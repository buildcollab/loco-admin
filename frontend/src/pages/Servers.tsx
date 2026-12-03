import { useEffect, useState } from "react";
import { Link, useLoaderData, useRevalidator, useSearchParams } from "react-router";
import {
  api,
  optional,
  type GrafanaLink,
  type InstanceView,
  type Latest,
  type MetricsOverview,
  type PromFamily,
  type ScrapeStatus,
  type SeriesKey,
  type ServerMetrics,
  type ServersData,
  type Timeseries,
} from "../api";
import { Sparkline } from "../Sparkline";
import { Alert, Card, Empty, Tag, cx } from "../ui";
import {
  ageLabel,
  formatCount,
  formatDuration,
  formatMetricValue,
  formatNumber,
  formatRate,
  formatRatio,
  formatSeconds,
  truncate,
} from "../format";

const WINDOWS = ["15m", "1h", "2h"] as const;
type Window = (typeof WINDOWS)[number];
const REFRESH_MS = 15_000;

interface PageData {
  servers: ServersData;
  overview: MetricsOverview | null;
  series: Record<string, Timeseries | null>;
  window: Window;
  loadedAt: number;
}

export async function serversLoader({ request }: { request: Request }): Promise<PageData> {
  const raw = new URL(request.url).searchParams.get("window");
  const window = (WINDOWS as readonly string[]).includes(raw ?? "") ? (raw as Window) : "1h";
  const servers = await api.servers();
  const [overview, ...perServer] = await Promise.all([
    optional(api.metricsOverview()),
    ...servers.servers.map((s) => optional(api.timeseries(s.server.id, window))),
  ]);
  const series: Record<string, Timeseries | null> = {};
  servers.servers.forEach((s, i) => {
    series[s.server.id] = perServer[i] ?? null;
  });
  return { servers, overview, series, window, loadedAt: Math.floor(Date.now() / 1000) };
}

/** Deep link into the provisioned Grafana dashboard. */
export function grafanaUrl(g: GrafanaLink, window: Window, instance?: string): string {
  const q = new URLSearchParams({ from: `now-${window}`, to: "now" });
  if (instance) q.set("var-instance", instance);
  return `${g.base_url}/d/${encodeURIComponent(g.dashboard_uid)}?${q.toString()}`;
}

export function Servers() {
  const data = useLoaderData() as PageData;
  const revalidator = useRevalidator();
  const [params] = useSearchParams();
  const counts = {
    up: data.servers.servers.filter((s) => s.status === "up").length,
    degraded: data.servers.servers.filter((s) => s.status === "degraded").length,
    down: data.servers.servers.filter((s) => s.status === "down").length,
  };

  // Keep the charts moving: reload every sampling interval while the tab is visible.
  useEffect(() => {
    const id = setInterval(() => {
      if (document.visibilityState === "visible" && revalidator.state === "idle") revalidator.revalidate();
    }, REFRESH_MS);
    return () => clearInterval(id);
  }, [revalidator]);

  return (
    <div className="stack">
      <div className="page-head">
        <div>
          <h1>Servers</h1>
          <div className="subtitle">Health &amp; metrics from configured Loco servers</div>
        </div>
        <div className="row">
          <div className="tabs" style={{ marginBottom: 0 }}>
            {WINDOWS.map((w) => {
              const next = new URLSearchParams(params);
              next.set("window", w);
              return (
                <Link key={w} to={`?${next.toString()}`} replace className={cx(w === data.window && "active")}>
                  {w}
                </Link>
              );
            })}
          </div>
          <button type="button" className="btn" disabled={revalidator.state !== "idle"} onClick={() => revalidator.revalidate()}>
            {revalidator.state !== "idle" ? "Refreshing…" : "Refresh"}
          </button>
        </div>
      </div>

      {data.servers.resolver_error ? <Alert tone="err" title="Server configuration error">{data.servers.resolver_error}</Alert> : null}

      {!data.servers.configured ? (
        <Card>
          <Empty title="No servers configured">
            <div className="muted">Set <code>LOCO_SERVERS</code> (inline JSON) or <code>LOCO_SERVERS_FILE</code>.</div>
            <pre className="pre" style={{ marginTop: 12, textAlign: "left", maxWidth: 560, marginInline: "auto" }}>{`LOCO_SERVERS='[
  {"name":"web-1","base_url":"http://10.0.0.4:5150","tags":["prod"],"token_env":"WEB1_MONITORING_TOKEN"}
]'`}</pre>
          </Empty>
        </Card>
      ) : (
        <>
          <div className="grid" style={{ gridTemplateColumns: "repeat(3, minmax(0,1fr))", maxWidth: 420 }}>
            <div className="tile"><div className="label"><span className="dot d-up" />Up</div><div className="value tabular">{counts.up}</div></div>
            <div className="tile"><div className="label"><span className="dot d-degraded" />Degraded</div><div className="value tabular">{counts.degraded}</div></div>
            <div className="tile"><div className="label"><span className="dot d-down" />Down</div><div className="value tabular">{counts.down}</div></div>
          </div>
          <div className="stack">
            {data.servers.servers.map((s) => (
              <ServerCard
                key={s.server.id}
                m={s}
                ts={data.series[s.server.id] ?? null}
                grafana={data.overview?.grafana ?? null}
                window={data.window}
                now={data.loadedAt}
              />
            ))}
          </div>
        </>
      )}
    </div>
  );
}

/* ---------------------------------------------------------- staleness */

function Freshness({ ts, now }: { ts: Timeseries | null; now: number }) {
  if (!ts) {
    return <span className="badge s-idle" title="Sampled metrics unavailable"><span className="dot d-idle" />No sampler data</span>;
  }
  if (!ts.sampler_enabled) {
    return <span className="badge s-idle" title="settings.metrics.sampler.enable is false"><span className="dot d-idle" />Sampler off</span>;
  }
  const st: ScrapeStatus = ts.status;
  if (st.last_success_at == null) {
    return (
      <span className="badge s-stale" title={st.last_error ?? "waiting for the first scrape"}>
        <span className="dot d-stale" />{st.last_error ? `Scrape failing: ${truncate(st.last_error, 40)}` : "Waiting for first sample"}
      </span>
    );
  }
  if (st.stale) {
    return (
      <span className="badge s-stale" title={st.last_error ?? undefined}>
        <span className="dot d-stale" />Stale · last sample {ageLabel(st.last_success_at, now)}
        {st.consecutive_failures > 0 ? ` · ${st.consecutive_failures} failed` : ""}
      </span>
    );
  }
  return <span className="badge s-live"><span className="dot d-live" />Live · {ageLabel(st.last_success_at, now)}</span>;
}

/* --------------------------------------------------------------- RED */

interface TileDef {
  key: SeriesKey;
  label: string;
  fmt: (v: number | null | undefined) => string;
  color: string;
  /** Always shown, even if the server exposes no data for it. */
  always?: boolean;
  yMax?: number;
  tone?: (v: number) => "warn" | "err" | undefined;
  hint?: (l: Latest) => string | null;
}

const BLUE = "#60a5fa";
const RED = "#fb7185";
const AMBER = "#fbbf24";
const GREEN = "#34d399";

const TILES: TileDef[] = [
  { key: "req_rate", label: "Requests", fmt: (v) => formatRate(v), color: BLUE, always: true, hint: (l) => (l.in_flight != null ? `${formatCount(l.in_flight)} in flight` : null) },
  { key: "err_ratio", label: "5xx errors", fmt: formatRatio, color: RED, always: true, yMax: 1, tone: (v) => (v > 0.02 ? "err" : v > 0.005 ? "warn" : undefined), hint: (l) => (l.err_rate != null ? formatRate(l.err_rate) : null) },
  { key: "latency_p95", label: "p95 latency", fmt: formatSeconds, color: AMBER, always: true, tone: (v) => (v > 2 ? "err" : v > 1 ? "warn" : undefined), hint: (l) => (l.latency_p50 != null ? `p50 ${formatSeconds(l.latency_p50)}` : null) },
  { key: "queue_queued", label: "Queue depth", fmt: formatCount, color: BLUE, hint: (l) => [l.queue_failed ? `${formatCount(l.queue_failed)} failed` : null, l.queue_oldest_age != null && l.queue_oldest_age > 0 ? `oldest ${formatSeconds(l.queue_oldest_age)}` : null].filter(Boolean).join(" · ") || null },
  { key: "agent_runs_rate", label: "Agent runs", fmt: (v) => formatRate(v, "/min"), color: GREEN, hint: (l) => (l.tokens_rate != null ? `${formatRate(l.tokens_rate, "tok/min")}` : null) },
  { key: "db_pool_in_use_ratio", label: "DB pool in use", fmt: formatRatio, color: AMBER, yMax: 1, tone: (v) => (v > 0.9 ? "err" : v > 0.75 ? "warn" : undefined) },
];

function RedTiles({ ts }: { ts: Timeseries }) {
  const { latest, series } = ts.fleet;
  const tiles = TILES.filter((t) => t.always || (series[t.key] ?? []).some((v) => v != null));
  return (
    <div className="grid red-grid">
      {tiles.map((t) => {
        const v = latest[t.key];
        const tone = v != null ? t.tone?.(v) : undefined;
        const hint = t.hint?.(latest);
        return (
          <div key={t.key} className={cx("tile", "red", tone)}>
            <div className="label">{t.label}</div>
            <div className="value tabular">{t.fmt(v)}</div>
            <div className="hint">{hint ?? " "}</div>
            <Sparkline start={ts.start} step={ts.step_secs} values={series[t.key] ?? []} color={t.color} yMax={t.yMax} label={`${t.label} over the last ${ts.window_secs / 60} minutes`} />
          </div>
        );
      })}
    </div>
  );
}

function Instances({ ts, grafana, window, now }: { ts: Timeseries; grafana: GrafanaLink | null; window: Window; now: number }) {
  if (ts.instances.length === 0) return null;
  const sorted = [...ts.instances].sort((a, b) => a.instance.localeCompare(b.instance));
  return (
    <div style={{ border: "1px solid var(--border)", borderRadius: 9 }} className="scroll-x">
      <div className="faint" style={{ padding: "8px 11px", fontSize: 12, borderBottom: "1px solid var(--border)" }}>
        {sorted.length} instance{sorted.length === 1 ? "" : "s"} reporting via <code>loco_instance_info</code>
        {" · "}fleet figures sum the ones seen in the last 2 min; queue depth, latency and pool use take the max
      </div>
      <table className="inst-table">
        <thead>
          <tr>
            <th>Instance</th><th>Seen</th><th>Req/s</th><th>5xx</th><th>p95</th><th>In flight</th><th>Tasks</th><th>Trend</th>{grafana ? <th /> : null}
          </tr>
        </thead>
        <tbody>
          {sorted.map((i: InstanceView) => (
            <tr key={i.instance} className={cx(i.stale && "dim")}>
              <td className="mono" title={i.instance}>{truncate(i.instance, 28)}{i.stale ? <span className="pill" style={{ marginLeft: 6 }}>stale</span> : null}</td>
              <td className="faint tabular">{ageLabel(i.last_seen, now)}</td>
              <td className="tabular">{formatRate(i.latest.req_rate, "")}</td>
              <td className="tabular">{formatRatio(i.latest.err_ratio)}</td>
              <td className="tabular">{formatSeconds(i.latest.latency_p95)}</td>
              <td className="tabular">{formatCount(i.latest.in_flight)}</td>
              <td className="tabular">{formatCount(i.latest.alive_tasks)}</td>
              <td className="spark-cell"><Sparkline start={ts.start} step={ts.step_secs} values={i.series?.req_rate ?? []} height={24} label={`${i.instance} request rate`} /></td>
              {grafana ? (
                <td><a className="link" href={grafanaUrl(grafana, window, i.instance)} target="_blank" rel="noopener noreferrer">Grafana</a></td>
              ) : null}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function ServerCard({ m, ts, grafana, window, now }: { m: ServerMetrics; ts: Timeseries | null; grafana: GrafanaLink | null; window: Window; now: number }) {
  const info = m.server_info.info as
    | { name?: string; version?: string; environment?: string; build?: Record<string, string>; routes?: { methods: string[]; uri: string }[] }
    | null;
  return (
    <Card
      title={
        <span className="row">
          {m.server.name}
          <span className={cx("badge", `s-${m.status}`)}><span className={cx("dot", `d-${m.status}`)} />{m.status.charAt(0).toUpperCase() + m.status.slice(1)}</span>
          <span className="pill">{m.server.source}</span>
          {m.server.tags.map((t) => <Tag key={t}>{t}</Tag>)}
        </span>
      }
      subtitle={<span className="mono">{m.server.base_url}</span>}
      actions={
        <span className="row" style={{ gap: 12 }}>
          <Freshness ts={ts} now={now} />
          <span className="faint tabular" style={{ fontSize: 12 }}>
            {m.uptime_seconds != null ? `up ${formatDuration(m.uptime_seconds)} · ` : ""}
            {m.latency_ms != null ? `${m.latency_ms} ms` : ""}
          </span>
          {grafana ? (
            <a className="btn sm" href={grafanaUrl(grafana, window)} target="_blank" rel="noopener noreferrer">Open in Grafana</a>
          ) : null}
        </span>
      }
    >
      <div className="stack" style={{ gap: 14 }}>
        {ts?.sampler_enabled ? <RedTiles ts={ts} /> : null}
        {ts?.sampler_enabled ? <Instances ts={ts} grafana={grafana} window={window} now={now} /> : null}

        <div className="grid" style={{ gridTemplateColumns: "repeat(3, 1fr)" }}>
          {m.probes.map((p) => (
            <div key={p.key} className="between" style={{ border: "1px solid var(--border)", borderRadius: 9, padding: "8px 11px" }}>
              <div>
                <div className="mono" style={{ fontSize: 12 }}>{p.path}</div>
                <div className="faint" style={{ fontSize: 11 }}>{p.error ? p.error : `${p.status ? `HTTP ${p.status}` : "no response"}${p.latency_ms != null ? ` · ${p.latency_ms} ms` : ""}`}</div>
              </div>
              <span style={{ color: p.ok ? "var(--ok)" : "var(--err)", fontSize: 16 }}>{p.ok ? "✓" : "✗"}</span>
            </div>
          ))}
        </div>

        {info ? (
          <div style={{ border: "1px solid var(--border)", borderRadius: 9, padding: "10px 12px" }}>
            <div className="row" style={{ marginBottom: 6 }}>
              <strong>{info.name}</strong>
              <span className="tag">v{info.version}</span>
              <span className="pill">{info.environment}</span>
              {info.build?.loco_version ? <span className="faint" style={{ fontSize: 12 }}>loco {info.build.loco_version}</span> : null}
            </div>
            {info.build ? (
              <div className="faint mono" style={{ fontSize: 11 }}>
                {info.build.rustc_version ? `rustc ${info.build.rustc_version} · ` : ""}
                {info.build.profile ?? ""} {info.build.target ? `· ${info.build.target}` : ""}
              </div>
            ) : null}
            {info.routes?.length ? (
              <div className="faint" style={{ fontSize: 12, marginTop: 6 }}>{formatNumber(info.routes.length)} routes registered</div>
            ) : null}
          </div>
        ) : m.server_info.not_found ? (
          <div className="faint" style={{ fontSize: 12 }}>No <code>/_server</code> endpoint (server predates the fork).</div>
        ) : null}

        {m.metrics.ok ? (
          <MetricsPanel families={m.metrics.families} sampleCount={m.metrics.sample_count} path={m.metrics.path} />
        ) : m.metrics.not_found ? (
          <div className="faint" style={{ fontSize: 12 }}>No metrics endpoint (<code>{m.metrics.path}</code>).</div>
        ) : (
          <Alert tone="warn" title="Could not scrape metrics">
            {m.metrics.path}{m.metrics.error ? ` — ${m.metrics.error}` : ""}
            {m.metrics.error === "HTTP 401" ? (m.server.has_token ? " (the configured token was rejected)" : " (set token_env for this server or LOCO_SERVERS_TOKEN)") : ""}
          </Alert>
        )}
      </div>
    </Card>
  );
}

function MetricsPanel({ families, sampleCount, path }: { families: PromFamily[]; sampleCount: number; path: string }) {
  const [filter, setFilter] = useState("");
  const [open, setOpen] = useState(false);
  const q = filter.trim().toLowerCase();
  const shown = q ? families.filter((f) => f.name.toLowerCase().includes(q)) : families;
  if (!open) {
    return (
      <div className="between" style={{ border: "1px solid var(--border)", borderRadius: 9, padding: "8px 11px" }}>
        <span className="faint" style={{ fontSize: 12 }}>{formatNumber(families.length)} families · {formatNumber(sampleCount)} samples · <code>{path}</code></span>
        <button type="button" className="btn sm" onClick={() => setOpen(true)}>Browse raw metrics</button>
      </div>
    );
  }
  return (
    <div style={{ border: "1px solid var(--border)", borderRadius: 9 }}>
      <div className="between" style={{ padding: "8px 11px", borderBottom: "1px solid var(--border)" }}>
        <span className="faint" style={{ fontSize: 12 }}>{formatNumber(families.length)} families · {formatNumber(sampleCount)} samples · <code>{path}</code></span>
        <input type="search" placeholder="filter metrics…" value={filter} onChange={(e) => setFilter(e.target.value)} style={{ width: 170, padding: "4px 8px", fontSize: 12 }} />
      </div>
      <div style={{ maxHeight: 340, overflow: "auto" }}>
        {shown.length === 0 ? (
          <div className="faint" style={{ padding: 12, fontSize: 12 }}>No families match “{filter}”.</div>
        ) : shown.map((f) => (
          <div key={f.name} style={{ padding: "8px 11px", borderBottom: "1px solid var(--border)" }}>
            <div className="row"><span className="mono" style={{ fontWeight: 600, fontSize: 12 }}>{f.name}</span>{f.type ? <span className="faint" style={{ fontSize: 10, textTransform: "uppercase" }}>{f.type}</span> : null}{f.truncated ? <span className="faint" style={{ fontSize: 10 }}>showing {formatNumber(f.samples.length)} of {formatNumber(f.sample_total)}</span> : null}</div>
            {f.help ? <div className="faint" style={{ fontSize: 11, marginTop: 2 }}>{f.help}</div> : null}
            <div style={{ marginTop: 3 }}>
              {f.samples.map((s, i) => (
                <div key={i} className="between mono" style={{ fontSize: 11 }}>
                  <span className="faint">{seriesLabel(f.name + (s.suffix ? `_${s.suffix}` : ""), s.labels)}</span>
                  <span className="tabular">{formatMetricValue(s.value)}</span>
                </div>
              ))}
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

function seriesLabel(name: string, labels: Record<string, string>): string {
  const keys = Object.keys(labels);
  if (!keys.length) return name;
  return `${name}{${keys.map((k) => `${k}="${labels[k]}"`).join(", ")}}`;
}
