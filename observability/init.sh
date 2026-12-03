#!/usr/bin/env bash
# One-time local setup: .env with generated secrets, and the token file
# Prometheus reads. Safe to re-run; existing values are kept.
set -euo pipefail
cd "$(dirname "$0")"
rand() { head -c 18 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
if [[ ! -f .env ]]; then
  sed -e "s/^GRAFANA_ADMIN_PASSWORD=.*/GRAFANA_ADMIN_PASSWORD=$(rand)/" \
      -e "s/^MONITORING_TOKEN=.*/MONITORING_TOKEN=$(rand)/" .env.example >.env
  echo "created .env"
fi
umask 077
set -a; . ./.env; set +a
printf '%s' "$MONITORING_TOKEN" >secrets/monitoring_token
chmod 644 secrets/monitoring_token # the Prometheus container reads it as another uid
echo "wrote secrets/monitoring_token"
echo "Grafana: http://localhost:3001  (admin / see GRAFANA_ADMIN_PASSWORD in .env)"
echo "Run the app with MONITORING_TOKEN=\$(grep ^MONITORING_TOKEN .env | cut -d= -f2)"
