#!/usr/bin/env python3
"""Offline codec for Cursor `agent.v1.AgentService/RunPoll` (Connect, server-streaming).

Why this exists
---------------
`docs/runpoll-poc.md` establishes from the official CLI bundle that RunPoll is a
ServerStreaming method of `agent.v1.AgentService` and that its request is
`BidiPollRequest{1 request_id BidiRequestId, 2 start_request bool}`, its response
`BidiPollResponse{1 seqno uint64, 2 data string, 3 eof bool}`.

This script can build the request frame and parse the response stream **without any
network access and without credentials**, so that the moment an authorised Cursor
account is available the real call is one command away:

    curl -sS -N -X POST https://api2.cursor.sh/agent.v1.AgentService/RunPoll \
      -H 'content-type: application/connect+proto' \
      -H 'connect-protocol-version: 1' \
      -H 'authorization: Bearer <token>' \
      --data-binary @request.bin | python3 runpoll_codec.py --decode -

Nothing here has been run against the real upstream: no credentials are available on
this machine. No results in this repository are derived from this script.

Wire format
-----------
Connect streaming envelope: 1 byte flags + 4 byte big-endian length + payload.
  bit0 = end-of-stream (this frame carries the trailer/error JSON, not a message)
  bit1 = payload is compressed
Message bodies are plain protobuf (proto3, no packed fields needed here).
"""
from __future__ import annotations

import argparse
import json
import sys
from typing import Any, Dict, List, Tuple

FLAG_END_STREAM = 0x01
FLAG_COMPRESSED = 0x02

WIRE_VARINT = 0
WIRE_LEN = 2


# --------------------------------------------------------------------------- protobuf

def encode_varint(value: int) -> bytes:
    if value < 0:
        raise ValueError("varint must be non-negative")
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def decode_varint(buf: bytes, pos: int) -> Tuple[int, int]:
    shift = 0
    result = 0
    while True:
        if pos >= len(buf):
            raise ValueError("truncated varint")
        byte = buf[pos]
        pos += 1
        result |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return result, pos
        shift += 7
        if shift > 63:
            raise ValueError("varint too long")


def _tag(field: int, wire: int) -> bytes:
    return encode_varint((field << 3) | wire)


def encode_string(field: int, value: str) -> bytes:
    raw = value.encode("utf-8")
    return _tag(field, WIRE_LEN) + encode_varint(len(raw)) + raw


def encode_bool(field: int, value: bool) -> bytes:
    return _tag(field, WIRE_VARINT) + encode_varint(1 if value else 0)


def encode_uint(field: int, value: int) -> bytes:
    return _tag(field, WIRE_VARINT) + encode_varint(value)


def decode_fields(buf: bytes) -> Dict[int, List[Any]]:
    """Decode the subset of protobuf this codec needs (varint + length-delimited)."""
    fields: Dict[int, List[Any]] = {}
    pos = 0
    while pos < len(buf):
        key, pos = decode_varint(buf, pos)
        field, wire = key >> 3, key & 0x07
        if wire == WIRE_VARINT:
            value, pos = decode_varint(buf, pos)
        elif wire == WIRE_LEN:
            size, pos = decode_varint(buf, pos)
            if pos + size > len(buf):
                raise ValueError("truncated length-delimited field %d" % field)
            value = buf[pos:pos + size]
            pos += size
        elif wire == 5:  # fixed32
            value = buf[pos:pos + 4]
            pos += 4
        elif wire == 1:  # fixed64
            value = buf[pos:pos + 8]
            pos += 8
        else:
            raise ValueError("unsupported wire type %d" % wire)
        fields.setdefault(field, []).append(value)
    return fields


# --------------------------------------------------------------------------- messages

def encode_bidi_request_id(request_id: str) -> bytes:
    """BidiRequestId{1 request_id string}."""
    return encode_string(1, request_id)


def encode_bidi_poll_request(request_id: str, start_request: bool = False) -> bytes:
    """BidiPollRequest{1 request_id BidiRequestId, 2 start_request bool}."""
    inner = encode_bidi_request_id(request_id)
    return (_tag(1, WIRE_LEN) + encode_varint(len(inner)) + inner
            + encode_bool(2, start_request))


def decode_bidi_poll_response(payload: bytes) -> Dict[str, Any]:
    """BidiPollResponse{1 seqno uint64, 2 data string, 3 eof bool}."""
    fields = decode_fields(payload)
    seqno = fields.get(1, [0])[-1]
    data = fields.get(2, [b""])[-1]
    eof = fields.get(3, [0])[-1]
    return {
        "seqno": int(seqno),
        "data": data.decode("utf-8", "replace"),
        "data_bytes": len(data),
        "eof": bool(eof),
    }


# --------------------------------------------------------------------------- connect

def envelope(payload: bytes, flags: int = 0) -> bytes:
    if len(payload) > 0xFFFFFFFF:
        raise ValueError("payload too large for a Connect frame")
    return bytes([flags]) + len(payload).to_bytes(4, "big") + payload


def parse_envelopes(buf: bytes) -> Tuple[List[Tuple[int, bytes]], bytes]:
    """Split a Connect server-stream buffer into (flags, payload) frames."""
    frames: List[Tuple[int, bytes]] = []
    pos = 0
    while pos + 5 <= len(buf):
        flags = buf[pos]
        size = int.from_bytes(buf[pos + 1:pos + 5], "big")
        if pos + 5 + size > len(buf):
            break
        frames.append((flags, buf[pos + 5:pos + 5 + size]))
        pos += 5 + size
    return frames, buf[pos:]


def describe_stream(buf: bytes) -> List[Dict[str, Any]]:
    frames, rest = parse_envelopes(buf)
    out: List[Dict[str, Any]] = []
    for flags, payload in frames:
        if flags & FLAG_END_STREAM:
            entry: Dict[str, Any] = {"kind": "end_stream", "flags": flags,
                                     "payload_text": payload.decode("utf-8", "replace")}
        else:
            if flags & FLAG_COMPRESSED:
                entry = {"kind": "compressed", "flags": flags, "bytes": len(payload)}
            else:
                entry = {"kind": "message", "flags": flags}
                entry.update(decode_bidi_poll_response(payload))
        out.append(entry)
    return out + [{"kind": "leftover_bytes", "bytes": len(rest)}] if rest else out


# --------------------------------------------------------------------------- self test

def _selftest() -> int:
    request_id = "6f1d0b2c-8f4a-4a51-9a3f-0d7d5c2b0a11"
    body = encode_bidi_poll_request(request_id, start_request=True)
    parsed = decode_fields(body)
    assert parsed[1][0] == encode_bidi_request_id(request_id), "nested BidiRequestId round-trip"
    assert parsed[2][0] == 1, "start_request bool"
    assert decode_fields(encode_bidi_poll_request(request_id, False))[2][0] == 0
    # 空 request_id 是合法的 proto3 默认值，也应能编码/解码
    assert decode_fields(encode_bidi_poll_request(""))[1][0] == encode_bidi_request_id("")

    stream = b""
    for i, chunk in enumerate(["hello", "世界", ""]):
        stream += envelope(encode_uint(1, i + 1) + encode_string(2, chunk))
    stream += envelope(encode_uint(1, 99) + encode_string(2, "bye") + encode_bool(3, True))
    stream += envelope(b'{"error":"cancelled"}', FLAG_END_STREAM)

    decoded = describe_stream(stream)
    assert [d["kind"] for d in decoded[:4]] == ["message"] * 4, decoded
    assert decoded[0]["seqno"] == 1 and decoded[0]["data"] == "hello"
    assert decoded[1]["data"] == "世界" and decoded[1]["data_bytes"] == 6
    assert decoded[2]["data"] == ""
    assert decoded[3]["seqno"] == 99 and decoded[3]["eof"] is True
    assert decoded[4]["kind"] == "end_stream"

    # 截断的 envelope 必须留在 leftover，不能被当成完整帧
    partial = stream[:-6]
    frames, rest = parse_envelopes(partial)
    assert len(frames) == 4 and len(rest) > 0, (len(frames), len(rest))

    # 大片段（单帧 300 KiB）不应被误判
    big = envelope(encode_uint(1, 7) + encode_string(2, "x" * (300 * 1024)))
    frames, rest = parse_envelopes(big)
    assert len(frames) == 1 and rest == b""
    assert decode_bidi_poll_response(frames[0][1])["data_bytes"] == 300 * 1024

    # 非法输入要显式报错，而不是静默产出空消息
    for bad in (b"\x08", b"\x0a\x05ab"):
        try:
            decode_fields(bad)
        except ValueError:
            pass
        else:
            raise AssertionError("malformed protobuf was accepted: %r" % bad)

    print("selftest OK: request framing, seqno/data/eof parsing, truncation, 300 KiB frame, error paths")
    return 0


def main(argv: List[str]) -> int:
    parser = argparse.ArgumentParser(description="Offline RunPoll (Connect/proto) codec")
    parser.add_argument("--selftest", action="store_true", help="run offline assertions")
    parser.add_argument("--request-id", help="build a RunPoll request frame for this request_id")
    parser.add_argument("--start-request", action="store_true", help="set BidiPollRequest.start_request")
    parser.add_argument("--out", help="write the request frame to this file (default: hexdump to stdout)")
    parser.add_argument("--decode", metavar="FILE", help="decode a captured response stream ('-' for stdin)")
    args = parser.parse_args(argv[1:])

    if args.selftest:
        return _selftest()

    did = False
    if args.request_id is not None:
        did = True
        frame = envelope(encode_bidi_poll_request(args.request_id, args.start_request))
        if args.out:
            with open(args.out, "wb") as handle:
                handle.write(frame)
            print("wrote %d bytes to %s" % (len(frame), args.out))
        else:
            print(frame.hex())
    if args.decode:
        did = True
        if args.decode == "-":
            raw = sys.stdin.buffer.read()
        else:
            with open(args.decode, "rb") as handle:
                raw = handle.read()
        for entry in describe_stream(raw):
            print(json.dumps(entry, ensure_ascii=False))
    if not did:
        parser.print_help()
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
