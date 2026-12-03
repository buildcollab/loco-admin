//! Servers console: discover other Loco servers and fetch their health,
//! `/_server` manifest and `/_metrics` (the endpoints added in the fork).
//!
//! Discovery is pluggable behind [`Resolver`]; only [`StaticResolver`] (a fixed
//! list from configuration) is implemented today, but dynamic resolvers
//! (Kubernetes, service registries) can be added without touching collection.

use crate::promtext::{self, PromFamily};
use serde::Serialize;
use std::time::Duration;

/* --------------------------------------------------------------- resolver */

#[derive(Debug, Clone, Serialize)]
pub struct Server {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub tags: Vec<String>,
    pub metrics_path: Option<String>,
    pub source: String,
    /// Name of the env var holding the bearer token sent to this server's
    /// `/_metrics` and `/_server`. Never serialised; the token itself is only
    /// read from the environment at request time.
    #[serde(skip_serializing)]
    pub token_env: Option<String>,
    /// Whether scrapes to this server carry an `Authorization` header.
    pub has_token: bool,
}

/// Env var holding a bearer token used for servers without their own `token_env`.
pub const DEFAULT_TOKEN_ENV: &str = "LOCO_SERVERS_TOKEN";

impl Server {
    /// Resolve the bearer token for this server from the environment.
    ///
    /// `Ok(None)` means scrapes are unauthenticated. `Err` means a token was
    /// configured but its env var is unset or empty, which is surfaced instead
    /// of silently scraping without credentials.
    pub fn bearer(&self) -> Result<Option<String>, String> {
        let nonempty = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        match &self.token_env {
            Some(name) => nonempty(name)
                .map(|t| Some(t.trim().to_string()))
                .ok_or_else(|| format!("token env var {name} is not set")),
            None => Ok(nonempty(DEFAULT_TOKEN_ENV).map(|t| t.trim().to_string())),
        }
    }
}

#[derive(Debug, serde::Deserialize)]
struct RawServer {
    name: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    metrics_path: Option<String>,
    #[serde(default)]
    token_env: Option<String>,
}

fn slug(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() {
        "server".to_string()
    } else {
        s
    }
}

/// Load the static server list from `LOCO_SERVERS` (inline JSON) or
/// `LOCO_SERVERS_FILE` (JSON/YAML: a bare list or `{ servers: [...] }`).
/// Returns `(servers, resolver_error)`.
pub fn resolve() -> (Vec<Server>, Option<String>) {
    let raw = if let Ok(inline) = std::env::var("LOCO_SERVERS") {
        Some(inline)
    } else if let Ok(path) = std::env::var("LOCO_SERVERS_FILE") {
        match std::fs::read_to_string(&path) {
            Ok(s) => Some(s),
            Err(_) => return (Vec::new(), Some(format!("could not read {path}"))),
        }
    } else {
        None
    };

    let Some(raw) = raw else {
        return (Vec::new(), None);
    };

    // serde_yaml parses JSON too, so it covers both env and file formats.
    let list: Vec<RawServer> = match serde_yaml::from_str::<ServersDoc>(&raw) {
        Ok(doc) => doc.into_list(),
        Err(err) => return (Vec::new(), Some(err.to_string())),
    };

    let mut seen = std::collections::HashSet::new();
    let mut servers = Vec::new();
    for r in list {
        let base = r.base_url.or(r.url).unwrap_or_default();
        if base.is_empty() {
            return (
                Vec::new(),
                Some(format!("server \"{}\" is missing base_url", r.name)),
            );
        }
        let base_url = base.trim_end_matches('/').to_string();
        let mut id = slug(&r.name);
        let mut n = 2;
        while !seen.insert(id.clone()) {
            id = format!("{}-{}", slug(&r.name), n);
            n += 1;
        }
        servers.push(Server {
            id,
            name: r.name,
            base_url,
            tags: r.tags.unwrap_or_default(),
            metrics_path: r.metrics_path.map(|p| {
                if p.starts_with('/') {
                    p
                } else {
                    format!("/{p}")
                }
            }),
            source: "static".to_string(),
            has_token: r.token_env.is_some()
                || std::env::var(DEFAULT_TOKEN_ENV).is_ok_and(|v| !v.trim().is_empty()),
            token_env: r.token_env.filter(|n| !n.trim().is_empty()),
        });
    }
    (servers, None)
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ServersDoc {
    Wrapped { servers: Vec<RawServer> },
    Bare(Vec<RawServer>),
}

impl ServersDoc {
    fn into_list(self) -> Vec<RawServer> {
        match self {
            Self::Wrapped { servers } => servers,
            Self::Bare(list) => list,
        }
    }
}

/* ------------------------------------------------------------- collection */

const HEALTH_PROBES: [(&str, &str); 3] = [
    ("ping", "/_ping"),
    ("health", "/_health"),
    ("readiness", "/_readiness"),
];
const SERVER_INFO_PATH: &str = "/_server";
const DEFAULT_METRICS_PATH: &str = "/_metrics";

#[derive(Debug, Serialize)]
pub struct Probe {
    pub key: String,
    pub path: String,
    pub ok: bool,
    pub status: u16,
    pub latency_ms: Option<u128>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct MetricsResult {
    pub ok: bool,
    pub path: String,
    pub not_found: bool,
    pub error: Option<String>,
    /// Families as served to the UI: each capped at [`API_SAMPLES_PER_FAMILY`]
    /// samples (see `PromFamily::truncated` / `sample_total`).
    pub families: Vec<PromFamily>,
    /// Samples parsed from the scrape (before the per-family API cap).
    pub sample_count: usize,
    /// Sample lines the parser could not read.
    pub skipped_lines: usize,
    /// The scrape hit the parser's hard limit and later samples were dropped.
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct ServerInfoResult {
    pub ok: bool,
    pub not_found: bool,
    pub error: Option<String>,
    pub info: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct ServerMetrics {
    pub server: Server,
    pub status: String, // up | degraded | down
    pub latency_ms: Option<u128>,
    pub probes: Vec<Probe>,
    pub server_info: ServerInfoResult,
    pub metrics: MetricsResult,
    pub uptime_seconds: Option<f64>,
}

fn client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .unwrap_or_default()
}

pub fn http_client(timeout: Duration) -> reqwest::Client {
    client(timeout)
}

pub fn timeout_ms() -> u64 {
    std::env::var("METRICS_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(4000)
}

async fn run_probe(client: &reqwest::Client, base: &str, key: &str, path: &str) -> Probe {
    let start = std::time::Instant::now();
    match client.get(format!("{base}{path}")).send().await {
        Ok(resp) => {
            let status = resp.status();
            let latency = start.elapsed().as_millis();
            let mut ok = status.is_success();
            if let Ok(body) = resp.json::<serde_json::Value>().await {
                if let Some(b) = body.get("ok").and_then(serde_json::Value::as_bool) {
                    ok = ok && b;
                }
            }
            Probe {
                key: key.to_string(),
                path: path.to_string(),
                ok,
                status: status.as_u16(),
                latency_ms: Some(latency),
                error: None,
            }
        }
        Err(err) => Probe {
            key: key.to_string(),
            path: path.to_string(),
            ok: false,
            status: 0,
            latency_ms: None,
            error: Some(short_err(&err)),
        },
    }
}

/// Cap per family in the `/api/servers` response. The sampler works on the full
/// parse; this only bounds what is sent to the browser.
pub const API_SAMPLES_PER_FAMILY: usize = 1000;

/// Largest `/_metrics` body accepted.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// GET `url`, attaching the bearer token (marked sensitive so it is redacted in
/// debug output).
fn authed_get(
    client: &reqwest::Client,
    url: String,
    bearer: Option<&str>,
) -> reqwest::RequestBuilder {
    let req = client.get(url);
    match bearer.and_then(|t| reqwest::header::HeaderValue::from_str(&format!("Bearer {t}")).ok()) {
        Some(mut value) => {
            value.set_sensitive(true);
            req.header(reqwest::header::AUTHORIZATION, value)
        }
        None => req,
    }
}

async fn fetch_server_info(
    client: &reqwest::Client,
    base: &str,
    bearer: Option<&str>,
) -> ServerInfoResult {
    match authed_get(client, format!("{base}{SERVER_INFO_PATH}"), bearer)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                return ServerInfoResult {
                    ok: false,
                    not_found: status.as_u16() == 404,
                    error: Some(format!("HTTP {}", status.as_u16())),
                    info: None,
                };
            }
            match resp.json::<serde_json::Value>().await {
                Ok(info) => ServerInfoResult {
                    ok: true,
                    not_found: false,
                    error: None,
                    info: Some(info),
                },
                Err(err) => ServerInfoResult {
                    ok: false,
                    not_found: false,
                    error: Some(short_err(&err)),
                    info: None,
                },
            }
        }
        Err(err) => ServerInfoResult {
            ok: false,
            not_found: false,
            error: Some(short_err(&err)),
            info: None,
        },
    }
}

/// Why a scrape failed.
#[derive(Debug, Clone)]
pub struct ScrapeError {
    pub message: String,
    pub not_found: bool,
}

impl ScrapeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            not_found: false,
        }
    }
}

/// Fetch and parse one `/_metrics` body (full parse, no API cap).
pub async fn fetch_parsed(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    bearer: Option<&str>,
) -> Result<promtext::Parsed, ScrapeError> {
    let mut resp = authed_get(client, format!("{base}{path}"), bearer)
        .send()
        .await
        .map_err(|e| ScrapeError::new(short_err(&e)))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(ScrapeError {
            message: format!("HTTP {}", status.as_u16()),
            not_found: status.as_u16() == 404,
        });
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ScrapeError::new(short_err(&e)))?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(ScrapeError::new(format!(
                "metrics body larger than {} MiB",
                MAX_BODY_BYTES / 1024 / 1024
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(promtext::parse(&String::from_utf8_lossy(&body)))
}

/// Scrape `/_metrics` of a server (resolving its bearer token), for the sampler.
pub async fn scrape_server(
    client: &reqwest::Client,
    server: &Server,
) -> Result<promtext::Parsed, ScrapeError> {
    let bearer = server.bearer().map_err(ScrapeError::new)?;
    let path = server
        .metrics_path
        .as_deref()
        .unwrap_or(DEFAULT_METRICS_PATH);
    fetch_parsed(client, &server.base_url, path, bearer.as_deref()).await
}

async fn scrape_metrics(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    bearer: Result<Option<String>, String>,
) -> MetricsResult {
    let failed = |e: ScrapeError| MetricsResult {
        ok: false,
        path: path.to_string(),
        not_found: e.not_found,
        error: Some(e.message),
        families: Vec::new(),
        sample_count: 0,
        skipped_lines: 0,
        truncated: false,
    };
    let bearer = match bearer {
        Ok(b) => b,
        Err(msg) => return failed(ScrapeError::new(msg)),
    };
    match fetch_parsed(client, base, path, bearer.as_deref()).await {
        Ok(mut parsed) => {
            for f in &mut parsed.families {
                f.limit(API_SAMPLES_PER_FAMILY);
            }
            MetricsResult {
                ok: true,
                path: path.to_string(),
                not_found: false,
                error: None,
                families: parsed.families,
                sample_count: parsed.sample_count,
                skipped_lines: parsed.skipped_lines,
                truncated: parsed.truncated,
            }
        }
        Err(e) => failed(e),
    }
}

fn short_err(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        "request timed out".to_string()
    } else if err.is_connect() {
        "connection failed".to_string()
    } else {
        err.to_string()
    }
}

fn derive_status(probes: &[Probe]) -> String {
    let ping_ok = probes
        .iter()
        .find(|p| p.key == "ping")
        .is_some_and(|p| p.ok);
    if !ping_ok {
        return "down".to_string();
    }
    let dep_failing = probes.iter().any(|p| p.key != "ping" && !p.ok);
    if dep_failing {
        "degraded".to_string()
    } else {
        "up".to_string()
    }
}

pub async fn collect_one(server: Server, timeout: Duration) -> ServerMetrics {
    let client = client(timeout);
    let base = server.base_url.clone();

    let probes_fut = futures::future::join_all(
        HEALTH_PROBES
            .iter()
            .map(|(key, path)| run_probe(&client, &base, key, path)),
    );
    // One token lookup per collection; failures surface in the info/metrics
    // results instead of silently scraping unauthenticated.
    let bearer = server.bearer();
    let info_fut = async {
        match &bearer {
            Ok(b) => fetch_server_info(&client, &base, b.as_deref()).await,
            Err(msg) => ServerInfoResult {
                ok: false,
                not_found: false,
                error: Some(msg.clone()),
                info: None,
            },
        }
    };
    let metrics_path = server
        .metrics_path
        .clone()
        .unwrap_or_else(|| DEFAULT_METRICS_PATH.to_string());
    let metrics_fut = scrape_metrics(&client, &base, &metrics_path, bearer.clone());

    let (probes, server_info, metrics) = futures::join!(probes_fut, info_fut, metrics_fut);

    let latency_ms = probes
        .iter()
        .find(|p| p.key == "ping")
        .and_then(|p| p.latency_ms);
    let uptime_seconds = metrics
        .families
        .iter()
        .find(|f| f.name == "loco_uptime_seconds")
        .and_then(|f| f.samples.first())
        .map(|s| s.value);

    ServerMetrics {
        status: derive_status(&probes),
        latency_ms,
        probes,
        server_info,
        metrics,
        uptime_seconds,
        server,
    }
}

pub async fn collect_all(servers: Vec<Server>, timeout: Duration) -> Vec<ServerMetrics> {
    futures::future::join_all(servers.into_iter().map(|s| collect_one(s, timeout))).await
}
