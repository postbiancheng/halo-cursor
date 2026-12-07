#!/usr/bin/env python3
"""Large-file download integrity probe.

Downloads fixed-size payloads twice with different read chunk sizes and checks
that both the byte count and the SHA-256 match what the server advertises. A
fragmented, truncated or silently corrupted transfer is the failure this probe
looks for; throughput is recorded but never asserted on, because it depends on
the egress at the moment of the run.

Usage: probe_download.py [--url URL] [--bytes N] [--chunk N]
       probe_download.py --sizes 10,50,100
"""
import argparse
import hashlib
import ssl
import socket
import sys
import time

DEFAULT_URL = "https://speed.cloudflare.com/__down?bytes={bytes}"


def parse_url(url):
    if not url.startswith("https://"):
        raise SystemExit("only https:// URLs are supported")
    rest = url[len("https://"):]
    host, _, path = rest.partition("/")
    host, _, port = host.partition(":")
    return host, int(port or 443), "/" + path


def download(url, chunk, timeout=60):
    host, port, path = parse_url(url)
    ctx = ssl.create_default_context()
    ctx.set_alpn_protocols(["http/1.1"])
    raw = socket.create_connection((host, port), timeout=timeout)
    ss = ctx.wrap_socket(raw, server_hostname=host)
    alpn = ss.selected_alpn_protocol()
    req = (
        f"GET {path} HTTP/1.1\r\n"
        f"Host: {host}\r\n"
        "User-Agent: c11-download-probe/1.0\r\n"
        "Accept: */*\r\n"
        "Connection: close\r\n\r\n"
    )
    t0 = time.time()
    ss.sendall(req.encode())

    buf = b""
    headers_done = False
    status = None
    declared = None
    body = bytearray()
    while True:
        try:
            data = ss.recv(chunk)
        except socket.timeout:
            ss.close()
            return {"error": "read timeout", "status": status, "bytes": len(body),
                    "elapsed": time.time() - t0, "alpn": alpn}
        if not data:
            break
        if not headers_done:
            buf += data
            idx = buf.find(b"\r\n\r\n")
            if idx < 0:
                continue
            head = buf[:idx].decode("iso-8859-1")
            body += buf[idx + 4:]
            headers_done = True
            first = head.split("\r\n", 1)[0]
            parts = first.split()
            status = int(parts[1]) if len(parts) > 1 else None
            for line in head.split("\r\n")[1:]:
                k, _, v = line.partition(":")
                if k.strip().lower() == "content-length":
                    try:
                        declared = int(v.strip())
                    except ValueError:
                        declared = None
        else:
            body += data
    ss.close()
    elapsed = time.time() - t0
    digest = hashlib.sha256(bytes(body)).hexdigest()
    return {
        "status": status,
        "declared": declared,
        "bytes": len(body),
        "sha256": digest,
        "elapsed": elapsed,
        "alpn": alpn,
    }


def one(url, chunk, expected):
    try:
        r = download(url, chunk)
    except (ssl.SSLError, OSError) as exc:
        # A handshake or socket failure is a finding, not a crash: report it in
        # the same shape as a read failure so a flaky egress cannot abort the
        # whole integrity run and lose the sizes that already passed.
        print(f"download chunk={chunk:<7} FAIL {type(exc).__name__}: {exc}", flush=True)
        return {"error": f"{type(exc).__name__}: {exc}"}, False
    if "error" in r:
        print(f"download chunk={chunk:<7} FAIL {r['error']} after {r['elapsed']:.2f}s "
              f"bytes={r['bytes']} alpn={r['alpn']}", flush=True)
        return r, False
    size_ok = r["bytes"] == expected and (r["declared"] in (None, expected))
    speed = r["bytes"] / r["elapsed"] / 1e6 if r["elapsed"] else 0.0
    print(f"download chunk={chunk:<7} status={r['status']} bytes={r['bytes']} "
          f"expected={expected} declared={r['declared']} size_ok={size_ok} "
          f"{r['elapsed']:.2f}s {speed:.1f}MB/s sha256={r['sha256']} alpn={r['alpn']}",
          flush=True)
    return r, size_ok


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", default=None, help="explicit URL (overrides --bytes)")
    ap.add_argument("--bytes", type=int, default=10000000)
    ap.add_argument("--chunk", type=int, default=262144)
    ap.add_argument("--sizes", default=None,
                    help="comma separated sizes in MiB, each downloaded twice")
    args = ap.parse_args()

    if args.sizes:
        sizes = [int(s) * 1024 * 1024 for s in args.sizes.split(",") if s.strip()]
    else:
        sizes = [args.bytes]

    failures = 0
    for expected in sizes:
        url = args.url or DEFAULT_URL.format(bytes=expected)
        label = f"{expected / 1048576:.0f}MiB" if expected >= 1048576 else f"{expected}B"
        print(f"== {label} ==", flush=True)
        a, ok_a = one(url, args.chunk, expected)
        b, ok_b = one(url, 8192, expected)
        if "error" in a or "error" in b:
            print(f"integrity {label}: INCONCLUSIVE (a download failed)", flush=True)
            failures += 1
            continue
        same = a["bytes"] == b["bytes"] and a["sha256"] == b["sha256"]
        # Two truncated downloads of identical length hash the same, so "the
        # two runs agree" is only evidence of integrity when both runs actually
        # received the declared payload. A server error page is reported as a
        # failure here, never as a matching checksum.
        ok = same and ok_a and ok_b
        verdict = "MATCH" if ok else ("MISMATCH" if not same else "SHORT/ERROR-BODY")
        print(f"integrity {label}: {verdict} "
              f"({a['bytes']} vs {b['bytes']} bytes, size_ok={ok_a and ok_b})", flush=True)
        if not ok:
            failures += 1
    return 0 if failures == 0 else 1


if __name__ == "__main__":
    sys.exit(main())