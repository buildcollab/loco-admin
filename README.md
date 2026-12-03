# loco-admin

An admin console for [Loco](https://loco.rs) (`loco-rs`) applications, built **as
a Loco app itself** on the [buildcollab/loco](https://github.com/buildcollab/loco)
fork. It connects to the **same Postgres database** a managed Loco app uses and
talks to other Loco servers over HTTP to give operators three consoles:

- **Background Jobs** — browse, filter and manage the `pg_loco_queue` table
  (requeue, run-now, cancel, delete, and bulk maintenance).
- **Scheduler** — visualise the cron jobs in a Loco `scheduler.yaml`, with the
  next projected run times and correlation to recent queue activity.
- **Servers** — fetch health and metrics from a fleet of Loco servers, using the
  fork's `/_server` (JSON manifest) and `/_metrics` (Prometheus) endpoints.

## Stack

- **Backend:** Rust + Loco (the `buildcollab/loco` fork), `sea-orm` for DB access,
  `reqwest` for server probes. JSON APIs under `/api/*`.
- **Frontend:** React 19 + React Router (SPA), built with rsbuild and served by
  Loco as static assets.

The backend is pinned to Rust 1.98 (`rust-toolchain.toml`, CI) to match the
fork, and depends on the fork (loco 1.4.0 based) by git rev in `Cargo.toml`.
Existing databases created under the older fork have `users.id` as `INT4`;
run `loco_admin-cli db migrate` once (it widens the column to `BIGINT`).

## Running

```sh
# 1. Build the frontend (Loco serves frontend/dist)
cd frontend && npm install && npm run build && cd ..

# 2. Point at the target app's database and start
DATABASE_URL=postgres://user:pass@host:5432/target_db \
  cargo loco start
```

Open http://localhost:5150.

### Configuration (env)

| Variable                | Purpose                                                        |
| ----------------------- | ------------------------------------------------------------- |
| `DATABASE_URL`          | Postgres of the managed Loco app (its `pg_loco_queue` table)  |
| `QUEUE_TABLE`           | Queue table name (default `pg_loco_queue`)                    |
| `SCHEDULER_CONFIG_PATH` | Path to the Loco `scheduler.yaml` (default `scheduler.yaml`)  |
| `LOCO_SERVERS`          | Servers console: inline JSON list (see below)                 |
| `LOCO_SERVERS_FILE`     | Servers console: path to a JSON/YAML list                     |
| `METRICS_TIMEOUT_MS`    | Per-request timeout when probing servers (default 4000)       |
| `LOCO_SERVERS_TOKEN`    | Bearer token sent to servers that have no `token_env` (below) |
| `METRICS_SAMPLER_ENABLE`| `true`/`false`: background sampler (default `true`)           |
| `METRICS_SAMPLE_INTERVAL_SECS` | Sampler interval (default 15, minimum 5)               |
| `METRICS_RETENTION_SECS`| Ring-buffer length (default 7200 = 2 h)                       |
| `GRAFANA_URL`           | Base URL of Grafana; unset hides "Open in Grafana" links      |
| `GRAFANA_DASHBOARD_UID` | Dashboard uid for the links (default `portal-overview`)       |

`LOCO_SERVERS` example:

```json
[
  { "name": "web-1", "base_url": "http://10.0.0.4:5150", "tags": ["prod"] },
  { "name": "worker-1", "url": "http://10.0.0.5:5150", "metrics_path": "/_metrics",
    "token_env": "WORKER1_MONITORING_TOKEN" }
]
```

`token_env` names the environment variable that holds the server's monitoring
token (the bearer token its `/_metrics` and `/_server` require). The token is
read from the environment on every request, sent as `Authorization: Bearer ...`
to `/_metrics` and `/_server` only (never to `/_ping`, `/_health`,
`/_readiness`), and never returned by the API. If `token_env` is set but the
variable is empty, the server shows an error instead of being scraped without
credentials. Servers without `token_env` use `LOCO_SERVERS_TOKEN` if set.

## Authentication

Every `/api/*` route except the auth flow (`/api/auth/register`, `/verify`,
`/login`, `/forgot`, `/reset`, `/magic-link*`, `/resend-verification-mail`)
requires a JWT in `Authorization: Bearer <token>`; without one the API answers
`401`. The SPA has a login page (`/login`), keeps the token in `localStorage`,
sends it on every request and returns to the login page on any `401`.
Operators are created with the CLI, which marks them verified:

```sh
cargo loco task user:create email:ops@example.com name:"Ops" password:"a-long-password"
# or, from a built binary: loco_admin-cli task user:create email:... name:... password:...
```

Self-service sign-up is **off by default**: `POST /api/auth/register` answers
`404` unless `settings.auth.allow_registration` is `true` (development config:
env `ALLOW_REGISTRATION=true`). Login, and magic-link requests/sign-in, require
a verified email and answer exactly like a wrong password otherwise. Accounts
created earlier through the old open registration and never verified can no
longer sign in; recreate them with the task or set `email_verified_at` in the
database. The `/api/auth/verify/{token}` and `/resend-verification-mail`
endpoints still exist for accounts created while registration was enabled.
Magic links go only to existing, verified accounts (and, as before, only for
the hard-coded `@example.com` / `@gmail.com` domains in `controllers/auth.rs`).

## API

The React frontend is a thin client over these JSON endpoints:

- `GET /api/jobs?status=&name=&tag=&q=&page=&page_size=&sort=&dir=` — job page
- `GET /api/jobs/stats` · `GET /api/jobs/facets` · `GET /api/jobs/{id}`
- `POST /api/jobs/actions` — `{ intent, ids?, status? }` (requeue / cancel /
  run-now / delete / requeue-all-failed / purge-status)
- `GET /api/scheduler` — parsed schedule + projected runs + recent activity
- `GET /api/servers` — resolved servers with health, `/_server` and `/_metrics`
- `GET /api/servers/{id}/timeseries?window=1h&series=&per_instance=1&instance_series=&max_points=240`
  — sampled series for one server (see below)
- `GET /api/metrics/overview` — latest fleet figures per server and in total,
  scrape status, and the Grafana link config

All of the above require a JWT.

## Servers console & the fork

For each configured server the collector probes the built-in `/_ping`,
`/_health` and `/_readiness` endpoints (status + latency → up / degraded / down),
then fetches the fork's `/_server` manifest (name, version, environment, build
info, route count) and scrapes `/_metrics` (parsed from the Prometheus text
format, including the fork's `loco_build_info`, `loco_routes_total` and
`loco_uptime_seconds`). Because loco-admin is itself built on the fork, it also
exposes `/_server` and `/_metrics` and can monitor itself.

## Metrics and the sampler

A background sampler (`src/initializers/sampler.rs`) scrapes every configured
server's `/_metrics` each `interval_secs` and keeps an in-memory ring buffer
(`retention_secs`, 2 h by default; lost on restart) of *derived* series per
`(server, instance)`. The Servers page draws them as sparklines (uPlot) next to
the RED numbers; the Overview page shows fleet totals.

```yaml
# config/<env>.yaml (rendered with tera, so env vars work)
settings:
  metrics:
    sampler:
      enable: true         # false: no background scraping, charts show "Sampler off"
      interval_secs: 15    # minimum 5
      retention_secs: 7200
    grafana:
      url: ""              # empty: no "Open in Grafana" links
      dashboard_uid: portal-overview
```

`config/test.yaml` sets `sampler.enable: false`, so tests never start the
sampler. If `settings.metrics` is missing from an environment's config the
defaults apply (sampler on, no Grafana).

Series (all per instance and for the fleet): `req_rate` and `err_rate` (req/s),
`err_ratio` (5xx / all), `latency_p50`, `latency_p95` (seconds, from the
`loco_http_request_duration_seconds` bucket deltas, Prometheus interpolation),
`in_flight`, `alive_tasks`, `queue_queued`, `queue_processing`, `queue_failed`,
`queue_oldest_age`, `job_fail_rate` (/min), `agent_runs_rate` (/min),
`tokens_rate` (/min), `llm_p95`, `db_pool_in_use_ratio` and
`cable_connections`. A series is `null` where the server does not export the
underlying family (for example the queue and agent families only exist on
servers that run the fork's Phase A instrumentation).

How the numbers are derived:

- Rates are counter deltas between two scrapes of the same instance divided by
  the elapsed time. A counter that went down, a changed `loco_start_time_seconds`
  or a shrinking `loco_uptime_seconds` restarts the delta: that interval has no
  point and the new value is the baseline. A label set that first appears (the
  first 5xx, say) counts from zero.
- Instances are told apart by `loco_instance_info{instance=...}`, so several
  tasks behind one load-balanced URL are tracked separately (a scrape through
  the balancer reaches one random task, so each task is sampled less often; use
  one entry per task when you can reach them directly). Instances not seen for
  2 minutes drop out of fleet figures and are shown as stale.
- Fleet figures sum rates and counts across instances, and take the **max** of
  queue depth, oldest-queued age, latency quantiles and pool ratio (queue depth
  is shared database state and quantiles do not add). `err_ratio` is recomputed
  from the summed rates.
- `stale` in the scrape status means no successful scrape within three
  intervals; the UI shows how long ago the last one was and the last error.

`GET /api/servers/{id}/timeseries` returns

```json
{
  "server_id": "web-1", "sampler_enabled": true,
  "interval_secs": 15, "retention_secs": 7200,
  "window_secs": 3600, "step_secs": 15, "start": 1764720000, "now": 1764723600,
  "status": { "last_attempt_at": 1764723598, "last_success_at": 1764723598,
              "consecutive_failures": 0, "last_error": null, "stale": false },
  "series_meta": [ { "key": "req_rate", "unit": "req/s", "agg": "sum" } ],
  "fleet": { "live_instances": 2, "latest": { "req_rate": 13.0 },
             "series": { "req_rate": [ 12.1, null, 13.0 ] } },
  "instances": [ { "instance": "task-a", "last_seen": 1764723598, "stale": false,
                   "latest": { "req_rate": 10.0 },
                   "series": { "req_rate": [ 9.8, null, 10.0 ] } } ]
}
```

Series arrays are aligned: entry `i` is at `start + i * step_secs`; `null` is a
gap. `window` accepts `90`, `90s`, `15m`, `2h`, `1d` (capped at the retention),
`series` / `instance_series` are comma-separated keys, and `per_instance=1`
includes each instance's own series. `404` for an unknown server id, `400` for
an unparsable window.

`GET /api/metrics/overview` returns `{ sampler_enabled, interval_secs,
retention_secs, now, totals: { req_rate, err_rate, err_ratio, latency_p95, ... },
servers: [ { id, status, live_instances, latest } ], grafana: { base_url,
dashboard_uid } | null }`. `totals` only covers servers with a fresh scrape.

### Open in Grafana

When `GRAFANA_URL` is set, every server card gets an "Open in Grafana" button
and each instance row a "Grafana" link to
`{GRAFANA_URL}/d/{dashboard_uid}?from=now-1h&to=now[&var-instance=<instance>]`.
Grafana is linked, not embedded: no second login, no iframe headers. The
instance value is the `loco_instance_info` id, which matches the Prometheus
`instance` label when the scraper sets it to the task id.

### loco-admin's own `/_metrics` and traces

`server.monitoring` is configured in every environment: `/_metrics` and
`/_server` are served with the loco families. In production
(`config/production.yaml`) `MONITORING_TOKEN` is required and has no default;
in development it is empty (open) unless set. Traces are exported over OTLP
when built with `--features otel` and `OTEL_TRACES_ENABLE=true`. The local
Prometheus, Tempo, Collector and Grafana stack, with the dashboard and alert
rules, is in [`observability/`](observability/README.md).

### Jobs console and the SQL queue

loco-admin reads and writes `pg_loco_queue` of the managed app and expects the
loco 1.3+ schema (`attempts`, `unique_key`, `priority`). Requeue, run now and
retry-all-failed behave like the queue itself: jobs with a unique key move to
`queued` one at a time and only when no twin is queued (otherwise they are
reported as skipped); a `processing` job whose heartbeat (`updated_at`) is
newer than `QUEUE_STALE_AFTER_SECS` (default 600, mirror the app's reaper age)
is never requeued; only `queued` jobs can be cancelled. Attempts are left
alone.

### End-to-end check

`scripts/e2e-observability.sh` boots loco-admin and, by default, points its own
sampler at itself through a throwaway `MONITORING_TOKEN`; it asserts `401`
without the token and that request-rate, latency, DB-pool, in-flight and
alive-task series are non-null. Set `TARGET_URL` (and `TARGET_TOKEN`) to
monitor another Loco app instead. See the header of the script.

## Development notes

- Backend CI: `cargo fmt --all -- --check`,
  `cargo clippy --all-features -- -D warnings -W clippy::pedantic -W clippy::nursery -W rust-2018-idioms`,
  `cargo test --all-features --all` (needs Postgres at `DATABASE_URL`, e.g.
  `postgres://postgres:postgres@localhost:5432/postgres_test`, and
  `frontend/dist` to exist).
- Frontend: `cd frontend && npm ci && npx tsc --noEmit && npm run build`.
