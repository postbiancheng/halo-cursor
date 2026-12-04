#!/usr/bin/env bash
# 传输层长连接对照组（不涉及 Cursor 凭据，纯公网主机）。
# 每组 3 次，单变量：同一主机/同一路径，只改「上行是否发送应用层字节」。
# 用法：./run-matrix.sh [output.log]
set -u
cd "$(dirname "$0")"
OUT="${1:-results/transport-matrix-$(date +%Y%m%d-%H%M%S).log}"
: > "$OUT"

say() { echo "$@" | tee -a "$OUT"; }

say "== transport matrix =="
say "started $(date '+%F %T %Z')"
say "default route iface: $(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
say ""

say "-- A. HTTP/1.1 SSE, no upstream bytes --"
for i in 1 2 3; do
  python3 probes/probe_h1_silent.py "https://stream.wikimedia.org/v2/stream/recentchange" --budget 45 2>&1 | tee -a "$OUT"
done

say ""
say "-- B. HTTP/1.1 SSE, 4-byte upstream every 25 s --"
for i in 1 2 3; do
  python3 probes/probe_h1_silent.py "https://stream.wikimedia.org/v2/stream/recentchange" --budget 65 --keepalive 25 2>&1 | tee -a "$OUT"
done

say ""
say "-- C. HTTP/2, no client PING, only WINDOW_UPDATE on received DATA --"
for i in 1 2 3; do
  python3 probes/probe_h2_silent.py --host stream.wikimedia.org --path /v2/stream/recentchange --budget 45 --acks-only 2>&1 | tee -a "$OUT"
done

say ""
say "-- D. HTTP/2, client PING every 10 s --"
for i in 1 2 3; do
  python3 probes/probe_h2_silent.py --host stream.wikimedia.org --path /v2/stream/recentchange --ping-every 10 --budget 65 2>&1 | tee -a "$OUT"
done

say ""
say "-- E. WebSocket, no client ping --"
for i in 1 2 3; do
  python3 probes/probe_ws_silent.py --url wss://ws.postman-echo.com/raw --budget 45 2>&1 | tee -a "$OUT"
done

say ""
say "-- F. WebSocket, client PING every 5 s --"
for i in 1 2 3; do
  python3 probes/probe_ws_silent.py --url wss://ws.postman-echo.com/raw --ping-every 5 --budget 65 2>&1 | tee -a "$OUT"
done

say ""
say "-- G. Cursor 实际接入点 api2.cursor.sh: h2 no-PING / PING 10 s --"
for i in 1 2 3; do
  python3 probes/probe_h2_silent.py --host api2.cursor.sh --method HEAD --path / --budget 45 --acks-only 2>&1 | tee -a "$OUT"
done
for i in 1 2 3; do
  python3 probes/probe_h2_silent.py --host api2.cursor.sh --method HEAD --path / --ping-every 10 --budget 65 2>&1 | tee -a "$OUT"
done

say ""
say "finished $(date '+%F %T %Z')"
say "log: $OUT"
