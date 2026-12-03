#!/usr/bin/env bash
# End-to-end check of the metrics pipeline: boot loco-admin against a running
# Loco app, generate traffic on that app, and assert that loco-admin's sampler
# reports a request rate above zero for it.
#
#   TARGET_URL=http://127.0.0.1:5160 \
#   TARGET_TOKEN=dev-token \                       # optional: the app's MONITORING_TOKEN
#   DATABASE_URL=postgres://user:pass@localhost/loco_admin_development \
#   scripts/e2e-observability.sh
#
# Requirements: a built binary (cargo build), frontend/dist (npm run build),
# the users table migrated in DATABASE_URL, curl and python3.
# loco-admin listens on :5150 (server.port in config/development.yaml).
set -euo pipefail

: "${TARGET_URL:?set TARGET_URL to the Loco app to monitor, e.g. http://127.0.0.1:5160}"
: "${DATABASE_URL:?set DATABASE_URL (loco-admin needs a migrated users table)}"
BIN="${BIN:-target/debug/loco_admin-cli}"
ADMIN="http://127.0.0.1:5150"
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

"$BIN" start >"$LOG" 2>&1 &
PID=$!
for _ in $(seq 1 60); do curl -fsS "$ADMIN/_ping" >/dev/null 2>&1 && break; sleep 1; done
curl -fsS "$ADMIN/_ping" >/dev/null || { echo "loco-admin did not start"; tail -20 "$LOG"; exit 1; }

EMAIL="e2e-$(date +%s)@example.com"
curl -fsS -X POST "$ADMIN/api/auth/register" -H 'content-type: application/json' \
  -d "{\"name\":\"e2e\",\"email\":\"$EMAIL\",\"password\":\"e2e-password\"}" >/dev/null
TOKEN=$(curl -fsS -X POST "$ADMIN/api/auth/login" -H 'content-type: application/json' \
  -d "{\"email\":\"$EMAIL\",\"password\":\"e2e-password\"}" |
  python3 -c 'import sys,json; print(json.load(sys.stdin)["token"])')

# Unauthenticated access must be refused.
code=$(curl -s -o /dev/null -w '%{http_code}' "$ADMIN/api/metrics/overview")
[[ "$code" == 401 ]] || { echo "expected 401 without token, got $code"; exit 1; }

echo "sending $REQUESTS requests to $TARGET_URL"
for _ in $(seq 1 "$REQUESTS"); do curl -s -o /dev/null "$TARGET_URL/_ping" || true; done

deadline=$((SECONDS + TIMEOUT_SECS))
while ((SECONDS < deadline)); do
  rate=$(curl -fsS "$ADMIN/api/metrics/overview" -H "authorization: Bearer $TOKEN" |
    python3 -c 'import sys,json; v=json.load(sys.stdin)["servers"][0]["latest"].get("req_rate"); print(v if v is not None else "")')
  if [[ -n "$rate" ]] && python3 -c "import sys; sys.exit(0 if float('$rate') > 0 else 1)"; then
    echo "OK: loco-admin reports req_rate=$rate for target"
    exit 0
  fi
  # Keep a trickle of traffic so there is a delta between two samples.
  curl -s -o /dev/null "$TARGET_URL/_ping" || true
  sleep 3
done
echo "FAIL: no request rate above zero within ${TIMEOUT_SECS}s"
tail -20 "$LOG"
exit 1
