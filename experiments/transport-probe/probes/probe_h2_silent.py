#!/usr/bin/env python3
"""HTTP/2 上行静默 / PING 保活探测。

目的：验证 HTTP/2 下「客户端 ACK/PING 是否能让连接躲过出口的空闲回收」，
      并给出阈值（秒）。这是 Cursor 原生 Connect BiDi（agent.v1.AgentService/Run）
      所在协议族的等价传输实验。

用法：
  python3 probe_h2_silent.py --host stream.wikimedia.org --path /v2/stream/recentchange \
      --ping-every 10 --budget 120
  python3 probe_h2_silent.py --host api2.cursor.sh --method HEAD --path / --subtle 0
"""
import argparse, socket, ssl, struct, sys, time

import h2.config
import h2.connection
import h2.events


def run(host, port, method, path, ping_every, budget, send_headers_only, acks_only):
    """acks_only：不发 PING，只靠 h2 层对收到的 DATA 回 WINDOW_UPDATE（即真实 ACK 流量）。"""
    ctx = ssl.create_default_context()
    ctx.set_alpn_protocols(["h2"])
    t0 = time.time()
    raw = socket.create_connection((host, port), timeout=15)
    tls = ctx.wrap_socket(raw, server_hostname=host)
    t_tls = time.time() - t0
    alpn = tls.selected_alpn_protocol()
    if alpn != "h2":
        print("%-30s ALPN-NEGOTIATED %s (h2 required)" % (host, alpn))
        return

    conn = h2.connection.H2Connection(config=h2.config.H2Configuration(client_side=True))
    conn.initiate_connection()
    tls.sendall(conn.data_to_send())
    sid = conn.get_next_available_stream_id()
    hdrs = [
        (":method", method),
        (":path", path),
        (":scheme", "https"),
        (":authority", host),
        ("user-agent", "c11-transport-probe/1.0"),
    ]
    if method == "GET":
        hdrs.append(("accept", "text/event-stream"))
    conn.send_headers(sid, hdrs, end_stream=True)
    tls.sendall(conn.data_to_send())

    t_req = time.time()
    tls.settimeout(1.0)
    down = 0
    pings = 0
    eof = None
    status = None
    next_ping = (time.time() + ping_every) if (ping_every and not acks_only) else None
    while time.time() - t_req < budget:
        if next_ping and time.time() >= next_ping:
            conn.ping(struct.pack("!Q", pings))
            data = conn.data_to_send()
            if data:
                tls.sendall(data)
            pings += 1
            next_ping = time.time() + ping_every
        try:
            chunk = tls.recv(65536)
        except socket.timeout:
            continue
        except OSError as exc:
            eof = "READ_FAIL %s" % type(exc).__name__
            break
        if not chunk:
            eof = "EOF"
            break
        acked = 0
        for ev in conn.receive_data(chunk):
            if isinstance(ev, h2.events.ResponseReceived):
                status = dict(ev.headers).get(b":status")
            elif isinstance(ev, h2.events.DataReceived):
                down += len(ev.data)
                conn.acknowledge_received_data(ev.flow_controlled_length, ev.stream_id)
                acked += ev.flow_controlled_length
            elif isinstance(ev, h2.events.ConnectionTerminated):
                eof = "GOAWAY(%s)" % ev.error_code
        out = conn.data_to_send()
        if out:
            tls.sendall(out)
        if eof:
            break

    dur = time.time() - t_req
    mode = "acks-only" if acks_only else ("ping-%gs" % ping_every if ping_every else "silent")
    print(
        "%-22s %-14s %-11s %6.2fs down=%9dB pings=%3d status=%s alpn=%s"
        % (host, path[:14], mode, dur, down, pings, status, alpn)
    )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", required=True)
    ap.add_argument("--port", type=int, default=443)
    ap.add_argument("--method", default="GET")
    ap.add_argument("--path", default="/")
    ap.add_argument("--ping-every", type=float, default=0)
    ap.add_argument("--budget", type=float, default=45)
    ap.add_argument("--acks-only", action="store_true")
    a = ap.parse_args()
    run(a.host, a.port, a.method, a.path, a.ping_every, a.budget, False, a.acks_only)


if __name__ == "__main__":
    main()
