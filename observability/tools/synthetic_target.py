#!/usr/bin/env python3
"""A synthetic Loco /_metrics endpoint, for developing dashboards.

loco-admin itself has no job queue, agents or cable channels, so those panels
stay empty when it is the only target. This serves the same families (names,
labels, buckets) as the loco fork's real sample, with made-up values that grow
over time. THE NUMBERS ARE FAKE. Use it only to see what a panel looks like.

    MONITORING_TOKEN=... python3 tools/synthetic_target.py [--port 5160] [--instance loco-synthetic]

Add it to prometheus/targets/ with `instance` set to the same name.
"""
import argparse
import http.server
import math
import os
import random
import threading
import time

HTTP_BUCKETS = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10]
JOB_BUCKETS = [0.01, 0.05, 0.1, 0.5, 1, 2.5, 5, 10, 30, 60, 300, 900]
LLM_BUCKETS = [1, 2.5, 5, 10, 20, 40, 80, 160, 320]
TOOL_BUCKETS = HTTP_BUCKETS

ROUTES = {  # (method, path): (req/s, median seconds)
    ("GET", "/api/threads"): (3.0, 0.03),
    ("POST", "/api/threads/{id}/messages"): (1.2, 0.35),
    ("GET", "/api/projects/{id}"): (2.0, 0.02),
    ("GET", "unmatched"): (0.2, 0.002),
}
WORKERS = {"SendEmail": (0.3, 0.4), "ReportBuilder": (0.05, 7.0)}
MODELS = {"claude-sonnet": (0.08, 6.0), "claude-haiku": (0.15, 1.6)}
TOOLS = {"search_docs": (0.2, 0.15), "run_sql": (0.08, 0.9)}


class Hist:
    def __init__(self, bounds):
        self.bounds, self.counts, self.sum, self.n = bounds, [0] * len(bounds), 0.0, 0

    def observe(self, v):
        self.sum += v
        self.n += 1
        for i, b in enumerate(self.bounds):
            if v <= b:
                self.counts[i] += 1

    def lines(self, name, labels):
        out = []
        for b, c in zip(self.bounds, self.counts):
            out.append(f'{name}_bucket{{{labels},le="{b:g}"}} {c}')
        out.append(f'{name}_bucket{{{labels},le="+Inf"}} {self.n}')
        out.append(f"{name}_sum{{{labels}}} {self.sum:.6f}")
        out.append(f"{name}_count{{{labels}}} {self.n}")
        return out


class State:
    def __init__(self, instance):
        self.instance, self.t0, self.last = instance, time.time(), time.time()
        self.lock = threading.Lock()
        self.http_h = {k: Hist(HTTP_BUCKETS) for k in ROUTES}
        self.http_c = {}
        self.job_h = {w: Hist(JOB_BUCKETS) for w in WORKERS}
        self.job_w = {w: Hist(JOB_BUCKETS) for w in WORKERS}
        self.jobs_done = {(w, o): 0 for w in WORKERS for o in ("ok", "error")}
        self.llm_h = {m: Hist(LLM_BUCKETS) for m in MODELS}
        self.llm_c = {(m, o): 0 for m in MODELS for o in ("ok", "error")}
        self.tokens = {(m, k): 0 for m in MODELS for k in ("input", "output", "cached")}
        self.runs = {("support", o): 0 for o in ("success", "error", "cancelled")}
        self.run_h = Hist(LLM_BUCKETS)
        self.tool_h = {t: Hist(TOOL_BUCKETS) for t in TOOLS}
        self.tool_c = {(t, o): 0 for t in TOOLS for o in ("ok", "error")}
        self.cable_msgs = 0

    def advance(self):
        now = time.time()
        dt, self.last = now - self.last, now
        r = random.random
        wobble = 1 + 0.4 * math.sin((now - self.t0) / 40)  # a slow day/night swing
        for (m, p), (rate, med) in ROUTES.items():
            for _ in range(self._n(rate * wobble * dt)):
                v = random.lognormvariate(math.log(med), 0.6)
                self.http_h[(m, p)].observe(v)
                status = "404" if p == "unmatched" else ("500" if r() < 0.015 else "200")
                self.http_c[(m, p, status)] = self.http_c.get((m, p, status), 0) + 1
        for w, (rate, med) in WORKERS.items():
            for _ in range(self._n(rate * dt)):
                self.job_h[w].observe(random.lognormvariate(math.log(med), 0.5))
                self.job_w[w].observe(random.lognormvariate(math.log(0.2), 0.8))
                self.jobs_done[(w, "error" if r() < 0.06 else "ok")] += 1
        for m, (rate, med) in MODELS.items():
            for _ in range(self._n(rate * wobble * dt)):
                self.llm_h[m].observe(random.lognormvariate(math.log(med), 0.5))
                self.llm_c[(m, "error" if r() < 0.03 else "ok")] += 1
                self.tokens[(m, "input")] += random.randint(500, 3000)
                self.tokens[(m, "output")] += random.randint(80, 600)
                self.tokens[(m, "cached")] += random.randint(0, 2500)
        for _ in range(self._n(0.12 * wobble * dt)):
            self.run_h.observe(random.lognormvariate(math.log(12), 0.6))
            self.runs[("support", random.choices(["success", "error", "cancelled"], [90, 6, 4])[0])] += 1
        for t, (rate, med) in TOOLS.items():
            for _ in range(self._n(rate * dt)):
                self.tool_h[t].observe(random.lognormvariate(math.log(med), 0.5))
                self.tool_c[(t, "error" if r() < 0.05 else "ok")] += 1
        self.cable_msgs += self._n(1.5 * dt)

    @staticmethod
    def _n(mean):
        # Poisson-ish count without numpy.
        n = int(mean)
        return n + (1 if random.random() < mean - n else 0)

    def render(self):
        with self.lock:
            self.advance()
            up = time.time() - self.t0
            now = time.time()
            q = int(8 + 6 * math.sin(up / 55))
            L = []
            add = L.append
            add("# TYPE loco_build_info gauge")
            add('loco_build_info{version="synthetic",loco_version="1.4.0",rustc_version="rustc 1.98.1",profile="debug",target="x86_64-unknown-linux-gnu",environment="development"} 1')
            add("# TYPE loco_uptime_seconds gauge")
            add(f"loco_uptime_seconds {up:.3f}")
            add("# TYPE loco_start_time_seconds gauge")
            add(f"loco_start_time_seconds {self.t0:.3f}")
            add("# TYPE loco_instance_info gauge")
            add(f'loco_instance_info{{instance="{self.instance}"}} 1')
            add("# TYPE loco_runtime_alive_tasks gauge")
            add(f"loco_runtime_alive_tasks {12 + int(4 * math.sin(up / 20))}")
            add("# TYPE loco_http_requests_in_flight gauge")
            add(f"loco_http_requests_in_flight {1 + int(2 * random.random())}")
            add("# TYPE loco_db_pool_connections gauge")
            used = int(3 + 2 * math.sin(up / 30) + random.random())
            add(f'loco_db_pool_connections{{pool="app",state="in_use"}} {used}')
            add(f'loco_db_pool_connections{{pool="app",state="idle"}} {10 - used}')
            add('loco_db_pool_connections{pool="queue",state="in_use"} 1')
            add('loco_db_pool_connections{pool="queue",state="idle"} 3')
            add("# TYPE loco_db_pool_max_connections gauge")
            add('loco_db_pool_max_connections{pool="app"} 10')
            add('loco_db_pool_max_connections{pool="queue"} 4')
            add("# TYPE loco_http_requests_total counter")
            for (m, p, s), c in sorted(self.http_c.items()):
                add(f'loco_http_requests_total{{method="{m}",path="{p}",status="{s}"}} {c}')
            add("# TYPE loco_http_request_duration_seconds histogram")
            for (m, p), h in self.http_h.items():
                L += h.lines("loco_http_request_duration_seconds", f'method="{m}",path="{p}"')
            add("# TYPE loco_queue_jobs gauge")
            for s, v in (("queued", q), ("processing", 2), ("completed", int(up * 0.3)), ("failed", 3), ("cancelled", 0)):
                add(f'loco_queue_jobs{{status="{s}"}} {v}')
            add("# TYPE loco_queue_oldest_queued_age_seconds gauge")
            add(f"loco_queue_oldest_queued_age_seconds {abs(math.sin(up / 90)) * 40:.2f}")
            add("# TYPE loco_queue_jobs_processed_total counter")
            for (w, o), c in sorted(self.jobs_done.items()):
                add(f'loco_queue_jobs_processed_total{{worker="{w}",outcome="{o}"}} {c}')
            add("# TYPE loco_queue_job_duration_seconds histogram")
            for w, h in self.job_h.items():
                L += h.lines("loco_queue_job_duration_seconds", f'worker="{w}"')
            add("# TYPE loco_queue_job_wait_seconds histogram")
            for w, h in self.job_w.items():
                L += h.lines("loco_queue_job_wait_seconds", f'worker="{w}"')
            add("# TYPE loco_agui_runs_total counter")
            for (a, o), c in sorted(self.runs.items()):
                add(f'loco_agui_runs_total{{agent="{a}",outcome="{o}"}} {c}')
            add("# TYPE loco_agui_run_duration_seconds histogram")
            L += self.run_h.lines("loco_agui_run_duration_seconds", 'agent="support",outcome="success"')
            add("# TYPE loco_agui_runs_active gauge")
            add(f"loco_agui_runs_active {int(abs(math.sin(up / 25)) * 3)}")
            add("# TYPE loco_agui_llm_requests_total counter")
            for (m, o), c in sorted(self.llm_c.items()):
                add(f'loco_agui_llm_requests_total{{model="{m}",outcome="{o}"}} {c}')
            add("# TYPE loco_agui_llm_request_duration_seconds histogram")
            for m, h in self.llm_h.items():
                L += h.lines("loco_agui_llm_request_duration_seconds", f'model="{m}",outcome="ok"')
            add("# TYPE loco_agui_tokens_total counter")
            for (m, k), c in sorted(self.tokens.items()):
                add(f'loco_agui_tokens_total{{model="{m}",kind="{k}"}} {c}')
            add("# TYPE loco_agui_tool_calls_total counter")
            for (t, o), c in sorted(self.tool_c.items()):
                add(f'loco_agui_tool_calls_total{{tool="{t}",outcome="{o}"}} {c}')
            add("# TYPE loco_agui_tool_duration_seconds histogram")
            for t, h in self.tool_h.items():
                L += h.lines("loco_agui_tool_duration_seconds", f'tool="{t}",outcome="ok"')
            add("# TYPE loco_cable_connections gauge")
            add(f'loco_cable_connections{{channel="ChatChannel"}} {4 + int(2 * math.sin(up / 35))}')
            add("# TYPE loco_cable_messages_total counter")
            add(f'loco_cable_messages_total{{channel="chat"}} {self.cable_msgs}')
            add("# TYPE loco_metrics_dropped_series_total counter")
            return "\n".join(L) + "\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=5160)
    ap.add_argument("--instance", default="loco-synthetic")
    ap.add_argument("--bind", default="0.0.0.0")
    a = ap.parse_args()
    token = os.environ.get("MONITORING_TOKEN", "")
    state = State(a.instance)

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/_ping":
                return self._send(200, '{"ok":true}', "application/json")
            if self.path != "/_metrics":
                return self._send(404, "not found")
            if token and self.headers.get("Authorization") != f"Bearer {token}":
                return self._send(401, "unauthorized")
            self._send(200, state.render(), "text/plain; version=0.0.4")

        def _send(self, code, body, ctype="text/plain"):
            b = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)

        def log_message(self, *args):
            pass

    print(f"synthetic loco target on {a.bind}:{a.port} instance={a.instance} (values are fake)")
    http.server.ThreadingHTTPServer((a.bind, a.port), H).serve_forever()


if __name__ == "__main__":
    main()
