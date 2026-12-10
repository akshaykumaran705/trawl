#!/usr/bin/env bash
# End-to-end smoke test: a small synthetic web, one crawl node, ground-truth checks.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=target/release
$BIN/websim --port 8811 --hosts 200 > /tmp/smoke-websim.log 2>&1 &
SIM=$!
trap 'kill $SIM 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do curl -sf http://127.0.0.1:8811/__seeds?n=1 >/dev/null && break; sleep 0.2; done
$BIN/trawl-node --listen 127.0.0.1:9311 --sim-ip 127.0.0.1 --seeds-from-sim http://127.0.0.1:8811 \
  --seed-count 20 --duration-s 15 --out-dir /tmp/smoke-data --report /tmp/smoke-report.json > /dev/null
curl -s http://127.0.0.1:8811/__truth > /tmp/smoke-truth.json
python3 - <<'PY'
import json
t = json.load(open("/tmp/smoke-truth.json"))
r = json.load(open("/tmp/smoke-report.json"))
pol = t["politeness"]
print("fetched", r["metrics"]["page_fetches"], "stored", r["metrics"]["stored"],
      "coverage", round(t["coverage"]["quality_weighted_coverage_pct"], 1), "politeness", pol)
assert r["metrics"]["stored"] > 500, "crawler stored too few pages"
assert pol["concurrent_requests_same_host"] == 0, "two requests in flight to one host"
assert pol["robots_disallowed_fetches"] == 0, "fetched a robots.txt-disallowed URL"
print("smoke test passed")
PY
