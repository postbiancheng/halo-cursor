#!/usr/bin/env python3
"""HTTP/1.1 上游静默探测。

目的：验证「同一条 TCP 连接上应用层上行静默 N 秒」是否会被出口路径切断。
做法：对目标主机发起 GET/SSE 请求，之后**完全不发任何上行字节**，
      只统计下游字节与切断时刻。

用法：
  python3 probe_h1_silent.py https://stream.wikimedia.org/v2/stream/recentchange --budget 45
  python3 probe_h1_silent.py ... --keepalive 25   # 每 25 s 在上行写 4 字节
"""
import argparse, socket, ssl, sys, time
from urllib.parse import urlsplit


def run(url, budget, keepalive, extra_headers):
    parts = urlsplit(url)
    host = parts.hostname
    port = parts.port or 443
    path = parts.path or "/"
    if parts.query:
        path += "?" + parts.query

    ctx = ssl.create_default_context()
    ctx.set_alpn_protocols(["http/1.1"])
    t_c0 = time.time()
    raw = socket.create_connection((host, port), timeout=15)
    t_tcp = time.time() - t_c0
    tls = ctx.wrap_socket(raw, server_hostname=host)
    t_tls = time.time() - t_c0
    alpn = tls.selected_alpn_protocol()

    req = (
        "GET %s HTTP/1.1\r\nHost: %s\r\nUser-Agent: c11-transport-probe/1.0\r\n"
        "Accept: text/event-stream\r\nConnection: keep-alive\r\n%s\r\n" % (path, host, extra_headers)
    )
    tls.sendall(req.encode())
    t_req = time.time()
    tls.settimeout(1.0)

    down = 0
    eof = None
    bumps = 0
    next_bump = t_req + keepalive if keepalive else None
    while time.time() - t_req < budget:
        if next_bump and time.time() >= next_bump:
            try:
                tls.sendall(b"\r\n")
                bumps += 1
            except OSError as exc:
                eof = "SEND_FAIL %s" % exc
                break
            next_bump = time.time() + keepalive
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
        down += len(chunk)

    dur = time.time() - t_req
    print(
        "%-34s %-9s since_req=%6.2fs down=%10dB bumps=%3d alpn=%s tcp=%.3fs tls=%.3fs"
        % (host, eof or "SURVIVED", dur, down, bumps, alpn, t_tcp, t_tls)
    )
    return eof, dur, down


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("url")
    ap.add_argument("--budget", type=float, default=45)
    ap.add_argument("--keepalive", type=float, default=0)
    ap.add_argument("--header", default="")
    a = ap.parse_args()
    run(a.url, a.budget, a.keepalive, a.header)


if __name__ == "__main__":
    main()
