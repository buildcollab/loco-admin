#!/usr/bin/env bash
# End-to-end check of the metrics pipeline: boot loco-admin, point its sampler
# at a Loco app, generate traffic on that app, and assert that the sampler
# reports non-null request-rate, latency and DB-pool series for it.
#
# Two modes:
#
#   # self-scrape (default): loco-admin monitors ITSELF through its own
#   # token-protected /_metrics. Nothing else has to be running.
#   DATABASE_URL=postgres://user:pass@localhost/loco_admin_development \
#   scripts/e2e-observability.sh
#
#   # external target: monitor another Loco app (e.g. portal)
#   TARGET_URL=http://127.0.0.1:5160 \
#   TARGET_TOKEN=dev-token \                       # optional: the app's MONITORING_TOKEN
#   DATABASE_URL=... scripts/e2e-observability.sh
#
# Requirements: a built binary (cargo build), frontend/dist (npm run build),
# curl and python3. The users table is migrated by the script (loco-admin's
# own table only). loco-admin listens on :5150 (config/development.yaml).
set -euo pipefail

: "${DATABASE_URL:?set DATABASE_URL (loco-admin needs a migrated users table)}"
ADMIN_URL="http://127.0.0.1:5150"
if [[ -z "${TARGET_URL:-}" ]]; then
  # Self-scrape: the target is loco-admin, protected with a throwaway token.
  SELF=1
  TARGET_URL="$ADMIN_URL"
  TARGET_TOKEN="e2e-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')"
  export MONITORING_TOKEN="$TARGET_TOKEN"
else
  SELF=0
fi
BIN="${BIN:-target/debug/loco_admin-cli}"
REQUESTS="${REQUESTS:-20}"
TIMEOUT_SECS="${TIMEOUT_SECS:-90}"
LOG="$(mktemp)"

cleanup() { [[ -n "${PID:-}" ]] && kill "$PID" 2>/dev/null || true; rm -f "$LOG"; }
trap cleanup EXIT

export LOCO_ENV=development
export METRICS_SAMPLE_INTERVAL_SECS=5
export METRICS_SAMPLER_ENABLE=true
export LOCO_SERVERS="[{\"name\":\"target\",\"base_url\":\"${TARGET_URL}\"${TARGET_TOKEN:+,\"token_env\":\"E2E_TARGET_TOKEN\"}}]"
export E2E_TARGET_TOKEN="${TARGET_TOKEN:-}"

"$BIN" db migrate >/dev/null
"$BIN" start >"$LOG" 2>&1 &
PID=$!
for _ in $(seq 1 60); do curl -fsS "$ADMIN_URL/_ping" >/dev/null 2>&1 && break; sleep 1; done
curl -fsS "$ADMIN_URL/_ping" >/dev/null || { echo "loco-admin did not start"; tail -20 "$LOG"; exit 1; }

EMAIL="e2e-$(date +%s)@example.com"
# Registration is disabled by default; create a verified operator like a real one.
"$BIN" task user:create "email:$EMAIL" name:e2e password:e2e-password >/dev/null
TOKEN=$(curl -fsS -X POST "$ADMIN_URL/api/auth/login" -H 'content-type: application/json' \
  -d "{\"email\":\"$EMAIL\",\"password\":\"e2e-password\"}" |
  python3 -c 'import sys,json; print(json.load(sys.stdin)["token"])')

# Unauthenticated access must be refused.
code=$(curl -s -o /dev/null -w '%{http_code}' "$ADMIN_URL/api/metrics/overview")
[[ "$code" == 401 ]] || { echo "expected 401 without token, got $code"; exit 1; }

# An unauthenticated scrape of the target must be refused when it has a token.
if [[ -n "${TARGET_TOKEN:-}" ]]; then
  code=$(curl -s -o /dev/null -w '%{http_code}' "$TARGET_URL/_metrics")
  [[ "$code" == 401 ]] || { echo "expected 401 on /_metrics without token, got $code"; exit 1; }
fi

echo "sending $REQUESTS requests to $TARGET_URL"
traffic() {
  for _ in $(seq 1 "$1"); do
    curl -s -o /dev/null "$TARGET_URL/_ping" || true
    curl -s -o /dev/null "$TARGET_URL/api/auth/current" || true # 401, still counted
    curl -s -o /dev/null "$TARGET_URL/no/such/route/$RANDOM" || true # one `unmatched` series
  done
}
traffic "$REQUESTS"

overview() {
  curl -fsS "$ADMIN_URL/api/metrics/overview" -H "authorization: Bearer $TOKEN"
}
# Series that must be non-null for a Loco app that serves HTTP and has a DB pool.
REQUIRED='req_rate latency_p50 latency_p95 db_pool_in_use_ratio in_flight alive_tasks'

deadline=$((SECONDS + TIMEOUT_SECS))
while ((SECONDS < deadline)); do
  if latest=$(overview | python3 -c '
import sys, json
want = sys.argv[1].split()
latest = json.load(sys.stdin)["servers"][0]["latest"]
missing = [k for k in want if latest.get(k) is None]
if missing:
    print("missing: " + ",".join(missing)); sys.exit(1)
if not latest["req_rate"] > 0:
    print("req_rate is 0"); sys.exit(1)
print(json.dumps({k: latest[k] for k in want}))
' "$REQUIRED"); then
    echo "OK: loco-admin reports non-null series for the target: $latest"
    # The time series carry points too, not just the latest value. The newest
    # point can sit past the last grid slot for a moment, so give it a few
    # more samples.
    SERVER_ID=$(overview | python3 -c 'import sys,json; print(json.load(sys.stdin)["servers"][0]["id"])')
    for _ in $(seq 1 12); do
      if curl -fsS "$ADMIN_URL/api/servers/$SERVER_ID/timeseries?window=600" \
        -H "authorization: Bearer $TOKEN" | python3 -c '
import sys, json
ts = json.load(sys.stdin)
for key in ("req_rate", "latency_p95", "db_pool_in_use_ratio"):
    pts = [v for v in ts["fleet"]["series"][key] if v is not None]
    if not pts:
        sys.exit(1)
    print(f"series {key}: {len(pts)} non-null point(s), last={pts[-1]}")
'; then exit 0; fi
      traffic 2
      sleep 3
    done
    echo "FAIL: /timeseries has no non-null points"
    exit 1
  fi
  # Keep a trickle of traffic so there is a delta between two samples.
  traffic 2
  sleep 3
done
echo "FAIL: series not populated within ${TIMEOUT_SECS}s (${latest:-no response})"
tail -20 "$LOG"
exit 1
