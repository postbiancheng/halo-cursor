#!/usr/bin/env bash
# Network baseline after the egress fix (2026-12-07).
# Same probes and targets as the Surge matrix, so the pre/post comparison is
# apples to apples: only the network is supposed to have changed.
# Each group runs 3 times with a 300 s budget.
set -u
cd "$(dirname "$0")"
OUT="${1:-results/network-baseline-$(date +%Y%m%d-%H%M%S).log}"
: > "$OUT"
say() { echo "$@" | tee -a "$OUT"; }

say "== network baseline (post egress fix) =="
say "started $(date '+%F %T %Z')"
say "default route iface: $(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
say "exit egress: $(curl -s -m 12 https://ipinfo.io/json | python3 -c 'import json,sys;d=json.load(sys.stdin);print(d.get("country","?"),d.get("region","?"),d.get("org","?"))' 2>/dev/null || echo unknown)"
say ""

say "-- A. HTTP/1.1 SSE, no upstream bytes, 300 s --"
for i in 1 2 3; do
  python3 probes/probe_h1_silent.py "https://stream.wikimedia.org/v2/stream/recentchange" --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "-- B. HTTP/2 long connection, api2.cursor.sh, no PING, 300 s --"
for i in 1 2 3; do
  python3 probes/probe_h2_silent.py --host api2.cursor.sh --method HEAD --path / --budget 300 --acks-only 2>&1 | tee -a "$OUT"
done

say ""
say "-- C. WebSocket, client sends nothing (WS_NO_PONG=1), 300 s --"
for i in 1 2 3; do
  WS_NO_PONG=1 python3 probes/probe_ws_silent.py --url wss://ws.postman-echo.com/raw --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "-- D. large file download integrity --"
for i in 1 2 3; do
  python3 probes/probe_download.py 2>&1 | tee -a "$OUT"
done

say ""
say "finished $(date '+%F %T %Z')"
say "log: $OUT"
