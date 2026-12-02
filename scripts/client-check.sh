#!/usr/bin/env bash
# Real client acceptance for the Halo Cursor provider plugin.
#
# Requirement (production plan §5): a real OpenAI-compatible coding client must be
# able to do ordinary work through the plugin, not just single chat calls. This
# script drives OpenCode (an unmodified third-party client) against the local
# Agent2API host in an isolated directory, and scores TASKS, not HTTP requests:
# every task writes or runs something that is then checked on disk.
#
# Tasks: plain question, long prose, long code, create a file, modify a file,
# multi-file change, run a test command, read the result and repair, a second
# round in the same session, and a user cancel.
#
# Nothing outside the work directory is touched. Prompts are short and contain no
# account data. Logs hold only the client's stdout, which is the assistant reply.
#
# Usage:
#   ./scripts/client-check.sh
#   HALO_CURSOR_CLIENT_MODEL=agent2api/cursor/auto ./scripts/client-check.sh
#   HALO_CURSOR_CLIENT_WORKDIR=/tmp/halo-client-check ./scripts/client-check.sh
#
# Exit codes: 0 all tasks passed, 1 a task failed, 2 setup failed.

set -u

HOST="${AGENT2API_HOST:-http://127.0.0.1:3065}"
MODEL="${HALO_CURSOR_CLIENT_MODEL:-agent2api/cursor/auto}"
PROVIDER="${HALO_CURSOR_CLIENT_PROVIDER:-agent2api}"
OPENCODE="${HALO_CURSOR_OPENCODE:-$HOME/.opencode/bin/opencode}"
WORKDIR="${HALO_CURSOR_CLIENT_WORKDIR:-}"
TASK_TIMEOUT="${HALO_CURSOR_CLIENT_TASK_TIMEOUT:-300}"

fail() { echo "FAIL: $*" >&2; exit 2; }

[ -x "$OPENCODE" ] || fail "opencode not found at $OPENCODE"
command -v node >/dev/null || fail "node is required"

KEY="${AGENT2API_API_KEY:-}"
if [ -z "$KEY" ]; then
  KEY="$(python3 - <<'PY'
import pathlib, re
home = pathlib.Path.home()
try:
    text = (home / ".dsh" / ".credentials.yaml").read_text()
    print(re.search(r"AGENT2API_API_KEY:\s*\"?([^\"\s]+)", text).group(1))
except Exception:
    pass
PY
)"
fi
[ -n "$KEY" ] || fail "set AGENT2API_API_KEY or ~/.dsh/.credentials.yaml"
export AGENT2API_API_KEY="$KEY"

if [ -z "$WORKDIR" ]; then
  WORKDIR="$(mktemp -d /tmp/halo-client-XXXXXX)"
else
  mkdir -p "$WORKDIR"
fi
cd "$WORKDIR" || fail "cannot enter $WORKDIR"

cat > opencode.json <<JSON
{
  "\$schema": "https://opencode.ai/config.json",
  "provider": {
    "$PROVIDER": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Agent2API",
      "options": {"baseURL": "$HOST/v1", "apiKey": "{env:AGENT2API_API_KEY}"},
      "models": {"cursor/auto": {"name": "cursor/auto"}}
    }
  },
  "model": "$MODEL"
}
JSON

PASS=0
FAILED=0
SKIPPED=0
ROWS=()

record() { ROWS+=("$(printf '%-34s %-8s %s' "$1" "$2" "$3")"); }
pass() { PASS=$((PASS + 1)); record "$1" PASS "$2"; echo "PASS  $1  $2"; }
nope() { FAILED=$((FAILED + 1)); record "$1" FAIL "$2"; echo "FAIL  $1  $2"; }
skip() { SKIPPED=$((SKIPPED + 1)); record "$1" SKIP "$2"; echo "SKIP  $1  $2"; }

# run NAME PROMPT -- runs one client turn, prints nothing, leaves output in
# $WORKDIR/.logs/NAME.log. Returns the client exit code.
run() {
  local name="$1" prompt="$2" extra="${3:-}"
  mkdir -p "$WORKDIR/.logs"
  # shellcheck disable=SC2086
  timeout "$TASK_TIMEOUT" "$OPENCODE" run --auto $extra -m "$MODEL" "$prompt" \
    >"$WORKDIR/.logs/$name.log" 2>&1
  return $?
}

chars() { wc -c <"$WORKDIR/.logs/$1.log" | tr -d ' '; }

echo "host    : $HOST"
echo "model   : $MODEL"
echo "client  : $("$OPENCODE" --version 2>/dev/null | tail -1)"
echo "workdir : $WORKDIR"
echo

# 1. plain question -----------------------------------------------------------
if run qa "用一句话解释 TCP 三次握手。"; then
  size=$(chars qa)
  if [ "$size" -gt 40 ]; then pass "plain question" "reply bytes=$size"; else nope "plain question" "reply bytes=$size"; fi
else
  nope "plain question" "client exit $?"
fi

# 2. long prose (a reply that needs more than one upstream connection) --------
if run prose "写一篇约1200字的中文说明，主题是日志分级；分小节展开，写完后立即结束。"; then
  size=$(chars prose)
  if [ "$size" -gt 3000 ]; then pass "long prose" "reply bytes=$size"; else nope "long prose" "reply bytes=$size"; fi
else
  nope "long prose" "client exit $?"
fi

# 3. long code ---------------------------------------------------------------
if run code "写一个 Node 脚本 fib.js，打印前 20 个斐波那契数，每行一个。写完后立即结束。"; then
  if [ -s fib.js ] && node fib.js 2>/dev/null | wc -l | grep -qx ' *20'; then
    pass "long code" "fib.js prints 20 lines"
  else
    nope "long code" "fib.js missing or wrong output"
  fi
else
  nope "long code" "client exit $?"
fi

# 4. create a file -----------------------------------------------------------
if run create "在这个目录创建 notes.md，内容为三行：第一行 alpha，第二行 beta，第三行 gamma。不要改动其他文件。"; then
  if [ -s notes.md ] && grep -qx 'alpha' notes.md && grep -qx 'gamma' notes.md; then
    pass "create a file" "notes.md has alpha..gamma"
  else
    nope "create a file" "notes.md missing or incomplete"
  fi
else
  nope "create a file" "client exit $?"
fi

# 5. modify a file -----------------------------------------------------------
if run modify "把 notes.md 的第二行 beta 改成 beta-updated，其他行保持原样。"; then
  if grep -qx 'beta-updated' notes.md && grep -qx 'alpha' notes.md; then
    pass "modify a file" "second line replaced"
  else
    nope "modify a file" "second line not replaced"
  fi
else
  nope "modify a file" "client exit $?"
fi

# 6. multi-file change -------------------------------------------------------
if run multi "创建 math.js（CommonJS 导出 add 函数）和 main.js（require math.js，打印 add(2,3) 的结果），然后运行 node main.js 确认输出 5。"; then
  if [ -s math.js ] && [ -s main.js ] && [ "$(node main.js 2>/dev/null | tr -d '[:space:]')" = "5" ]; then
    pass "multi-file change" "main.js prints 5"
  else
    nope "multi-file change" "math.js/main.js wrong or not linked"
  fi
else
  nope "multi-file change" "client exit $?"
fi

# 7. run a test command and read the result ----------------------------------
if run testrun "创建 test/math.test.mjs，用 node:test 测试 math.js 的 add(2,3) 等于 5，然后运行 node --test test/，并告诉我结果。"; then
  if [ -s test/math.test.mjs ] && node --test test/ >/dev/null 2>&1; then
    pass "run tests and read result" "node --test passes"
  else
    nope "run tests and read result" "test file missing or suite red"
  fi
else
  nope "run tests and read result" "client exit $?"
fi

# 8. repair a failing test ---------------------------------------------------
cat > math.js <<'JS'
function add(a, b) {
  return a - b
}
module.exports = { add }
JS
if run repair "运行 node --test test/ 看失败原因，然后修复 math.js 让测试通过，最后再运行一次确认。"; then
  if node --test test/ >/dev/null 2>&1; then
    pass "repair after a failing test" "suite green after fix"
  else
    nope "repair after a failing test" "suite still red"
  fi
else
  nope "repair after a failing test" "client exit $?"
fi

# 9. second round in the same session ---------------------------------------
if run round2 "在 math.js 里再加一个 multiply 函数，并在 test/math.test.mjs 里补一个用例，然后运行 node --test test/ 确认全绿。" --continue; then
  if node --test test/ >/dev/null 2>&1 && grep -q multiply math.js; then
    pass "second tool round in one session" "multiply added, suite green"
  else
    nope "second tool round in one session" "multiply missing or suite red"
  fi
else
  nope "second tool round in one session" "client exit $?"
fi

# 10. user cancel ------------------------------------------------------------
mkdir -p "$WORKDIR/.logs"
( timeout "$TASK_TIMEOUT" "$OPENCODE" run --auto -m "$MODEL" \
    "写一份约3000字的中文报告，主题是流式接口的超时设计，分十个小节逐节展开。" \
    >"$WORKDIR/.logs/cancel.log" 2>&1 & echo $! >"$WORKDIR/.logs/cancel.pid" ; wait ) &
CANCEL_GROUP=$!
sleep 12
CANCEL_PID="$(cat "$WORKDIR/.logs/cancel.pid" 2>/dev/null || true)"
if [ -n "$CANCEL_PID" ] && kill -0 "$CANCEL_PID" 2>/dev/null; then
  kill -TERM "$CANCEL_PID" 2>/dev/null || true
  sleep 2
  kill -KILL "$CANCEL_PID" 2>/dev/null || true
  wait "$CANCEL_GROUP" 2>/dev/null || true
  if run aftercancel "只回复两个字：正常"; then
    pass "user cancel leaves the provider usable" "next turn served"
  else
    nope "user cancel leaves the provider usable" "next turn failed"
  fi
else
  wait "$CANCEL_GROUP" 2>/dev/null || true
  skip "user cancel leaves the provider usable" "the reply ended before the cancel"
fi

echo
echo "=== client task summary ==="
for row in "${ROWS[@]}"; do echo "  $row"; done
echo
echo "tasks: $PASS passed, $FAILED failed, $SKIPPED skipped (workdir $WORKDIR)"
if [ "$FAILED" -gt 0 ]; then
  echo "CLIENT FAIL"
  exit 1
fi
echo "CLIENT PASS"
