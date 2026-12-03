//! Servers console API. Resolves the configured Loco servers and fetches their
//! health, `/_server` manifest and `/_metrics`, and serves the sampled
//! time series. Every handler requires a valid JWT.

use crate::{
    metrics_store::{now_secs, MetricsStore, Query as SeriesQuery},
    servers,
};
use loco_rs::prelude::*;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Serialize)]
struct ServersResponse {
    servers: Vec<servers::ServerMetrics>,
    resolver_error: Option<String>,
    configured: bool,
}

async fn index(_auth: auth::JWT, State(_ctx): State<AppContext>) -> Result<Response> {
    let (list, resolver_error) = servers::resolve();
    let configured = !list.is_empty() || resolver_error.is_some();
    let timeout = Duration::from_millis(servers::timeout_ms());
    let metrics = servers::collect_all(list, timeout).await;

    format::json(ServersResponse {
        servers: metrics,
        resolver_error,
        configured,
    })
}

#[derive(Debug, Deserialize)]
struct TimeseriesParams {
    /// `15m`, `1h`, `2h`, `90s` or plain seconds. Default `1h`.
    window: Option<String>,
    /// Comma separated series keys; default all.
    series: Option<String>,
    /// `1`/`true` to include each instance's own series.
    per_instance: Option<String>,
    /// Comma separated keys for the per-instance series (default: `series`).
    instance_series: Option<String>,
    /// Upper bound on points per series (default 240).
    max_points: Option<usize>,
}

/// Parse `90`, `90s`, `15m`, `2h`, `1d` into seconds.
pub(crate) fn parse_window(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (digits, mult) = match raw.chars().last()? {
        's' => (&raw[..raw.len() - 1], 1),
        'm' => (&raw[..raw.len() - 1], 60),
        'h' => (&raw[..raw.len() - 1], 3600),
        'd' => (&raw[..raw.len() - 1], 86_400),
        c if c.is_ascii_digit() => (raw, 1),
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(mult)
}

fn split_keys(raw: Option<&str>) -> Vec<String> {
    raw.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToString::to_string)
            .collect()
    })
    .unwrap_or_default()
}

async fn timeseries(
    _auth: auth::JWT,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<TimeseriesParams>,
) -> Result<Response> {
    let (list, _) = servers::resolve();
    if !list.iter().any(|s| s.id == id) {
        return not_found();
    }
    let window_secs = match params.window.as_deref() {
        None => 3600,
        Some(w) => match parse_window(w) {
            Some(secs) if secs > 0 => secs,
            _ => return bad_request("invalid window; use e.g. 15m, 1h, 2h"),
        },
    };
    let query = SeriesQuery {
        window_secs,
        max_points: params.max_points.unwrap_or(240),
        per_instance: params
            .per_instance
            .as_deref()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
        series: split_keys(params.series.as_deref()),
        instance_series: split_keys(params.instance_series.as_deref()),
    };
    format::json(MetricsStore::global().timeseries(&id, now_secs(), &query))
}

pub fn routes() -> Routes {
    Routes::new()
        .prefix("/api/servers")
        .add("/", get(index))
        .add("/{id}/timeseries", get(timeseries))
}

#[cfg(test)]
mod tests {
    use super::parse_window;

    #[test]
    fn window_formats() {
        assert_eq!(parse_window("90"), Some(90));
        assert_eq!(parse_window("90s"), Some(90));
        assert_eq!(parse_window("15m"), Some(900));
        assert_eq!(parse_window("2h"), Some(7200));
        assert_eq!(parse_window("1d"), Some(86_400));
        assert_eq!(parse_window(""), None);
        assert_eq!(parse_window("h"), None);
        assert_eq!(parse_window("-5m"), None);
        assert_eq!(parse_window("abc"), None);
        assert_eq!(parse_window("99999999999999999999h"), None);
    }
}
