#!/usr/bin/env python3
"""HTTP/1.1 上游静默探测（经本地 HTTP CONNECT / SOCKS5 代理入口）。

目的：对比「Surge 接入模式」（TUN 透明代理 / HTTP 代理 / SOCKS5 代理）是否改变
      30 s 上行静默回收现象。上游节点、规则完全由代理客户端决定，探针只改接入方式。

用法：
  python3 probe_h1_proxy.py https://stream.wikimedia.org/v2/stream/recentchange \
      --proxy http://127.0.0.1:6152 --budget 300
  python3 probe_h1_proxy.py ... --proxy socks5://127.0.0.1:6153 --budget 300
"""
import argparse, socket, ssl, struct, time
from urllib.parse import urlsplit


def _recv_until(sock, marker, limit=65536):
    buf = b""
    while marker not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            raise OSError("proxy closed during handshake")
        buf += chunk
        if len(buf) > limit:
            raise OSError("proxy handshake too large")
    return buf


def connect_via(proxy, host, port):
    p = urlsplit(proxy)
    scheme = p.scheme.lower()
    phost, pport = p.hostname, p.port
    sock = socket.create_connection((phost, pport), timeout=15)
    if scheme in ("http", "https"):
        req = "CONNECT %s:%d HTTP/1.1\r\nHost: %s:%d\r\n\r\n" % (host, port, host, port)
        sock.sendall(req.encode())
        head = _recv_until(sock, b"\r\n\r\n")
        status = head.split(b"\r\n", 1)[0].decode("latin-1")
        if " 200" not in status:
            raise OSError("proxy CONNECT failed: %s" % status)
    elif scheme == "socks5":
        sock.sendall(b"\x05\x01\x00")
        if sock.recv(2) != b"\x05\x00":
            raise OSError("socks5 auth negotiation failed")
        req = b"\x05\x01\x00\x03" + bytes([len(host)]) + host.encode() + struct.pack(">H", port)
        sock.sendall(req)
        resp = sock.recv(10)
        if len(resp) < 2 or resp[1] != 0:
            raise OSError("socks5 connect failed: %r" % resp)
    else:
        raise SystemExit("unsupported proxy scheme: %s" % scheme)
    return sock


def run(url, proxy, budget, keepalive):
    parts = urlsplit(url)
    host, port = parts.hostname, parts.port or 443
    path = parts.path or "/"
    if parts.query:
        path += "?" + parts.query

    ctx = ssl.create_default_context()
    ctx.set_alpn_protocols(["http/1.1"])
    t_c0 = time.time()
    raw = connect_via(proxy, host, port)
    t_tcp = time.time() - t_c0
    tls = ctx.wrap_socket(raw, server_hostname=host)
    t_tls = time.time() - t_c0
    alpn = tls.selected_alpn_protocol()

    req = (
        "GET %s HTTP/1.1\r\nHost: %s\r\nUser-Agent: c11-transport-probe/1.0\r\n"
        "Accept: text/event-stream\r\nConnection: keep-alive\r\n\r\n" % (path, host)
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
        "%-34s %-9s since_req=%6.2fs down=%10dB bumps=%3d alpn=%s tcp=%.3fs tls=%.3fs via=%s"
        % (host, eof or "SURVIVED", dur, down, bumps, alpn, t_tcp, t_tls, urlsplit(proxy).scheme)
    )
    return eof, dur, down


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("url")
    ap.add_argument("--proxy", required=True)
    ap.add_argument("--budget", type=float, default=45)
    ap.add_argument("--keepalive", type=float, default=0)
    a = ap.parse_args()
    run(a.url, a.proxy, a.budget, a.keepalive)


if __name__ == "__main__":
    main()
