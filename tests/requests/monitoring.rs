//! loco-admin's own `/_metrics` and `/_server`: closed without the bearer
//! token, and they describe loco-admin's own traffic with the loco families.

use loco_admin::app::App;
use loco_rs::{app::Hooks, boot::StartMode, environment::Environment, TestServer};
use serial_test::serial;
use std::net::SocketAddr;

const TOKEN: &str = "own-monitoring-token";

async fn server(token: Option<&str>) -> TestServer {
    let mut config = App::load_config(&Environment::Test).await.unwrap();
    config.server.monitoring.token = token.map(ToString::to_string);
    let boot = App::boot(StartMode::ServerOnly, &Environment::Test, config)
        .await
        .unwrap();
    TestServer::new(
        boot.router
            .unwrap()
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
}

fn bearer(value: &str) -> (axum::http::HeaderName, axum::http::HeaderValue) {
    (
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Bearer {value}")).unwrap(),
    )
}

#[tokio::test]
#[serial]
async fn metrics_and_server_info_require_the_monitoring_token() {
    let server = server(Some(TOKEN)).await;
    for path in ["/_metrics", "/_server"] {
        let res = server.get(path).await;
        assert_eq!(res.status_code(), 401, "{path} without token");
        let (n, v) = bearer("wrong");
        assert_eq!(
            server.get(path).add_header(n, v).await.status_code(),
            401,
            "{path} with a wrong token"
        );
        let (n, v) = bearer(TOKEN);
        assert_eq!(
            server.get(path).add_header(n, v).await.status_code(),
            200,
            "{path} with the token"
        );
    }
    // Probes stay open for load balancers.
    for path in ["/_ping", "/_health"] {
        assert_eq!(server.get(path).await.status_code(), 200, "{path}");
    }
}

#[tokio::test]
#[serial]
async fn metrics_report_own_requests_with_the_loco_families() {
    let server = server(Some(TOKEN)).await;
    server.get("/_ping").await;
    server.get("/api/jobs").await; // 401, still counted
    server.get("/no/such/route").await;
    let (n, v) = bearer(TOKEN);
    let body = server.get("/_metrics").add_header(n, v).await.text();
    // The registry is process-wide, so other tests' requests are in it too:
    // assert on series, not on counts.
    for needle in [
        "loco_http_requests_total{method=\"GET\",path=\"/_ping\",status=\"200\"}",
        "loco_http_requests_total{method=\"GET\",path=\"/api/jobs\",status=\"401\"}",
        "loco_http_requests_total{method=\"GET\",path=\"unmatched\",",
        "loco_http_request_duration_seconds_bucket{method=\"GET\",path=\"/_ping\",le=\"+Inf\"}",
        "loco_instance_info{instance=",
        "loco_db_pool_max_connections{pool=\"app\"}",
        "loco_build_info{",
    ] {
        assert!(body.contains(needle), "missing `{needle}` in:\n{body}");
    }
    // The route template, not the raw URI, labels the series.
    assert!(!body.contains("/no/such/route"));
}

#[tokio::test]
#[serial]
async fn an_empty_token_leaves_the_endpoints_open_for_development() {
    let server = server(None).await;
    assert_eq!(server.get("/_metrics").await.status_code(), 200);
}
