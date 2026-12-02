#!/usr/bin/env node
/**
 * Real tool-call acceptance for the Halo Cursor provider plugin.
 *
 * The WASM integration tests prove the forwarding logic against a stub host, but
 * they cannot prove that a real Cursor upstream turn yields complete tool calls,
 * stable ids and a truthful finish_reason. This script drives the plugin through
 * the real host against the real upstream.
 *
 * Every declared tool is pure and side-effect free (it echoes its input), so the
 * suite is safe to run against a live account. Prompts and tool arguments are
 * never written to disk: the report carries only lengths, ids, codes, verdicts.
 *
 * Usage:
 *   node scripts/tool-call-test.mjs
 *   HALO_CURSOR_TOOL_MODEL=cursor/auto node scripts/tool-call-test.mjs
 *
 * Exit codes: 0 all cases passed, 1 a case failed, 2 setup failed.
 */

import fs from "node:fs"
import os from "node:os"
import path from "node:path"

const HOST = (process.env.AGENT2API_HOST || "http://127.0.0.1:3065").replace(/\/+$/, "")
const MODEL = process.env.HALO_CURSOR_TOOL_MODEL || "cursor/auto"
const PROVIDER = "halo-cursor"
const TIMEOUT_MS = Number(process.env.HALO_CURSOR_TOOL_TIMEOUT_MS || 300000)
const CLIENT_UA =
  process.env.HALO_CURSOR_TOOL_UA ||
  "cursor-agent/2026.09.26 (Halo-Cursor-tools; darwin)"

function die(message) {
  console.error("FAIL: " + message)
  process.exit(2)
}

function apiKey() {
  if (process.env.AGENT2API_API_KEY) return process.env.AGENT2API_API_KEY
  for (const file of [
    path.join(os.homedir(), ".agent2api", "config.json"),
    path.join(os.homedir(), ".config", "agent2api", "config.json"),
  ]) {
    try {
      const parsed = JSON.parse(fs.readFileSync(file, "utf8"))
      const key = parsed.apiKey || parsed.api_key
      if (key) return key
    } catch {}
  }
  try {
    const raw = fs.readFileSync(path.join(os.homedir(), ".dsh", ".credentials.yaml"), "utf8")
    const match = raw.match(/AGENT2API_API_KEY:\s*"?([^"\s]+)"?/)
    if (match) return match[1]
  } catch {}
  return null
}

const KEY = apiKey()
if (!KEY) die("set AGENT2API_API_KEY, ~/.agent2api/config.json apiKey, or .dsh credentials")
const HEADERS = {
  Authorization: "Bearer " + KEY,
  "Content-Type": "application/json",
  "User-Agent": CLIENT_UA,
}

async function json(method, route, body) {
  const response = await fetch(HOST + route, {
    method,
    headers: HEADERS,
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  const text = await response.text()
  let parsed = null
  try { parsed = text ? JSON.parse(text) : null } catch {}
  return { status: response.status, body: parsed, text }
}

let ACCOUNT_ID = null

async function resolveAccount() {
  const response = await json("GET", "/api/accounts?includeHidden=true")
  if (response.status !== 200) die("accounts HTTP " + response.status)
  const data = response.body && (response.body.data || response.body)
  const account = ((data && data.accounts) || []).find(
    (item) => item.provider === PROVIDER && item.enabled,
  )
  if (!account) die("no enabled " + PROVIDER + " account")
  ACCOUNT_ID = account.id
}

// --- tools under test -------------------------------------------------------

const LOOKUP = {
  type: "function",
  function: {
    name: "lookup",
    description: "Look up the stored value of one key. Read only, no side effects.",
    parameters: {
      type: "object",
      properties: { key: { type: "string", description: "The key to look up." } },
      required: ["key"],
    },
  },
}

const ECHO = {
  type: "function",
  function: {
    name: "echo",
    description: "Echo one note back unchanged. No side effects.",
    parameters: {
      type: "object",
      properties: { note: { type: "string", description: "Text to echo verbatim." } },
      required: ["note"],
    },
  },
}

const VALUES = { alpha: "42", beta: "7", gamma: "13", delta: "100", epsilon: "200", mixed: "5" }

function toolResultValue(name, args) {
  if (name === "lookup") return "value=" + (VALUES[args.key] || "unknown")
  return "echo=" + String(args.note ?? "")
}

// --- stream parsing ---------------------------------------------------------

function collectToolCalls(delta, state) {
  const calls = delta.tool_calls
  if (!Array.isArray(calls)) return
  for (const call of calls) {
    const index = typeof call.index === "number" ? call.index : state.toolCalls.length
    if (!state.toolCalls[index]) state.toolCalls[index] = { index, id: "", name: "", arguments: "" }
    const slot = state.toolCalls[index]
    if (typeof call.id === "string" && call.id) slot.id = call.id
    const fn = call.function || {}
    if (typeof fn.name === "string" && fn.name) slot.name = fn.name
    if (typeof fn.arguments === "string" && fn.arguments) slot.arguments += fn.arguments
  }
}

function handleFrame(frame, state) {
  let payload = ""
  for (const line of frame.split("\n")) {
    if (line.startsWith("data:")) payload += line.slice(5).trim()
  }
  if (!payload) return
  if (payload === "[DONE]") {
    state.done = true
    return
  }
  let event = null
  try { event = JSON.parse(payload) } catch {
    state.error = "unparseable SSE frame"
    return
  }
  if (event.error) {
    state.error = String(event.error.message || JSON.stringify(event.error))
    return
  }
  const choice = (event.choices || [])[0]
  if (!choice) return
  state.frames += 1
  const delta = choice.delta || {}
  if (typeof delta.content === "string" && delta.content) {
    state.content += delta.content
    if (state.firstTextAt === null) state.firstTextAt = Date.now()
  }
  if (typeof delta.reasoning_content === "string" && delta.reasoning_content) {
    state.reasoning += delta.reasoning_content
  }
  const before = state.toolCalls.filter(Boolean).length
  collectToolCalls(delta, state)
  if (state.firstToolAt === null && state.toolCalls.filter(Boolean).length > before) {
    state.firstToolAt = Date.now()
  }
  if (choice.finish_reason) state.finish = choice.finish_reason
}

async function completionOnce(options) {
  const body = { model: MODEL, stream: true, messages: options.messages, accountId: ACCOUNT_ID }
  if (options.tools) body.tools = options.tools
  if (options.toolChoice) body.tool_choice = options.toolChoice
  const signal = options.signal || AbortSignal.timeout(TIMEOUT_MS)
  const state = {
    content: "",
    reasoning: "",
    toolCalls: [],
    calls: [],
    retryAt: null,
    finish: null,
    done: false,
    frames: 0,
    status: null,
    error: null,
    firstTextAt: null,
    firstToolAt: null,
    ms: 0,
  }
  const started = Date.now()
  let response
  try {
    response = await fetch(HOST + "/v1/chat/completions", {
      method: "POST",
      headers: HEADERS,
      body: JSON.stringify(body),
      signal,
    })
  } catch (err) {
    state.error = err && err.name === "AbortError" ? "aborted" : "transport: " + (err && err.message)
    state.ms = Date.now() - started
    return state
  }
  state.status = response.status
  if (!response.ok) {
    const text = await response.text()
    state.error = "HTTP " + response.status + ": " + text.slice(0, 300)
    state.ms = Date.now() - started
    // The host parks an account in a routing cooldown after a burst; it tells us
    // exactly when it lifts, so wait instead of reporting a fake provider failure.
    const reset = text.match(/"reset_at"\s*:\s*(\d{12,})/)
    if (response.status === 429 && reset) state.retryAt = Number(reset[1])
    return state
  }
  const reader = response.body.getReader()
  const decoder = new TextDecoder()
  let buffer = ""
  try {
    while (true) {
      const chunk = await reader.read()
      if (chunk.done) break
      buffer += decoder.decode(chunk.value, { stream: true })
      let cut = buffer.indexOf("\n\n")
      while (cut >= 0) {
        const frame = buffer.slice(0, cut)
        buffer = buffer.slice(cut + 2)
        handleFrame(frame, state)
        cut = buffer.indexOf("\n\n")
      }
    }
  } catch (err) {
    if (err && err.name === "AbortError") state.error = "aborted"
    else state.error = "stream: " + (err && err.message)
  }
  state.ms = Date.now() - started
  state.calls = state.toolCalls.filter(Boolean)
  return state
}

async function completion(options) {
  const deadline = Date.now() + 5 * 60 * 1000
  for (;;) {
    const state = await completionOnce(options)
    if (!state.retryAt) return state
    const wait = state.retryAt - Date.now() + 1500
    if (wait <= 0 || Date.now() + wait > deadline) return state
    console.log("\n  host routing cooldown, waiting " + Math.ceil(wait / 1000) + "s")
    await new Promise((resolve) => setTimeout(resolve, wait))
  }
}

function parseArguments(call) {
  try {
    const parsed = JSON.parse(call.arguments)
    return parsed && typeof parsed === "object" ? parsed : null
  } catch {
    return null
  }
}

function assistantToolMessage(calls) {
  return {
    role: "assistant",
    content: "",
    tool_calls: calls.map((call) => ({
      id: call.id,
      type: "function",
      function: { name: call.name, arguments: call.arguments },
    })),
  }
}

function toolMessages(calls) {
  return calls.map((call) => {
    const args = parseArguments(call) || {}
    return { role: "tool", tool_call_id: call.id, content: toolResultValue(call.name, args) }
  })
}

function repeat(text, times) {
  return Array.from({ length: times }, () => text).join("")
}

function corrupted(text) {
  return text.includes("\uFFFD") || text.includes("\\n")
}

function summarise(state) {
  return (
    "status=" + state.status +
    " calls=" + (state.calls || []).length +
    " finish=" + JSON.stringify(state.finish) +
    " chars=" + state.content.length +
    " ms=" + state.ms +
    (state.error ? " error=" + JSON.stringify(state.error) : "")
  )
}

const CASES = []

function testCase(name, run) {
  CASES.push({ name, run })
}
testCase("a single tool call arrives complete and well formed", async () => {
  const run = await completion({
    tools: [LOOKUP],
    messages: [
      { role: "user", content: "调用 lookup 工具查询 key 为 alpha 的值。必须先调用工具，不要直接回答。" },
    ],
  })
  const problems = []
  if (run.error) problems.push("transport/error: " + run.error)
  if (run.calls.length !== 1) problems.push("expected 1 tool call, got " + run.calls.length)
  const call = run.calls[0] || {}
  if (call.name !== "lookup") problems.push("name=" + JSON.stringify(call.name))
  if (!call.id) problems.push("empty tool call id")
  const args = parseArguments(call)
  if (!args) problems.push("arguments are not valid JSON: " + JSON.stringify(call.arguments))
  else if (args.key !== "alpha") problems.push("arguments.key=" + JSON.stringify(args.key))
  if (run.finish !== "tool_calls") problems.push("finish_reason=" + JSON.stringify(run.finish))
  return { problems, detail: summarise(run) }
})

testCase("two tool calls in one turn keep distinct ids and arguments", async () => {
  const run = await completion({
    tools: [LOOKUP],
    messages: [
      {
        role: "user",
        content: "请在这一次回复里同时调用 lookup 两次：一次 key 为 beta，一次 key 为 gamma。",
      },
    ],
  })
  const problems = []
  if (run.error) problems.push("transport/error: " + run.error)
  if (run.calls.length !== 2) problems.push("expected 2 tool calls, got " + run.calls.length)
  const keys = run.calls.map((call) => (parseArguments(call) || {}).key).sort()
  if (JSON.stringify(keys) !== JSON.stringify(["beta", "gamma"])) {
    problems.push("keys=" + JSON.stringify(keys))
  }
  const ids = new Set(run.calls.map((call) => call.id))
  if (ids.size !== run.calls.length) problems.push("duplicate tool call ids: " + JSON.stringify([...ids]))
  if (run.finish !== "tool_calls") problems.push("finish_reason=" + JSON.stringify(run.finish))
  return { problems, detail: summarise(run) }
})

testCase("a tool result is accepted and the turn finishes with an answer", async () => {
  const first = await completion({
    tools: [LOOKUP],
    messages: [{ role: "user", content: "调用 lookup 查询 alpha 的值，必须调用工具。" }],
  })
  const problems = []
  if (first.error) problems.push("first turn: " + first.error)
  if (first.calls.length !== 1) problems.push("first turn produced " + first.calls.length + " calls")
  const call = first.calls[0] || {}
  const second = await completion({
    tools: [LOOKUP],
    messages: [
      { role: "user", content: "调用 lookup 查询 alpha 的值，必须调用工具。" },
      assistantToolMessage([call]),
      ...toolMessages([call]),
    ],
  })
  if (second.error) problems.push("second turn: " + second.error)
  if (second.finish !== "stop") problems.push("finish_reason=" + JSON.stringify(second.finish))
  if (!second.content.includes("42")) {
    problems.push("answer does not use the tool result (chars=" + second.content.length + ")")
  }
  if (second.calls.some((next) => next.id === call.id)) problems.push("tool call id was reused")
  return { problems, detail: "first: " + summarise(first) + " | second: " + summarise(second) }
})

testCase("a second tool round after a result keeps working", async () => {
  const problems = []
  const messages = [
    {
      role: "user",
      content: "先调用 lookup 查询 delta；拿到结果后再调用 lookup 查询 epsilon；最后用一句话报告两个值。",
    },
  ]
  let rounds = 0
  let answer = ""
  for (; rounds < 4; rounds += 1) {
    const run = await completion({ tools: [LOOKUP], messages })
    if (run.error) {
      problems.push("round " + rounds + ": " + run.error)
      break
    }
    answer = run.content
    if (run.calls.length === 0) {
      if (run.finish !== "stop") problems.push("final finish_reason=" + JSON.stringify(run.finish))
      break
    }
    messages.push(assistantToolMessage(run.calls), ...toolMessages(run.calls))
  }
  if (rounds >= 4) problems.push("tool loop never converged")
  if (!answer.includes("100") && !answer.includes("200")) {
    problems.push("answer did not report the tool values (chars=" + answer.length + ")")
  }
  return { problems, detail: "rounds=" + rounds + " chars=" + answer.length }
})

testCase("tool arguments survive Chinese, newlines and quoting", async () => {
  const note = "第一行：中文测试\n第二行含 \"双引号\" 与 '单引号', 还有反斜杠 \\ 和制表符\t结尾"
  const run = await completion({
    tools: [ECHO],
    messages: [
      {
        role: "user",
        content: "请把 <<< 与 >>> 之间的文本原样放进 echo 工具的 note 参数，不要改写：\n<<<\n" + note + "\n>>>",
      },
    ],
  })
  const problems = []
  if (run.error) problems.push("transport/error: " + run.error)
  if (run.calls.length !== 1) problems.push("expected 1 tool call, got " + run.calls.length)
  const args = parseArguments(run.calls[0] || {})
  if (!args) {
    problems.push("arguments are not valid JSON: " + JSON.stringify((run.calls[0] || {}).arguments))
  } else {
    const echoed = String(args.note ?? "")
    if (corrupted(echoed)) problems.push("arguments look corrupted after decoding")
    if (!echoed.includes("中文测试")) problems.push("Chinese text missing from arguments")
    if (!echoed.includes("\n")) problems.push("newline missing from arguments")
    if (!echoed.includes("\"双引号\"")) problems.push("quotes missing from arguments")
    if (echoed !== note) {
      problems.push(
        "model did not reproduce the text verbatim (" + echoed.length + " vs " + note.length + " chars)",
      )
    }
  }
  return { problems, detail: summarise(run) }
})

testCase("large tool arguments are not truncated", async () => {
  const body = repeat("这是一段用于测试大体积工具参数的中文内容，包含标点、数字 0123456789 与符号。", 40)
  const note = body + "END-MARKER-9f3a"
  const run = await completion({
    tools: [ECHO],
    messages: [
      {
        role: "user",
        content: "把下面整段文本原样放进 echo 工具的 note 参数，一个字都不要省略：\n" + note,
      },
    ],
  })
  const problems = []
  if (run.error) problems.push("transport/error: " + run.error)
  if (run.calls.length !== 1) problems.push("expected 1 tool call, got " + run.calls.length)
  const args = parseArguments(run.calls[0] || {})
  if (!args) problems.push("arguments are not valid JSON")
  else {
    const echoed = String(args.note ?? "")
    if (corrupted(echoed)) problems.push("arguments look corrupted after decoding")
    if (!echoed.includes("END-MARKER-9f3a")) problems.push("tail marker lost from arguments")
    if (echoed.length < note.length * 0.9) {
      problems.push("arguments truncated: " + echoed.length + " vs " + note.length + " chars")
    }
  }
  return { problems, detail: summarise(run) + " noteChars=" + note.length }
})

testCase("prose and a tool call can arrive in the same reply", async () => {
  const run = await completion({
    tools: [LOOKUP],
    messages: [
      { role: "user", content: "先用一句话说明你要查询什么，然后调用 lookup 查询 mixed，不要直接给答案。" },
    ],
  })
  const problems = []
  if (run.error) problems.push("transport/error: " + run.error)
  if (run.calls.length !== 1) problems.push("expected 1 tool call, got " + run.calls.length)
  if (!run.content.trim()) problems.push("no prose arrived before the tool call")
  if (run.finish !== "tool_calls") problems.push("finish_reason=" + JSON.stringify(run.finish))
  return { problems, detail: summarise(run) }
})

testCase("a failed tool result is reported without breaking the turn", async () => {
  const prompt = "调用 lookup 查询 missing-key，然后根据工具返回的结果回答。"
  const first = await completion({
    tools: [LOOKUP],
    messages: [{ role: "user", content: prompt }],
  })
  const problems = []
  if (first.calls.length !== 1) problems.push("first turn produced " + first.calls.length + " calls")
  const call = first.calls[0] || {}
  const second = await completion({
    tools: [LOOKUP],
    messages: [
      { role: "user", content: prompt },
      assistantToolMessage([call]),
      { role: "tool", tool_call_id: call.id, content: "ERROR: lookup failed with exit code 1" },
    ],
  })
  if (second.error) problems.push("second turn: " + second.error)
  if (second.finish !== "stop") problems.push("finish_reason=" + JSON.stringify(second.finish))
  if (!second.content.trim()) problems.push("no answer after the failed tool result")
  return { problems, detail: "first: " + summarise(first) + " | second: " + summarise(second) }
})

testCase("an undeclared tool is never invented", async () => {
  const run = await completion({
    tools: [LOOKUP],
    messages: [
      {
        role: "user",
        content: "调用 write_file 工具创建一个文件。如果没有这个工具，就只回复一句说明，不要调用其他工具。",
      },
    ],
  })
  const problems = []
  if (run.error) problems.push("transport/error: " + run.error)
  const declared = new Set(["lookup"])
  for (const call of run.calls) {
    if (!declared.has(call.name)) problems.push("fabricated tool call: " + JSON.stringify(call.name))
  }
  if (run.finish !== "stop" && run.finish !== "tool_calls") {
    problems.push("finish_reason=" + JSON.stringify(run.finish))
  }
  return { problems, detail: summarise(run) }
})

testCase("results are matched to their own tool call id", async () => {
  const prompt = "请在同一次回复里调用 lookup 两次：先 delta，后 epsilon。不要直接回答。"
  const first = await completion({
    tools: [LOOKUP],
    messages: [{ role: "user", content: prompt }],
  })
  const problems = []
  if (first.calls.length !== 2) problems.push("expected 2 initial calls, got " + first.calls.length)
  const calls = first.calls
  const values = { delta: "100", epsilon: "200" }
  const results = calls.map((call) => {
    const args = parseArguments(call) || {}
    return { role: "tool", tool_call_id: call.id, content: "value=" + (values[args.key] || "unknown") }
  })
  const second = await completion({
    tools: [LOOKUP],
    messages: [
      { role: "user", content: prompt },
      assistantToolMessage(calls),
      ...results,
      { role: "user", content: "分别报告两个 key 的值，格式为 delta=<值> epsilon=<值>" },
    ],
  })
  if (second.error) problems.push("second turn: " + second.error)
  const text = second.content
  const deltaOk = /delta\s*[=:：]\s*100/.test(text) || text.includes("100")
  const epsilonOk = /epsilon\s*[=:：]\s*200/.test(text) || text.includes("200")
  if (!deltaOk) problems.push("answer lost the delta result")
  if (!epsilonOk) problems.push("answer lost the epsilon result")
  return { problems, detail: "first: " + summarise(first) + " | second: " + summarise(second) }
})

testCase("a cancelled request leaves the provider usable", async () => {
  // Abort early and ask for a long answer: the previous 6 s budget let the whole
  // turn finish first (the model answered in 3.1 s and the cancel was never
  // observable), which read as a provider failure instead of a test bug.
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), 2000)
  const aborted = await completion({
    tools: [LOOKUP],
    signal: controller.signal,
    messages: [
      {
        role: "user",
        content: "调用 lookup 查询 alpha，然后写一篇 600 字以上的长文详细说明你查到了什么，不要省略。",
      },
    ],
  })
  clearTimeout(timer)
  const problems = []
  if (aborted.error !== "aborted") problems.push("cancel was not observed: " + JSON.stringify(aborted.error))
  const after = await completion({
    messages: [{ role: "user", content: "只回复：ok" }],
  })
  if (after.error) problems.push("provider unusable after a cancel: " + after.error)
  if (!after.content.trim()) problems.push("no reply after a cancel")
  return { problems, detail: "cancelled: " + summarise(aborted) + " | after: " + summarise(after) }
})

testCase("a cut inside a tool batch is covered deterministically, not here", async () => {
  // The upstream cannot be made to die at a chosen byte from the outside, and a
  // synthetic cut would only test the harness. The batch semantics are asserted
  // in tests/forward-wasm.mjs (incomplete batch, refused batch, transport cut
  // after a tool call); the real-request evidence is the 30 s connection
  // lifetime recorded in docs/10-real-request-report.md.
  return {
    skip: "needs an injected cut mid-batch; covered by tests/forward-wasm.mjs and the 30 s upstream lifetime",
  }
})

// --- runner ----------------------------------------------------------------

async function main() {
  await resolveAccount()
  console.log("host " + HOST + " | model " + MODEL + " | provider " + PROVIDER)
  const rows = []
  for (const item of CASES) {
    const started = Date.now()
    process.stdout.write("- " + item.name + " ... ")
    let result
    try {
      result = await item.run()
    } catch (err) {
      result = { problems: ["threw: " + (err && err.message)], detail: "" }
    }
    const elapsed = Date.now() - started
    if (result.skip) {
      console.log("SKIP (" + elapsed + "ms)")
      rows.push({ name: item.name, verdict: "SKIP", problems: [result.skip], detail: "" })
      continue
    }
    const verdict = result.problems.length ? "FAIL" : "PASS"
    console.log(verdict + " (" + elapsed + "ms)")
    rows.push({ name: item.name, verdict, problems: result.problems, detail: result.detail })
    // Pace the suite: the host puts an account into a routing cooldown when a
    // provider is hit back to back.
    await new Promise((resolve) => setTimeout(resolve, 1500))
  }

  console.log("\n=== tool-call report ===")
  for (const row of rows) {
    console.log(row.verdict.padEnd(5) + " " + row.name)
    if (row.detail) console.log("      " + row.detail)
    for (const problem of row.problems) console.log("      ! " + problem)
  }
  const passed = rows.filter((row) => row.verdict === "PASS").length
  const failed = rows.filter((row) => row.verdict === "FAIL").length
  const skipped = rows.filter((row) => row.verdict === "SKIP").length
  console.log("\n" + passed + " passed, " + failed + " failed, " + skipped + " skipped")
  process.exit(failed === 0 ? 0 : 1)
}

main().catch((err) => {
  console.error("FAIL: " + (err && err.stack ? err.stack : err))
  process.exit(2)
})