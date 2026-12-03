//! Sampled-metrics overview (fleet tiles) and Grafana link configuration.
//! Requires a valid JWT.

use crate::{
    metrics_config::{GrafanaLink, MetricsConfig},
    metrics_store::{now_secs, MetricsStore, Overview},
    servers,
};
use loco_rs::prelude::*;
use serde::Serialize;

#[derive(Serialize)]
struct OverviewResponse {
    #[serde(flatten)]
    overview: Overview,
    /// `None` hides the "Open in Grafana" links in the UI.
    grafana: Option<GrafanaLink>,
}

async fn overview(_auth: auth::JWT, State(ctx): State<AppContext>) -> Result<Response> {
    let cfg = MetricsConfig::from_settings(ctx.config.settings.as_ref());
    let (list, _) = servers::resolve();
    let ids: Vec<String> = list.into_iter().map(|s| s.id).collect();
    format::json(OverviewResponse {
        overview: MetricsStore::global().overview(&ids, now_secs()),
        grafana: cfg.grafana_link(),
    })
}

pub fn routes() -> Routes {
    Routes::new()
        .prefix("/api/metrics")
        .add("/overview", get(overview))
}
