//! Background sampler: scrapes every configured server on a fixed interval and
//! feeds the in-memory [`MetricsStore`].
//!
//! Disabled by `settings.metrics.sampler.enable: false` (the test config does
//! this) so integration tests never start a background scraper.

use crate::{
    metrics_config::MetricsConfig,
    metrics_store::{now_secs, MetricsStore, StoreSettings},
    servers,
};
use async_trait::async_trait;
use loco_rs::{
    app::{AppContext, Initializer},
    Result,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STARTED: AtomicBool = AtomicBool::new(false);

pub struct SamplerInitializer;

#[async_trait]
impl Initializer for SamplerInitializer {
    fn name(&self) -> String {
        "metrics-sampler".to_string()
    }

    async fn before_run(&self, ctx: &AppContext) -> Result<()> {
        let cfg = MetricsConfig::from_settings(ctx.config.settings.as_ref());
        let store = MetricsStore::global();
        store.configure(
            StoreSettings {
                interval_secs: cfg.sampler.interval_secs,
                retention_secs: cfg.sampler.retention_secs,
            },
            cfg.sampler.enable,
        );
        if !cfg.sampler.enable {
            tracing::info!("metrics sampler disabled");
            return Ok(());
        }
        // `before_run` may run more than once in a process (tests, tasks).
        if STARTED.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let interval = Duration::from_secs(cfg.sampler.interval_secs);
        tracing::info!(
            interval_secs = cfg.sampler.interval_secs,
            retention_secs = cfg.sampler.retention_secs,
            "metrics sampler started"
        );
        tokio::spawn(run(store, interval));
        Ok(())
    }
}

async fn run(store: &'static MetricsStore, interval: Duration) {
    // Never wait longer than one interval for a scrape, whatever
    // METRICS_TIMEOUT_MS says, so ticks cannot pile up.
    let timeout = Duration::from_millis(servers::timeout_ms()).min(interval);
    let client = servers::http_client(timeout);
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        sample_once(store, &client).await;
    }
}

/// One pass over every configured server (re-read each time so edits to
/// `LOCO_SERVERS_FILE` are picked up without a restart).
pub async fn sample_once(store: &MetricsStore, client: &reqwest::Client) {
    let (list, _err) = servers::resolve();
    let ids: Vec<String> = list.iter().map(|s| s.id.clone()).collect();
    store.retain_servers(&ids);
    futures::future::join_all(list.iter().map(|server| async move {
        let result = servers::scrape_server(client, server).await;
        let now = now_secs();
        match result {
            Ok(parsed) => store.ingest(&server.id, now, &parsed.families),
            Err(e) => {
                tracing::debug!(server = %server.id, error = %e.message, "metrics scrape failed");
                store.ingest_failure(&server.id, now, &e.message);
            }
        }
    }))
    .await;
}
