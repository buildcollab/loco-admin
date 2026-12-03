//! Sampler, scrape auth and the metrics API against a stub Loco server.

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use loco_admin::{
    app::App,
    initializers::sampler::sample_once,
    metrics_store::{MetricsStore, StoreSettings},
    servers,
};
use loco_rs::testing::prelude::*;
use serde_json::{json, Value};
use serial_test::serial;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use super::prepare_data;

const TOKEN: &str = "stub-secret";

#[derive(Default)]
struct Stub {
    scrapes: AtomicU64,
    /// `(path, authorization header)` of every request.
    seen: Mutex<Vec<(String, Option<String>)>>,
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(&format!("Bearer {TOKEN}"))
}

fn record(stub: &Stub, path: &str, headers: &HeaderMap) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    stub.seen.lock().unwrap().push((path.to_string(), auth));
}

async fn metrics(State(stub): State<Arc<Stub>>, headers: HeaderMap) -> impl IntoResponse {
    record(&stub, "/_metrics", &headers);
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, String::new());
    }
    let n = stub.scrapes.fetch_add(1, Ordering::SeqCst) + 1;
    // 200 requests, 20 of them 5xx, per scrape; all faster than 100 ms.
    let ok = 180 * n;
    let err = 20 * n;
    let all = ok + err;
    let body = format!(
        "# TYPE loco_instance_info gauge\nloco_instance_info{{instance=\"stub-task\"}} 1\n\
         # TYPE loco_start_time_seconds gauge\nloco_start_time_seconds 1700000000\n\
         # TYPE loco_http_requests_total counter\n\
         loco_http_requests_total{{method=\"GET\",path=\"/x\",status=\"200\"}} {ok}\n\
         loco_http_requests_total{{method=\"GET\",path=\"/x\",status=\"500\"}} {err}\n\
         # TYPE loco_http_request_duration_seconds histogram\n\
         loco_http_request_duration_seconds_bucket{{method=\"GET\",path=\"/x\",le=\"0.1\"}} {all}\n\
         loco_http_request_duration_seconds_bucket{{method=\"GET\",path=\"/x\",le=\"+Inf\"}} {all}\n\
         loco_http_request_duration_seconds_sum{{method=\"GET\",path=\"/x\"}} 1\n\
         loco_http_request_duration_seconds_count{{method=\"GET\",path=\"/x\"}} {all}\n\
         # TYPE loco_queue_jobs gauge\nloco_queue_jobs{{status=\"queued\"}} 4\n"
    );
    (StatusCode::OK, body)
}

async fn server_info(State(stub): State<Arc<Stub>>, headers: HeaderMap) -> impl IntoResponse {
    record(&stub, "/_server", &headers);
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    (
        StatusCode::OK,
        Json(json!({"name": "stub", "version": "1", "environment": "test"})),
    )
}

async fn ping(State(stub): State<Arc<Stub>>, headers: HeaderMap) -> Json<Value> {
    record(&stub, "/_ping", &headers);
    Json(json!({"ok": true}))
}

async fn start_stub() -> (String, Arc<Stub>) {
    let stub = Arc::new(Stub::default());
    let app = Router::new()
        .route("/_metrics", get(metrics))
        .route("/_server", get(server_info))
        .route("/_ping", get(ping))
        .route("/_health", get(ping))
        .route("/_readiness", get(ping))
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), stub)
}

fn configure(base: &str, token_env: Option<&str>) {
    let mut server = json!({"name": "stub", "base_url": base});
    if let Some(t) = token_env {
        server["token_env"] = json!(t);
    }
    std::env::set_var("LOCO_SERVERS", json!([server]).to_string());
    std::env::remove_var("LOCO_SERVERS_FILE");
    std::env::remove_var(servers::DEFAULT_TOKEN_ENV);
    let store = MetricsStore::global();
    store.clear();
    store.configure(StoreSettings::default(), true);
}

async fn get_json(request: &loco_rs::TestServer, token: &str, path: &str) -> (u16, Value) {
    let (name, value) = prepare_data::auth_header(token);
    let res = request.get(path).add_header(name, value).await;
    let status = res.status_code().as_u16();
    (
        status,
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

#[tokio::test]
#[serial]
async fn sampler_scrapes_with_bearer_token_and_serves_series() {
    let (base, stub) = start_stub().await;
    configure(&base, Some("STUB_TOKEN_OK"));
    std::env::set_var("STUB_TOKEN_OK", TOKEN);

    request::<App, _, _>(|request, ctx| async move {
        let user = prepare_data::init_user_login(&request, &ctx).await;
        let client = servers::http_client(Duration::from_secs(3));

        sample_once(MetricsStore::global(), &client).await;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        sample_once(MetricsStore::global(), &client).await;

        let (status, ts) = get_json(
            &request,
            &user.token,
            "/api/servers/stub/timeseries?window=15m&per_instance=1",
        )
        .await;
        assert_eq!(status, 200, "{ts}");
        assert_eq!(ts["status"]["stale"], false);
        assert_eq!(ts["status"]["consecutive_failures"], 0);
        let rate = ts["fleet"]["latest"]["req_rate"].as_f64().unwrap();
        // 200 requests in ~1.1 s
        assert!(rate > 50.0 && rate < 250.0, "req_rate was {rate}");
        let ratio = ts["fleet"]["latest"]["err_ratio"].as_f64().unwrap();
        assert!((ratio - 0.1).abs() < 1e-6, "err_ratio was {ratio}");
        assert!(ts["fleet"]["latest"]["latency_p95"].as_f64().unwrap() <= 0.1);
        assert_eq!(ts["fleet"]["latest"]["queue_queued"], 4.0);
        assert_eq!(ts["fleet"]["live_instances"], 1);
        assert_eq!(ts["instances"][0]["instance"], "stub-task");
        assert!(ts["instances"][0]["series"]["req_rate"].is_array());
        assert!(ts["series_meta"].as_array().unwrap().len() >= 14);

        // Overview, including the Grafana link from test.yaml.
        let (status, ov) = get_json(&request, &user.token, "/api/metrics/overview").await;
        assert_eq!(status, 200);
        assert_eq!(ov["grafana"]["base_url"], "https://grafana.test.example");
        assert!(ov["totals"]["req_rate"].as_f64().unwrap() > 50.0);
        assert_eq!(ov["servers"][0]["id"], "stub");

        // Bad inputs.
        let (status, _) = get_json(
            &request,
            &user.token,
            "/api/servers/stub/timeseries?window=banana",
        )
        .await;
        assert_eq!(status, 400);
        let (status, _) = get_json(&request, &user.token, "/api/servers/nope/timeseries").await;
        assert_eq!(status, 404);
    })
    .await;

    // The token went to /_metrics only on the sampler path, never to health probes.
    let seen = stub.seen.lock().unwrap().clone();
    assert!(seen
        .iter()
        .filter(|(p, _)| p == "/_metrics")
        .all(|(_, a)| a.as_deref() == Some("Bearer stub-secret")));
}

#[tokio::test]
#[serial]
async fn collect_sends_token_to_metrics_and_info_but_not_probes() {
    let (base, stub) = start_stub().await;
    configure(&base, Some("STUB_TOKEN_OK2"));
    std::env::set_var("STUB_TOKEN_OK2", TOKEN);

    request::<App, _, _>(|request, ctx| async move {
        let user = prepare_data::init_user_login(&request, &ctx).await;
        let (status, body) = get_json(&request, &user.token, "/api/servers").await;
        assert_eq!(status, 200);
        let s = &body["servers"][0];
        assert_eq!(s["status"], "up");
        assert_eq!(s["metrics"]["ok"], true);
        assert_eq!(s["server_info"]["ok"], true);
        // Histogram grouped as one family with suffixes.
        let fams = s["metrics"]["families"].as_array().unwrap();
        let hist = fams
            .iter()
            .find(|f| f["name"] == "loco_http_request_duration_seconds")
            .expect("histogram family");
        assert_eq!(hist["type"], "histogram");
        assert!(hist["samples"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["suffix"] == "bucket"));
        // The token itself is never serialised.
        assert!(!body.to_string().contains(TOKEN));
        assert_eq!(s["server"]["has_token"], true);
    })
    .await;

    let seen = stub.seen.lock().unwrap().clone();
    for (path, auth) in seen {
        match path.as_str() {
            "/_metrics" | "/_server" => {
                assert_eq!(auth.as_deref(), Some("Bearer stub-secret"), "{path}")
            }
            _ => assert_eq!(auth, None, "{path} must not receive the token"),
        }
    }
}

#[tokio::test]
#[serial]
async fn wrong_or_missing_token_is_reported_not_hidden() {
    let (base, _stub) = start_stub().await;

    // Wrong token -> 401 from the stub, recorded as a failure.
    configure(&base, Some("STUB_TOKEN_BAD"));
    std::env::set_var("STUB_TOKEN_BAD", "nope");
    let client = servers::http_client(Duration::from_secs(3));
    sample_once(MetricsStore::global(), &client).await;
    let ts = MetricsStore::global().timeseries(
        "stub",
        loco_admin::metrics_store::now_secs(),
        &Default::default(),
    );
    assert_eq!(ts.status.consecutive_failures, 1);
    assert_eq!(ts.status.last_error.as_deref(), Some("HTTP 401"));
    assert!(ts.status.stale);

    // Configured but unset env var -> explicit error, nothing sent.
    configure(&base, Some("STUB_TOKEN_UNSET"));
    std::env::remove_var("STUB_TOKEN_UNSET");
    sample_once(MetricsStore::global(), &client).await;
    let ts = MetricsStore::global().timeseries(
        "stub",
        loco_admin::metrics_store::now_secs(),
        &Default::default(),
    );
    assert_eq!(
        ts.status.last_error.as_deref(),
        Some("token env var STUB_TOKEN_UNSET is not set")
    );

    // No token configured at all -> stub answers 401.
    configure(&base, None);
    sample_once(MetricsStore::global(), &client).await;
    let ts = MetricsStore::global().timeseries(
        "stub",
        loco_admin::metrics_store::now_secs(),
        &Default::default(),
    );
    assert_eq!(ts.status.last_error.as_deref(), Some("HTTP 401"));
}

#[tokio::test]
#[serial]
async fn unreachable_server_becomes_stale_failure() {
    configure("http://127.0.0.1:1", None);
    let client = servers::http_client(Duration::from_secs(2));
    sample_once(MetricsStore::global(), &client).await;
    let ts = MetricsStore::global().timeseries(
        "stub",
        loco_admin::metrics_store::now_secs(),
        &Default::default(),
    );
    assert_eq!(ts.status.last_error.as_deref(), Some("connection failed"));
    assert!(ts.instances.is_empty());
}
