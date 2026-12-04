#!/usr/bin/env python3
"""Read-only scanner over the Cursor CLI bundle.

Reproduces the evidence used in `docs/runpoll-poc.md` and `docs/h2-keepalive-feasibility.md`:
  * the declared method table of `agent.v1.AgentService` / `aiserver.v1.BidiService`
  * the php-style message descriptors of the Bidi* messages used by Run/RunSSE/RunPoll

Makes no network calls and needs no credentials. Paths are resolved at runtime, so no
user-specific location is committed.
"""
from __future__ import annotations

import glob
import os
import re
import sys

VERSIONS = os.path.expanduser("~/.local/share/cursor-agent/versions")


def bundle_path() -> str:
    explicit = os.environ.get("CURSOR_AGENT_BUNDLE")
    if explicit:
        return explicit
    candidates = sorted(glob.glob(os.path.join(VERSIONS, "*", "index.js")))
    if not candidates:
        sys.exit("no cursor-agent bundle found under %s (set CURSOR_AGENT_BUNDLE)" % VERSIONS)
    return candidates[-1]


def service_tables(text: str) -> list[str]:
    return re.findall(r'typeName:"([A-Za-z0-9_.]+)",methods:\{(.{0,4000}?)\}\}', text)


def message_defs(text: str, names: list[str]) -> dict[str, list[str]]:
    found: dict[str, list[str]] = {}
    for name in names:
        needle = '["' + name + "|"
        out, start = set(), 0
        while True:
            i = text.find(needle, start)
            if i < 0:
                break
            end = text.find('"', i + 2 + len(name) + 1)
            out.add(text[i + 2:end])
            start = end
        found[name] = sorted(out)
    return found


def main() -> int:
    path = bundle_path()
    with open(path, "rb") as handle:
        text = handle.read().decode("utf-8", "replace")
    print("bundle:", os.path.relpath(path, os.path.expanduser("~")))
    print("bytes :", len(text))
    print()
    for name, body in service_tables(text):
        if not any(key in name for key in ("AgentService", "BidiService")):
            continue
        print("== %s ==" % name)
        for method in re.finditer(r'(\w+):\{name:"(\w+)",I:([A-Za-z0-9_$.]+),O:([A-Za-z0-9_$.]+),kind:u\.I\.(\w+)\}', body):
            print("  %-28s %-12s in=%s out=%s" % (method.group(1), method.group(5), method.group(3), method.group(4)))
        print()
    i = text.find('typeName:"aiserver.v1.BidiService",methods:{')
    if i >= 0:
        print("== aiserver.v1.BidiService (raw, 320 bytes) ==")
        print("  " + text[i:i + 320].replace(chr(10), " "))
        print()
    print("== message descriptors ==")
    for name, defs in message_defs(text, ["BidiRequestId", "BidiAppendRequest",
                                          "BidiPollRequest", "BidiPollResponse"]).items():
        print("  %-20s %s" % (name, defs[0] if defs else "NOT FOUND"))
    print()
    print("runPoll call sites (excluding the declaration):", max(0, text.count("runPoll") - 1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
