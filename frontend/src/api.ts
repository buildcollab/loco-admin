// Thin client for the Loco backend JSON APIs. In dev, rsbuild proxies /api to
// the Loco server; in production the SPA is served by Loco so /api is same-origin.
// Every call carries the session JWT; a 401 clears the session and redirects to
// the login page.

import { redirect } from "react-router";
import { clearSession, getToken, loginUrl } from "./auth";

export interface Job {
  id: string;
  name: string;
  task_data: unknown;
  status: string;
  run_at: string;
  interval: number | null;
  created_at: string;
  updated_at: string;
  tags: string[];
  priority: number;
  /** Failed attempts so far; a queued job with attempts > 0 waits for a retry. */
  attempts: number;
  unique_key: string | null;
}

export interface JobPage {
  rows: Job[];
  total: number;
  page: number;
  page_size: number;
  page_count: number;
}

export interface JobStats {
  total: number;
  by_status: Record<string, number>;
  due_now: number;
  recurring: number;
}

export interface Facets {
  names: string[];
  tags: string[];
}

export interface ScheduledJob {
  name: string;
  run: string;
  shell: boolean;
  run_on_start: boolean;
  schedule: string;
  tags: string[];
  next_runs: string[];
  is_english: boolean;
  parse_error: string | null;
}

export interface SchedulerData {
  path: string;
  exists: boolean;
  error: string | null;
  jobs: ScheduledJob[];
  recent: Job[];
}

export interface Probe {
  key: string;
  path: string;
  ok: boolean;
  status: number;
  latency_ms: number | null;
  error: string | null;
}

export interface PromSample {
  /** bucket | sum | count for histogram/summary samples. */
  suffix?: "bucket" | "sum" | "count";
  labels: Record<string, string>;
  value: number | null;
}

export interface PromFamily {
  name: string;
  type: string | null;
  help: string | null;
  samples: PromSample[];
  /** Samples the family really has; `samples` may be capped. */
  sample_total: number;
  truncated: boolean;
}

export interface ServerMetrics {
  server: {
    id: string;
    name: string;
    base_url: string;
    tags: string[];
    metrics_path: string | null;
    source: string;
    has_token: boolean;
  };
  status: "up" | "degraded" | "down";
  latency_ms: number | null;
  probes: Probe[];
  server_info: {
    ok: boolean;
    not_found: boolean;
    error: string | null;
    info: Record<string, unknown> | null;
  };
  metrics: {
    ok: boolean;
    path: string;
    not_found: boolean;
    error: string | null;
    families: PromFamily[];
    sample_count: number;
    skipped_lines: number;
    truncated: boolean;
  };
  uptime_seconds: number | null;
}

export interface ServersData {
  servers: ServerMetrics[];
  resolver_error: string | null;
  configured: boolean;
}

/* ---- sampled time series (GET /api/servers/{id}/timeseries, /api/metrics/overview) ---- */

export type SeriesKey =
  | "req_rate"
  | "err_rate"
  | "err_ratio"
  | "latency_p50"
  | "latency_p95"
  | "in_flight"
  | "alive_tasks"
  | "queue_queued"
  | "queue_processing"
  | "queue_failed"
  | "queue_oldest_age"
  | "job_fail_rate"
  | "agent_runs_rate"
  | "tokens_rate"
  | "llm_p95"
  | "db_pool_in_use_ratio"
  | "cable_connections";

export type Latest = Partial<Record<SeriesKey, number | null>>;
export type SeriesMap = Partial<Record<SeriesKey, Array<number | null>>>;

export interface ScrapeStatus {
  last_attempt_at: number | null;
  last_success_at: number | null;
  consecutive_failures: number;
  last_error: string | null;
  stale: boolean;
}

export interface InstanceView {
  instance: string;
  last_seen: number;
  stale: boolean;
  latest: Latest;
  series?: SeriesMap;
}

export interface Timeseries {
  server_id: string;
  sampler_enabled: boolean;
  interval_secs: number;
  retention_secs: number;
  window_secs: number;
  /** Seconds between entries of every series array. */
  step_secs: number;
  /** Unix seconds of entry 0; entry i is at start + i * step_secs. */
  start: number;
  now: number;
  status: ScrapeStatus;
  series_meta: Array<{ key: SeriesKey; unit: string; agg: "sum" | "max" }>;
  fleet: { live_instances: number; latest: Latest; series: SeriesMap };
  instances: InstanceView[];
}

export interface GrafanaLink {
  base_url: string;
  dashboard_uid: string;
}

export interface MetricsOverview {
  sampler_enabled: boolean;
  interval_secs: number;
  retention_secs: number;
  now: number;
  totals: Latest;
  servers: Array<{ id: string; status: ScrapeStatus; live_instances: number; latest: Latest }>;
  grafana: GrafanaLink | null;
}

function isRedirect(e: unknown): boolean {
  return e instanceof Response && e.status >= 300 && e.status < 400;
}

/** Resolve to `null` on failure, but never swallow the login redirect. */
export async function optional<T>(p: Promise<T>): Promise<T | null> {
  try {
    return await p;
  } catch (e) {
    if (isRedirect(e)) throw e;
    return null;
  }
}

function authHeaders(extra: Record<string, string> = {}): Record<string, string> {
  const token = getToken();
  return token ? { ...extra, authorization: `Bearer ${token}` } : extra;
}

function unauthorized(): never {
  clearSession();
  throw redirect(loginUrl(window.location.pathname + window.location.search));
}

async function getJson<T>(url: string): Promise<T> {
  // Loaders run in parallel with the route guard; do not send a request we know
  // will be rejected.
  if (!getToken()) unauthorized();
  const res = await fetch(url, { headers: authHeaders({ accept: "application/json" }) });
  if (res.status === 401) unauthorized();
  if (!res.ok) {
    let detail = "";
    try {
      detail = await res.text();
    } catch {
      /* ignore */
    }
    throw new Response(detail || `Request failed (${res.status})`, {
      status: res.status,
    });
  }
  return res.json() as Promise<T>;
}

export const api = {
  jobs: (qs: string) => getJson<JobPage>(`/api/jobs?${qs}`),
  jobStats: () => getJson<JobStats>("/api/jobs/stats"),
  facets: () => getJson<Facets>("/api/jobs/facets"),
  job: (id: string) => getJson<Job>(`/api/jobs/${encodeURIComponent(id)}`),
  scheduler: () => getJson<SchedulerData>("/api/scheduler"),
  servers: () => getJson<ServersData>("/api/servers"),
  metricsOverview: () => getJson<MetricsOverview>("/api/metrics/overview"),
  timeseries: (id: string, window: string) =>
    getJson<Timeseries>(
      `/api/servers/${encodeURIComponent(id)}/timeseries?window=${encodeURIComponent(window)}` +
        "&per_instance=1&instance_series=req_rate",
    ),
  login: async (email: string, password: string): Promise<{ token: string; name: string }> => {
    const res = await fetch("/api/auth/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ email, password }),
    });
    if (res.status === 401) throw new Error("Invalid email or password.");
    if (!res.ok) throw new Error(`Login failed (${res.status}).`);
    return res.json();
  },
  action: async (body: {
    intent: string;
    ids?: string[];
    status?: string;
  }): Promise<{ ok: boolean; affected: number; message: string }> => {
    const res = await fetch("/api/jobs/actions", {
      method: "POST",
      headers: authHeaders({ "content-type": "application/json" }),
      body: JSON.stringify(body),
    });
    if (res.status === 401) {
      // Called from event handlers, not a loader: navigate directly.
      clearSession();
      window.location.assign(loginUrl(window.location.pathname + window.location.search));
      return { ok: false, affected: 0, message: "Session expired" };
    }
    return res.json();
  },
};
