#!/usr/bin/env python3
"""Generates dashboards/portal-overview.json (the dashboard is committed as JSON
and provisioned from file; this script is the readable source of it).

    python3 gen_dashboard.py > dashboards/portal-overview.json

Every query uses the real family names of the loco fork's /_metrics (see the
fork's website/.../observability-design.md, section 2 and Appendix A).
"""
import json

PROM = {"type": "prometheus", "uid": "prometheus"}
TEMPO = {"type": "tempo", "uid": "tempo"}
# Every selector filters on the template variables.
F = 'job=~"$job",instance=~"$instance"'
RI = "$__rate_interval"

panels = []
_id = [0]


def nid():
    _id[0] += 1
    return _id[0]


def target(expr, legend="", ref="A", instant=False, fmt=None):
    t = {"datasource": PROM, "expr": expr, "legendFormat": legend, "refId": ref}
    if instant:
        t["instant"] = True
        t["range"] = False
    if fmt:
        t["format"] = fmt
    return t


def row(title, y):
    panels.append({"type": "row", "title": title, "id": nid(), "collapsed": False,
                   "gridPos": {"h": 1, "w": 24, "x": 0, "y": y}, "panels": []})


def thresholds(steps):
    return {"mode": "absolute", "steps": [{"color": c, "value": v} for v, c in steps]}


def ts(title, targets, x, y, w=8, h=8, unit="short", desc="", stack=False,
       steps=None, minv=None, maxv=None, links=None, fill=12):
    defaults = {
        "unit": unit,
        "color": {"mode": "palette-classic"},
        "custom": {"drawStyle": "line", "lineWidth": 1, "fillOpacity": fill,
                   "showPoints": "never", "spanNulls": False,
                   "stacking": {"mode": "normal" if stack else "none"},
                   "thresholdsStyle": {"mode": "line" if steps else "off"}},
    }
    if steps:
        defaults["thresholds"] = thresholds(steps)
    if minv is not None:
        defaults["min"] = minv
    if maxv is not None:
        defaults["max"] = maxv
    if links:
        defaults["links"] = links
    panels.append({
        "type": "timeseries", "title": title, "id": nid(), "description": desc,
        "datasource": PROM, "targets": targets, "fieldConfig": {"defaults": defaults, "overrides": []},
        "options": {"legend": {"displayMode": "list", "placement": "bottom", "showLegend": True},
                    "tooltip": {"mode": "multi", "sort": "desc"}},
        "gridPos": {"h": h, "w": w, "x": x, "y": y},
    })


def stat(title, expr, x, y, w=4, h=4, unit="short", desc="", steps=None, decimals=None, mappings=None):
    defaults = {"unit": unit, "color": {"mode": "thresholds"},
                "thresholds": thresholds(steps or [(None, "green")])}
    if decimals is not None:
        defaults["decimals"] = decimals
    if mappings:
        defaults["mappings"] = mappings
    panels.append({
        "type": "stat", "title": title, "id": nid(), "description": desc,
        "datasource": PROM, "targets": [target(expr)],
        "fieldConfig": {"defaults": defaults, "overrides": []},
        "options": {"reduceOptions": {"calcs": ["lastNotNull"], "fields": "", "values": False},
                    "colorMode": "value", "graphMode": "area", "textMode": "auto"},
        "gridPos": {"h": h, "w": w, "x": x, "y": y},
    })


def table(title, expr, x, y, w, h, rename, unit="short", desc="", exclude=()):
    panels.append({
        "type": "table", "title": title, "id": nid(), "description": desc,
        "datasource": PROM,
        "targets": [target(expr, instant=True, fmt="table")],
        "fieldConfig": {"defaults": {"unit": unit, "custom": {"align": "auto"}}, "overrides": []},
        "options": {"showHeader": True, "sortBy": [{"displayName": rename.get("Value", "Value"), "desc": True}]},
        "transformations": [
            {"id": "organize", "options": {
                "excludeByName": {k: True for k in ("Time", *exclude)},
                "renameByName": rename}},
        ],
        "gridPos": {"h": h, "w": w, "x": x, "y": y},
    })


TRACES_URL = ('/explore?left=%7B%22datasource%22:%22tempo%22,%22queries%22:%5B%7B%22refId%22:%22A%22,'
              '%22datasource%22:%7B%22type%22:%22tempo%22,%22uid%22:%22tempo%22%7D,%22queryType%22:%22traceql%22,'
              '%22query%22:%22%7B%20resource.service.instance.id%20%3D~%20%5C%22${instance:regex}%5C%22%20%7D%22%7D%5D,'
              '%22range%22:%7B%22from%22:%22${__from}%22,%22to%22:%22${__to}%22%7D%7D')

# ----------------------------------------------------------------- HTTP
y = 0
row("HTTP", y); y += 1
stat("Request rate", f"sum(rate(loco_http_requests_total{{{F}}}[{RI}]))", 0, y, unit="reqps", decimals=2)
stat("5xx ratio", f'(sum(rate(loco_http_requests_total{{{F},status=~"5.."}}[{RI}])) or vector(0)) / sum(rate(loco_http_requests_total{{{F}}}[{RI}]))',
     4, y, unit="percentunit", decimals=2, steps=[(None, "green"), (0.02, "red")],
     desc="Alert: above 2% for 5 minutes.")
stat("Latency p95", f"histogram_quantile(0.95, sum by (le) (rate(loco_http_request_duration_seconds_bucket{{{F}}}[{RI}])))",
     8, y, unit="s", decimals=3, steps=[(None, "green"), (0.5, "orange"), (1, "red")])
stat("In flight", f"sum(loco_http_requests_in_flight{{{F}}})", 12, y)
stat("Targets up", 'sum(up{job=~"$job",job!="prometheus",instance=~"$instance"})', 16, y, desc="Scrape targets with up == 1. Alert: up == 0.",
     steps=[(None, "red"), (1, "green")])
stat("Uptime", f"min(loco_uptime_seconds{{{F}}})", 20, y, unit="s", decimals=0,
     desc="Shortest uptime of the selected instances (a recent restart shows here).")
y += 4
ts("Request rate by status", [target(f"sum by (status) (rate(loco_http_requests_total{{{F}}}[{RI}]))", "{{status}}")],
   0, y, unit="reqps", stack=True)
ts("5xx ratio", [target(f'(sum(rate(loco_http_requests_total{{{F},status=~"5.."}}[{RI}])) or vector(0)) / sum(rate(loco_http_requests_total{{{F}}}[{RI}]))', "5xx ratio")],
   8, y, unit="percentunit", steps=[(None, "green"), (0.02, "red")], minv=0,
   desc="Share of requests answered with 5xx. The line is the 2% alert threshold.")
ts("Latency p50 / p95 / p99", [
    target(f"histogram_quantile({q}, sum by (le) (rate(loco_http_request_duration_seconds_bucket{{{F}}}[{RI}])))", f"p{int(q*100)}", ref)
    for q, ref in ((0.5, "A"), (0.95, "B"), (0.99, "C"))],
   16, y, unit="s", minv=0, fill=0,
   desc="From the loco_http_request_duration_seconds histogram, all routes. Click a series to open traces in Tempo.",
   links=[{"title": "Open traces in Tempo", "url": TRACES_URL}])
y += 8
table("Slowest 10 routes (p95, 15m)",
      f"topk(10, histogram_quantile(0.95, sum by (le, method, path) (rate(loco_http_request_duration_seconds_bucket{{{F}}}[15m]))) > 0)",
      0, y, 12, 8, {"method": "Method", "path": "Route", "Value": "p95"}, unit="s",
      desc="path is the route template; unmatched requests are folded into path=\"unmatched\".")
ts("In flight by instance", [target(f"sum by (instance) (loco_http_requests_in_flight{{{F}}})", "{{instance}}")],
   12, y, w=12, desc="loco_http_requests_in_flight per instance.")
y += 8

# ---------------------------------------------------------------- Queue
row("Queue", y); y += 1
ts("Depth by status", [target(f"max by (status) (loco_queue_jobs{{{F}}})", "{{status}}")], 0, y, w=6,
   desc="Sampled from the queue table. max, not sum: every instance reads the same table.")
ts("Oldest queued age", [target(f"max(loco_queue_oldest_queued_age_seconds{{{F}}})", "oldest due job")], 6, y, w=6,
   unit="s", steps=[(None, "green"), (300, "red")], minv=0, desc="Alert: above 300 s.")
ts("Failures / min by worker",
   [target(f'sum by (worker) (rate(loco_queue_jobs_processed_total{{{F},outcome="error"}}[{RI}])) * 60', "{{worker}}")],
   12, y, w=6, unit="short")
ts("Job duration p95 by worker",
   [target(f"histogram_quantile(0.95, sum by (le, worker) (rate(loco_queue_job_duration_seconds_bucket{{{F}}}[{RI}])))", "{{worker}}")],
   18, y, w=6, unit="s", fill=0)
y += 8

# --------------------------------------------------------------- Agents
row("Agents", y); y += 1
ts("Runs / min by outcome", [target(f"sum by (outcome) (rate(loco_agui_runs_total{{{F}}}[{RI}])) * 60", "{{outcome}}")],
   0, y, w=6, stack=True)
ts("Active runs", [target(f"sum(loco_agui_runs_active{{{F}}})", "active")], 6, y, w=6, minv=0)
ts("LLM request p95 by model",
   [target(f"histogram_quantile(0.95, sum by (le, model) (rate(loco_agui_llm_request_duration_seconds_bucket{{{F}}}[{RI}])))", "{{model}}")],
   12, y, w=6, unit="s", fill=0)
ts("Tokens / min by kind", [target(f"sum by (kind) (rate(loco_agui_tokens_total{{{F}}}[{RI}])) * 60", "{{kind}}")],
   18, y, w=6, stack=True)
y += 8
ts("Tool calls / min by tool and outcome",
   [target(f"sum by (tool, outcome) (rate(loco_agui_tool_calls_total{{{F}}}[{RI}])) * 60", "{{tool}} {{outcome}}")],
   0, y, w=8)
ts("Tool errors by tool (/s, 15m)",
   [target(f'sum by (tool) (rate(loco_agui_tool_calls_total{{{F},outcome="error"}}[15m]))', "{{tool}}")],
   8, y, w=8)
ts("Cost per hour (USD)", [target(f"sum(rate(portal_agui_cost_usd_total{{{F}}}[1h])) * 3600", "cost / h")],
   16, y, w=8, unit="currencyUSD",
   desc="portal_agui_cost_usd_total is exported by portal only; empty for other apps.")
y += 8

# -------------------------------------------------------------- Runtime
row("Runtime", y); y += 1
ts("DB pool in use",
   [target(f'sum by (pool) (loco_db_pool_connections{{{F},state="in_use"}}) / sum by (pool) (loco_db_pool_max_connections{{{F}}})', "{{pool}}")],
   0, y, w=6, unit="percentunit", steps=[(None, "green"), (0.9, "red")], minv=0, maxv=1,
   desc="Alert: a pool above 90% for 5 minutes.")
ts("Alive tasks", [target(f"loco_runtime_alive_tasks{{{F}}}", "{{instance}}")], 6, y, w=6)
ts("Cable connections", [target(f"sum by (channel) (loco_cable_connections{{{F}}})", "{{channel}}")], 12, y, w=4)
stat("Dropped series", f"sum(increase(loco_metrics_dropped_series_total{{{F}}}[$__range])) or vector(0)", 16, y, w=3, h=8,
     steps=[(None, "green"), (1, "red")],
     desc="Series folded into label value `other` because a family reached its 500-series cap (loco_metrics_dropped_series_total), over the selected time range.")
table("Build", f"max by (version, loco_version, environment, rustc_version) (loco_build_info{{{F}}})", 19, y, 5, 8,
      {"version": "Version", "loco_version": "Loco", "environment": "Env", "Value": "#"},
      exclude=("Value", "rustc_version"), desc="loco_build_info")
y += 8

# ---------------------------------------------------------------- Traces
row("Traces", y); y += 1
panels.append({
    "type": "table", "title": "Recent traces (Tempo)", "id": nid(),
    "description": "TraceQL search of the selected instances. Needs the otel feature and telemetry.traces.enable.",
    "datasource": TEMPO,
    "targets": [{"datasource": TEMPO, "refId": "A", "queryType": "traceql", "limit": 20, "tableType": "traces",
                 "query": '{ resource.service.instance.id =~ "${instance:regex}" }'}],
    "fieldConfig": {"defaults": {}, "overrides": []},
    "options": {"showHeader": True},
    "gridPos": {"h": 8, "w": 24, "x": 0, "y": y},
})

dashboard = {
    "uid": "portal-overview",
    "title": "Portal overview (loco)",
    "description": "RED, queue, agents and runtime of loco apps (portal, loco-admin). Provisioned from file; edit observability/grafana/gen_dashboard.py.",
    "tags": ["loco", "portal"],
    "schemaVersion": 39,
    "version": 1,
    "editable": False,
    "graphTooltip": 1,
    "refresh": "30s",
    "time": {"from": "now-1h", "to": "now"},
    "timezone": "browser",
    "links": [{"title": "Traces (Tempo)", "type": "link", "icon": "external link", "url": TRACES_URL, "targetBlank": True}],
    "templating": {"list": [
        {"name": "job", "label": "Job", "type": "query", "datasource": PROM, "multi": True, "includeAll": True,
         "allValue": ".*", "refresh": 2, "sort": 1,
         "query": {"query": "label_values(loco_instance_info, job)", "refId": "job"},
         "current": {"selected": True, "text": "All", "value": "$__all"}},
        {"name": "instance", "label": "Instance", "type": "query", "datasource": PROM, "multi": True, "includeAll": True,
         "allValue": ".*", "refresh": 2, "sort": 1,
         "query": {"query": 'label_values(loco_instance_info{job=~"$job"}, instance)', "refId": "instance"},
         "current": {"selected": True, "text": "All", "value": "$__all"}},
    ]},
    "panels": panels,
}
print(json.dumps(dashboard, indent=2))
