//! `settings.metrics` from `config/*.yaml`.
//!
//! ```yaml
//! settings:
//!   metrics:
//!     sampler:
//!       enable: true          # scrape servers in the background
//!       interval_secs: 15
//!       retention_secs: 7200  # ring buffer length
//!     grafana:
//!       url: ""               # base URL; empty/unset hides "Open in Grafana"
//!       dashboard_uid: portal-overview
//! ```

use serde::{Deserialize, Serialize};

const MIN_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SamplerConfig {
    pub enable: bool,
    pub interval_secs: u64,
    pub retention_secs: u64,
}

impl Default for SamplerConfig {
    fn default() -> Self {
        Self {
            enable: true,
            interval_secs: 15,
            retention_secs: 7200,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct GrafanaConfig {
    pub url: Option<String>,
    pub dashboard_uid: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MetricsConfig {
    pub sampler: SamplerConfig,
    pub grafana: GrafanaConfig,
}

/// What the SPA needs to build "Open in Grafana" links.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GrafanaLink {
    pub base_url: String,
    pub dashboard_uid: String,
}

impl MetricsConfig {
    /// Read `settings.metrics`; anything missing or malformed falls back to the
    /// defaults (sampler on, no Grafana).
    #[must_use]
    pub fn from_settings(settings: Option<&serde_json::Value>) -> Self {
        let mut cfg = settings
            .and_then(|s| s.get("metrics"))
            .and_then(|m| serde_json::from_value::<Self>(m.clone()).ok())
            .unwrap_or_default();
        cfg.sampler.interval_secs = cfg.sampler.interval_secs.max(MIN_INTERVAL_SECS);
        cfg.sampler.retention_secs = cfg
            .sampler
            .retention_secs
            .max(cfg.sampler.interval_secs * 4);
        cfg
    }

    /// `None` when no Grafana URL is configured.
    #[must_use]
    pub fn grafana_link(&self) -> Option<GrafanaLink> {
        let base = self.grafana.url.as_deref()?.trim().trim_end_matches('/');
        if base.is_empty() || !(base.starts_with("http://") || base.starts_with("https://")) {
            return None;
        }
        Some(GrafanaLink {
            base_url: base.to_string(),
            dashboard_uid: self
                .grafana
                .dashboard_uid
                .clone()
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| "portal-overview".to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_when_absent() {
        let c = MetricsConfig::from_settings(None);
        assert!(c.sampler.enable);
        assert_eq!(c.sampler.interval_secs, 15);
        assert_eq!(c.sampler.retention_secs, 7200);
        assert!(c.grafana_link().is_none());
    }

    #[test]
    fn reads_values_and_clamps() {
        let c = MetricsConfig::from_settings(Some(&json!({"metrics": {
            "sampler": {"enable": false, "interval_secs": 1, "retention_secs": 10},
            "grafana": {"url": "https://g.example.com/", "dashboard_uid": ""}
        }})));
        assert!(!c.sampler.enable);
        assert_eq!(c.sampler.interval_secs, 5);
        assert_eq!(c.sampler.retention_secs, 20);
        let link = c.grafana_link().unwrap();
        assert_eq!(link.base_url, "https://g.example.com");
        assert_eq!(link.dashboard_uid, "portal-overview");
    }

    #[test]
    fn empty_or_non_http_grafana_url_hides_link() {
        for url in [
            json!(""),
            json!(null),
            json!("javascript:alert(1)"),
            json!("   "),
        ] {
            let c =
                MetricsConfig::from_settings(Some(&json!({"metrics": {"grafana": {"url": url}}})));
            assert!(c.grafana_link().is_none());
        }
    }
}
