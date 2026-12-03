#!/usr/bin/env node
/**
 * Recovery policy comparison for the Halo Cursor provider plugin.
 *
 * Requirement (0.2.3 plan §4): compare maxStreamContinues = 0, 1, 2, 3, 5 on the
 * same tasks and pick the default from measured correctness, success rate,
 * latency and real consumption - not from "more retries looks better".
 *
 * Each rung runs the same task set, repeated REPEATS times. A task counts as
 * *correct* only when the content proves it finished: the closing marker arrived,
 * the numbering reached its last line, the program parses. A task that ends with
 * HTTP 200 but a truncated body is a failed task, never a success - a length floor
 * alone cannot tell "the model wrote 2600 characters" from "the stream was cut at
 * 30 s after 2600 characters", and the first version of this script was fooled by
 * exactly that.
 *
 * Settings are written through the host's provider-settings API and read back, so
 * the run proves the rung it measured instead of trusting that the PATCH applied.
 *
 *   HALO_CURSOR_MATRIX_LADDER=0,1,2,3,5   continuations per rung
 *   HALO_CURSOR_MATRIX_TASKS=4            tasks per rung (of the fixed set)
 *   HALO_CURSOR_MATRIX_REPEATS=3          runs per task per rung
 *   HALO_CURSOR_MATRIX_MODEL=cursor/auto
 *
 * Usage:
 *   node scripts/recovery-matrix.mjs
 *   HALO_CURSOR_MATRIX_LADDER=0,2 node scripts/recovery-matrix.mjs
 *
 * Exit codes: 0 completed, 1 a rung could not be measured, 2 setup failed.
 */

import fs from "node:fs"
import os from "node:os"
import path from "node:path"

const HOST = (process.env.AGENT2API_HOST || "http://127.0.0.1:3065").replace(/\/+$/, "")
const MODEL = process.env.HALO_CURSOR_MATRIX_MODEL || "cursor/auto"
const PROVIDER = "halo-cursor"
const LADDER = String(process.env.HALO_CURSOR_MATRIX_LADDER || "0,1,2,3,5")
  .split(",")
  .map((value) => Number(value.trim()))
  .filter((value) => Number.isFinite(value) && value >= 0)
const TASK_LIMIT = Number(process.env.HALO_CURSOR_MATRIX_TASKS || 4)
const REPEATS = Math.max(1, Number(process.env.HALO_CURSOR_MATRIX_REPEATS || 3))
const TIMEOUT_MS = Number(process.env.HALO_CURSOR_MATRIX_TIMEOUT_MS || 600000)
const CLIENT_UA = "cursor-agent/2026.09.26 (Halo-Cursor-matrix; darwin)"
const DIAG_PREFIX = ": halo-cursor-diagnostics "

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

async function hostJson(method, route, body) {
  const init = { method, headers: { Authorization: "Bearer " + KEY, "Content-Type": "application/json" } }
  if (body !== undefined) init.body = JSON.stringify(body)
  const response = await fetch(HOST + route, init)
  const text = await response.text()
  if (!response.ok) throw new Error(method + " " + route + " -> " + response.status + " " + text.slice(0, 200))
  try {
    return JSON.parse(text)
  } catch {
    throw new Error(method + " " + route + " returned non-JSON")
  }
}

async function settingsRow() {
  const payload = await hostJson("GET", "/api/plugins/provider-settings")
  const rows = (payload && payload.data && payload.data.settings) || []
  const row = rows.find((item) => item.provider === PROVIDER)
  if (!row) die("provider settings row for " + PROVIDER + " is missing")
  return row
}

/**
 * Writes one setting and proves it took effect by reading the row back. A rung
 * measured against a value the host did not accept would be a fabricated result.
 */
async function setContinues(value) {
  const row = await settingsRow()
  await hostJson("PATCH", "/api/plugins/provider-settings", {
    provider: PROVIDER,
    revision: row.revision,
    values: { maxStreamContinues: value },
  })
  const after = await settingsRow()
  const applied = after.effective && after.effective.maxStreamContinues
  if (applied !== value) die("maxStreamContinues did not apply: wanted " + value + ", host reports " + applied)
  return applied
}

// --- task set ---------------------------------------------------------------

const TASKS = [
  {
    name: "short",
    prompt: "只回复两个字：收到",
    check: (text) => (text.includes("收到") ? { ok: true, detail: "echoed" } : { ok: false, detail: "no echo" }),
  },
  {
    name: "article",
    prompt:
      "写一篇不少于 1200 字的中文说明，主题是 HTTP 流式传输的缓冲区管理。第一行只写 BEGIN-BODY，最后一行只写 END-BODY。直接输出正文，不要先规划字数，不要标题。",
    check: (text) => {
      // A length floor cannot separate "wrote 2600 characters" from "was cut at
      // 30 s after 2600 characters", so the closing marker is the real proof.
      const start = text.indexOf("BEGIN-BODY")
      const end = text.indexOf("END-BODY")
      if (start < 0) return { ok: false, detail: "no BEGIN-BODY marker" }
      if (end < 0) return { ok: false, detail: "no END-BODY marker (truncated body)" }
      const body = text.slice(start + "BEGIN-BODY".length, end).trim()
      const length = [...body].length
      if (length < 800) return { ok: false, detail: length + " chars between markers, wanted at least 800" }
      return { ok: true, detail: length + " chars between markers" }
    },
  },
  {
    name: "code",
    prompt:
      "请输出一个完整的 JavaScript 函数，函数名为 sumPrimes，接收 n 并返回小于 n 的所有质数之和，附带 module.exports。只输出一个 js 代码块，不要省略号。",
    check: (text) => {
      const fence = text.match(/```(?:js|javascript)?\n([\s\S]*?)```/)
      if (!fence) return { ok: false, detail: "no fenced block" }
      try {
        new Function(fence[1])
      } catch (err) {
        return { ok: false, detail: "does not parse: " + err.message }
      }
      if (!/sumPrimes/.test(fence[1])) return { ok: false, detail: "no sumPrimes in the block" }
      if (!/module\.exports/.test(fence[1])) return { ok: false, detail: "no module.exports in the block" }
      return { ok: true, detail: fence[1].split("\n").length + " lines parse" }
    },
  },
  {
    // 1200 characters fit in one connection most of the time and 4500 never fit
    // at any cap, so neither settles whether a cap of 1 or of 2 is the right
    // default. This length sits in between: one connection usually cannot carry
    // it, two usually can.
    name: "midarticle",
    prompt:
      "写一篇不少于 2600 字的中文说明，主题是 TLS 握手与连接复用之间的取舍。第一行只写 BEGIN-BODY，最后一行只写 END-BODY。直接输出正文，不要先规划字数，不要标题，不要分点，连续成段。",
    check: (text) => {
      const start = text.indexOf("BEGIN-BODY")
      const end = text.indexOf("END-BODY")
      if (start < 0) return { ok: false, detail: "no BEGIN-BODY marker" }
      if (end < 0) return { ok: false, detail: "no END-BODY marker (truncated body)" }
      const body = text.slice(start + "BEGIN-BODY".length, end).trim()
      const length = [...body].length
      if (length < 2200) return { ok: false, detail: length + " chars between markers, wanted at least 2200" }
      return { ok: true, detail: length + " chars between markers" }
    },
  },
  {
    // The four short tasks above only ever needed one continuation, which cannot
    // separate a cap of 2 from a cap of 5. This one asks for a body long enough
    // that a single 30 s connection cannot carry it, so the rung's cap is what
    // decides whether the task finishes.
    name: "longarticle",
    prompt:
      "写一篇不少于 4500 字的中文技术说明，主题是 TCP 拥塞控制从 Tahoe 到 BBR 的演进。第一行只写 BEGIN-BODY，最后一行只写 END-BODY。直接输出正文，不要先规划字数，不要标题，不要分点，连续成段。",
    check: (text) => {
      const start = text.indexOf("BEGIN-BODY")
      const end = text.indexOf("END-BODY")
      if (start < 0) return { ok: false, detail: "no BEGIN-BODY marker" }
      if (end < 0) return { ok: false, detail: "no END-BODY marker (truncated body)" }
      const body = text.slice(start + "BEGIN-BODY".length, end).trim()
      const length = [...body].length
      if (length < 4000) return { ok: false, detail: length + " chars between markers, wanted at least 4000" }
      return { ok: true, detail: length + " chars between markers" }
    },
  },
  {
    name: "numbered",
    prompt:
      "请输出一个从 1 到 40 的编号列表，每行格式严格为“数字. 内容”，内容用一句话说明该数字的用途。不要输出任何其他文字，不要重复编号，不要跳号。",
    check: (text) => {
      const numbers = []
      const pattern = /^\s*(\d+)[.、)]/gm
      let match = pattern.exec(text)
      while (match) {
        numbers.push(Number(match[1]))
        match = pattern.exec(text)
      }
      // Stopping at line 20 with consecutive numbering is a truncated reply, not
      // a short one: the task asked for 1..40, so the last line is the proof.
      if (numbers.length < 40) return { ok: false, detail: numbers.length + " of 40 numbered lines (truncated)" }
      for (let index = 0; index < numbers.length; index += 1) {
        if (numbers[index] !== index + 1) {
          return { ok: false, detail: "expected " + (index + 1) + " at line " + (index + 1) + ", got " + numbers[index] }
        }
      }
      return { ok: true, detail: numbers.length + " consecutive lines" }
    },
  },
]

// --- one measured request ---------------------------------------------------

/**
 * One task attempt.
 *
 * Requirement 3 draws a line between the caller's request and the upstream
 * requests the plugin made on its behalf. `attempts`/`replays`/`continues` come
 * from the plugin's own diagnostics record, so a rung that repairs a cut with two
 * continuations is visible as such instead of looking like one clean request.
 */
async function once(prompt) {
  const started = Date.now()
  const result = {
    status: null,
    done: false,
    finish: null,
    chars: 0,
    ttft: null,
    ms: 0,
    wallMs: 0,
    error: null,
    code: null,
    endReason: null,
    attempts: 0,
    continues: 0,
    replays: 0,
    upstreamCuts: 0,
    usageMissing: 0,
    extraInputTokens: 0,
    extraOutputTokens: 0,
    inputTokens: 0,
    outputTokens: 0,
    partial: false,
    retryAt: null,
    cooldownWaits: 0,
    cooldownMs: 0,
    text: "",
  }
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), TIMEOUT_MS)
  const startedAt = Date.now()
  let records = 0
  try {
    const response = await fetch(HOST + "/v1/chat/completions", {
      method: "POST",
      headers: HEADERS,
      signal: controller.signal,
      body: JSON.stringify({ model: MODEL, stream: true, messages: [{ role: "user", content: prompt }] }),
    })
    result.status = response.status
    if (response.status !== 200) {
      const text = await response.text()
      result.error = text.slice(0, 300)
      result.retryAt = cooldownUntil(text)
      try { result.code = JSON.parse(text).error.code } catch {}
      result.ms = Date.now() - started
      result.wallMs = result.ms
      return result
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
          records += 1
          try {
            const record = JSON.parse(line.slice(DIAG_PREFIX.length))
            result.attempts = record.attempts || 0
            result.continues = record.continues || 0
            result.replays = record.replays || 0
            result.upstreamCuts = record.upstreamCuts || 0
            result.usageMissing = record.usageMissing || 0
            result.extraInputTokens = record.extraInputTokens || 0
            result.extraOutputTokens = record.extraOutputTokens || 0
            result.inputTokens = record.inputTokens || 0
            result.outputTokens = record.outputTokens || 0
            result.partial = !!record.partial
            result.endReason = record.endReason || null
            if (record.code) result.code = record.code
          } catch {}
          continue
        }
        if (line.startsWith(": ")) continue
        if (!line.startsWith("data: ")) continue
        const payload = line.slice(6).trim()
        if (payload === "[DONE]") {
          result.done = true
          continue
        }
        let frame = null
        try { frame = JSON.parse(payload) } catch { continue }
        if (frame.error) {
          result.code = frame.error.code || "error"
          result.error = String(frame.error.message || "").slice(0, 300)
          continue
        }
        for (const choice of frame.choices || []) {
          const delta = choice.delta || {}
          if (typeof delta.content === "string" && delta.content.length) {
            if (result.ttft === null) result.ttft = Date.now() - started
            result.chars += delta.content.length
            result.text += delta.content
          }
          if (choice.finish_reason) result.finish = choice.finish_reason
        }
      }
    }
  } catch (err) {
    result.error = String(err && err.message ? err.message : err)
  } finally {
    clearTimeout(timer)
    result.ms = Date.now() - started
    if (records === 0 && result.status === 200) result.endReason = result.endReason || "no-diagnostics"
    result.wallMs = Date.now() - startedAt
  }
  return result
}

/**
 * Runs one task, waiting out a host routing cooldown.
 *
 * The cooldown is host throttling, so it is accounted separately and removed from
 * the latency the provider is charged with; the true end-to-end wall time stays in
 * `wallMs` so a report never hides waiting behind a smaller number.
 */
async function task(taskDef) {
  const startedAt = Date.now()
  let cooldownWaits = 0
  let cooldownMs = 0
  for (let attempt = 0; attempt < 4; attempt += 1) {
    const result = await once(taskDef.prompt)
    result.cooldownWaits = cooldownWaits
    result.cooldownMs = cooldownMs
    if (!result.retryAt) {
      result.wallMs = Date.now() - startedAt
      result.ms = Math.max(0, result.wallMs - cooldownMs)
      const verdict = taskDef.check(result.text)
      result.correct = verdict.ok && !result.partial && result.done
      result.detail = verdict.detail
      return result
    }
    const wait = result.retryAt - Date.now() + 1500
    cooldownWaits += 1
    if (wait > 0) {
      cooldownMs += wait
      await sleep(wait)
    }
  }
  return {
    status: 429,
    done: false,
    chars: 0,
    ms: 0,
    wallMs: Date.now() - startedAt,
    correct: false,
    detail: "routing cooldown never cleared",
    code: "routing_cooldown",
    attempts: 0,
    continues: 0,
    replays: 0,
    upstreamCuts: 0,
    usageMissing: 0,
    extraInputTokens: 0,
    extraOutputTokens: 0,
    inputTokens: 0,
    outputTokens: 0,
    cooldownWaits,
    cooldownMs,
    text: "",
  }
}

// --- rung runner and report -------------------------------------------------

function percentile(values, q) {
  if (!values.length) return null
  const sorted = [...values].sort((a, b) => a - b)
  const index = Math.min(sorted.length - 1, Math.max(0, Math.ceil((q / 100) * sorted.length) - 1))
  return sorted[index]
}

function summarise(rows) {
  const total = rows.length
  const correct = rows.filter((row) => row.correct).length
  const firstTry = rows.filter((row) => row.correct && row.attempts <= 1 && row.continues === 0).length
  const ttfts = rows.map((row) => row.ttft).filter((value) => typeof value === "number")
  return {
    total,
    correct,
    firstTry,
    taskRate: total ? correct / total : 0,
    firstTryRate: total ? firstTry / total : 0,
    ttftP50: percentile(ttfts, 50),
    ttftP95: percentile(ttfts, 95),
    msP50: percentile(rows.map((row) => row.ms), 50),
    msP95: percentile(rows.map((row) => row.ms), 95),
    wallP50: percentile(rows.map((row) => row.wallMs), 50),
    attempts: rows.reduce((sum, row) => sum + row.attempts, 0),
    continues: rows.reduce((sum, row) => sum + row.continues, 0),
    replays: rows.reduce((sum, row) => sum + row.replays, 0),
    cuts: rows.reduce((sum, row) => sum + row.upstreamCuts, 0),
    usageMissing: rows.reduce((sum, row) => sum + row.usageMissing, 0),
    inputTokens: rows.reduce((sum, row) => sum + row.inputTokens, 0),
    outputTokens: rows.reduce((sum, row) => sum + row.outputTokens, 0),
    extraInputTokens: rows.reduce((sum, row) => sum + row.extraInputTokens, 0),
    extraOutputTokens: rows.reduce((sum, row) => sum + row.extraOutputTokens, 0),
    cooldownWaits: rows.reduce((sum, row) => sum + row.cooldownWaits, 0),
    cooldownMs: rows.reduce((sum, row) => sum + row.cooldownMs, 0),
    // A reply cut at the upstream connection lifetime is a transport event, not
    // a model choice. Counting them separately keeps "the model stopped" apart
    // from "the connection died mid-sentence".
    cutRows: rows.filter((row) => row.partial || row.endReason === "transport_cut").length,
    boundaryRows: rows.filter((row) => row.ms >= 29_000 && row.ms <= 31_000).length,
  }
}

const pad = (value, width) => String(value).padEnd(width)
const num = (value, width = 6) => String(value === null || value === undefined ? "-" : value).padStart(width)

async function runRung(continues, tasks) {
  const applied = await setContinues(continues)
  console.log("")
  console.log("=== maxStreamContinues = " + applied + " (verified by read-back) ===")
  const rows = []
  for (const taskDef of tasks) {
    for (let repeat = 0; repeat < REPEATS; repeat += 1) {
      const result = await task(taskDef)
      result.task = taskDef.name
      rows.push(result)
      const state = result.correct ? "PASS" : "FAIL"
      console.log(
        "  " + pad(state, 5) + pad(taskDef.name, 10) + "run " + (repeat + 1) + "/" + REPEATS +
        " chars=" + num(result.chars, 6) +
        " attempts=" + num(result.attempts, 2) +
        " continues=" + num(result.continues, 2) +
        " replays=" + num(result.replays, 2) +
        " cuts=" + num(result.upstreamCuts, 2) +
        " ms=" + num(result.ms, 7) +
        " end=" + pad(result.endReason || "-", 14) +
        " " + result.detail,
      )
      if (!result.correct && result.error) console.log("        error: " + String(result.error).slice(0, 180))
      // A short gap keeps the host from putting this provider into a routing
      // cooldown, which would turn a measurement into a wait.
      await sleep(1200)
    }
  }
  return { continues: applied, rows, summary: summarise(rows), tasks: perTask(rows, tasks) }
}

/**
 * Per-task reliability.
 *
 * A rung is only *reliable* for a task when every repeat of that task passed.
 * Reporting 2/3 as "correct" would hide exactly the failure this comparison is
 * looking for: a reply that sometimes reaches its closing marker and sometimes
 * gets cut at the 30 s connection lifetime.
 */
function perTask(rows, tasks) {
  return tasks.map((taskDef) => {
    const own = rows.filter((row) => row.task === taskDef.name)
    const passed = own.filter((row) => row.correct).length
    return { name: taskDef.name, passed, total: own.length, reliable: passed === own.length && own.length > 0 }
  })
}

async function main() {
  console.log("host  : " + HOST)
  console.log("model : " + MODEL)
  console.log("ladder: " + LADDER.join(", "))
  // HALO_CURSOR_MATRIX_ONLY selects tasks by name, which is how a single long
  // task can be swept across the whole ladder without paying for the short ones.
  const only = String(process.env.HALO_CURSOR_MATRIX_ONLY || "")
    .split(",")
    .map((value) => value.trim())
    .filter(Boolean)
  const tasks = only.length
    ? TASKS.filter((item) => only.includes(item.name))
    : TASKS.slice(0, TASK_LIMIT)
  if (!tasks.length) die("HALO_CURSOR_MATRIX_ONLY matched no task")
  console.log("tasks : " + tasks.map((item) => item.name).join(", "))

  const before = await settingsRow()
  const original = before.effective && before.effective.maxStreamContinues
  console.log("original maxStreamContinues: " + original)

  const rungs = []
  let failed = false
  try {
    for (const continues of LADDER) {
      try {
        rungs.push(await runRung(continues, tasks))
      } catch (err) {
        console.error("rung " + continues + " could not be measured: " + err.message)
        failed = true
      }
    }
  } finally {
    // Always restore the operator's setting, even when a rung threw.
    await setContinues(Number(original))
    console.log("")
    console.log("restored maxStreamContinues to " + original)
  }

  console.log("")
  console.log("=== comparison ===")
  console.log(
    pad("cap", 5) + pad("correct", 10) + pad("reliable", 10) + pad("cut", 6) +
    pad("ttftP50", 9) + pad("msP50", 8) + pad("upstream", 10) +
    pad("cont", 6) + pad("extraIn", 9) + pad("extraOut", 10),
  )
  for (const rung of rungs) {
    const s = rung.summary
    const reliable = rung.tasks.filter((item) => item.reliable).length
    console.log(
      pad(rung.continues, 5) +
      pad(s.correct + "/" + s.total, 10) +
      pad(reliable + "/" + rung.tasks.length, 10) +
      pad(s.cutRows, 6) +
      pad(s.ttftP50 === null ? "-" : s.ttftP50, 9) +
      pad(s.msP50, 8) +
      pad(s.attempts, 10) +
      pad(s.continues, 6) +
      pad(s.extraInputTokens, 9) +
      pad(s.extraOutputTokens, 10),
    )
  }
  console.log("")
  console.log("  reliable = every repeat of that task passed (a task that passes once")
  console.log("             and is cut once is not reliable)")
  for (const rung of rungs) {
    const unstable = rung.tasks.filter((item) => !item.reliable)
    if (!unstable.length) continue
    console.log(
      "  cap " + rung.continues + " unstable: " +
      unstable.map((item) => item.name + " " + item.passed + "/" + item.total).join(", "),
    )
  }

  // The recommendation is deliberately not "the rung with the highest success
  // rate": a higher cap only pays for itself when it converts a *failed* task into
  // a correct one, and it always costs extra upstream requests and tokens.
  const reliability = (rung) => rung.tasks.filter((item) => item.reliable).length
  const best = [...rungs].sort((a, b) => {
    // A task that only sometimes finishes is not a working default, so per-task
    // reliability outranks the raw pass count.
    if (reliability(b) !== reliability(a)) return reliability(b) - reliability(a)
    if (b.summary.correct !== a.summary.correct) return b.summary.correct - a.summary.correct
    if (a.summary.attempts !== b.summary.attempts) return a.summary.attempts - b.summary.attempts
    return a.summary.extraOutputTokens - b.summary.extraOutputTokens
  })[0]
  if (best) {
    console.log("")
    console.log(
      "best default by reliability, then correctness, then upstream cost: maxStreamContinues=" +
      best.continues + " (" + reliability(best) + "/" + best.tasks.length + " tasks reliable, " +
      best.summary.correct + "/" + best.summary.total + " runs correct, " +
      best.summary.attempts + " upstream requests, " + best.summary.continues + " continuations)",
    )
    const perfect = rungs.filter((rung) => reliability(rung) === rung.tasks.length)
    if (!perfect.length) {
      console.log("")
      console.log("NOTE: no rung made every task reliable. The upstream connection")
      console.log("      lifetime (~30 s) bounds each attempt, so a task that needs more")
      console.log("      than the cap allows cannot be completed at any setting tested.")
    }
  }

  if (failed) process.exit(1)
  const totalCorrect = rungs.reduce((sum, rung) => sum + rung.summary.correct, 0)
  if (totalCorrect === 0) die("no rung produced a correct task; the measurement proves nothing")
  console.log("")
  console.log("RECOVERY MATRIX DONE")
}

main().catch((err) => die(String(err && err.stack ? err.stack : err)))
