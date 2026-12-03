//! Prometheus text exposition format (v0.0.4) parser.
//!
//! Differences from a naive line parser, all covered by tests:
//!
//! * `_bucket` / `_sum` / `_count` samples of a `histogram` or `summary` are
//!   grouped under the base family (the name on the `# TYPE` line) and carry a
//!   [`PromSample::suffix`], so a histogram is one family, not three.
//! * Label values may contain `}`, `,`, spaces, `#`, escaped quotes, escaped
//!   backslashes, `\n` and non-ASCII text.
//! * `NaN`, `+Inf` and `-Inf` values are accepted (any case).
//! * There is no silent per-family sample cap. The parser keeps everything up
//!   to a generous total ([`MAX_SAMPLES`]) and reports `truncated` if it had to
//!   stop; API responses apply their own cap through [`PromFamily::limit`].

use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// Upper bound on the samples kept from one scrape. A portal-sized app emits a
/// few thousand; this only exists to bound memory on a hostile or broken
/// endpoint.
pub const MAX_SAMPLES: usize = 250_000;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PromSample {
    /// `bucket`, `sum` or `count` for samples that belong to a histogram or
    /// summary; absent for plain samples.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    pub labels: BTreeMap<String, String>,
    /// Non-finite values serialise as `null` (JSON has no NaN/Inf).
    pub value: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PromFamily {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub help: Option<String>,
    pub samples: Vec<PromSample>,
    /// Samples the family really has, before any API cap.
    pub sample_total: usize,
    /// True when `samples` was cut down to fit an API cap.
    pub truncated: bool,
}

impl PromFamily {
    /// Keep at most `cap` samples (for API responses), remembering the total.
    pub fn limit(&mut self, cap: usize) {
        if self.samples.len() > cap {
            self.samples.truncate(cap);
            self.truncated = true;
        }
    }
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub families: Vec<PromFamily>,
    /// Samples kept (after `MAX_SAMPLES`).
    pub sample_count: usize,
    /// Sample lines that could not be parsed and were skipped.
    pub skipped_lines: usize,
    /// True when `MAX_SAMPLES` was hit and later samples were dropped.
    pub truncated: bool,
}

/// Samples that make up a histogram/summary family, by line suffix.
const GROUP_SUFFIXES: [&str; 3] = ["_bucket", "_sum", "_count"];

#[must_use]
pub fn parse_value(token: &str) -> Option<f64> {
    match token.to_ascii_lowercase().as_str() {
        "+inf" | "inf" | "+infinity" | "infinity" => Some(f64::INFINITY),
        "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
        "nan" | "+nan" | "-nan" => Some(f64::NAN),
        _ => token.parse().ok(),
    }
}

fn unescape_help(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                // `\\` -> backslash; unknown escapes and a trailing lone
                // backslash are kept verbatim.
                Some('\\') | None => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse the inside of a `{...}` block starting at `s` (just after `{`).
/// Returns the labels and the rest of the line after the closing `}`.
fn parse_labels(s: &str) -> Option<(BTreeMap<String, String>, &str)> {
    let mut labels = BTreeMap::new();
    let mut rest = s;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if let Some(after) = rest.strip_prefix('}') {
            return Some((labels, after));
        }
        let eq = rest.find('=')?;
        let key = rest[..eq].trim();
        if key.is_empty() || key.contains(['"', '{', '}']) {
            return None;
        }
        rest = rest[eq + 1..].trim_start();
        rest = rest.strip_prefix('"')?;
        let mut value = String::new();
        let mut chars = rest.char_indices();
        let end = loop {
            let (i, c) = chars.next()?;
            match c {
                '"' => break i,
                '\\' => match chars.next()?.1 {
                    'n' => value.push('\n'),
                    '"' => value.push('"'),
                    '\\' => value.push('\\'),
                    other => {
                        value.push('\\');
                        value.push(other);
                    }
                },
                other => value.push(other),
            }
        };
        rest = &rest[end + 1..];
        labels.insert(key.to_string(), value);
    }
}

struct Line<'a> {
    name: &'a str,
    labels: BTreeMap<String, String>,
    value: f64,
}

/// `<name>[{labels}] <value> [timestamp] [# exemplar]`
fn parse_sample_line(line: &str) -> Option<Line<'_>> {
    let name_end = line
        .find(|c: char| c == '{' || c.is_whitespace())
        .unwrap_or(line.len());
    let name = &line[..name_end];
    if name.is_empty() {
        return None;
    }
    let mut rest = line[name_end..].trim_start();
    let mut labels = BTreeMap::new();
    if let Some(inner) = rest.strip_prefix('{') {
        let (l, after) = parse_labels(inner)?;
        labels = l;
        rest = after;
    }
    // Value is the first token; an optional timestamp and exemplar follow.
    let token = rest.split_whitespace().next()?;
    let value = parse_value(token)?;
    Some(Line {
        name,
        labels,
        value,
    })
}

fn is_grouped_kind(kind: &str) -> bool {
    matches!(kind, "histogram" | "summary" | "gaugehistogram")
}

/// Map a sample name to `(family name, suffix)`.
fn resolve<'a>(name: &'a str, types: &HashMap<String, String>) -> (&'a str, Option<&'static str>) {
    if types.contains_key(name) {
        return (name, None);
    }
    for suffix in GROUP_SUFFIXES {
        if let Some(base) = name.strip_suffix(suffix) {
            if types.get(base).is_some_and(|k| is_grouped_kind(k)) {
                return (base, Some(&suffix[1..]));
            }
        }
    }
    (name, None)
}

fn family_mut<'a>(
    order: &mut Vec<String>,
    families: &'a mut HashMap<String, PromFamily>,
    name: &str,
) -> &'a mut PromFamily {
    families.entry(name.to_string()).or_insert_with(|| {
        order.push(name.to_string());
        PromFamily {
            name: name.to_string(),
            kind: None,
            help: None,
            samples: Vec::new(),
            sample_total: 0,
            truncated: false,
        }
    })
}

/// Parse a Prometheus text exposition body.
#[must_use]
pub fn parse(text: &str) -> Parsed {
    let mut order: Vec<String> = Vec::new();
    let mut families: HashMap<String, PromFamily> = HashMap::new();
    let mut types: HashMap<String, String> = HashMap::new();
    let mut out = Parsed::default();

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            let rest = rest.trim_start();
            if let Some(h) = rest.strip_prefix("HELP ") {
                let mut it = h.trim_start().splitn(2, ' ');
                if let Some(name) = it.next() {
                    family_mut(&mut order, &mut families, name).help = it.next().map(unescape_help);
                }
            } else if let Some(t) = rest.strip_prefix("TYPE ") {
                let mut it = t.trim_start().splitn(2, ' ');
                if let (Some(name), Some(kind)) = (it.next(), it.next()) {
                    let kind = kind.trim().to_ascii_lowercase();
                    types.insert(name.to_string(), kind.clone());
                    family_mut(&mut order, &mut families, name).kind = Some(kind);
                }
            }
            continue;
        }

        let Some(sample) = parse_sample_line(line) else {
            out.skipped_lines += 1;
            continue;
        };
        if out.sample_count >= MAX_SAMPLES {
            out.truncated = true;
            continue;
        }
        let (family, suffix) = resolve(sample.name, &types);
        let fam = family_mut(&mut order, &mut families, family);
        fam.samples.push(PromSample {
            suffix: suffix.map(ToString::to_string),
            labels: sample.labels,
            value: sample.value,
        });
        fam.sample_total += 1;
        out.sample_count += 1;
    }

    out.families = order
        .into_iter()
        .filter_map(|n| families.remove(&n))
        .collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real `/_metrics` sample of the loco fork (observability design,
    /// Appendix A), verbatim: every loco-owned family, produced by a booted
    /// test app. Values are illustrative.
    const FORK_SAMPLE: &str = include_str!("../tests/fixtures/metrics_fork.txt");
    /// Hand-written, because the real sample has no label that needs escaping.
    const ESCAPES_SAMPLE: &str = include_str!("../tests/fixtures/metrics_escapes.txt");

    fn fam<'a>(p: &'a Parsed, name: &str) -> &'a PromFamily {
        p.families
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("family {name} missing"))
    }

    #[test]
    fn fork_fixture_parses_into_expected_families() {
        let p = parse(FORK_SAMPLE);
        assert_eq!(p.skipped_lines, 0);
        assert!(!p.truncated);

        let build = fam(&p, "loco_build_info");
        assert_eq!(build.kind.as_deref(), Some("gauge"));
        assert_eq!(build.samples[0].labels["version"], "test");
        assert_eq!(build.samples[0].labels["loco_version"], "1.4.0");
        assert_eq!(build.samples[0].value, 1.0);

        let reqs = fam(&p, "loco_http_requests_total");
        assert_eq!(reqs.kind.as_deref(), Some("counter"));
        assert_eq!(reqs.samples.len(), 3);
        assert!(reqs
            .samples
            .iter()
            .any(|s| s.labels["path"] == "unmatched" && s.labels["status"] == "404"));

        let info = fam(&p, "loco_instance_info");
        assert_eq!(
            info.samples[0].labels["instance"],
            "2e580e6a-c703-4386-9548-50b87c8ff4a3"
        );

        assert_eq!(
            fam(&p, "loco_queue_jobs").samples.len(),
            5,
            "one sample per status"
        );
        assert!(p
            .families
            .iter()
            .any(|f| f.name == "loco_agui_tokens_total"));
        assert!(p
            .families
            .iter()
            .any(|f| f.name == "loco_cable_connections"));
        assert!(p
            .families
            .iter()
            .any(|f| f.name == "loco_db_pool_connections"));
    }

    #[test]
    fn histogram_suffixes_group_under_base_family() {
        let p = parse(FORK_SAMPLE);
        // No separate *_bucket / *_sum / *_count families exist.
        for f in &p.families {
            assert!(
                !(f.name.ends_with("_bucket")
                    || f.name.ends_with("_sum")
                    || f.name.ends_with("_count")),
                "{} should have been grouped",
                f.name
            );
        }
        let h = fam(&p, "loco_http_request_duration_seconds");
        assert_eq!(h.kind.as_deref(), Some("histogram"));
        let buckets: Vec<_> = h
            .samples
            .iter()
            .filter(|s| s.suffix.as_deref() == Some("bucket") && s.labels["path"] == "/_ping")
            .collect();
        assert_eq!(buckets.len(), 12, "11 finite buckets + +Inf");
        assert_eq!(buckets.last().unwrap().labels["le"], "+Inf");
        assert_eq!(buckets.last().unwrap().value, 2.0);
        let sum = h
            .samples
            .iter()
            .find(|s| s.suffix.as_deref() == Some("sum") && s.labels["path"] == "/_ping")
            .unwrap();
        assert!((sum.value - 0.000_518_821).abs() < 1e-12);
        let count = h
            .samples
            .iter()
            .find(|s| s.suffix.as_deref() == Some("count") && s.labels["path"] == "/_ping")
            .unwrap();
        assert_eq!(count.value, 2.0);
    }

    #[test]
    fn real_sample_contains_every_family_the_sampler_reads() {
        let p = parse(FORK_SAMPLE);
        let kinds: Vec<(&str, &str)> = vec![
            ("loco_instance_info", "gauge"),
            ("loco_uptime_seconds", "gauge"),
            ("loco_start_time_seconds", "gauge"),
            ("loco_http_requests_total", "counter"),
            ("loco_http_request_duration_seconds", "histogram"),
            ("loco_http_requests_in_flight", "gauge"),
            ("loco_runtime_alive_tasks", "gauge"),
            ("loco_queue_jobs", "gauge"),
            ("loco_queue_oldest_queued_age_seconds", "gauge"),
            ("loco_queue_jobs_processed_total", "counter"),
            ("loco_queue_job_duration_seconds", "histogram"),
            ("loco_db_pool_connections", "gauge"),
            ("loco_db_pool_max_connections", "gauge"),
            ("loco_agui_runs_total", "counter"),
            ("loco_agui_tokens_total", "counter"),
            ("loco_agui_llm_request_duration_seconds", "histogram"),
            ("loco_cable_connections", "gauge"),
            ("loco_metrics_dropped_series_total", "counter"),
        ];
        for (name, kind) in kinds {
            assert_eq!(fam(&p, name).kind.as_deref(), Some(kind), "{name}");
        }
        // A family declared without samples (nothing dropped yet) still parses.
        assert!(fam(&p, "loco_metrics_dropped_series_total")
            .samples
            .is_empty());
        let queue: Vec<_> = fam(&p, "loco_queue_jobs")
            .samples
            .iter()
            .map(|s| s.labels["status"].as_str())
            .collect();
        assert_eq!(
            queue,
            ["cancelled", "completed", "failed", "processing", "queued"]
        );
    }

    #[test]
    fn escaped_label_values_from_the_hand_written_fixture() {
        let p = parse(ESCAPES_SAMPLE);
        assert_eq!(p.skipped_lines, 0);
        let s = &fam(&p, "weird_label_escapes").samples[0];
        assert_eq!(s.labels["note"], "say \"hi\"\\n");
        assert_eq!(s.labels["path"], "/a b/{x}");
        assert!(s.value.is_nan());
    }

    #[test]
    fn summary_quantiles_group_with_sum_and_count() {
        let p = parse(
            "# TYPE rpc_seconds summary\n\
             rpc_seconds{quantile=\"0.5\"} 0.1\n\
             rpc_seconds{quantile=\"0.99\"} 0.9\n\
             rpc_seconds_sum 12\n\
             rpc_seconds_count 40\n",
        );
        assert_eq!(p.families.len(), 1);
        let f = &p.families[0];
        assert_eq!(f.samples.len(), 4);
        assert_eq!(f.samples[0].suffix, None);
        assert_eq!(f.samples[2].suffix.as_deref(), Some("sum"));
    }

    #[test]
    fn counter_named_like_a_suffix_is_not_swallowed() {
        // `foo_count` is declared on its own, so it must stay its own family.
        let p = parse("# TYPE foo_count counter\nfoo_count 3\n# TYPE foo histogram\nfoo_bucket{le=\"+Inf\"} 1\nfoo_sum 2\nfoo_count 1\n");
        let names: Vec<_> = p.families.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["foo_count", "foo"]);
        // Declared name wins: the later `foo_count 1` sample joins `foo_count`.
        assert_eq!(p.families[0].samples.len(), 2);
    }

    #[test]
    fn untyped_samples_stay_ungrouped() {
        let p = parse("x_bucket{le=\"1\"} 1\nx_sum 2\n");
        assert_eq!(p.families.len(), 2);
    }

    #[test]
    fn labels_with_escapes_and_awkward_characters() {
        let p = parse(
            "m{a=\"say \\\"hi\\\"\",b=\"back\\\\slash\",c=\"line\\nbreak\",d=\"}{,= #\",e=\"héllo ✓\"} 7\n",
        );
        let l = &p.families[0].samples[0].labels;
        assert_eq!(l["a"], "say \"hi\"");
        assert_eq!(l["b"], "back\\slash");
        assert_eq!(l["c"], "line\nbreak");
        assert_eq!(l["d"], "}{,= #");
        assert_eq!(l["e"], "héllo ✓");
        assert_eq!(p.families[0].samples[0].value, 7.0);
    }

    #[test]
    fn whitespace_trailing_comma_and_timestamp() {
        let p = parse("m{ a = \"1\" , b=\"2\", } 5 1700000000000\n");
        let s = &p.families[0].samples[0];
        assert_eq!(s.labels["a"], "1");
        assert_eq!(s.labels["b"], "2");
        assert_eq!(s.value, 5.0);
    }

    #[test]
    fn special_values() {
        let p = parse("a NaN\nb +Inf\nc -Inf\nd inf\ne 1.5e3\nf -2\ng{le=\"+Inf\"} 3\n");
        let v = |n: &str| p.families.iter().find(|f| f.name == n).unwrap().samples[0].value;
        assert!(v("a").is_nan());
        assert_eq!(v("b"), f64::INFINITY);
        assert_eq!(v("c"), f64::NEG_INFINITY);
        assert_eq!(v("d"), f64::INFINITY);
        assert_eq!(v("e"), 1500.0);
        assert_eq!(v("f"), -2.0);
        assert_eq!(
            p.families.iter().find(|f| f.name == "g").unwrap().samples[0].labels["le"],
            "+Inf"
        );
    }

    #[test]
    fn no_per_family_cap_loses_data() {
        let mut body = String::from("# TYPE big counter\n");
        for i in 0..5_000 {
            body.push_str(&format!("big{{id=\"{i}\"}} {i}\n"));
        }
        let p = parse(&body);
        assert_eq!(p.families[0].samples.len(), 5_000);
        assert_eq!(p.sample_count, 5_000);
        assert!(!p.truncated);
    }

    #[test]
    fn api_limit_truncates_but_remembers_total() {
        let mut body = String::new();
        for i in 0..300 {
            body.push_str(&format!("big{{id=\"{i}\"}} 1\n"));
        }
        let mut f = parse(&body).families.remove(0);
        f.limit(100);
        assert_eq!(f.samples.len(), 100);
        assert_eq!(f.sample_total, 300);
        assert!(f.truncated);
    }

    #[test]
    fn global_cap_sets_truncated() {
        let mut body = String::new();
        for i in 0..(MAX_SAMPLES + 10) {
            body.push_str(&format!("m{{i=\"{i}\"}} 1\n"));
        }
        let p = parse(&body);
        assert_eq!(p.sample_count, MAX_SAMPLES);
        assert!(p.truncated);
    }

    #[test]
    fn malformed_lines_are_counted_not_fatal() {
        let p = parse("ok 1\nbroken{a=\"unterminated} 2\nnovalue\nbad notanumber\nok2 2\n# EOF\n");
        assert_eq!(p.families.len(), 2);
        assert_eq!(p.skipped_lines, 3);
    }

    #[test]
    fn help_is_unescaped() {
        let p = parse("# HELP m Line one\\nline two \\\\ end\n# TYPE m gauge\nm 1\n");
        assert_eq!(
            p.families[0].help.as_deref(),
            Some("Line one\nline two \\ end")
        );
    }

    #[test]
    fn exemplar_after_value_is_ignored() {
        let p = parse("m_bucket 3 # {trace_id=\"abc\"} 1 1700000000\n");
        assert_eq!(p.families[0].samples[0].value, 3.0);
    }
}
