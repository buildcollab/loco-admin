//! In-memory time-series store for the Servers console.
//!
//! The sampler scrapes each configured server's `/_metrics` every few seconds
//! and feeds the parsed families to [`MetricsStore::ingest`]. For each
//! `(server, instance)` the store keeps the previous raw snapshot and a ring of
//! *derived* points (request rate, 5xx ratio, p50/p95 latency, queue depth ...)
//! covering [`StoreSettings::retention_secs`]. Nothing is persisted: a restart
//! loses the history, which is acceptable until a real TSDB is in place.
//!
//! Conventions
//! * Rates come from counter deltas between two snapshots of the *same
//!   instance*, divided by the real elapsed time between them. A counter that
//!   went down, or a process whose `loco_start_time_seconds` changed / uptime
//!   shrank, restarts the delta: that interval yields no point and the new
//!   value becomes the baseline.
//! * A label set seen for the first time (e.g. the first 5xx response) counts
//!   from zero, since the series did not exist before.
//! * Quantiles use Prometheus' `histogram_quantile` interpolation over the
//!   summed bucket deltas of all label sets.
//! * Several tasks behind one URL are told apart by `loco_instance_info`.
//!   The fleet view carries each instance's latest point forward for up to
//!   [`CARRY_SECS`] and sums (rates, counts) or maxes (queue depth, latency,
//!   pool ratio: shared or non-additive) across instances.

// Time-series arithmetic: unix-second/f64 conversions are bounded by the ring
// size and clock range, exact float comparison is only on parsed `le` bounds,
// and mutex guards are held for short non-async critical sections.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::suboptimal_flops,
    clippy::significant_drop_tightening,
    clippy::too_many_lines
)]

use crate::promtext::{PromFamily, PromSample};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex, OnceLock,
};

/// How long an instance's latest point is carried forward in the fleet view,
/// and how long an instance counts as "live" for fleet figures.
pub const CARRY_SECS: f64 = 120.0;
/// Hard cap on tracked instances per server (a broken label must not grow
/// memory without bound).
const MAX_INSTANCES_PER_SERVER: usize = 64;
/// Instance id used when the target does not expose `loco_instance_info`.
pub const DEFAULT_INSTANCE: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agg {
    Sum,
    Max,
}

pub struct SeriesDef {
    pub key: &'static str,
    pub unit: &'static str,
    /// How instances combine into the server-wide figure.
    pub agg: Agg,
}

macro_rules! series_table {
    ($(($idx:ident, $key:literal, $unit:literal, $agg:ident)),+ $(,)?) => {
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        #[derive(Clone, Copy)]
        #[repr(usize)]
        enum S { $($idx),+ }
        pub const SERIES: &[SeriesDef] = &[
            $(SeriesDef { key: $key, unit: $unit, agg: Agg::$agg }),+
        ];
    };
}

series_table![
    (ReqRate, "req_rate", "req/s", Sum),
    (ErrRate, "err_rate", "req/s", Sum),
    (ErrRatio, "err_ratio", "ratio", Max), // fleet value is derived, see `fleet_row`
    (LatP50, "latency_p50", "s", Max),
    (LatP95, "latency_p95", "s", Max),
    (InFlight, "in_flight", "count", Sum),
    (AliveTasks, "alive_tasks", "count", Sum),
    (QueueQueued, "queue_queued", "jobs", Max),
    (QueueProcessing, "queue_processing", "jobs", Max),
    (QueueFailed, "queue_failed", "jobs", Max),
    (QueueOldest, "queue_oldest_age", "s", Max),
    (JobFailRate, "job_fail_rate", "jobs/min", Sum),
    (AgentRuns, "agent_runs_rate", "runs/min", Sum),
    (Tokens, "tokens_rate", "tokens/min", Sum),
    (LlmP95, "llm_p95", "s", Max),
    (DbPool, "db_pool_in_use_ratio", "ratio", Max),
    (Cable, "cable_connections", "count", Sum),
];

const N_SERIES: usize = SERIES.len();

fn series_index(key: &str) -> Option<usize> {
    SERIES.iter().position(|d| d.key == key)
}

/* ------------------------------------------------------------- settings */

#[derive(Debug, Clone)]
pub struct StoreSettings {
    pub interval_secs: u64,
    pub retention_secs: u64,
}

impl Default for StoreSettings {
    fn default() -> Self {
        Self {
            interval_secs: 15,
            retention_secs: 2 * 60 * 60,
        }
    }
}

impl StoreSettings {
    fn capacity(&self) -> usize {
        // +2 so a full window fits even with scheduling jitter.
        usize::try_from(self.retention_secs / self.interval_secs.max(1)).unwrap_or(480) + 2
    }
}

/* ------------------------------------------------------------- snapshot */

type SeriesKey = String;
/// `labels (sorted, without le) -> value`
type CounterMap = BTreeMap<SeriesKey, f64>;
/// `labels (sorted, without le) -> [(le, cumulative count)]` sorted by `le`
type HistMap = BTreeMap<SeriesKey, Vec<(f64, f64)>>;

fn label_key<'a>(labels: impl Iterator<Item = (&'a String, &'a String)>) -> SeriesKey {
    labels.fold(String::new(), |mut acc, (k, v)| {
        acc.push_str(k);
        acc.push('=');
        acc.push_str(v);
        acc.push('\u{1f}');
        acc
    })
}

fn family<'a>(families: &'a [PromFamily], name: &str) -> Option<&'a PromFamily> {
    families.iter().find(|f| f.name == name)
}

fn plain(f: &PromFamily) -> impl Iterator<Item = &PromSample> {
    f.samples.iter().filter(|s| s.suffix.is_none())
}

/// Sum of all samples of a gauge family; `None` when the family is absent.
fn gauge_sum(families: &[PromFamily], name: &str) -> Option<f64> {
    let f = family(families, name)?;
    Some(plain(f).map(|s| s.value).filter(|v| v.is_finite()).sum())
}

fn gauge_max(families: &[PromFamily], name: &str) -> Option<f64> {
    let f = family(families, name)?;
    plain(f)
        .map(|s| s.value)
        .filter(|v| v.is_finite())
        .reduce(f64::max)
}

fn counters(
    families: &[PromFamily],
    name: &str,
    keep: impl Fn(&BTreeMap<String, String>) -> bool,
) -> Option<CounterMap> {
    let f = family(families, name)?;
    let mut out = CounterMap::new();
    for s in plain(f) {
        if s.value.is_finite() && keep(&s.labels) {
            *out.entry(label_key(s.labels.iter())).or_insert(0.0) += s.value;
        }
    }
    Some(out)
}

fn histograms(families: &[PromFamily], name: &str) -> Option<HistMap> {
    let f = family(families, name)?;
    let mut out: HistMap = BTreeMap::new();
    for s in f
        .samples
        .iter()
        .filter(|s| s.suffix.as_deref() == Some("bucket"))
    {
        let Some(le) = s
            .labels
            .get("le")
            .and_then(|v| crate::promtext::parse_value(v))
        else {
            continue;
        };
        if s.value.is_finite() {
            let key = label_key(s.labels.iter().filter(|(k, _)| k.as_str() != "le"));
            out.entry(key).or_default().push((le, s.value));
        }
    }
    for buckets in out.values_mut() {
        buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    Some(out)
}

/// Saturation of the fullest connection pool: the maximum over `pool` of
/// `sum(loco_db_pool_connections{state="in_use"}) / loco_db_pool_max_connections`,
/// as in the dashboard. A pool without a positive max is skipped; `None` when
/// no pool reports both families.
fn db_pool_ratio(families: &[PromFamily]) -> Option<f64> {
    let conns = family(families, "loco_db_pool_connections")?;
    let max = family(families, "loco_db_pool_max_connections")?;
    let mut in_use: BTreeMap<&str, f64> = BTreeMap::new();
    for s in plain(conns) {
        if s.labels.get("state").is_some_and(|v| v == "in_use") && s.value.is_finite() {
            let pool = s.labels.get("pool").map_or("", String::as_str);
            *in_use.entry(pool).or_insert(0.0) += s.value;
        }
    }
    let mut maxes: BTreeMap<&str, f64> = BTreeMap::new();
    for s in plain(max) {
        if s.value.is_finite() {
            let pool = s.labels.get("pool").map_or("", String::as_str);
            *maxes.entry(pool).or_insert(0.0) += s.value;
        }
    }
    maxes
        .iter()
        .filter(|(_, m)| **m > 0.0)
        .map(|(pool, m)| in_use.get(pool).copied().unwrap_or(0.0) / m)
        .reduce(f64::max)
}

/// Everything the derivations need from one scrape.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub at: f64,
    pub instance: Option<String>,
    uptime: Option<f64>,
    start_time: Option<f64>,
    req_all: Option<CounterMap>,
    req_5xx: Option<CounterMap>,
    http_hist: Option<HistMap>,
    jobs_failed: Option<CounterMap>,
    agent_runs: Option<CounterMap>,
    tokens: Option<CounterMap>,
    llm_hist: Option<HistMap>,
    in_flight: Option<f64>,
    alive_tasks: Option<f64>,
    queue: BTreeMap<String, f64>,
    queue_present: bool,
    queue_oldest: Option<f64>,
    /// Highest `in_use / max` over the pools that report both (`app`, `queue`).
    db_ratio: Option<f64>,
    cable: Option<f64>,
}

impl Snapshot {
    #[must_use]
    pub fn from_families(at: f64, families: &[PromFamily]) -> Self {
        let instance = family(families, "loco_instance_info")
            .and_then(|f| plain(f).find_map(|s| s.labels.get("instance").cloned()))
            .filter(|i| !i.is_empty());

        let queue_family = family(families, "loco_queue_jobs");
        let mut queue = BTreeMap::new();
        if let Some(f) = queue_family {
            for s in plain(f) {
                if let (Some(status), true) = (s.labels.get("status"), s.value.is_finite()) {
                    *queue.entry(status.clone()).or_insert(0.0) += s.value;
                }
            }
        }

        let db_ratio = db_pool_ratio(families);

        Self {
            at,
            instance,
            uptime: gauge_max(families, "loco_uptime_seconds"),
            start_time: gauge_max(families, "loco_start_time_seconds"),
            req_all: counters(families, "loco_http_requests_total", |_| true),
            req_5xx: counters(families, "loco_http_requests_total", |l| {
                l.get("status").is_some_and(|s| s.starts_with('5'))
            }),
            http_hist: histograms(families, "loco_http_request_duration_seconds"),
            jobs_failed: counters(families, "loco_queue_jobs_processed_total", |l| {
                l.get("outcome").is_some_and(|o| o == "error")
            }),
            agent_runs: counters(families, "loco_agui_runs_total", |_| true),
            tokens: counters(families, "loco_agui_tokens_total", |_| true),
            llm_hist: histograms(families, "loco_agui_llm_request_duration_seconds"),
            in_flight: gauge_sum(families, "loco_http_requests_in_flight"),
            alive_tasks: gauge_sum(families, "loco_runtime_alive_tasks"),
            queue_present: queue_family.is_some(),
            queue,
            queue_oldest: gauge_max(families, "loco_queue_oldest_queued_age_seconds"),
            db_ratio,
            cable: gauge_sum(families, "loco_cable_connections"),
        }
    }
}

/* --------------------------------------------------------------- maths */

/// Increase of a counter family between two snapshots, summed over label sets.
///
/// * label set only in `cur`: counted from zero (it was born in the interval);
/// * value went down: that label set was reset, contributes nothing;
/// * label set only in `prev`: gone, contributes nothing.
#[must_use]
pub fn counter_increase(prev: &CounterMap, cur: &CounterMap) -> f64 {
    cur.iter()
        .map(|(k, c)| match prev.get(k) {
            Some(p) if c >= p => c - p,
            Some(_) => 0.0,
            None => *c,
        })
        .sum()
}

/// Per-`le` cumulative increase of a histogram family, summed over label sets.
/// A label set with any decreasing bucket (a reset) is skipped.
#[must_use]
pub fn histogram_increase(prev: &HistMap, cur: &HistMap) -> Vec<(f64, f64)> {
    let mut acc: BTreeMap<u64, (f64, f64)> = BTreeMap::new(); // key: bits of le (le >= 0)
    for (key, cur_buckets) in cur {
        let prev_buckets = prev.get(key);
        let lookup = |le: f64| {
            prev_buckets.map_or(0.0, |b| {
                b.iter().find(|(l, _)| *l == le).map_or(0.0, |(_, v)| *v)
            })
        };
        if cur_buckets.iter().any(|(le, v)| *v < lookup(*le)) {
            continue; // reset in this label set
        }
        for (le, v) in cur_buckets {
            let e = acc.entry(le.to_bits()).or_insert((*le, 0.0));
            e.1 += v - lookup(*le);
        }
    }
    let mut out: Vec<(f64, f64)> = acc.into_values().collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

/// Prometheus `histogram_quantile`: linear interpolation inside the bucket
/// holding the `q`-th observation. `buckets` are cumulative and sorted by `le`
/// (the last one `+Inf`). Returns `None` when there are no observations.
#[must_use]
pub fn histogram_quantile(q: f64, buckets: &[(f64, f64)]) -> Option<f64> {
    let (_, total) = *buckets.last()?;
    if total <= 0.0 || !(0.0..=1.0).contains(&q) {
        return None;
    }
    let rank = q * total;
    let idx = buckets.iter().position(|(_, c)| *c >= rank)?;
    let (upper, count) = buckets[idx];
    if upper.is_infinite() {
        // Observation beyond the last finite bound: report that bound.
        return idx.checked_sub(1).map(|i| buckets[i].0);
    }
    let (lower, below) = if idx == 0 {
        (0.0, 0.0)
    } else {
        buckets[idx - 1]
    };
    let in_bucket = count - below;
    if in_bucket <= 0.0 {
        return Some(upper);
    }
    Some(lower + (upper - lower) * ((rank - below) / in_bucket))
}

fn restarted(prev: &Snapshot, cur: &Snapshot) -> bool {
    let start_changed =
        matches!((prev.start_time, cur.start_time), (Some(a), Some(b)) if (a - b).abs() > 1.0);
    let uptime_shrank = matches!((prev.uptime, cur.uptime), (Some(a), Some(b)) if b + 1.0 < a);
    start_changed || uptime_shrank
}

/// Derive one point (all series) from `cur`, using `prev` for deltas.
#[must_use]
pub fn derive(prev: Option<&Snapshot>, cur: &Snapshot) -> [Option<f64>; N_SERIES] {
    let mut v = [None; N_SERIES];
    v[S::InFlight as usize] = cur.in_flight;
    v[S::AliveTasks as usize] = cur.alive_tasks;
    v[S::QueueOldest as usize] = cur.queue_oldest;
    v[S::Cable as usize] = cur.cable;
    if cur.queue_present {
        let get = |s: &str| Some(cur.queue.get(s).copied().unwrap_or(0.0));
        v[S::QueueQueued as usize] = get("queued");
        v[S::QueueProcessing as usize] = get("processing");
        v[S::QueueFailed as usize] = get("failed");
    }
    v[S::DbPool as usize] = cur.db_ratio;

    let Some(prev) = prev else { return v };
    let dt = cur.at - prev.at;
    if dt <= 0.0 || restarted(prev, cur) {
        return v; // delta restarts: no rate for this interval
    }

    let rate = |p: &Option<CounterMap>, c: &Option<CounterMap>, per: f64| match (p, c) {
        (Some(p), Some(c)) => Some(counter_increase(p, c) / dt * per),
        _ => None,
    };
    let quantile = |p: &Option<HistMap>, c: &Option<HistMap>, q: f64| match (p, c) {
        (Some(p), Some(c)) => histogram_quantile(q, &histogram_increase(p, c)),
        _ => None,
    };

    let req = rate(&prev.req_all, &cur.req_all, 1.0);
    let err = rate(&prev.req_5xx, &cur.req_5xx, 1.0);
    v[S::ReqRate as usize] = req;
    v[S::ErrRate as usize] = err;
    v[S::ErrRatio as usize] = match (req, err) {
        (Some(r), Some(e)) if r > 0.0 => Some((e / r).min(1.0)),
        _ => None,
    };
    v[S::LatP50 as usize] = quantile(&prev.http_hist, &cur.http_hist, 0.5);
    v[S::LatP95 as usize] = quantile(&prev.http_hist, &cur.http_hist, 0.95);
    v[S::JobFailRate as usize] = rate(&prev.jobs_failed, &cur.jobs_failed, 60.0);
    v[S::AgentRuns as usize] = rate(&prev.agent_runs, &cur.agent_runs, 60.0);
    v[S::Tokens as usize] = rate(&prev.tokens, &cur.tokens, 60.0);
    v[S::LlmP95 as usize] = quantile(&prev.llm_hist, &cur.llm_hist, 0.95);
    v
}

/* ---------------------------------------------------------------- state */

#[derive(Debug, Clone)]
struct Point {
    t: f64,
    v: [Option<f64>; N_SERIES],
}

#[derive(Debug, Default)]
struct InstanceState {
    prev: Option<Snapshot>,
    points: VecDeque<Point>,
    last_seen: f64,
}

#[derive(Debug, Default)]
struct ServerState {
    instances: BTreeMap<String, InstanceState>,
    last_attempt_at: Option<f64>,
    last_success_at: Option<f64>,
    consecutive_failures: u32,
    last_error: Option<String>,
}

#[derive(Debug, Default)]
struct Inner {
    settings: StoreSettings,
    servers: HashMap<String, ServerState>,
}

#[derive(Default)]
pub struct MetricsStore {
    inner: Mutex<Inner>,
    sampler_enabled: AtomicBool,
}

static GLOBAL: OnceLock<MetricsStore> = OnceLock::new();

impl MetricsStore {
    /// Process-wide store shared by the sampler and the controllers.
    pub fn global() -> &'static Self {
        GLOBAL.get_or_init(Self::default)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn configure(&self, settings: StoreSettings, sampler_enabled: bool) {
        self.lock().settings = settings;
        self.sampler_enabled
            .store(sampler_enabled, Ordering::Relaxed);
    }

    pub fn sampler_enabled(&self) -> bool {
        self.sampler_enabled.load(Ordering::Relaxed)
    }

    pub fn settings(&self) -> StoreSettings {
        self.lock().settings.clone()
    }

    /// Drop history of servers that are no longer configured.
    pub fn retain_servers(&self, ids: &[String]) {
        self.lock().servers.retain(|id, _| ids.contains(id));
    }

    pub fn clear(&self) {
        self.lock().servers.clear();
    }

    /// Record a failed scrape.
    pub fn ingest_failure(&self, server_id: &str, now: f64, error: &str) {
        let mut inner = self.lock();
        let st = inner.servers.entry(server_id.to_string()).or_default();
        st.last_attempt_at = Some(now);
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        st.last_error = Some(error.to_string());
    }

    /// Record a successful scrape.
    pub fn ingest(&self, server_id: &str, now: f64, families: &[PromFamily]) {
        let snap = Snapshot::from_families(now, families);
        let instance = snap
            .instance
            .clone()
            .unwrap_or_else(|| DEFAULT_INSTANCE.to_string());

        let mut inner = self.lock();
        let capacity = inner.settings.capacity();
        let retention = inner.settings.retention_secs as f64;
        let st = inner.servers.entry(server_id.to_string()).or_default();
        st.last_attempt_at = Some(now);
        st.last_success_at = Some(now);
        st.consecutive_failures = 0;
        st.last_error = None;

        // Forget instances that stopped reporting (replaced tasks).
        st.instances.retain(|_, i| now - i.last_seen <= retention);
        if !st.instances.contains_key(&instance) && st.instances.len() >= MAX_INSTANCES_PER_SERVER {
            if let Some(oldest) = st
                .instances
                .iter()
                .min_by(|a, b| a.1.last_seen.total_cmp(&b.1.last_seen))
                .map(|(k, _)| k.clone())
            {
                st.instances.remove(&oldest);
            }
        }

        let inst = st.instances.entry(instance).or_default();
        let values = derive(inst.prev.as_ref(), &snap);
        inst.points.push_back(Point { t: now, v: values });
        while inst.points.len() > capacity {
            inst.points.pop_front();
        }
        inst.last_seen = now;
        inst.prev = Some(snap);
    }
}

/* ------------------------------------------------------------ read side */

#[derive(Debug, Serialize, Clone)]
pub struct ScrapeStatus {
    pub last_attempt_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    /// No successful scrape within 3 sampling intervals (or never).
    pub stale: bool,
}

#[derive(Debug, Serialize)]
pub struct InstanceView {
    pub instance: String,
    pub last_seen: i64,
    /// Not seen within [`CARRY_SECS`]; excluded from fleet figures.
    pub stale: bool,
    pub latest: BTreeMap<&'static str, Option<f64>>,
    /// Present only when requested (`per_instance=1`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<BTreeMap<&'static str, Vec<Option<f64>>>>,
}

#[derive(Debug, Serialize)]
pub struct Fleet {
    /// Instances counted in `latest` (seen in the last [`CARRY_SECS`]).
    pub live_instances: usize,
    pub latest: BTreeMap<&'static str, Option<f64>>,
    pub series: BTreeMap<&'static str, Vec<Option<f64>>>,
}

#[derive(Debug, Serialize)]
pub struct SeriesMeta {
    pub key: &'static str,
    pub unit: &'static str,
    /// `sum` or `max`: how instances combine into the fleet figure.
    pub agg: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Timeseries {
    pub server_id: String,
    pub sampler_enabled: bool,
    pub interval_secs: u64,
    pub retention_secs: u64,
    pub window_secs: u64,
    /// Seconds between entries of every series array.
    pub step_secs: u64,
    /// Unix seconds of each entry: `start + i * step`.
    pub start: i64,
    pub now: i64,
    pub status: ScrapeStatus,
    pub series_meta: Vec<SeriesMeta>,
    pub fleet: Fleet,
    pub instances: Vec<InstanceView>,
}

#[derive(Debug, Default)]
pub struct Query {
    pub window_secs: u64,
    pub max_points: usize,
    pub per_instance: bool,
    /// Restrict series by key; empty = all.
    pub series: Vec<String>,
    /// Restrict the per-instance series (when `per_instance`); empty = same as
    /// `series`. Keeps payloads small when only a sparkline or two is shown.
    pub instance_series: Vec<String>,
}

fn status_of(st: Option<&ServerState>, now: f64, interval: u64) -> ScrapeStatus {
    st.map_or(
        ScrapeStatus {
            last_attempt_at: None,
            last_success_at: None,
            consecutive_failures: 0,
            last_error: None,
            stale: true,
        },
        |s| ScrapeStatus {
            last_attempt_at: s.last_attempt_at.map(|t| t as i64),
            last_success_at: s.last_success_at.map(|t| t as i64),
            consecutive_failures: s.consecutive_failures,
            last_error: s.last_error.clone(),
            stale: s
                .last_success_at
                .is_none_or(|t| now - t > (interval as f64) * 3.0),
        },
    )
}

/// Value of `idx` for one instance at grid time `g`: its latest point at or
/// before `g`, if not older than the carry window.
fn at_grid(points: &VecDeque<Point>, g: f64, idx: usize) -> Option<f64> {
    let n = points.partition_point(|p| p.t <= g);
    let p = points.get(n.checked_sub(1)?)?;
    if g - p.t > CARRY_SECS {
        return None;
    }
    p.v[idx]
}

fn combine(agg: Agg, vals: impl Iterator<Item = f64>) -> Option<f64> {
    match agg {
        Agg::Sum => vals.fold(None, |a, v| Some(a.unwrap_or(0.0) + v)),
        Agg::Max => vals.reduce(f64::max),
    }
}

/// Fleet value of series `idx` over `instances` at time `g`.
fn fleet_at(instances: &[&InstanceState], g: f64, idx: usize) -> Option<f64> {
    if idx == S::ErrRatio as usize {
        // Not additive: ratio of the summed rates.
        let req = fleet_at(instances, g, S::ReqRate as usize)?;
        let err = fleet_at(instances, g, S::ErrRate as usize)?;
        return (req > 0.0).then(|| (err / req).min(1.0));
    }
    combine(
        SERIES[idx].agg,
        instances.iter().filter_map(|i| at_grid(&i.points, g, idx)),
    )
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

impl MetricsStore {
    #[must_use]
    pub fn timeseries(&self, server_id: &str, now: f64, q: &Query) -> Timeseries {
        let inner = self.lock();
        let settings = inner.settings.clone();
        let st = inner.servers.get(server_id);

        let window = q.window_secs.clamp(60, settings.retention_secs.max(60));
        let max_points = q.max_points.clamp(10, 1000);
        // Grid step: at least the sampling interval, coarser if the window
        // would otherwise exceed `max_points`.
        let step = settings
            .interval_secs
            .max(window.div_ceil(max_points as u64))
            .max(1);
        let n = (window / step) as usize + 1;
        let end = (now / step as f64).floor() * step as f64;
        let start = end - (step * (n as u64 - 1)) as f64;

        let wanted: Vec<usize> = if q.series.is_empty() {
            (0..N_SERIES).collect()
        } else {
            q.series.iter().filter_map(|k| series_index(k)).collect()
        };
        let grid: Vec<f64> = (0..n).map(|i| start + (i as u64 * step) as f64).collect();

        let instance_states: Vec<(&String, &InstanceState)> =
            st.map(|s| s.instances.iter().collect()).unwrap_or_default();
        let live: Vec<&InstanceState> = instance_states
            .iter()
            .map(|(_, i)| *i)
            .filter(|i| now - i.last_seen <= CARRY_SECS)
            .collect();

        let mut fleet_series = BTreeMap::new();
        let mut fleet_latest = BTreeMap::new();
        for &idx in &wanted {
            let col: Vec<Option<f64>> = grid
                .iter()
                .map(|g| fleet_at(&live, *g, idx).map(round3))
                .collect();
            fleet_series.insert(SERIES[idx].key, col);
            fleet_latest.insert(SERIES[idx].key, fleet_at(&live, now, idx).map(round3));
        }

        let inst_wanted: Vec<usize> = if q.instance_series.is_empty() {
            wanted.clone()
        } else {
            q.instance_series
                .iter()
                .filter_map(|k| series_index(k))
                .collect()
        };

        let instances = instance_states
            .iter()
            .map(|(name, inst)| {
                let latest = wanted
                    .iter()
                    .map(|&idx| {
                        let v = inst
                            .points
                            .back()
                            .filter(|p| now - p.t <= CARRY_SECS)
                            .and_then(|p| p.v[idx])
                            .map(round3);
                        (SERIES[idx].key, v)
                    })
                    .collect();
                let series = q.per_instance.then(|| {
                    inst_wanted
                        .iter()
                        .map(|&idx| {
                            let col = grid
                                .iter()
                                .map(|g| at_grid(&inst.points, *g, idx).map(round3))
                                .collect();
                            (SERIES[idx].key, col)
                        })
                        .collect()
                });
                InstanceView {
                    instance: (*name).clone(),
                    last_seen: inst.last_seen as i64,
                    stale: now - inst.last_seen > CARRY_SECS,
                    latest,
                    series,
                }
            })
            .collect();

        Timeseries {
            server_id: server_id.to_string(),
            sampler_enabled: self.sampler_enabled(),
            interval_secs: settings.interval_secs,
            retention_secs: settings.retention_secs,
            window_secs: window,
            step_secs: step,
            start: start as i64,
            now: now as i64,
            status: status_of(st, now, settings.interval_secs),
            series_meta: SERIES
                .iter()
                .map(|d| SeriesMeta {
                    key: d.key,
                    unit: d.unit,
                    agg: if d.agg == Agg::Sum { "sum" } else { "max" },
                })
                .collect(),
            fleet: Fleet {
                live_instances: live.len(),
                latest: fleet_latest,
                series: fleet_series,
            },
            instances,
        }
    }

    /// Latest fleet figures and scrape status for each of `server_ids`, plus a
    /// total across servers.
    #[must_use]
    pub fn overview(&self, server_ids: &[String], now: f64) -> Overview {
        let inner = self.lock();
        let interval = inner.settings.interval_secs;
        let mut servers = Vec::new();
        let mut totals: BTreeMap<&'static str, Option<f64>> = BTreeMap::new();
        for id in server_ids {
            let st = inner.servers.get(id);
            let live: Vec<&InstanceState> = st
                .map(|s| {
                    s.instances
                        .values()
                        .filter(|i| now - i.last_seen <= CARRY_SECS)
                        .collect()
                })
                .unwrap_or_default();
            let latest: BTreeMap<&'static str, Option<f64>> = (0..N_SERIES)
                .map(|idx| (SERIES[idx].key, fleet_at(&live, now, idx).map(round3)))
                .collect();
            servers.push(ServerOverview {
                id: id.clone(),
                status: status_of(st, now, interval),
                live_instances: live.len(),
                latest,
            });
        }
        // Totals only over servers with a fresh scrape.
        for idx in [
            S::ReqRate,
            S::ErrRate,
            S::InFlight,
            S::AgentRuns,
            S::Tokens,
            S::JobFailRate,
        ] {
            let key = SERIES[idx as usize].key;
            totals.insert(
                key,
                combine(
                    Agg::Sum,
                    servers
                        .iter()
                        .filter(|s| !s.status.stale)
                        .filter_map(|s| s.latest[key]),
                )
                .map(round3),
            );
        }
        let req = totals.get("req_rate").copied().flatten();
        let err = totals.get("err_rate").copied().flatten();
        totals.insert(
            "err_ratio",
            match (req, err) {
                (Some(r), Some(e)) if r > 0.0 => Some(round3((e / r).min(1.0))),
                _ => None,
            },
        );
        for idx in [S::LatP95, S::QueueQueued, S::QueueFailed, S::QueueOldest] {
            let key = SERIES[idx as usize].key;
            totals.insert(
                key,
                combine(
                    Agg::Max,
                    servers
                        .iter()
                        .filter(|s| !s.status.stale)
                        .filter_map(|s| s.latest[key]),
                ),
            );
        }
        Overview {
            sampler_enabled: self.sampler_enabled(),
            interval_secs: inner.settings.interval_secs,
            retention_secs: inner.settings.retention_secs,
            now: now as i64,
            totals,
            servers,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ServerOverview {
    pub id: String,
    pub status: ScrapeStatus,
    pub live_instances: usize,
    pub latest: BTreeMap<&'static str, Option<f64>>,
}

#[derive(Debug, Serialize)]
pub struct Overview {
    pub sampler_enabled: bool,
    pub interval_secs: u64,
    pub retention_secs: u64,
    pub now: i64,
    /// Across servers with a fresh scrape: rates summed, depth/latency maxed.
    pub totals: BTreeMap<&'static str, Option<f64>>,
    pub servers: Vec<ServerOverview>,
}

/// Unix time in seconds as a float.
#[must_use]
pub fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::promtext;

    /// Build a `/_metrics` body for one instance.
    struct Body {
        instance: &'static str,
        start: f64,
        uptime: f64,
        ok: u64,
        err: u64,
        /// Cumulative http buckets (le, count) for one route.
        buckets: Vec<(&'static str, u64)>,
        queued: u64,
    }

    impl Body {
        fn render(&self) -> String {
            let mut s = format!(
                "# TYPE loco_instance_info gauge\nloco_instance_info{{instance=\"{}\"}} 1\n\
                 # TYPE loco_start_time_seconds gauge\nloco_start_time_seconds {}\n\
                 # TYPE loco_uptime_seconds gauge\nloco_uptime_seconds {}\n\
                 # TYPE loco_http_requests_total counter\n\
                 loco_http_requests_total{{method=\"GET\",path=\"/a\",status=\"200\"}} {}\n\
                 loco_http_requests_total{{method=\"GET\",path=\"/a\",status=\"503\"}} {}\n\
                 # TYPE loco_queue_jobs gauge\nloco_queue_jobs{{status=\"queued\"}} {}\n\
                 loco_queue_jobs{{status=\"failed\"}} 1\n\
                 # TYPE loco_http_request_duration_seconds histogram\n",
                self.instance, self.start, self.uptime, self.ok, self.err, self.queued
            );
            for (le, c) in &self.buckets {
                s.push_str(&format!(
                    "loco_http_request_duration_seconds_bucket{{method=\"GET\",path=\"/a\",le=\"{le}\"}} {c}\n"
                ));
            }
            s
        }
        fn families(&self) -> Vec<PromFamily> {
            promtext::parse(&self.render()).families
        }
    }

    fn body(instance: &'static str, uptime: f64, ok: u64, err: u64, hist: [u64; 4]) -> Body {
        Body {
            instance,
            start: 1000.0,
            uptime,
            ok,
            err,
            buckets: vec![
                ("0.1", hist[0]),
                ("0.5", hist[1]),
                ("1", hist[2]),
                ("+Inf", hist[3]),
            ],
            queued: 3,
        }
    }

    fn store() -> MetricsStore {
        let s = MetricsStore::default();
        s.configure(StoreSettings::default(), true);
        s
    }

    fn latest(ts: &Timeseries, key: &str) -> Option<f64> {
        ts.fleet.latest[key]
    }

    fn q() -> Query {
        Query {
            window_secs: 600,
            max_points: 240,
            per_instance: true,
            series: vec![],
            instance_series: vec![],
        }
    }

    #[test]
    fn quantile_matches_prometheus_interpolation() {
        // 100 observations: 50 <=0.1, 90 <=0.5, 100 <=1.
        let b = [
            (0.1, 50.0),
            (0.5, 90.0),
            (1.0, 100.0),
            (f64::INFINITY, 100.0),
        ];
        // p50: rank 50 -> exactly the upper edge of the first bucket.
        assert!((histogram_quantile(0.5, &b).unwrap() - 0.1).abs() < 1e-9);
        // p95: rank 95 sits in (0.5,1]: 0.5 + 0.5 * (95-90)/(100-90) = 0.75
        assert!((histogram_quantile(0.95, &b).unwrap() - 0.75).abs() < 1e-9);
        // p25: rank 25 in first bucket: 0 + 0.1 * 25/50 = 0.05
        assert!((histogram_quantile(0.25, &b).unwrap() - 0.05).abs() < 1e-9);
    }

    #[test]
    fn quantile_in_inf_bucket_reports_highest_finite_bound() {
        let b = [(0.1, 0.0), (1.0, 10.0), (f64::INFINITY, 100.0)];
        assert_eq!(histogram_quantile(0.99, &b), Some(1.0));
        assert_eq!(histogram_quantile(0.5, &[(f64::INFINITY, 0.0)]), None);
        assert_eq!(histogram_quantile(0.5, &[]), None);
    }

    #[test]
    fn rate_ratio_and_quantiles_from_two_scrapes() {
        let s = store();
        s.ingest(
            "web",
            1000.0,
            &body("a", 100.0, 100, 0, [10, 80, 100, 100]).families(),
        );
        // +30s: +285 ok, +15 5xx => 300 requests => 10 req/s, 5% errors.
        // New observations: 300 total; bucket deltas 100/200/290/300.
        s.ingest(
            "web",
            1030.0,
            &body("a", 130.0, 385, 15, [110, 280, 390, 400]).families(),
        );
        let ts = s.timeseries("web", 1030.0, &q());
        assert!((latest(&ts, "req_rate").unwrap() - 10.0).abs() < 1e-6);
        assert!((latest(&ts, "err_rate").unwrap() - 0.5).abs() < 1e-6);
        assert!((latest(&ts, "err_ratio").unwrap() - 0.05).abs() < 1e-6);
        // Hist deltas: le0.1 +100, le0.5 +200, le1 +290, +Inf +300.
        // p50: rank 150 in (0.1,0.5]: 0.1 + 0.4*(150-100)/(200-100) = 0.3
        assert!((latest(&ts, "latency_p50").unwrap() - 0.3).abs() < 1e-3);
        // p95: rank 285 in (0.5,1]: 0.5 + 0.5*(285-200)/(290-200) = 0.9722
        assert!((latest(&ts, "latency_p95").unwrap() - 0.972).abs() < 2e-3);
        // Gauges present from the first scrape.
        assert_eq!(latest(&ts, "queue_queued"), Some(3.0));
        assert_eq!(latest(&ts, "queue_failed"), Some(1.0));
        assert_eq!(ts.instances.len(), 1);
        assert_eq!(ts.fleet.live_instances, 1);
    }

    #[test]
    fn first_scrape_has_gauges_but_no_rates() {
        let s = store();
        s.ingest(
            "web",
            1000.0,
            &body("a", 100.0, 100, 0, [1, 2, 3, 4]).families(),
        );
        let ts = s.timeseries("web", 1000.0, &q());
        assert_eq!(latest(&ts, "req_rate"), None);
        assert_eq!(latest(&ts, "queue_queued"), Some(3.0));
    }

    #[test]
    fn restart_via_start_time_restarts_the_delta() {
        let s = store();
        s.ingest(
            "web",
            1000.0,
            &body("a", 100.0, 1000, 0, [1, 2, 3, 4]).families(),
        );
        let mut restarted = body("a", 5.0, 20, 0, [1, 1, 1, 1]);
        restarted.start = 2000.0; // new process, same instance id
        s.ingest("web", 1015.0, &restarted.families());
        let ts = s.timeseries("web", 1015.0, &q());
        assert_eq!(latest(&ts, "req_rate"), None, "no negative or bogus rate");
        // Next interval measures from the new baseline.
        let mut next = body("a", 20.0, 170, 0, [1, 1, 1, 1]);
        next.start = 2000.0;
        s.ingest("web", 1030.0, &next.families());
        let ts = s.timeseries("web", 1030.0, &q());
        assert!((latest(&ts, "req_rate").unwrap() - 10.0).abs() < 1e-6);
    }

    #[test]
    fn restart_detected_from_uptime_when_start_time_absent() {
        let mk = |uptime: f64, ok: u64| {
            promtext::parse(&format!(
                "# TYPE loco_uptime_seconds gauge\nloco_uptime_seconds {uptime}\n\
                 # TYPE loco_http_requests_total counter\n\
                 loco_http_requests_total{{status=\"200\"}} {ok}\n"
            ))
            .families
        };
        let s = store();
        s.ingest("web", 100.0, &mk(500.0, 900));
        s.ingest("web", 115.0, &mk(3.0, 40)); // uptime shrank
        let ts = s.timeseries("web", 115.0, &q());
        assert_eq!(latest(&ts, "req_rate"), None);
    }

    #[test]
    fn counter_decrease_without_restart_signal_contributes_nothing() {
        let prev = CounterMap::from([("a".into(), 100.0), ("b".into(), 10.0)]);
        let cur = CounterMap::from([("a".into(), 4.0), ("b".into(), 25.0), ("c".into(), 7.0)]);
        // a reset (0), b +15, c is new (+7)
        assert!((counter_increase(&prev, &cur) - 22.0).abs() < 1e-9);
    }

    #[test]
    fn histogram_reset_in_one_label_set_skips_only_that_set() {
        let key = |k: &str| k.to_string();
        let prev = HistMap::from([
            (key("x"), vec![(1.0, 50.0), (f64::INFINITY, 100.0)]),
            (key("y"), vec![(1.0, 5.0), (f64::INFINITY, 10.0)]),
        ]);
        let cur = HistMap::from([
            (key("x"), vec![(1.0, 2.0), (f64::INFINITY, 3.0)]), // reset
            (key("y"), vec![(1.0, 9.0), (f64::INFINITY, 20.0)]),
        ]);
        let inc = histogram_increase(&prev, &cur);
        assert_eq!(inc, vec![(1.0, 4.0), (f64::INFINITY, 10.0)]);
    }

    #[test]
    fn two_instances_behind_one_url_are_kept_apart_and_fleet_sums() {
        let s = store();
        // Scrapes alternate between two tasks, as through a load balancer.
        s.ingest(
            "alb",
            1000.0,
            &body("task-a", 100.0, 0, 0, [0; 4]).families(),
        );
        s.ingest(
            "alb",
            1015.0,
            &body("task-b", 100.0, 0, 0, [0; 4]).families(),
        );
        s.ingest(
            "alb",
            1030.0,
            &body("task-a", 130.0, 300, 0, [300; 4]).families(),
        ); // 10/s over 30s
        s.ingest(
            "alb",
            1045.0,
            &body("task-b", 130.0, 90, 0, [90; 4]).families(),
        ); // 3/s over 30s
        let ts = s.timeseries("alb", 1045.0, &q());
        assert_eq!(ts.instances.len(), 2);
        assert_eq!(ts.fleet.live_instances, 2);
        let a = ts
            .instances
            .iter()
            .find(|i| i.instance == "task-a")
            .unwrap();
        let b = ts
            .instances
            .iter()
            .find(|i| i.instance == "task-b")
            .unwrap();
        assert!((a.latest["req_rate"].unwrap() - 10.0).abs() < 1e-6);
        assert!((b.latest["req_rate"].unwrap() - 3.0).abs() < 1e-6);
        assert!(
            (latest(&ts, "req_rate").unwrap() - 13.0).abs() < 1e-6,
            "fleet sums"
        );
        // Queue depth is shared DB state: max, never sum.
        assert_eq!(latest(&ts, "queue_queued"), Some(3.0));
    }

    #[test]
    fn instances_not_seen_recently_drop_out_of_fleet_figures() {
        let s = store();
        s.ingest("alb", 1000.0, &body("old", 10.0, 0, 0, [0; 4]).families());
        s.ingest(
            "alb",
            1015.0,
            &body("old", 25.0, 150, 0, [150; 4]).families(),
        );
        s.ingest("alb", 1500.0, &body("new", 10.0, 0, 0, [0; 4]).families());
        let ts = s.timeseries("alb", 1500.0, &q());
        assert_eq!(ts.fleet.live_instances, 1);
        let old = ts.instances.iter().find(|i| i.instance == "old").unwrap();
        assert!(old.stale);
        assert_eq!(latest(&ts, "req_rate"), None);
    }

    #[test]
    fn staleness_and_failures_are_reported() {
        let s = store();
        s.ingest("web", 1000.0, &body("a", 10.0, 0, 0, [0; 4]).families());
        s.ingest_failure("web", 1015.0, "connection failed");
        let ts = s.timeseries("web", 1020.0, &q());
        assert!(!ts.status.stale);
        assert_eq!(ts.status.consecutive_failures, 1);
        assert_eq!(ts.status.last_error.as_deref(), Some("connection failed"));
        let ts = s.timeseries("web", 1000.0 + 15.0 * 3.0 + 1.0, &q());
        assert!(ts.status.stale);
        // Unknown servers are stale, with no instances.
        let ts = s.timeseries("nope", 1000.0, &q());
        assert!(ts.status.stale);
        assert!(ts.instances.is_empty());
    }

    #[test]
    fn ring_buffer_is_bounded_by_retention() {
        let s = MetricsStore::default();
        s.configure(
            StoreSettings {
                interval_secs: 10,
                retention_secs: 100,
            },
            true,
        );
        let fams = body("a", 10.0, 0, 0, [0; 4]).families();
        for i in 0..200 {
            s.ingest("web", 1000.0 + f64::from(i) * 10.0, &fams);
        }
        let inner = s.lock();
        let n = inner.servers["web"].instances["a"].points.len();
        assert_eq!(n, 12, "retention/interval + 2");
    }

    #[test]
    fn grid_step_grows_with_window_and_series_filter_applies() {
        let s = store();
        s.ingest("web", 1000.0, &body("a", 10.0, 0, 0, [0; 4]).families());
        let ts = s.timeseries(
            "web",
            1000.0,
            &Query {
                window_secs: 7200,
                max_points: 240,
                per_instance: false,
                series: vec!["req_rate".into(), "bogus".into()],
                instance_series: vec![],
            },
        );
        assert_eq!(ts.step_secs, 30);
        assert_eq!(ts.fleet.series.len(), 1);
        assert_eq!(ts.fleet.series["req_rate"].len(), 241);
        assert!(ts.instances[0].series.is_none());
    }

    #[test]
    fn overview_totals_skip_stale_servers() {
        let s = store();
        s.ingest("a", 1000.0, &body("x", 100.0, 0, 0, [0; 4]).families());
        s.ingest("a", 1010.0, &body("x", 110.0, 100, 0, [100; 4]).families());
        s.ingest("b", 100.0, &body("y", 100.0, 0, 0, [0; 4]).families());
        s.ingest("b", 110.0, &body("y", 110.0, 1000, 0, [1000; 4]).families());
        let ov = s.overview(&["a".into(), "b".into(), "c".into()], 1010.0);
        assert_eq!(ov.servers.len(), 3);
        assert!(ov.servers[1].status.stale && ov.servers[2].status.stale);
        assert!((ov.totals["req_rate"].unwrap() - 10.0).abs() < 1e-6);
    }

    /* ----- against the real loco /_metrics sample (Appendix A of the design) */

    const REAL: &str = include_str!("../tests/fixtures/metrics_fork.txt");

    /// Add `by` to the value of every sample line that starts with `prefix`.
    fn bump(text: &str, prefix: &str, by: f64) -> String {
        text.lines()
            .map(|l| {
                if l.starts_with(prefix) {
                    let (head, val) = l.rsplit_once(' ').unwrap();
                    format!("{head} {}", val.parse::<f64>().unwrap() + by)
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    #[test]
    fn snapshot_reads_every_family_of_the_real_sample() {
        let at = 1000.0;
        let snap = Snapshot::from_families(at, &promtext::parse(REAL).families);
        assert_eq!(
            snap.instance.as_deref(),
            Some("2e580e6a-c703-4386-9548-50b87c8ff4a3")
        );
        assert!((snap.uptime.unwrap() - 0.049_626_608).abs() < 1e-9);
        assert!((snap.start_time.unwrap() - 1_796_302_375.956_302_4).abs() < 1e-3);
        // 1 + 2 + 2 requests, none of them 5xx.
        assert_eq!(snap.req_all.as_ref().unwrap().values().sum::<f64>(), 5.0);
        assert_eq!(snap.req_all.as_ref().unwrap().len(), 3);
        assert_eq!(snap.req_5xx.as_ref().unwrap().values().sum::<f64>(), 0.0);
        // One histogram per (method, path): /_health, /_ping, unmatched.
        let http = snap.http_hist.as_ref().unwrap();
        assert_eq!(http.len(), 3);
        assert!(http
            .values()
            .all(|b| b.len() == 12 && b[11].0.is_infinite()));
        // Only the `error` outcome counts as a failed job.
        assert_eq!(
            snap.jobs_failed.as_ref().unwrap().values().sum::<f64>(),
            1.0
        );
        assert_eq!(snap.agent_runs.as_ref().unwrap().values().sum::<f64>(), 1.0);
        // cached + input + output
        assert_eq!(snap.tokens.as_ref().unwrap().values().sum::<f64>(), 2310.0);
        assert_eq!(snap.llm_hist.as_ref().unwrap().len(), 1);
        assert_eq!(snap.in_flight, Some(1.0));
        assert_eq!(snap.alive_tasks, Some(8.0));
        assert!(snap.queue_present);
        assert_eq!(snap.queue["queued"], 12.0);
        assert_eq!(snap.queue["processing"], 2.0);
        assert_eq!(snap.queue["failed"], 3.0);
        assert_eq!(snap.queue["completed"], 340.0);
        assert_eq!(snap.queue_oldest, Some(4.5));
        // app pool: 0 in use of 1.
        assert_eq!(snap.db_ratio, Some(0.0));
        assert_eq!(snap.cable, Some(1.0));
    }

    #[test]
    fn real_sample_yields_non_null_series_between_two_scrapes() {
        let first = promtext::parse(REAL).families;
        // 30 s later: 30 more 200s and three 500s on /_ping, all of them in
        // the fastest bucket; 6 agent runs; +300 input tokens; 4 more LLM
        // requests of at most 1 s; 3 more failed SendEmail attempts.
        let mut t = bump(
            REAL,
            "loco_http_requests_total{method=\"GET\",path=\"/_ping\"",
            30.0,
        );
        t.push_str("loco_http_requests_total{method=\"GET\",path=\"/_ping\",status=\"500\"} 3\n");
        let t = bump(
            &t,
            "loco_http_request_duration_seconds_bucket{method=\"GET\",path=\"/_ping\"",
            33.0,
        );
        let t = bump(&t, "loco_agui_runs_total", 6.0);
        let t = bump(
            &t,
            "loco_agui_tokens_total{model=\"claude-sonnet\",kind=\"input\"}",
            300.0,
        );
        // Cumulative buckets: every bucket gains the 4 new observations.
        let t = bump(&t, "loco_agui_llm_request_duration_seconds_bucket", 4.0);
        let t = bump(
            &t,
            "loco_queue_jobs_processed_total{worker=\"SendEmail\",outcome=\"error\"}",
            3.0,
        );
        let second = promtext::parse(&t).families;

        let s = store();
        s.ingest("web", 1000.0, &first);
        s.ingest("web", 1030.0, &second);
        let ts = s.timeseries("web", 1030.0, &q());
        // Every series the Servers page draws is non-null for this sample.
        for key in [
            "req_rate",
            "err_rate",
            "err_ratio",
            "latency_p50",
            "latency_p95",
            "in_flight",
            "alive_tasks",
            "queue_queued",
            "queue_processing",
            "queue_failed",
            "queue_oldest_age",
            "job_fail_rate",
            "agent_runs_rate",
            "tokens_rate",
            "llm_p95",
            "db_pool_in_use_ratio",
            "cable_connections",
        ] {
            assert!(latest(&ts, key).is_some(), "{key} is null");
        }
        // 33 requests in 30 s, 3 of them 5xx.
        assert!((latest(&ts, "req_rate").unwrap() - 1.1).abs() < 1e-9);
        assert!((latest(&ts, "err_rate").unwrap() - 0.1).abs() < 1e-9);
        assert!((latest(&ts, "err_ratio").unwrap() - 3.0 / 33.0).abs() < 1e-3);
        // All new observations fell in the first (<= 5 ms) bucket.
        assert!(latest(&ts, "latency_p95").unwrap() <= 0.005);
        assert!((latest(&ts, "agent_runs_rate").unwrap() - 12.0).abs() < 1e-9);
        assert!((latest(&ts, "tokens_rate").unwrap() - 600.0).abs() < 1e-9);
        assert!((latest(&ts, "job_fail_rate").unwrap() - 6.0).abs() < 1e-9);
        assert!(latest(&ts, "llm_p95").unwrap() <= 1.0);
        assert_eq!(latest(&ts, "queue_queued"), Some(12.0));
        assert_eq!(latest(&ts, "queue_oldest_age"), Some(4.5));
        assert_eq!(ts.instances.len(), 1);
        assert_eq!(
            ts.instances[0].instance,
            "2e580e6a-c703-4386-9548-50b87c8ff4a3"
        );
    }

    #[test]
    fn db_pool_ratio_is_the_fullest_pool_not_the_sum() {
        let fams = promtext::parse(
            "# TYPE loco_db_pool_connections gauge\n\
             loco_db_pool_connections{pool=\"app\",state=\"idle\"} 1\n\
             loco_db_pool_connections{pool=\"app\",state=\"in_use\"} 9\n\
             loco_db_pool_connections{pool=\"queue\",state=\"in_use\"} 1\n\
             # TYPE loco_db_pool_max_connections gauge\n\
             loco_db_pool_max_connections{pool=\"app\"} 10\n\
             loco_db_pool_max_connections{pool=\"queue\"} 100\n",
        )
        .families;
        // 9/10 for the app pool; a sum would report 10/110.
        let snap = Snapshot::from_families(0.0, &fams);
        assert_eq!(snap.db_ratio, Some(0.9));
        // No max reported: no ratio.
        let no_max = promtext::parse(
            "# TYPE loco_db_pool_connections gauge\nloco_db_pool_connections{pool=\"app\",state=\"in_use\"} 1\n",
        )
        .families;
        assert_eq!(Snapshot::from_families(0.0, &no_max).db_ratio, None);
    }
}
