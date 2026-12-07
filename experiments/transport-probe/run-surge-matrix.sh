#!/usr/bin/env bash
# Surge 出口对照（与 12-04 Loon 矩阵同一探针、同一目标，budget 提到 300 s）。
# 每组 3 次，单变量：只改「上行是否发送字节 / 协议」。
# 用法：./run-surge-matrix.sh [output.log]
set -u
cd "$(dirname "$0")"
OUT="${1:-results/surge-matrix-$(date +%Y%m%d-%H%M%S).log}"
: > "$OUT"
say() { echo "$@" | tee -a "$OUT"; }

say "== surge egress matrix =="
say "started $(date '+%F %T %Z')"
say "default route iface: $(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
say "surge version: $(defaults read /Applications/Surge.app/Contents/Info.plist CFBundleShortVersionString 2>/dev/null || echo unknown)"
# Only the coarse egress tag is recorded: the proxy exit IP itself is a node
# address and must not end up in a committed log.
say "exit egress: $(curl -s -m 12 https://ipinfo.io/json | python3 -c 'import json,sys;d=json.load(sys.stdin);print(d.get("country","?"),d.get("region","?"),d.get("org","?"))' 2>/dev/null || echo unknown)"
say ""

say "-- A. HTTP/1.1 SSE, no upstream bytes, 300 s --"
for i in 1 2 3; do
  python3 probes/probe_h1_silent.py "https://stream.wikimedia.org/v2/stream/recentchange" --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "-- E. WebSocket, fully silent client (no ping), 300 s --"
for i in 1 2 3; do
  python3 probes/probe_ws_silent.py --url wss://ws.postman-echo.com/raw --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "-- G1. api2.cursor.sh HTTP/2, acks-only (no PING), 300 s --"
for i in 1 2 3; do
  python3 probes/probe_h2_silent.py --host api2.cursor.sh --method HEAD --path / --budget 300 --acks-only 2>&1 | tee -a "$OUT"
done

say ""
say "-- G2. api2.cursor.sh HTTP/2, client PING every 10 s, 300 s --"
for i in 1 2 3; do
  python3 probes/probe_h2_silent.py --host api2.cursor.sh --method HEAD --path / --ping-every 10 --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "finished $(date '+%F %T %Z')"
say "log: $OUT"
