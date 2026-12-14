#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
export HALO_CURSOR_EXPECTED_VERSION="${HALO_CURSOR_EXPECTED_VERSION:-$VERSION}"
export AGENT2API_HOST="${AGENT2API_HOST:-http://127.0.0.1:3065}"

# Requirement 4 (0.2.x plan): the smoke run has two long-stream sections.
#   native       -- continuation disabled, must arrive on one upstream connection
#   continuation -- continuation enabled, reports whether one was needed
# Durations are seconds of measured content span for the native section.
# An explicitly empty value skips the native section (useful when only the
# continuation section is being re-verified); unset means the default targets.
export HALO_CURSOR_NATIVE_DURATIONS="${HALO_CURSOR_NATIVE_DURATIONS-40 60 120 300}"
export HALO_CURSOR_CONTINUATION_SECONDS="${HALO_CURSOR_CONTINUATION_SECONDS:-40}"

python3 - <<'PY'
import http.client, json, os, pathlib, sys, time, urllib.error, urllib.request

HOST = os.environ["AGENT2API_HOST"].rstrip("/")
EXPECT = os.environ["HALO_CURSOR_EXPECTED_VERSION"]
PROVIDER = "halo-cursor"
PACK = "agent2api-wasm-halo-cursor"
CHAT_MODEL = os.environ.get("HALO_CURSOR_SMOKE_MODEL", "cursor/auto")
NATIVE_DURATIONS = [float(item) for item in os.environ["HALO_CURSOR_NATIVE_DURATIONS"].split()]
CONTINUATION_SECONDS = float(os.environ["HALO_CURSOR_CONTINUATION_SECONDS"])

key = os.environ.get("AGENT2API_API_KEY")
cfg = pathlib.Path.home() / ".agent2api" / "config.json"
if not key and cfg.exists():
    data = json.loads(cfg.read_text())
    key = data.get("apiKey") or data.get("api_key")
if not key:
    creds = pathlib.Path.home() / ".dsh" / ".credentials.yaml"
    if creds.exists():
        try:
            import yaml  # type: ignore

            refs = (yaml.safe_load(creds.read_text()) or {}).get("refs") or {}
            key = refs.get("AGENT2API_API_KEY")
        except Exception:
            key = None
if not key:
    print(
        "FAIL: set AGENT2API_API_KEY, ~/.agent2api/config.json apiKey, or .dsh credentials",
        file=sys.stderr,
    )
    raise SystemExit(2)

# Distinctive UA so request logs are attributable (Host may still show unknown
# client unless the catalog knows cursor-agent).
CLIENT_UA = os.environ.get(
    "HALO_CURSOR_SMOKE_UA",
    f"cursor-agent/2026.09.26 (Halo-Cursor-smoke-{os.getpid()}; darwin)",
)
H = {
    "Authorization": f"Bearer {key}",
    "Content-Type": "application/json",
    "User-Agent": CLIENT_UA,
}

SUMMARY = []


def call(method, path, body=None, timeout=120, stream=False, strict=True):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(f"{HOST}{path}", data=data, headers=H, method=method)
    started = time.monotonic()
    # Filled in place by read_sse so a stream that fails mid-flight still reports
    # how far it got. The native long-stream section needs that evidence.
    partial = {}
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            if stream:
                return resp.status, read_sse(resp, started, partial)
            raw = resp.read().decode()
            return resp.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", "replace")
        try:
            payload = json.loads(raw) if raw else raw
        except json.JSONDecodeError:
            payload = raw
        return err.code, payload
    except (http.client.HTTPException, OSError, ValueError) as err:
        if strict:
            fail(f"{method} {path}: {err}")
        partial["error"] = str(err)
        return 0, partial


def read_sse(response, started, outcome=None):
    outcome = {} if outcome is None else outcome
    outcome.update({"chars": 0, "events": 0, "first_content": None, "finish": None, "done": False})
    data = []
    event = ""
    last_content = None
    last_progress = started
    for raw in response:
        now = time.monotonic()
        if now - last_progress >= 15:
            print(
                f"PROGRESS: {now - started:.1f}s, {outcome['events']} content deltas, "
                f"{outcome['chars']} chars",
                file=sys.stderr,
                flush=True,
            )
            last_progress = now
        line = raw.decode("utf-8").rstrip("\r\n")
        # The plugin ends every request with one SSE comment carrying its own
        # diagnostics record; a comment is inert for OpenAI clients.
        if line.startswith(": halo-cursor-diagnostics "):
            outcome["diagnostics"] = json.loads(line.split("diagnostics ", 1)[1])
            continue
        if line.startswith(":"):
            continue
        if line.startswith("data:"):
            data.append(line[5:].lstrip(" "))
        elif line.startswith("event:"):
            event = line[6:].strip()
        elif not line:
            if not data:
                if event == "error":
                    raise ValueError("SSE error event without a body")
                event = ""
                continue
            payload = "\n".join(data)
            data.clear()
            if event == "error":
                raise ValueError("SSE error event")
            event = ""
            if payload == "[DONE]":
                outcome["done"] = True
                break
            frame = json.loads(payload)
            if not isinstance(frame, dict):
                raise ValueError("invalid SSE JSON frame")
            if "error" in frame or frame.get("type") == "error":
                error = frame.get("error")
                detail = error.get("code") or error.get("message") if isinstance(error, dict) else error
                elapsed = time.monotonic() - started
                raise ValueError(
                    f"SSE upstream error after {elapsed:.1f}s and {outcome['events']} content deltas: "
                    f"{str(detail or frame.get('message'))[:400]}"
                )
            for choice in frame.get("choices") or []:
                delta = choice.get("delta") or {}
                text = delta.get("content")
                # Host may normalize missing finish_reason to ""; only non-empty counts.
                finish = choice.get("finish_reason") or None
                if isinstance(text, str) and text:
                    if outcome["finish"] is not None:
                        raise ValueError("content after finish_reason")
                    last_content = time.monotonic() - started
                    if outcome["first_content"] is None:
                        outcome["first_content"] = last_content
                    outcome["chars"] += len(text)
                    outcome["events"] += 1
                    # Tracked per delta, so a cut that raises still reports how
                    # long the upstream actually streamed content.
                    outcome["content_span"] = last_content - outcome["first_content"]
                if finish:
                    if outcome["finish"] is not None:
                        raise ValueError("repeated finish_reason")
                    outcome["finish"] = finish
    if outcome["first_content"] is not None:
        outcome["content_span"] = last_content - outcome["first_content"]
    return outcome


def fail(msg):
    print(f"FAIL: {msg}", file=sys.stderr)
    raise SystemExit(1)


def ok(msg):
    print(f"OK: {msg}")


def warn(msg):
    print(f"WARN: {msg}", file=sys.stderr)


# ---------------------------------------------------------------------------
# Preflight: the installed pack must be the build under test and be ready.
# ---------------------------------------------------------------------------
status, plugins = call("GET", "/api/plugins")
if status != 200:
    fail(f"plugins HTTP {status}: {plugins}")
packs = ((plugins.get("data") or plugins).get("packs") or [])
pack = next((item for item in packs if item.get("id") == PACK), None)
if not pack:
    fail(f"pack {PACK} not installed")
phase = (pack.get("startup") or {}).get("phase")
if pack.get("version") != EXPECT or phase != "ready":
    fail(f"pack version/phase want {EXPECT}/ready got {pack.get('version')}/{phase}")
ok(f"plugin {EXPECT} ready")

status, models = call("GET", "/v1/models")
if status != 200:
    fail(f"models HTTP {status}: {models}")
rows = (models.get("data") or []) if isinstance(models, dict) else []
owned = [row for row in rows if row.get("owned_by") == PROVIDER]
chat_models = [
    row["id"]
    for row in owned
    if row.get("id") and row.get("kind", "chat") != "image"
]
if not chat_models:
    fail("no halo-cursor chat models in /v1/models")
if "auto" not in chat_models:
    fail(f"auto missing from halo-cursor catalog: {chat_models[:12]}")
ok(f"/v1/models has {len(owned)} halo-cursor models; auto present")

refresh = None
for attempt in range(3):
    status, refresh = call(
        "POST", "/api/models/refresh", {"provider": PROVIDER, "force": True}, timeout=90
    )
    if status != 200 or not isinstance(refresh, dict):
        if attempt == 2:
            fail(f"models.refresh HTTP {status}")
        time.sleep(1.5)
        continue
    refresh_data = refresh.get("data") or refresh
    failed = refresh_data.get("failed")
    if failed or refresh_data.get("error"):
        if attempt == 2:
            fail(f"models.refresh reported an upstream failure: {failed or refresh_data.get('error')}")
        time.sleep(1.5)
        continue
    rows = refresh_data.get("results") or []
    if rows and not any(
        row.get("provider") == PROVIDER and row.get("status") in {"refreshed", "unchanged"}
        for row in rows
        if isinstance(row, dict)
    ):
        if attempt == 2:
            fail("models.refresh did not refresh halo-cursor")
        time.sleep(1.5)
        continue
    break
ok("models.refresh completed")

status, accounts = call("GET", "/api/accounts?includeHidden=true")
if status != 200:
    fail(f"accounts HTTP {status}: {accounts}")
account = next(
    (
        item
        for item in ((accounts.get("data") or accounts).get("accounts") or [])
        if item.get("provider") == PROVIDER and item.get("enabled")
    ),
    None,
)
if not account:
    fail("no enabled halo-cursor account")
account_id = account["id"]
ok(f"enabled {PROVIDER} account found")


# ---------------------------------------------------------------------------
# Settings: the native section must run with generation-level continuation
# turned off, so a repaired cut cannot be mistaken for one healthy connection.
# ---------------------------------------------------------------------------
def settings_row():
    status, body = call("GET", "/api/plugins/provider-settings")
    if status != 200:
        fail(f"provider-settings HTTP {status}: {body}")
    data = body.get("data") or body
    row = next(
        (item for item in data.get("settings") or [] if item.get("provider") == PROVIDER),
        None,
    )
    if not row:
        fail(f"provider-settings has no {PROVIDER} row")
    return row


def set_setting(key_name, value, expect):
    row = settings_row()
    status, body = call(
        "PATCH",
        "/api/plugins/provider-settings",
        {"provider": PROVIDER, "revision": row["revision"], "values": {key_name: value}},
    )
    if status != 200:
        fail(f"PATCH provider-settings HTTP {status}: {str(body)[:300]}")
    after = settings_row()
    effective = (after.get("effective") or {}).get(key_name)
    if effective != expect:
        fail(f"setting {key_name} want {expect!r} got {effective!r}")
    return effective


# ---------------------------------------------------------------------------
# Usage snapshot (quota accounting only). The request diagnostics do NOT travel
# here: host session storage is not shared between two dispatches, so a later
# usage.query only ever sees its own (empty) ring. Each request publishes its
# record as an SSE comment instead, which read_sse() picks up (see C-09).
# ---------------------------------------------------------------------------
def usage_row():
    status, snap = call("GET", "/api/accounts/usage/snapshot")
    if status != 200:
        return {}, {}
    data = snap.get("data") or snap
    results = data.get("results") or []
    if isinstance(results, dict):
        row = results.get(account_id) or {}
    else:
        row = next((item for item in results if item.get("id") == account_id), {}) or {}
    usage = row.get("usage") if isinstance(row.get("usage"), dict) else row
    return row, (usage if isinstance(usage, dict) else row)




usage_ok = False
last = None
status, usage_start = call(
    "POST",
    "/api/accounts/usage/start",
    {"accountIds": [account_id]},
)
if status != 200:
    fail(f"usage.start HTTP {status}: {usage_start}")

for _ in range(40):
    status, snap = call("GET", "/api/accounts/usage/snapshot")
    if status != 200:
        time.sleep(0.5)
        continue
    data = snap.get("data") or snap
    results = data.get("results") or []
    if isinstance(results, dict):
        row = results.get(account_id) or {}
    else:
        row = next((item for item in results if item.get("id") == account_id), {}) or {}
    usage = row.get("usage") if isinstance(row.get("usage"), dict) else row
    last = usage if isinstance(usage, dict) else row
    if row and not row.get("error") and isinstance(last, dict) and (
        last.get("windows") or last.get("credits")
    ):
        usage_ok = True
        break
    queries = data.get("queries") or []
    active = next((q for q in queries if q.get("id") == account_id), None)
    if active and active.get("error"):
        fail(f"usage query error: {active.get('error')}")
    if active and active.get("status") in {"queued", "running", None}:
        time.sleep(0.5)
        continue
    time.sleep(0.5)
if not usage_ok:
    fail(f"usage snapshot empty/failed: {json.dumps(last, ensure_ascii=False)[:300]}")
ok(
    f"usage available={last.get('available')} windows={len(last.get('windows') or [])} "
    f"credits={bool(last.get('credits'))}"
)
# The diagnostics channel is asserted on the first real request below, because it
# rides on that request's own stream.


# ---------------------------------------------------------------------------
# Chat helpers.
# ---------------------------------------------------------------------------
def chat(prompt, timeout, strict=True):
    status, outcome = call(
        "POST",
        "/v1/chat/completions",
        {
            "model": CHAT_MODEL,
            "accountId": account_id,
            "stream": True,
            "messages": [{"role": "user", "content": prompt}],
        },
        timeout=timeout,
        stream=True,
        strict=strict,
    )
    healthy = (
        status == 200
        and outcome.get("done")
        and outcome.get("finish") in {"stop", "length"}
        and outcome.get("chars")
    )
    if not healthy and strict:
        if status != 200:
            fail(f"chat HTTP {status}: {outcome}")
        fail(f"incomplete chat stream: {outcome}")
    return outcome


def host_entry(started_at, strict=True):
    """The host's own record of one request, including its retry count."""
    deadline = time.monotonic() + 30
    last_entries = []
    while time.monotonic() < deadline:
        status, stats = call("GET", "/api/stats/requests?limit=80")
        if status != 200:
            fail(f"stats.requests HTTP {status}")
        entries = ((stats.get("data") or stats).get("entries") or [])
        last_entries = [
            item
            for item in entries
            if item.get("ts", 0) >= started_at - 2000
            and (item.get("clientEvidence") or {}).get("userAgent") == CLIENT_UA
        ]
        recent = next(
            (
                item
                for item in last_entries
                if item.get("provider") == PROVIDER and item.get("accountId") == account_id
            ),
            None,
        )
        if recent:
            # Statistics rows are created before they are finalised: status 0/None
            # means the host is still finishing, so keep polling until the deadline.
            if recent.get("status") in (0, None):
                time.sleep(0.5)
                continue
            if recent.get("providerLabel") != "Halo Cursor" or recent.get("status") != 200:
                if strict:
                    fail(
                        f"smoke halo-cursor request status={recent.get('status')!r} "
                        f"label={recent.get('providerLabel')!r}"
                    )
                return recent
            client = (recent.get("client") or "").lower()
            client_label = recent.get("clientLabel") or ""
            if client != "cursor" and "cursor" not in client_label.lower():
                fail(f"client not matched as Cursor: {client!r} / {client_label!r}")
            return recent
        time.sleep(0.5)
    summary = [
        f"{item.get('provider')}:{item.get('status')}:{item.get('model')}"
        for item in last_entries[:8]
    ]
    fail(f"{CHAT_MODEL} did not route to the selected Halo Cursor account; seen={summary}")


def record_of(outcome):
    """The diagnostics record the request itself carried, or a hard failure."""
    record = outcome.get("diagnostics")
    if not isinstance(record, dict):
        fail("the request stream carried no halo-cursor diagnostics comment")
    return record


# ---------------------------------------------------------------------------
# Short request.
# ---------------------------------------------------------------------------
chat_started_at = int(time.time() * 1000)
short = chat("只回：ready", timeout=180)
short_entry = host_entry(chat_started_at)
ok(f"short {CHAT_MODEL} chat, TTFT={short['first_content']:.2f}s, {short['events']} content deltas")
if short_entry.get("attempts", 1) != 1:
    fail(f"host retried the short request {short_entry.get('attempts')} times")
ok("short request had no host-side retry")
short_record = record_of(short)
if short_record.get("attempts") != 1 or short_record.get("continues") != 0:
    fail(f"short request diagnostics: {short_record}")
if short_record.get("outcome") != "finished" or short_record.get("partial"):
    fail(f"short request did not finish cleanly: {short_record}")
ok(
    f"wire diagnostics: attempts={short_record['attempts']} continues={short_record['continues']} "
    f"endReason={short_record['endReason']!r} headMs={short_record.get('headMs')}"
)


# ---------------------------------------------------------------------------
# Native long stream: continuation disabled, one upstream connection expected.
# ---------------------------------------------------------------------------
print("\n=== native long stream (continuation disabled) ===")
set_setting("maxStreamContinues", 0, 0)
ok("maxStreamContinues=0 for the native section")

target_chars = max(1200, int(max(NATIVE_DURATIONS or [10]) * 90))
prompt = (
    f"用中文写一篇约{target_chars}字的文章，主题是流式 API 的可靠性："
    "覆盖请求验证、首包、分帧、心跳、结束事件与超时，分小节展开；"
    "写到目标篇幅附近后立即总结并结束，不要续写额外章节。"
)
native_failures = []
native_unmet = []
for target in NATIVE_DURATIONS:
    print(f"\n-- native target {target:.0f}s --")
    started_at = int(time.time() * 1000)
    outcome = chat(prompt, timeout=max(360, int(target) + 420), strict=False)
    entry = host_entry(started_at, strict=False)
    record = record_of(outcome)
    span = outcome.get("content_span", 0.0)
    error = outcome.get("error")
    healthy = (
        not error
        and bool(outcome.get("done"))
        and outcome.get("finish") in {"stop", "length"}
        and bool(outcome.get("chars"))
    )
    print(
        f"   client span {span:.1f}s, {outcome.get('events', 0)} deltas, "
        f"{outcome.get('chars', 0)} chars, healthy={healthy}; "
        f"plugin attempts={record.get('attempts')} continues={record.get('continues')} "
        f"endReason={record.get('endReason')!r}; host attempts={entry.get('attempts')}"
    )
    if record.get("attempts") != 1:
        native_failures.append(
            f"{target:.0f}s: plugin opened {record.get('attempts')} upstream attempts"
        )
        continue
    if record.get("continues") != 0:
        native_failures.append(
            f"{target:.0f}s: {record.get('continues')} continuation(s) - the client stream "
            "was repaired, not served by one connection"
        )
        continue
    if entry.get("attempts", 1) != 1:
        native_failures.append(
            f"{target:.0f}s: host retried the request {entry.get('attempts')} times"
        )
        continue
    if healthy:
        if record.get("partial"):
            native_failures.append(f"{target:.0f}s: plugin recorded a partial reply")
            continue
        if record.get("endReason") != "end_frame":
            native_failures.append(f"{target:.0f}s: unexpected endReason={record.get('endReason')!r}")
            continue
        if span < target:
            # The model can simply finish early. That is an unmet target, not a
            # transport failure, and it must not be reported as a healthy long run.
            native_unmet.append(f"{target:.0f}s (finished early, span {span:.1f}s)")
            SUMMARY.append(("native", f"{target:.0f}s", f"UNMET {span:.1f}s", record, entry))
            warn(
                f"native {target:.0f}s target not reached: the model ended after {span:.1f}s "
                f"(finish={outcome.get('finish')}, deltas={outcome.get('events', 0)}) - "
                "counted as unmet, not as a transport failure"
            )
            continue
        SUMMARY.append(("native", f"{target:.0f}s", f"PASS {span:.1f}s", record, entry))
        ok(f"native {target:.0f}s target reached on one upstream connection ({span:.1f}s)")
        continue
    # Not healthy. One attempt and zero continuations means the plugin did its
    # job and the upstream ended the connection; that is an unmet target caused
    # by the third-party connection lifetime, and it must never be reported as a
    # plugin fix or as a healthy native long stream.
    reason = error or f"finish={outcome.get('finish')!r}"
    native_unmet.append(f"{target:.0f}s (endReason={record.get('endReason')!r}, span {span:.1f}s)")
    SUMMARY.append(("native", f"{target:.0f}s", f"CUT {span:.1f}s", record, entry))
    warn(
        f"native {target:.0f}s target NOT reached: the upstream ended the single "
        f"connection after {span:.1f}s of output ({reason}); one upstream attempt, no "
        "continuation and no plugin timeout, so this is the third-party connection "
        "lifetime, not a plugin defect"
    )

if native_failures:
    set_setting("maxStreamContinues", 2, 2)
    fail("native long stream: " + "; ".join(native_failures))
if NATIVE_DURATIONS:
    ok("native long stream: every target used one upstream attempt and no continuation")
else:
    warn(
        "native long stream section skipped: HALO_CURSOR_NATIVE_DURATIONS is empty, so the "
        "single-connection claim is NOT covered by this run"
    )


# ---------------------------------------------------------------------------
# Generation-level continuation: enabled, and reported honestly.
# ---------------------------------------------------------------------------
print("\n=== generation-level continuation (enabled) ===")
# The budget is set to the largest value the settings schema allows, so that the
# budget itself is never the limiter in this section: what is measured is whether
# a real cut is repaired. The default (2) is covered by the integration tests and
# is deliberately not used here, because with a ~30 s upstream connection lifetime
# three attempts cannot finish a multi-thousand-character reply.
set_setting("maxStreamContinues", 5, 5)
ok("maxStreamContinues=5 for the continuation section")
continuation_prompt = (
    "用中文写一篇约4000字的说明，主题是流式 API 的生成级续接："
    "覆盖断流判定、上下文折叠、重复正文裁剪、恢复预算与退避，分小节展开；"
    "写到目标篇幅附近后立即总结并结束，不要续写额外章节。"
)
started_at = int(time.time() * 1000)
outcome = chat(
    continuation_prompt, timeout=max(420, int(CONTINUATION_SECONDS) + 420), strict=False
)
entry = host_entry(started_at, strict=False)
record = record_of(outcome)
continues = record.get("continues") or 0
partial = bool(record.get("partial"))
healthy = (
    not outcome.get("error")
    and bool(outcome.get("done"))
    and outcome.get("finish") in {"stop", "length"}
    and bool(outcome.get("chars"))
)
span = outcome.get("content_span", 0.0)
print(
    f"   client span {span:.1f}s, {outcome['events']} deltas, {outcome.get('chars', 0)} chars, "
    f"healthy={healthy}; plugin attempts={record.get('attempts')} continues={continues} "
    f"partial={partial} endReason={record.get('endReason')!r}"
)
# Restore the historical default before any assertion can abort the run, so a
# failed section never leaves the host configured for the test's budget.
set_setting("maxStreamContinues", 2, 2)
ok("maxStreamContinues restored to 2 after the continuation section")
continuation_unmet = []
if healthy and continues >= 1 and not partial:
    ok(
        f"a real cut was repaired by {continues} generation-level continuation(s); "
        f"attempts={record.get('attempts')} endReason={record.get('endReason')!r}"
    )
    SUMMARY.append(("continuation", "enabled", f"repaired x{continues}", record, entry))
elif healthy and not partial:
    warn(
        "no continuation was needed in this run, so real-environment recovery was NOT "
        "exercised; the deterministic cover is tests/forward-wasm.mjs (EOF continuation, "
        "transport cut, stream idle, tool-batch semantics)"
    )
    SUMMARY.append(("continuation", "enabled", "not-needed", record, entry))
else:
    # The budget was the schema maximum, so an unfinished reply here means the
    # upstream cut every single attempt. It is reported as an incomplete
    # verification with the budget that was spent - never as a pass, and never as
    # a plugin defect without evidence.
    reason = outcome.get("error") or f"finish={outcome.get('finish')!r}"
    continuation_unmet.append(
        f"partial reply after {record.get('attempts')} attempts / {continues} continuation(s)"
    )
    SUMMARY.append(("continuation", "enabled", f"PARTIAL x{continues}", record, entry))
    warn(
        f"continuation section ended incomplete: {reason}; the reply is reported as partial "
        f"(attempts={record.get('attempts')}, continues={continues}, budget=5), so recovery was "
        "exercised but could not finish the reply"
    )

print("\n=== summary ===")
for section, target, verdict, record, entry in SUMMARY:
    print(
        f"{section:<13} {target:<8} {verdict:<14} plugin attempts={record.get('attempts')} "
        f"continues={record.get('continues')} heartbeats={record.get('heartbeats')} "
        f"endReason={record.get('endReason')!r} host attempts={entry.get('attempts')}"
    )
if native_unmet or continuation_unmet:
    if native_unmet:
        print(
            "\nSMOKE INCOMPLETE: native single-connection long stream is NOT verified for "
            + ", ".join(native_unmet)
            + ". See the summary for early completions and interrupted streams.",
            file=sys.stderr,
        )
    if continuation_unmet:
        print(
            "\nSMOKE INCOMPLETE: generation-level continuation is NOT verified to completion: "
            + ", ".join(continuation_unmet)
            + ". The budget was the schema maximum; the upstream cut every attempt.",
            file=sys.stderr,
        )
    print("Every other section passed.", file=sys.stderr)
    raise SystemExit(3)
print("\nSMOKE PASS")
PY
