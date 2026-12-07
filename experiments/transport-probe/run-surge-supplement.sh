#!/usr/bin/env bash
# Surge 补充对照：WS 真静默（不回 pong）+ 接入模式（TUN / HTTP 代理 / SOCKS5）。
set -u
cd "$(dirname "$0")"
OUT="${1:-results/surge-supplement-$(date +%Y%m%d-%H%M%S).log}"
: > "$OUT"
say() { echo "$@" | tee -a "$OUT"; }

say "== surge supplement =="
say "started $(date '+%F %T %Z')"
# Only the coarse egress tag is recorded: the proxy exit IP itself is a node
# address and must not end up in a committed log.
say "exit egress: $(curl -s -m 12 https://ipinfo.io/json | python3 -c 'import json,sys;d=json.load(sys.stdin);print(d.get("country","?"),d.get("region","?"),d.get("org","?"))' 2>/dev/null || echo unknown)"
say ""

say "-- E'. WebSocket, WS_NO_PONG=1 (client never sends anything), 300 s --"
for i in 1 2 3; do
  WS_NO_PONG=1 python3 probes/probe_ws_silent.py --url wss://ws.postman-echo.com/raw --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "-- H. HTTP/1.1 SSE via Surge HTTP proxy 127.0.0.1:6152, 300 s --"
for i in 1 2 3; do
  python3 probes/probe_h1_proxy.py "https://stream.wikimedia.org/v2/stream/recentchange" --proxy http://127.0.0.1:6152 --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "-- I. HTTP/1.1 SSE via Surge SOCKS5 proxy 127.0.0.1:6153, 300 s --"
for i in 1 2 3; do
  python3 probes/probe_h1_proxy.py "https://stream.wikimedia.org/v2/stream/recentchange" --proxy socks5://127.0.0.1:6153 --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "finished $(date '+%F %T %Z')"
say "log: $OUT"
