#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
export HALO_CURSOR_EXPECTED_VERSION="${HALO_CURSOR_EXPECTED_VERSION:-$VERSION}"
export AGENT2API_HOST="${AGENT2API_HOST:-http://127.0.0.1:3065}"

# Native single-connection acceptance (requirement m10210 §3 / m10246 §2-§5).
#
# Generation-level continuation is turned OFF for the whole run, so a repaired
# cut can never be mistaken for one healthy upstream connection. Each target
# duration is attempted several times; a run only counts as PASS when the
# plugin opened exactly one upstream attempt, continued zero times, the host
# retried zero times, the stream ended on the protocol end frame, nothing was
# recorded as partial, and the visible output actually spanned the target.
#
# A model that simply stops early is reported as EARLY (target not covered) and
# is neither a pass nor a transport failure.
export HALO_CURSOR_NATIVE_TARGETS="${HALO_CURSOR_NATIVE_TARGETS:-40 60 120 300}"
export HALO_CURSOR_NATIVE_REPEATS="${HALO_CURSOR_NATIVE_REPEATS:-3}"
export HALO_CURSOR_NATIVE_MODEL="${HALO_CURSOR_NATIVE_MODEL:-claude-opus-5-5}"
export HALO_CURSOR_NATIVE_LONG_TASK_CHARS="${HALO_CURSOR_NATIVE_LONG_TASK_CHARS:-4500}"

python3 - <<'PY'
import http.client, json, os, pathlib, sys, time, urllib.error, urllib.request

HOST = os.environ["AGENT2API_HOST"].rstrip("/")
EXPECT = os.environ["HALO_CURSOR_EXPECTED_VERSION"]
PROVIDER = "halo-cursor"
PACK = "agent2api-wasm-halo-cursor"
MODEL = os.environ["HALO_CURSOR_NATIVE_MODEL"]
TARGETS = [float(item) for item in os.environ["HALO_CURSOR_NATIVE_TARGETS"].split()]
REPEATS = int(os.environ["HALO_CURSOR_NATIVE_REPEATS"])
LONG_TASK_CHARS = int(os.environ["HALO_CURSOR_NATIVE_LONG_TASK_CHARS"])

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
    print("FAIL: set AGENT2API_API_KEY or ~/.agent2api/config.json apiKey", file=sys.stderr)
    raise SystemExit(2)

CLIENT_UA = os.environ.get(
    "HALO_CURSOR_SMOKE_UA",
    f"cursor-agent/2026.09.26 (Halo-Cursor-native-{os.getpid()}; darwin)",
)
H = {
    "Authorization": f"Bearer {key}",
    "Content-Type": "application/json",
    "User-Agent": CLIENT_UA,
}


def fail(msg):
    print(f"FAIL: {msg}", file=sys.stderr)
    raise SystemExit(1)


def ok(msg):
    print(f"OK: {msg}")


def warn(msg):
    print(f"WARN: {msg}", file=sys.stderr)


def call(method, path, body=None, timeout=120, stream=False, strict=True):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(f"{HOST}{path}", data=data, headers=H, method=method)
    started = time.monotonic()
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
    """Collect deltas, finish reason and the plugin's own diagnostics comment."""
    outcome = {} if outcome is None else outcome
    outcome.update({"chars": 0, "events": 0, "first_content": None, "finish": None,
                    "done": False, "text": [], "content_span": 0.0})
    data = []
    event = ""
    last_content = None
    last_progress = started
    for raw in response:
        now = time.monotonic()
        if now - last_progress >= 20:
            print(
                f"PROGRESS: {now - started:.1f}s, {outcome['events']} content deltas, "
                f"{outcome['chars']} chars",
                file=sys.stderr,
                flush=True,
            )
            last_progress = now
        line = raw.decode("utf-8").rstrip("\r\n")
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
                finish = choice.get("finish_reason") or None
                if isinstance(text, str) and text:
                    if outcome["finish"] is not None:
                        raise ValueError("content after finish_reason")
                    last_content = time.monotonic() - started
                    if outcome["first_content"] is None:
                        outcome["first_content"] = last_content
                    outcome["chars"] += len(text)
                    outcome["events"] += 1
                    outcome["text"].append(text)
                    outcome["content_span"] = last_content - outcome["first_content"]
                if finish:
                    if outcome["finish"] is not None:
                        raise ValueError("repeated finish_reason")
                    outcome["finish"] = finish
    if outcome["first_content"] is not None:
        outcome["content_span"] = last_content - outcome["first_content"]
    return outcome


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


def host_entry(started_at):
    """The host's own record for one request, including its retry count."""
    deadline = time.monotonic() + 45
    seen = []
    while time.monotonic() < deadline:
        status, stats = call("GET", "/api/stats/requests?limit=100")
        if status != 200:
            fail(f"stats.requests HTTP {status}")
        entries = ((stats.get("data") or stats).get("entries") or [])
        seen = [
            item
            for item in entries
            if item.get("ts", 0) >= started_at - 2000
            and (item.get("clientEvidence") or {}).get("userAgent") == CLIENT_UA
            and item.get("provider") == PROVIDER
        ]
        recent = seen[0] if seen else None
        if recent:
            if recent.get("status") in (0, None):
                time.sleep(0.5)
                continue
            return recent
        time.sleep(0.5)
    fail("the host recorded no request for this run: " + json.dumps(seen[:3], ensure_ascii=False)[:300])


def record_of(outcome):
    record = outcome.get("diagnostics")
    if not isinstance(record, dict):
        fail("the request stream carried no halo-cursor diagnostics comment")
    return record


def chat(prompt, timeout):
    status, outcome = call(
        "POST",
        "/v1/chat/completions",
        {
            "model": MODEL,
            "accountId": account_id,
            "stream": True,
            "messages": [{"role": "user", "content": prompt}],
        },
        timeout=timeout,
        stream=True,
        strict=False,
    )
    outcome["status"] = status
    return outcome


# ---------------------------------------------------------------------------
# Preflight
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
ok("enabled halo-cursor account found")

# Continuation OFF for the whole native section.
original_continues = settings_row()["effective"]["maxStreamContinues"]
set_setting("maxStreamContinues", 0, 0)
ok("maxStreamContinues=0 (generation-level continuation disabled)")

print(f"\nmodel={MODEL} targets={TARGETS} repeats={REPEATS}")


def judge(target, outcome, entry):
    """Apply the acceptance rule to one run and return a (verdict, note) pair."""
    record = record_of(outcome)
    attempt = (record.get("attemptDetails") or [{}])[0]
    healthy = (
        not outcome.get("error")
        and bool(outcome.get("done"))
        and outcome.get("finish") in {"stop", "length"}
        and bool(outcome.get("chars"))
    )
    facts = (
        f"span={outcome.get('content_span', 0.0):.1f}s "
        f"attemptMs={attempt.get('ms')} headMs={record.get('headMs')} "
        f"chars={outcome.get('chars', 0)} deltas={outcome.get('events', 0)} "
        f"finish={outcome.get('finish')!r} "
        f"pluginAttempts={record.get('attempts')} continues={record.get('continues')} "
        f"endReason={record.get('endReason')!r} partial={record.get('partial')} "
        f"hostAttempts={entry.get('attempts')} status={outcome.get('status')}"
    )
    if record.get("attempts") != 1:
        return "FAIL", facts + " -> the plugin opened more than one upstream attempt"
    if record.get("continues") != 0:
        return "FAIL", facts + " -> the client stream was repaired by a continuation"
    if entry.get("attempts", 1) != 1:
        return "FAIL", facts + " -> the host retried the request"
    if record.get("partial"):
        return "FAIL", facts + " -> the plugin recorded a partial reply"
    if not healthy:
        reason = outcome.get("error") or f"finish={outcome.get('finish')!r}"
        return "CUT", facts + f" -> upstream ended the connection ({reason})"
    if record.get("endReason") != "end_frame":
        return "CUT", facts + f" -> ended without the protocol end frame"
    # The target is how long the *upstream connection* stayed alive, so the
    # measure is the attempt's own wall time (connect + first byte + streaming),
    # not the visible content span, which excludes the first-token wait. A model
    # that answers quickly and stops is EARLY: it did not cover the target, and
    # that is neither a pass nor a transport failure.
    attempt_ms = attempt.get("ms") or 0
    if attempt_ms < target * 1000:
        return "EARLY", facts + f" -> the model finished after {attempt_ms / 1000:.1f}s of one connection"
    return "PASS", facts


results = []
print("\n=== native single-connection long stream (continuation disabled) ===")
for target in TARGETS:
    # Ask for enough prose that the model is still generating when the target
    # span is reached; the requested length is only a hint, never a criterion.
    # Measured sustained rate is ~140 characters per second and this model
    # overshoots a bare length hint by roughly 2x, so the hint is scaled to
    # land above the target without wasting minutes on a 40 s target.
    chars = max(2500, int(target * 70))
    prompt = (
        f"用中文写一篇约{chars}字的技术长文，主题是分布式数据库的设计与实现："
        "覆盖存储引擎、LSM 树、WAL、事务隔离、两阶段提交、Raft 复制、一致性读与故障恢复；"
        "关键设计要点请配简短的 Rust 代码片段说明；"
        f"连续写作，不要提前收尾，写满约{chars}字后在末尾用一句话总结并结束。"
    )
    for run in range(1, REPEATS + 1):
        print(f"\n-- target {target:.0f}s run {run}/{REPEATS} --", flush=True)
        started_at = int(time.time() * 1000)
        outcome = chat(prompt, timeout=max(420, int(target) + 480))
        entry = host_entry(started_at)
        verdict, facts = judge(target, outcome, entry)
        print(f"   {verdict} {facts}")
        results.append({"target": target, "run": run, "verdict": verdict, "facts": facts})

print("\n=== long single-generation task (%d chars) ===" % LONG_TASK_CHARS)
long_prompt = (
    f"请一次性写一篇完整的中文长文，正文必须超过{LONG_TASK_CHARS}字（这是硬性篇幅要求，"
    "不足就是任务失败），主题是中国古代科技史：按朝代顺序分节，每节包含发明、人物、影响三部分；"
    "全文用 1. 2. 3. 这样的编号分节，每节不少于 600 字；"
    "不要中途停下，不要重复段落，不要提前收尾，写满篇幅后立即结束。"
)
long_results = []
for run in range(1, REPEATS + 1):
    print(f"\n-- long task run {run}/{REPEATS} --", flush=True)
    started_at = int(time.time() * 1000)
    outcome = chat(long_prompt, timeout=900)
    entry = host_entry(started_at)
    # The long task is judged on transport facts only (one attempt, no
    # continuation, end frame); its own acceptance criterion is the character
    # count below, not a derived span target.
    verdict, facts = judge(0.0, outcome, entry)
    text = "".join(outcome.get("text") or [])
    complete = len(text) >= LONG_TASK_CHARS
    print(
        f"   {verdict} {facts} textChars={len(text)} "
        f"meetsTargetChars={complete}"
    )
    if not complete and verdict == "PASS":
        verdict = "EARLY"
    long_results.append(
        {"run": run, "verdict": verdict, "chars": len(text), "facts": facts}
    )

# ---------------------------------------------------------------------------
# Restore the original setting before reporting.
# ---------------------------------------------------------------------------
set_setting("maxStreamContinues", original_continues, original_continues)
ok(f"maxStreamContinues restored to {original_continues}")

print("\n=== verdict ===")
by_target = {}
for item in results:
    by_target.setdefault(item["target"], []).append(item["verdict"])
failed = False
for target in TARGETS:
    verdicts = by_target.get(target, [])
    passed = verdicts.count("PASS")
    print(f"{target:.0f}s: {passed}/{len(verdicts)} PASS {verdicts}")
    if passed != len(verdicts):
        failed = True
long_pass = sum(1 for item in long_results if item["verdict"] == "PASS")
print(f"long {LONG_TASK_CHARS}-char task: {long_pass}/{len(long_results)} PASS")
if long_pass != len(long_results):
    failed = True

if failed:
    print("\nNATIVE ACCEPTANCE INCOMPLETE: at least one target was not covered by one "
          "healthy upstream connection.", file=sys.stderr)
    raise SystemExit(3)
print("\nNATIVE ACCEPTANCE PASS: every target ran on one upstream connection, "
      "with no continuation and no host retry.")
PY
