#!/usr/bin/env python3
"""WebSocket 上行静默 / PING 保活探测。

目的：验证「WebSocket 长连接是否同样受出口上行静默回收影响」，
      并确认「服务端 ping / 客户端 pong」为什么能让 Codex 的 WS 路径活过 30 s。

只依赖标准库（手写 RFC6455 握手与帧），不引入第三方 websocket 包。

用法：
  python3 probe_ws_silent.py --url wss://ws.postman-echo.com/raw --budget 70
  python3 probe_ws_silent.py --url ... --ping-every 5
"""
import argparse, base64, os, socket, ssl, struct, time
from urllib.parse import urlsplit

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def handshake(host, path):
    ctx = ssl.create_default_context()
    ctx.set_alpn_protocols(["http/1.1"])
    t0 = time.time()
    raw = socket.create_connection((host, 443), timeout=15)
    tls = ctx.wrap_socket(raw, server_hostname=host)
    t_tls = time.time() - t0
    key = base64.b64encode(os.urandom(16)).decode()
    req = (
        "GET %s HTTP/1.1\r\nHost: %s\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        "Sec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\nUser-Agent: c11-transport-probe/1.0\r\n\r\n"
        % (path, host, key)
    )
    tls.sendall(req.encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        buf += tls.recv(4096)
    head, rest = buf.split(b"\r\n\r\n", 1)
    ok = b"101" in head.split(b"\r\n")[0]
    return tls, ok, head.decode("latin1"), t_tls, rest


def frame(opcode, payload, mask=True):
    b0 = 0x80 | opcode
    n = len(payload)
    out = bytes([b0])
    mbit = 0x80 if mask else 0
    if n < 126:
        out += bytes([mbit | n])
    elif n < 65536:
        out += bytes([mbit | 126]) + struct.pack("!H", n)
    else:
        out += bytes([mbit | 127]) + struct.pack("!Q", n)
    if mask:
        key = os.urandom(4)
        out += key + bytes(b ^ key[i % 4] for i, b in enumerate(payload))
    else:
        out += payload
    return out


NO_PONG = os.environ.get("WS_NO_PONG") == "1"


def run(url, budget, ping_every):
    pongs_skipped = 0
    parts = urlsplit(url)
    host = parts.hostname
    path = parts.path or "/"
    tls, ok, head, t_tls, rest = handshake(host, path)
    if not ok:
        print("%-30s HANDSHAKE-FAILED %s" % (host, head.splitlines()[0] if head else ""))
        return

    t_req = time.time()
    tls.settimeout(1.0)
    down = 0
    pings = 0
    eof = None
    buf = rest
    next_ping = (time.time() + ping_every) if ping_every else None
    while time.time() - t_req < budget:
        if next_ping and time.time() >= next_ping:
            tls.sendall(frame(0x9, b"keepalive"))
            pings += 1
            next_ping = time.time() + ping_every
        try:
            chunk = tls.recv(65536)
        except socket.timeout:
            buf = buf  # 继续等
            continue
        except OSError as exc:
            eof = "READ_FAIL %s" % type(exc).__name__
            break
        if not chunk:
            eof = "EOF"
            break
        down += len(chunk)
        buf += chunk
        # 解析并回应 ping
        while len(buf) >= 2:
            b0, b1 = buf[0], buf[1]
            ln = b1 & 0x7F
            off = 2
            if ln == 126:
                if len(buf) < 4:
                    break
                ln = struct.unpack("!H", buf[2:4])[0]
                off = 4
            elif ln == 127:
                if len(buf) < 10:
                    break
                ln = struct.unpack("!Q", buf[2:10])[0]
                off = 10
            if len(buf) < off + ln:
                break
            payload = buf[off:off + ln]
            buf = buf[off + ln:]
            if b0 & 0x0F == 0x9:
                if NO_PONG:
                    pongs_skipped += 1  # 故意不回 pong，用来区分「存活靠客户端上行」还是「靠服务端帧」
                else:
                    tls.sendall(frame(0xA, payload))  # pong -> 上行字节
            elif b0 & 0x0F == 0x8:
                eof = "CLOSE-FRAME"
                break
        if eof:
            break

    dur = time.time() - t_req
    print(
        "%-30s %-11s %6.2fs down=%8dB client_pings=%3d server_pings=%3d pongs=%3d tls=%.3fs"
        % (
            host,
            eof or "SURVIVED",
            dur,
            down,
            pings,
            pings + pongs_skipped,
            pongs_skipped if NO_PONG else pings + pongs_skipped,
            t_tls,
        )
    )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", required=True)
    ap.add_argument("--budget", type=float, default=70)
    ap.add_argument("--ping-every", type=float, default=0)
    a = ap.parse_args()
    run(a.url, a.budget, a.ping_every)


if __name__ == "__main__":
    main()
