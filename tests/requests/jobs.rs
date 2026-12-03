//! The jobs console against a `pg_loco_queue` created by loco itself
//! (`initialize_database`), including its unique-key index, retry attempts and
//! heartbeat semantics.

use loco_admin::app::App;
use loco_rs::{bgworker::pg, testing::prelude::*};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use serde_json::{json, Value};
use serial_test::serial;

use super::prepare_data;

type Req = loco_rs::TestServer;

async fn act(request: &Req, token: &str, body: Value) -> Value {
    let (n, v) = prepare_data::auth_header(token);
    let res = request
        .post("/api/jobs/actions")
        .add_header(n, v)
        .json(&body)
        .await;
    assert_eq!(res.status_code(), 200, "{}", res.text());
    serde_json::from_str(&res.text()).unwrap()
}

async fn get(request: &Req, token: &str, path: &str) -> Value {
    let (n, v) = prepare_data::auth_header(token);
    let res = request.get(path).add_header(n, v).await;
    assert_eq!(res.status_code(), 200, "{}", res.text());
    serde_json::from_str(&res.text()).unwrap()
}

async fn sql(ctx: &loco_rs::app::AppContext, q: &str) {
    ctx.db.execute_unprepared(q).await.unwrap();
}

async fn status_of(ctx: &loco_rs::app::AppContext, id: &str) -> String {
    ctx.db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT status FROM pg_loco_queue WHERE id = $1",
            [id.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<String>("", "status")
        .unwrap()
}

async fn queued_in_future(ctx: &loco_rs::app::AppContext, id: &str) -> bool {
    ctx.db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT run_at > NOW() + INTERVAL '1 minute' AS later FROM pg_loco_queue WHERE id = $1",
            [id.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<bool>("", "later")
        .unwrap()
}

#[tokio::test]
#[serial]
async fn the_table_is_loco_s_and_listing_exposes_its_new_columns() {
    request::<App, _, _>(|request, ctx| async move {
        prepare_data::reset_queue(&ctx).await;
        let pool = ctx.db.get_postgres_connection_pool();
        let unique = pg::enqueue_unique(pool, "SendEmail", json!({"to": "a"}), None, Some(7), "welcome:1")
            .await
            .unwrap();
        // Same name and key while queued: the same job comes back.
        let again = pg::enqueue_unique(pool, "SendEmail", json!({"to": "a"}), None, Some(7), "welcome:1")
            .await
            .unwrap();
        assert_eq!(unique, again);
        sql(&ctx, "UPDATE pg_loco_queue SET attempts = 2 WHERE id = (SELECT id FROM pg_loco_queue LIMIT 1)").await;

        let user = prepare_data::init_user_login(&request, &ctx).await;
        let page = get(&request, &user.token, "/api/jobs").await;
        assert_eq!(page["total"], 1);
        let row = &page["rows"][0];
        assert_eq!(row["unique_key"], "welcome:1");
        assert_eq!(row["priority"], 7);
        assert_eq!(row["attempts"], 2);
        assert_eq!(row["status"], "queued");

        let stats = get(&request, &user.token, "/api/jobs/stats").await;
        assert_eq!(stats["by_status"]["queued"], 1);
        assert_eq!(stats["retrying"], 1, "queued with attempts > 0 is a retry");
        let one = get(&request, &user.token, &format!("/api/jobs/{unique}")).await;
        assert_eq!(one["unique_key"], "welcome:1");
    })
    .await;
}

#[tokio::test]
#[serial]
async fn requeue_moves_finished_jobs_and_leaves_running_and_queued_ones() {
    request::<App, _, _>(|request, ctx| async move {
        prepare_data::reset_queue(&ctx).await;
        sql(
            &ctx,
            "INSERT INTO pg_loco_queue (id, name, task_data, status, run_at, attempts) VALUES
            ('f', 'W', '{}', 'failed',     NOW() + INTERVAL '2 hour', 3),
            ('c', 'W', '{}', 'cancelled',  NOW(), 0),
            ('d', 'W', '{}', 'completed',  NOW(), 0),
            ('q', 'W', '{}', 'queued',     NOW() + INTERVAL '2 hour', 0),
            ('live', 'W', '{}', 'processing', NOW(), 0)",
        )
        .await;
        sql(
            &ctx,
            "INSERT INTO pg_loco_queue (id, name, task_data, status, run_at, updated_at) VALUES
            ('stale', 'W', '{}', 'processing', NOW(), NOW() - INTERVAL '2 hour')",
        )
        .await;
        let user = prepare_data::init_user_login(&request, &ctx).await;

        let r = act(
            &request,
            &user.token,
            json!({"intent": "requeue", "ids": ["f","c","d","q","live","stale","missing"]}),
        )
        .await;
        assert_eq!(r["affected"], 4, "{r}");
        assert_eq!(
            r["skipped"], 3,
            "queued, live and missing are left alone: {r}"
        );
        for id in ["f", "c", "d", "stale"] {
            assert_eq!(status_of(&ctx, id).await, "queued", "{id}");
        }
        assert_eq!(
            status_of(&ctx, "live").await,
            "processing",
            "fresh heartbeat: not requeued"
        );
        assert!(
            queued_in_future(&ctx, "q").await,
            "requeue does not touch a queued job"
        );
        // run_at was pulled to now for the one that was due in 2 hours.
        assert!(!queued_in_future(&ctx, "f").await);
        // Attempts are the queue's bookkeeping; the console leaves them alone.
        let one = get(&request, &user.token, "/api/jobs/f").await;
        assert_eq!(one["attempts"], 3);
    })
    .await;
}

#[tokio::test]
#[serial]
async fn run_now_pulls_queued_jobs_forward_and_requeues_finished_ones() {
    request::<App, _, _>(|request, ctx| async move {
        prepare_data::reset_queue(&ctx).await;
        sql(
            &ctx,
            "INSERT INTO pg_loco_queue (id, name, task_data, status, run_at) VALUES
            ('later', 'W', '{}', 'queued', NOW() + INTERVAL '3 hour'),
            ('failed', 'W', '{}', 'failed', NOW()),
            ('live', 'W', '{}', 'processing', NOW())",
        )
        .await;
        let user = prepare_data::init_user_login(&request, &ctx).await;
        let r = act(
            &request,
            &user.token,
            json!({"intent": "run-now", "ids": ["later","failed","live"]}),
        )
        .await;
        assert_eq!(r["affected"], 2, "{r}");
        assert_eq!(r["skipped"], 1, "{r}");
        assert!(!queued_in_future(&ctx, "later").await);
        assert_eq!(status_of(&ctx, "failed").await, "queued");
        assert_eq!(status_of(&ctx, "live").await, "processing");
    })
    .await;
}

#[tokio::test]
#[serial]
async fn requeue_respects_the_unique_key_index() {
    request::<App, _, _>(|request, ctx| async move {
        prepare_data::reset_queue(&ctx).await;
        // Two failed twins (the index only covers queued rows), and a failed
        // job whose twin is already queued.
        sql(
            &ctx,
            "INSERT INTO pg_loco_queue (id, name, task_data, status, run_at, unique_key) VALUES
            ('a1', 'W', '{}', 'failed', NOW(), 'k1'),
            ('a2', 'W', '{}', 'failed', NOW(), 'k1'),
            ('b1', 'W', '{}', 'queued', NOW(), 'k2'),
            ('b2', 'W', '{}', 'failed', NOW(), 'k2'),
            ('c1', 'OtherWorker', '{}', 'failed', NOW(), 'k1')",
        )
        .await;
        let user = prepare_data::init_user_login(&request, &ctx).await;

        let r = act(
            &request,
            &user.token,
            json!({"intent": "requeue", "ids": ["a1","a2","b2","c1"]}),
        )
        .await;
        // a1 and c1 (different worker name: not a twin) move; a2 loses to a1;
        // b2 loses to the queued b1.
        assert_eq!(r["affected"], 2, "{r}");
        assert_eq!(r["skipped"], 2, "{r}");
        assert_eq!(status_of(&ctx, "a1").await, "queued");
        assert_eq!(status_of(&ctx, "a2").await, "failed");
        assert_eq!(status_of(&ctx, "b2").await, "failed");
        assert_eq!(status_of(&ctx, "c1").await, "queued");
    })
    .await;
}

#[tokio::test]
#[serial]
async fn requeue_all_failed_matches_the_queues_retry_failed() {
    request::<App, _, _>(|request, ctx| async move {
        prepare_data::reset_queue(&ctx).await;
        sql(
            &ctx,
            "INSERT INTO pg_loco_queue (id, name, task_data, status, run_at, unique_key) VALUES
            ('p1', 'W', '{}', 'failed', NOW(), NULL),
            ('p2', 'W', '{}', 'failed', NOW(), NULL),
            ('u1', 'W', '{}', 'failed', NOW(), 'k'),
            ('u2', 'W', '{}', 'failed', NOW(), 'k'),
            ('t1', 'W', '{}', 'queued', NOW(), 'other'),
            ('t2', 'W', '{}', 'failed', NOW(), 'other')",
        )
        .await;
        let user = prepare_data::init_user_login(&request, &ctx).await;
        let r = act(
            &request,
            &user.token,
            json!({"intent": "requeue-all-failed"}),
        )
        .await;
        // p1, p2, and one of the u twins; t2 stays failed behind its queued twin.
        assert_eq!(r["affected"], 3, "{r}");
        assert_eq!(r["skipped"], 2, "{r}");
        assert_eq!(status_of(&ctx, "p1").await, "queued");
        assert_eq!(status_of(&ctx, "u1").await, "queued");
        assert_eq!(status_of(&ctx, "u2").await, "failed");
        assert_eq!(status_of(&ctx, "t2").await, "failed");
    })
    .await;
}

#[tokio::test]
#[serial]
async fn cancel_only_stops_jobs_that_have_not_started() {
    request::<App, _, _>(|request, ctx| async move {
        prepare_data::reset_queue(&ctx).await;
        sql(
            &ctx,
            "INSERT INTO pg_loco_queue (id, name, task_data, status, run_at) VALUES
            ('q', 'W', '{}', 'queued', NOW()),
            ('p', 'W', '{}', 'processing', NOW())",
        )
        .await;
        let user = prepare_data::init_user_login(&request, &ctx).await;
        let r = act(
            &request,
            &user.token,
            json!({"intent": "cancel", "ids": ["q","p"]}),
        )
        .await;
        assert_eq!(r["affected"], 1, "{r}");
        assert_eq!(r["skipped"], 1, "{r}");
        assert_eq!(status_of(&ctx, "q").await, "cancelled");
        assert_eq!(status_of(&ctx, "p").await, "processing");
        // Cancelled jobs can come back through requeue.
        let r = act(
            &request,
            &user.token,
            json!({"intent": "requeue", "ids": ["q"]}),
        )
        .await;
        assert_eq!(r["affected"], 1, "{r}");
    })
    .await;
}

#[tokio::test]
#[serial]
async fn stats_report_stranded_processing_jobs() {
    request::<App, _, _>(|request, ctx| async move {
        prepare_data::reset_queue(&ctx).await;
        sql(
            &ctx,
            "INSERT INTO pg_loco_queue (id, name, task_data, status, run_at, updated_at) VALUES
            ('live', 'W', '{}', 'processing', NOW(), NOW()),
            ('gone', 'W', '{}', 'processing', NOW(), NOW() - INTERVAL '1 hour')",
        )
        .await;
        let user = prepare_data::init_user_login(&request, &ctx).await;
        let stats = get(&request, &user.token, "/api/jobs/stats").await;
        assert_eq!(stats["by_status"]["processing"], 2);
        assert_eq!(stats["stale"], 1);
    })
    .await;
}
