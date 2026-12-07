#!/usr/bin/env bash
# Network baseline supplement after the egress fix (2026-12-07).
#
# The main matrix runs the WebSocket probe with WS_NO_PONG=1, i.e. the client
# sends nothing at all and never answers a server ping. That measures two things
# at once (egress policy AND the echo server's own idle policy), so this script
# separates them: C2 lets the client answer pings (the only difference), and if
# that survives while C1 does not, the ~32 s close is the server's idle policy,
# not the egress.
#
# D2 covers the large-file sizes the acceptance plan asks for (50 MiB, 100 MiB).
set -u
cd "$(dirname "$0")"
OUT="${1:-results/network-supplement-$(date +%Y%m%d-%H%M%S).log}"
: > "$OUT"
say() { echo "$@" | tee -a "$OUT"; }

say "== network baseline supplement (post egress fix) =="
say "started $(date '+%F %T %Z')"
say "default route iface: $(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
say "exit egress: $(curl -s -m 12 https://ipinfo.io/json | python3 -c 'import json,sys;d=json.load(sys.stdin);print(d.get("country","?"),d.get("region","?"),d.get("org","?"))' 2>/dev/null || echo unknown)"
say ""

say "-- C2. WebSocket, client answers server pings, 300 s --"
for i in 1 2 3; do
  python3 probes/probe_ws_silent.py --url wss://ws.postman-echo.com/raw --budget 300 2>&1 | tee -a "$OUT"
done

say ""
say "-- D2. large file download integrity, 50 MiB and 100 MiB --"
python3 probes/probe_download.py --sizes 50,100 2>&1 | tee -a "$OUT"

say ""
say "finished $(date '+%F %T %Z')"
say "log: $OUT"