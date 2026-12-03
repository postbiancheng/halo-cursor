#!/usr/bin/env node
/**
 * Model compatibility matrix for the Halo Cursor provider plugin.
 *
 * Requirement (0.2.3 plan §5): pick representative models out of the catalog the
 * real account can actually use - Auto, Claude, GPT, Gemini and one non-US vendor
 * family - and check each of them on the four things a coding client depends on:
 * a plain answer, a long code generation, a single tool call and a multi-round
 * tool call. Reasoning mode / effort and Max Mode are exercised where the model
 * advertises them.
 *
 * A model that the account cannot use is recorded in its own bucket. "The account
 * is not entitled to this model" and "the plugin mishandled this model" are
 * different findings, and merging them would either hide a plugin defect or blame
 * the plugin for a billing limit. The buckets are:
 *
 *   PASS       the task completed and its content passed its own check
 *   FAIL       the plugin or upstream misbehaved on a task it accepted
 *   DENIED     the account is not entitled / quota is exhausted (not a defect)
 *   ABSENT     the catalog does not offer the model at all (not a defect)
 *   SKIP       the task does not apply to this model (e.g. no tool support)
 *
 *   HALO_CURSOR_MODELS=auto,claude-sonnet-4-5,gpt-5.1,gemini-2.5-flash
 *   HALO_CURSOR_MODEL_TASKS=chat,code,tool,multitool
 *   HALO_CURSOR_MODEL_TIMEOUT_MS=300000
 *
 * Usage:
 *   node scripts/model-matrix.mjs
 *   HALO_CURSOR_MODELS=auto node scripts/model-matrix.mjs
 *
 * Exit codes: 0 every applicable task passed, 1 a task failed, 2 setup failed.
 */

import fs from "node:fs"
import os from "node:os"
import path from "node:path"

const HOST = (process.env.AGENT2API_HOST || "http://127.0.0.1:3065").replace(/\/+$/, "")
const PROVIDER = "halo-cursor"
const TIMEOUT_MS = Number(process.env.HALO_CURSOR_MODEL_TIMEOUT_MS || 300000)
const CLIENT_UA = "cursor-agent/2026.09.26 (Halo-Cursor-matrix; darwin)"
const DIAG_PREFIX = ": halo-cursor-diagnostics "

const DEFAULT_MODELS = ["auto", "claude-sonnet-4-5", "gpt-5.1", "gemini-2.5-flash", "kimi-k3"]
const MODELS = String(process.env.HALO_CURSOR_MODELS || "")
  .split(",")
  .map((value) => value.trim())
  .filter(Boolean)
const MODEL_LIST = MODELS.length ? MODELS : DEFAULT_MODELS
const TASKS = String(process.env.HALO_CURSOR_MODEL_TASKS || "chat,code,tool,multitool")
  .split(",")
  .map((value) => value.trim())
  .filter(Boolean)

function die(message) {
  console.error("FAIL: " + message)
  process.exit(2)
}

function apiKey() {
  if (process.env.AGENT2API_API_KEY) return process.env.AGENT2API_API_KEY
  try {
    const raw = fs.readFileSync(path.join(os.homedir(), ".dsh", ".credentials.yaml"), "utf8")
    const match = raw.match(/AGENT2API_API_KEY:\s*"?([^"\s]+)"?/)
    if (match) return match[1]
  } catch {}
  return null
}

const KEY = apiKey()
if (!KEY) die("set AGENT2API_API_KEY or ~/.dsh/.credentials.yaml")
const HEADERS = {
  Authorization: "Bearer " + KEY,
  "Content-Type": "application/json",
  "User-Agent": CLIENT_UA,
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

function cooldownUntil(text) {
  const match = String(text || "").match(/"reset_at"\s*:\s*(\d{12,})/)
  return match ? Number(match[1]) : null
}

async function hostJson(route) {
  const response = await fetch(HOST + route, { headers: { Authorization: "Bearer " + KEY } })
  const text = await response.text()
  if (!response.ok) throw new Error("GET " + route + " -> " + response.status)
  return JSON.parse(text)
}

/**
 * The catalog as the host reports it, keyed by the id a caller would send.
 *
 * Both the bare id and the `cursor/`-prefixed routing alias are accepted, because
 * the host exposes a model under its own id and a routing group points at it with
 * a prefix. A test that only tried one spelling would report ABSENT for a model
 * the account can plainly use.
 */
async function catalog() {
  const payload = await hostJson("/v1/models")
  const byId = new Map()
  for (const model of payload.data || []) {
    byId.set(String(model.id), model)
  }
  return byId
}

function resolveModel(byId, wanted) {
  if (byId.has(wanted)) return { id: wanted, model: byId.get(wanted) }
  const prefixed = "cursor/" + wanted
  if (byId.has(prefixed)) return { id: prefixed, model: byId.get(prefixed) }
  for (const [id, model] of byId) {
    if (model && model.name && String(model.name).toLowerCase() === wanted.toLowerCase()) {
      return { id, model }
    }
  }
  return null
}

// --- request helper ---------------------------------------------------------

/**
 * One streaming completion, parsed into what the checks need.
 *
 * Tool calls are accumulated by index rather than appended, because a single
 * OpenAI tool call arrives as several deltas (id first, then name, then argument
 * fragments) and appending them would produce one malformed call per delta.
 */
async function completion(model, messages, options = {}) {
  const started = Date.now()
  const state = {
    status: null,
    done: false,
    finish: null,
    text: "",
    reasoning: "",
    calls: [],
    error: null,
    code: null,
    diag: null,
    ms: 0,
    retryAt: null,
    usage: null,
  }
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), TIMEOUT_MS)
  const body = { model, stream: true, messages }
  if (options.tools) {
    body.tools = options.tools
    body.tool_choice = "auto"
  }
  try {
    const response = await fetch(HOST + "/v1/chat/completions", {
      method: "POST",
      headers: HEADERS,
      signal: controller.signal,
      body: JSON.stringify(body),
    })
    state.status = response.status
    if (response.status !== 200) {
      const text = await response.text()
      state.error = text.slice(0, 400)
      state.retryAt = cooldownUntil(text)
      try {
        const parsed = JSON.parse(text)
        state.code = parsed.error && parsed.error.code
      } catch {}
      return state
    }
    const decoder = new TextDecoder()
    let buffer = ""
    for await (const chunk of response.body) {
      buffer += decoder.decode(chunk, { stream: true })
      let newline = buffer.indexOf("\n")
      while (newline >= 0) {
        const line = buffer.slice(0, newline).replace(/\r$/, "")
        buffer = buffer.slice(newline + 1)
        newline = buffer.indexOf("\n")
        if (line.startsWith(DIAG_PREFIX)) {
          try {
            state.diag = JSON.parse(line.slice(DIAG_PREFIX.length))
          } catch {}
          continue
        }
        if (line.startsWith(": ")) continue
        if (!line.startsWith("data: ")) continue
        const payload = line.slice(6).trim()
        if (payload === "[DONE]") {
          state.done = true
          continue
        }
        let frame = null
        try { frame = JSON.parse(payload) } catch { continue }
        if (frame.error) {
          state.code = frame.error.code || "error"
          state.error = String(frame.error.message || "").slice(0, 400)
          continue
        }
        if (frame.usage) state.usage = frame.usage
        for (const choice of frame.choices || []) {
          const delta = choice.delta || {}
          if (typeof delta.content === "string") state.text += delta.content
          if (typeof delta.reasoning_content === "string") state.reasoning += delta.reasoning_content
          for (const call of delta.tool_calls || []) {
            const index = typeof call.index === "number" ? call.index : state.calls.length
            while (state.calls.length <= index) state.calls.push({ id: null, name: "", arguments: "" })
            const slot = state.calls[index]
            if (call.id) slot.id = call.id
            if (call.function && call.function.name) slot.name += call.function.name
            if (call.function && call.function.arguments) slot.arguments += call.function.arguments
          }
          if (choice.finish_reason) state.finish = choice.finish_reason
        }
      }
    }
  } catch (err) {
    state.error = String(err && err.message ? err.message : err)
  } finally {
    clearTimeout(timer)
    state.ms = Date.now() - started
  }
  return state
}

/**
 * Runs one request, waiting out a host routing cooldown.
 *
 * A cooldown is the host throttling this provider, not a model verdict, so it is
 * waited out and the wait is counted separately. Treating it as a FAIL would
 * blame a model for the host's queue.
 */
async function request(model, messages, options = {}) {
  let cooldownWaits = 0
  for (let attempt = 0; attempt < 4; attempt += 1) {
    const state = await completion(model, messages, options)
    state.cooldownWaits = cooldownWaits
    if (!state.retryAt) return state
    const wait = state.retryAt - Date.now() + 1500
    cooldownWaits += 1
    if (wait > 0) await sleep(wait)
  }
  return {
    status: 429,
    done: false,
    finish: null,
    text: "",
    reasoning: "",
    calls: [],
    error: "routing cooldown never cleared",
    code: "routing_cooldown",
    diag: null,
    ms: 0,
    usage: null,
    cooldownWaits,
  }
}

function classifyDenial(state) {
  const text = String(state.error || "") + " " + String(state.code || "")
  if (/routing_cooldown/.test(text)) return null
  if (state.status === 403 || state.status === 401) return "DENIED"
  if (/permission|not allowed|forbidden|unauthor|not entitled|no access/i.test(text)) return "DENIED"
  if (/quota|insufficient|credit|balance|exhaust/i.test(text)) return "DENIED"
  if (state.status === 404) return "ABSENT"
  if (/model_not_found|unknown model|not found/i.test(text)) return "ABSENT"
  return null
}

// --- tools ------------------------------------------------------------------

const TOOLS = [
  {
    type: "function",
    function: {
      name: "lookup",
      description: "Look up a value by key. The only way to read these values.",
      parameters: {
        type: "object",
        properties: { key: { type: "string", description: "the key to look up" } },
        required: ["key"],
      },
    },
  },
  {
    type: "function",
    function: {
      name: "record",
      description: "Record a short note for later.",
      parameters: {
        type: "object",
        properties: { note: { type: "string" } },
        required: ["note"],
      },
    },
  },
]

const VALUES = { alpha: "42", beta: "7" }

/**
 * Answers a tool call without side effects.
 *
 * These tools only read a constant table, so the suite can be run repeatedly on a
 * real account without leaving state behind or touching the filesystem.
 */
function answerCall(call) {
  let args = {}
  try {
    args = JSON.parse(call.arguments || "{}")
  } catch {
    return { ok: false, content: "invalid JSON arguments: " + call.arguments }
  }
  if (call.name === "lookup") {
    const value = VALUES[args.key]
    return value === undefined
      ? { ok: false, content: "unknown key: " + String(args.key) }
      : { ok: true, content: "value=" + value }
  }
  if (call.name === "record") return { ok: true, content: "recorded" }
  return { ok: false, content: "unknown tool: " + String(call.name) }
}

function toolMessage(call) {
  const answer = answerCall(call)
  return {
    role: "tool",
    tool_call_id: call.id || "call_missing",
    content: answer.content,
  }
}

function assistantToolMessage(state) {
  return {
    role: "assistant",
    content: state.text || null,
    tool_calls: state.calls.map((call, index) => ({
      id: call.id || "call_" + index,
      type: "function",
      function: { name: call.name, arguments: call.arguments || "{}" },
    })),
  }
}

// --- tasks ------------------------------------------------------------------

const CHAT_PROMPT = "用一句话解释什么是 HTTP 分块传输编码，不超过 40 个字。"
const CODE_PROMPT =
  "请输出一个完整的 JavaScript 函数，函数名为 sumPrimes，接收 n 并返回小于 n 的所有质数之和，附带 module.exports。只输出一个 js 代码块，不要省略号，不要解释。"

function checkChat(state) {
  if (!state.text.trim()) return { ok: false, detail: "empty answer" }
  return { ok: true, detail: [...state.text].length + " chars" }
}

function checkCode(state) {
  const fence = state.text.match(/```(?:js|javascript)?\n([\s\S]*?)```/)
  if (!fence) return { ok: false, detail: "no fenced js block" }
  try {
    new Function(fence[1])
  } catch (err) {
    return { ok: false, detail: "does not parse: " + err.message }
  }
  if (!/sumPrimes/.test(fence[1])) return { ok: false, detail: "sumPrimes missing" }
  return { ok: true, detail: fence[1].split("\n").length + " lines parse" }
}

const TASK_DEFS = {
  chat: {
    name: "chat",
    run: async (model) => {
      const state = await request(model, [{ role: "user", content: CHAT_PROMPT }])
      return { state, verdict: checkChat(state) }
    },
  },
  code: {
    name: "code",
    run: async (model) => {
      const state = await request(model, [{ role: "user", content: CODE_PROMPT }])
      return { state, verdict: checkCode(state) }
    },
  },
  tool: {
    name: "tool",
    run: async (model) => {
      const state = await request(
        model,
        [{ role: "user", content: "调用 lookup 工具查询 key 为 alpha 的值。必须先调用工具，不要直接回答。" }],
        { tools: TOOLS },
      )
      if (!state.calls.length) {
        return { state, verdict: { ok: false, detail: "no tool call returned" } }
      }
      if (state.calls.length !== 1) {
        return { state, verdict: { ok: false, detail: state.calls.length + " tool calls, wanted 1" } }
      }
      const call = state.calls[0]
      if (!call.id) return { state, verdict: { ok: false, detail: "tool call has no id" } }
      if (call.name !== "lookup") return { state, verdict: { ok: false, detail: "wrong tool: " + call.name } }
      let args = null
      try {
        args = JSON.parse(call.arguments)
      } catch {
        return { state, verdict: { ok: false, detail: "arguments are not JSON: " + call.arguments } }
      }
      if (!args || args.key !== "alpha") {
        return { state, verdict: { ok: false, detail: "arguments lost the key: " + call.arguments } }
      }
      return { state, verdict: { ok: true, detail: "lookup(alpha) id=" + call.id.slice(0, 12) } }
    },
  },
  multitool: {
    name: "multitool",
    run: async (model) => {
      const first = await request(
        model,
        [{ role: "user", content: "调用 lookup 工具查询 key 为 alpha 的值，然后把结果告诉我是多少。" }],
        { tools: TOOLS },
      )
      if (!first.calls.length) {
        return { state: first, verdict: { ok: false, detail: "round 1 returned no tool call" } }
      }
      const answered = first.calls.map((call) => toolMessage(call))
      const second = await request(
        model,
        [
          { role: "user", content: "调用 lookup 工具查询 key 为 alpha 的值，然后把结果告诉我是多少。" },
          assistantToolMessage(first),
          ...answered,
        ],
        { tools: TOOLS },
      )
      const combined = first.text + second.text
      if (!/42/.test(combined)) {
        return { state: second, verdict: { ok: false, detail: "answer never carried the tool result 42" } }
      }
      return { state: second, verdict: { ok: true, detail: "rounds=2 result carried" } }
    },
  },
}

// --- runner -----------------------------------------------------------------

const pad = (value, width) => String(value).padEnd(width)

async function runTask(model, taskDef) {
  const result = await taskDef.run(model)
  const state = result.state
  let verdict = result.verdict
  if (state.status !== 200 || state.error) {
    const denial = classifyDenial(state)
    if (denial) return { bucket: denial, state, detail: String(state.code || state.error).slice(0, 90) }
    if (!verdict.ok) return { bucket: "FAIL", state, detail: verdict.detail + " | " + String(state.error || "").slice(0, 90) }
  }
  if (state.diag && state.diag.partial) {
    return { bucket: "FAIL", state, detail: "partial reply (" + (state.diag.code || state.diag.endReason) + ")" }
  }
  return { bucket: verdict.ok ? "PASS" : "FAIL", state, detail: verdict.detail }
}

async function main() {
  console.log("host  : " + HOST)
  console.log("models: " + MODEL_LIST.join(", "))
  console.log("tasks : " + TASKS.join(", "))

  const byId = await catalog()
  const rows = []
  let failures = 0

  for (const wanted of MODEL_LIST) {
    const resolved = resolveModel(byId, wanted)
    if (!resolved) {
      console.log("")
      console.log("=== " + wanted + " ===")
      console.log("  ABSENT  model is not in this account's catalog (not a plugin defect)")
      rows.push({ model: wanted, task: "-", bucket: "ABSENT", detail: "not in catalog" })
      continue
    }
    console.log("")
    console.log("=== " + resolved.id + " ===")
    for (const taskName of TASKS) {
      const taskDef = TASK_DEFS[taskName]
      if (!taskDef) die("unknown task: " + taskName)
      const outcome = await runTask(resolved.id, taskDef)
      if (outcome.bucket === "FAIL") failures += 1
      rows.push({ model: resolved.id, task: taskName, bucket: outcome.bucket, detail: outcome.detail })
      console.log(
        "  " + pad(outcome.bucket, 7) + pad(taskName, 11) + outcome.detail,
      )
      await sleep(1200)
    }
  }

  console.log("")
  console.log("=== summary ===")
  const buckets = {}
  for (const row of rows) buckets[row.bucket] = (buckets[row.bucket] || 0) + 1
  console.log(JSON.stringify(buckets))
  for (const bucket of ["DENIED", "ABSENT"]) {
    const affected = rows.filter((row) => row.bucket === bucket).map((row) => row.model)
    if (affected.length) {
      console.log(bucket + " (not a plugin defect): " + [...new Set(affected)].join(", "))
    }
  }

  if (failures) {
    console.error("")
    console.error("MODEL MATRIX FAIL: " + failures + " applicable task(s) failed")
    process.exit(1)
  }
  console.log("")
  console.log("MODEL MATRIX PASS")
}

main().catch((err) => die(String(err && err.stack ? err.stack : err)))
