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
