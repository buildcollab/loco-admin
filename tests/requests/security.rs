//! Every `/api/*` route except the auth flow must reject requests without a
//! valid JWT, and destructive routes must not act before rejecting.

use loco_admin::app::App;
use loco_rs::testing::prelude::*;
use sea_orm::ConnectionTrait;
use serde_json::json;
use serial_test::serial;

use super::prepare_data;

/// `(method, path)` of every protected route.
const PROTECTED: &[(&str, &str)] = &[
    ("GET", "/api/jobs"),
    ("GET", "/api/jobs/stats"),
    ("GET", "/api/jobs/facets"),
    ("GET", "/api/jobs/some-id"),
    ("POST", "/api/jobs/actions"),
    ("GET", "/api/scheduler"),
    ("GET", "/api/servers"),
    ("GET", "/api/servers/web/timeseries"),
    ("GET", "/api/metrics/overview"),
    ("GET", "/api/auth/current"),
];

async fn send(
    request: &loco_rs::TestServer,
    method: &str,
    path: &str,
    auth: Option<(axum::http::HeaderName, axum::http::HeaderValue)>,
) -> (u16, String) {
    let mut req = match method {
        "GET" => request.get(path),
        "POST" => request.post(path).json(&json!({"intent": "delete-all"})),
        other => panic!("unsupported method {other}"),
    };
    if let Some((name, value)) = auth {
        req = req.add_header(name, value);
    }
    let res = req.await;
    (res.status_code().as_u16(), res.text())
}

async fn reset_queue(ctx: &loco_rs::app::AppContext) {
    for sql in [
        "DROP TABLE IF EXISTS pg_loco_queue",
        "CREATE TABLE pg_loco_queue (
            id VARCHAR NOT NULL, name VARCHAR NOT NULL, task_data JSONB NOT NULL,
            status VARCHAR NOT NULL DEFAULT 'queued', run_at TIMESTAMPTZ NOT NULL,
            interval BIGINT, created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(), tags JSONB)",
        "INSERT INTO pg_loco_queue (id, name, task_data, status, run_at)
         VALUES ('job-1', 'DownloadWorker', '{}', 'failed', NOW())",
    ] {
        ctx.db.execute_unprepared(sql).await.unwrap();
    }
}

async fn job_count(ctx: &loco_rs::app::AppContext) -> i64 {
    use sea_orm::{DbBackend, Statement};
    ctx.db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT COUNT(*)::bigint AS n FROM pg_loco_queue",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "n")
        .unwrap()
}

#[tokio::test]
#[serial]
async fn protected_routes_reject_missing_or_bad_tokens() {
    request::<App, _, _>(|request, _ctx| async move {
        for (method, path) in PROTECTED {
            let (status, _) = send(&request, method, path, None).await;
            assert_eq!(status, 401, "{method} {path} without token");

            let bad = prepare_data::auth_header("not-a-jwt");
            let (status, _) = send(&request, method, path, Some(bad)).await;
            assert_eq!(status, 401, "{method} {path} with garbage token");
        }
    })
    .await;
}

#[tokio::test]
#[serial]
async fn token_signed_with_another_secret_is_rejected() {
    request::<App, _, _>(|request, ctx| async move {
        let user = prepare_data::init_user_login(&request, &ctx).await;
        let forged = user
            .user
            .generate_jwt("abIJmWsBvRtRw7sQBTLX", 3600)
            .unwrap();
        for (method, path) in PROTECTED {
            let (status, _) = send(
                &request,
                method,
                path,
                Some(prepare_data::auth_header(&forged)),
            )
            .await;
            assert_eq!(status, 401, "{method} {path} with forged token");
        }
    })
    .await;
}

#[tokio::test]
#[serial]
async fn unauthenticated_destructive_actions_do_nothing() {
    request::<App, _, _>(|request, ctx| async move {
        reset_queue(&ctx).await;
        for intent in ["delete", "requeue-all-failed", "purge-status"] {
            let res = request
                .post("/api/jobs/actions")
                .json(&json!({"intent": intent, "ids": ["job-1"], "status": "failed"}))
                .await;
            assert_eq!(res.status_code(), 401);
        }
        assert_eq!(
            job_count(&ctx).await,
            1,
            "job must survive unauthenticated actions"
        );
    })
    .await;
}

#[tokio::test]
#[serial]
async fn authenticated_requests_succeed() {
    request::<App, _, _>(|request, ctx| async move {
        reset_queue(&ctx).await;
        let user = prepare_data::init_user_login(&request, &ctx).await;
        let auth = || Some(prepare_data::auth_header(&user.token));

        for path in [
            "/api/jobs",
            "/api/jobs/stats",
            "/api/jobs/facets",
            "/api/jobs/job-1",
            "/api/scheduler",
            "/api/servers",
            "/api/metrics/overview",
            "/api/auth/current",
        ] {
            let (status, body) = send(&request, "GET", path, auth()).await;
            assert_eq!(status, 200, "GET {path} with token: {body}");
        }

        let (_, body) = send(&request, "GET", "/api/jobs", auth()).await;
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(list["total"], 1);

        // Destructive action works with a token.
        let (name, value) = prepare_data::auth_header(&user.token);
        let res = request
            .post("/api/jobs/actions")
            .add_header(name, value)
            .json(&json!({"intent": "delete", "ids": ["job-1"]}))
            .await;
        assert_eq!(res.status_code(), 200);
        assert_eq!(job_count(&ctx).await, 0);
    })
    .await;
}

#[tokio::test]
#[serial]
async fn auth_entrypoints_and_health_stay_open() {
    request::<App, _, _>(|request, _ctx| async move {
        // login with bad credentials is a 401 from the handler itself, not the
        // extractor: it must still be reachable and answer in JSON.
        let res = request
            .post("/api/auth/login")
            .json(&json!({"email": "nobody@example.com", "password": "x"}))
            .await;
        assert_eq!(res.status_code(), 401);
        for path in ["/api/auth/register", "/api/auth/forgot"] {
            let res = request
                .post(path)
                .json(&json!({"email": "a@example.com"}))
                .await;
            assert_ne!(res.status_code(), 401, "{path} must not require a token");
        }
        assert_eq!(request.get("/_ping").await.status_code(), 200);
    })
    .await;
}
