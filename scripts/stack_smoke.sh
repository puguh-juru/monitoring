#!/usr/bin/env bash
# Smoke-test a running deploy/compose.test.yaml stack.
# Requires: curl, python3, docker compose. Uses DEV-ONLY credentials from compose.test.yaml.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
COMPOSE=(docker compose -f "$ROOT/deploy/compose.test.yaml")
BASE="http://127.0.0.1:8080"
JAR="$(mktemp)"; trap 'rm -f "$JAR"' EXIT

echo "[1/6] health/readiness"
curl -fsS "$BASE/healthz" | grep -q '"status":"ok"'
curl -fsS "$BASE/readyz" | grep -q '"database":true'

echo "[2/6] login + authenticated pages"
python3 - "$JAR" <<'PY'
import http.cookiejar, re, sys, urllib.parse, urllib.request
jar = http.cookiejar.MozillaCookieJar(sys.argv[1]); op = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))
base = "http://127.0.0.1:8080"
html = op.open(base + "/login").read().decode()
csrf = re.search(r'name="_csrf" value="([^"]+)"', html).group(1)
req = urllib.request.Request(base + "/login", data=urllib.parse.urlencode({"_csrf": csrf, "email": "admin@juru.local", "password": "admin12345"}).encode(), method="POST")
op.open(req)
for path in ["/", "/monitoring", "/gateways", "/nodes", "/settings/mqtt", "/settings/influx", "/settings/telegram", "/firmware", "/ota", "/reports", "/audit", "/users"]:
    r = op.open(base + path)
    assert r.status == 200, (path, r.status)
    assert b"Power Monitoring" in r.read(), path
r = op.open(base + "/api/v1/me"); assert b'"role":"admin"' in r.read()
jar.save(ignore_discard=True, ignore_expires=True)
print("  login, 12 pages, /api/v1/me OK")
PY

echo "[3/6] legacy MQTT payload -> outbox -> InfluxDB fields"
"${COMPOSE[@]}" exec -T mosquitto mosquitto_pub -u sim-gateway -P gateway-pass-dev -q 1 \
  -t "power meter/data" -m '{"device":"DIRIS_SMOKE","panel_id":1,"message_id":999999,"timestamp":385000,"voltage":{"v12":777.77,"v1":231.49},"frequency":50.05,"current":{"i1":16.965,"in":7.065},"power":{"total":84.9},"pf":0.991,"thd_voltage":{"v1":3.8},"thd_current":{"i1":23.0},"energy":6173491.9}'
"${COMPOSE[@]}" exec -T mosquitto mosquitto_pub -u sim-gateway -P gateway-pass-dev -q 1 \
  -t "alert pemadaman/gedung" -m '{"device":"POWER_ALERT","node":"SMOKE_GEDUNG","status":"OFF","power_status":0,"battery_percent":24.1,"timestamp":547941}'
sleep 3
"${COMPOSE[@]}" exec -T postgres psql -U powerd -d powerd -tAc "select count(*) from dead_letters where created_at > now() - interval '1 minute'" | grep -qx 0
python3 - <<'PY'
import json, urllib.request
req = urllib.request.Request("http://127.0.0.1:8086/api/v2/query?org=powermeter-org",
    data=json.dumps({"query": 'from(bucket: "powermeter-bucket") |> range(start: -15m) |> filter(fn: (r) => r._measurement == "panel_data" and r._field == "voltage_l12_v")', "type": "flux"}).encode(),
    headers={"Authorization": "Token powerd-dev-token-super-secret", "Content-Type": "application/json"}, method="POST")
out = urllib.request.urlopen(req).read().decode()
assert "777.77" in out, out[:400]
req = urllib.request.Request("http://127.0.0.1:8086/api/v2/query?org=powermeter-org",
    data=json.dumps({"query": 'from(bucket: "powermeter-bucket") |> range(start: -15m) |> filter(fn: (r) => r._measurement == "alert_data" and r._field == "power_status") |> last()', "type": "flux"}).encode(),
    headers={"Authorization": "Token powerd-dev-token-super-secret", "Content-Type": "application/json"}, method="POST")
out = urllib.request.urlopen(req).read().decode()
assert ",0" in out or "0\n" in out or "0\r\n" in out, out[:400]
print("  legacy panel + alert stored with expected Influx fields")
PY

echo "[4/6] simulator status/OTA readiness in DB + 11-panel tagged series"
gateways_online=0
panels_online=0
tagged_panels=0
for _ in $(seq 1 30); do
  gateways_online="$("${COMPOSE[@]}" exec -T postgres psql -U powerd -d powerd -tAc "select count(*) from gateways where online" | tr -d '[:space:]')"
  panels_online="$("${COMPOSE[@]}" exec -T postgres psql -U powerd -d powerd -tAc "select count(*) from nodes where online and kind='node-panel'" | tr -d '[:space:]')"
  tagged_panels="$(python3 - <<'PY'
import json, urllib.error, urllib.request
q = 'from(bucket: "powermeter-bucket") |> range(start: -5m) |> filter(fn: (r) => r._measurement == "panel_data_v2" and r._field == "voltage_l1_v") |> group(columns: ["panel"]) |> last() |> group() |> count() |> keep(columns: ["_value"])'
try:
    req = urllib.request.Request("http://127.0.0.1:8086/api/v2/query?org=powermeter-org",
        data=json.dumps({"query": q, "type": "flux"}).encode(),
        headers={"Authorization": "Token powerd-dev-token-super-secret", "Content-Type": "application/json"}, method="POST")
    out = urllib.request.urlopen(req, timeout=5).read().decode()
    print(out.strip().split(",")[-1] if out.strip() else "0")
except Exception:
    print("0")
PY
)"
  [ "${gateways_online:-0}" -ge 1 ] 2>/dev/null && [ "${panels_online:-0}" -ge 11 ] 2>/dev/null && [ "${tagged_panels:-0}" = "11" ] && break
  sleep 2
done
[ "${gateways_online:-0}" -ge 1 ] 2>/dev/null || { echo "no online gateway reported" >&2; exit 1; }
[ "${panels_online:-0}" -ge 11 ] 2>/dev/null || { echo "expected 11 online panel nodes, got ${panels_online:-0}" >&2; exit 1; }
[ "${tagged_panels:-0}" = "11" ] || { echo "expected 11 tagged panels in panel_data_v2, got ${tagged_panels:-0}" >&2; exit 1; }
echo "  ${panels_online} panel nodes online; panel_data_v2 has ${tagged_panels} distinct tagged panels"

echo "[5/6] Grafana datasource + provisioned dashboard query"
curl -fsS -u admin:admin-dev-password "http://127.0.0.1:3000/api/search?type=dash-db" | grep -q "power-monitoring-panel-3phase"
curl -fsS -u admin:admin-dev-password -H 'Content-Type: application/json' -X POST "http://127.0.0.1:3000/api/ds/query" \
  -d '{"from":"now-6h","to":"now","queries":[{"refId":"A","datasource":{"type":"influxdb","uid":"afyl7prff3mkgb"},"query":"from(bucket: \"powermeter-bucket\") |> range(start: -6h) |> filter(fn: (r) => r._measurement == \"panel_data\") |> last()","intervalMs":60000,"maxDataPoints":100}]}' \
  | grep -q '"status":200'

echo "[6/6] outbox drains"
for _ in $(seq 1 15); do
  n="$("${COMPOSE[@]}" exec -T postgres psql -U powerd -d powerd -tAc 'select count(*) from telemetry_outbox' | tr -d '[:space:]')"
  [ "$n" = "0" ] && break
  sleep 1
done
[ "$n" = "0" ] || { echo "outbox still has $n rows" >&2; exit 1; }
echo "stack smoke test passed"
