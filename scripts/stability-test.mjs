#!/usr/bin/env node
/**
 * Long-run stability measurement for the Halo Cursor provider plugin.
 *
 * Requirement (production plan §10): measure stability at a configurable scale and
 * report what actually happened - success rate, first-byte latency, cut rate,
 * continuation trigger and repair rate, and the error distribution. Nothing is
 * hidden to make a target look good: a request that ends partial is counted as a
 * failed task even when the HTTP status was 200.
 *
 * Scale is configurable and capped, so the run never spends more quota than the
 * operator allows:
 *   HALO_CURSOR_STABILITY_SHORT=100        short requests (default 100)
 *   HALO_CURSOR_STABILITY_LONG=20          long requests (default 20)
 *   HALO_CURSOR_STABILITY_CONCURRENCY=4    parallel requests per burst (default 4)
 *   HALO_CURSOR_STABILITY_MAX_REQUESTS=1000 hard cap on total requests
 *   HALO_CURSOR_STABILITY_LONG_SECONDS=40  content span a long request should reach
 *
 * Usage:
 *   node scripts/stability-test.mjs
 *   HALO_CURSOR_STABILITY_SHORT=10 HALO_CURSOR_STABILITY_LONG=2 node scripts/stability-test.mjs
 *
 * Exit codes: 0 all measurements completed, 1 a task failed, 2 setup failed.
 */

import fs from "node:fs"
import os from "node:os"
import path from "node:path"

const HOST = (process.env.AGENT2API_HOST || "http://127.0.0.1:3065").replace(/\/+$/, "")
const MODEL = process.env.HALO_CURSOR_STABILITY_MODEL || "cursor/auto"
const PROVIDER = "halo-cursor"
const SHORT = Number(process.env.HALO_CURSOR_STABILITY_SHORT || 100)
const LONG = Number(process.env.HALO_CURSOR_STABILITY_LONG || 20)
const CONCURRENCY = Number(process.env.HALO_CURSOR_STABILITY_CONCURRENCY || 4)
const MAX_REQUESTS = Number(process.env.HALO_CURSOR_STABILITY_MAX_REQUESTS || 1000)
const LONG_SECONDS = Number(process.env.HALO_CURSOR_STABILITY_LONG_SECONDS || 40)
const TIMEOUT_MS = Number(process.env.HALO_CURSOR_STABILITY_TIMEOUT_MS || 600000)
const CLIENT_UA = "cursor-agent/2026.09.26 (Halo-Cursor-stability; darwin)"
const DIAG_PREFIX = ": halo-cursor-diagnostics "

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

let budget = MAX_REQUESTS
function spend(count = 1) {
  budget -= count
  if (budget < 0) throw new Error("request budget exhausted (" + MAX_REQUESTS + ")")
}

// --- account quota ----------------------------------------------------------

/**
 * Reads the account's own quota for this provider.
 *
 * Requirement 3 asks for the real quota change as a cross-check on the token
 * counts: a plugin-side token total is an estimate derived from what upstream
 * reported, while the account balance is what was actually deducted. They are
 * reported side by side rather than reconciled, because the host caches the
 * snapshot and the upstream window moves in whole percentage points - a small
 * task can legitimately leave the balance unchanged.
 *
 * Returns null when the snapshot is unavailable, so a missing reading is
 * reported as missing instead of as zero.
 */
async function quota() {
  try {
    const response = await fetch(HOST + "/api/accounts/usage/snapshot", { headers: HEADERS })
    if (response.status !== 200) return null
    const payload = await response.json()
    const rows = (payload.data && payload.data.results) || []
    const row = rows.find((item) => {
      const sources = (item.usage && item.usage.quotaSources) || []
      return sources.some((source) => source.provider === PROVIDER)
    })
    if (!row || !row.usage) return null
    const windows = {}
    for (const source of row.usage.quotaSources || []) {
      if (source.provider !== PROVIDER) continue
      const value = typeof source.remainingPercent === "number" ? source.remainingPercent : null
      if (value !== null) windows[source.label] = value
    }
    return { available: typeof row.usage.available === "number" ? row.usage.available : null, windows }
  } catch {
    return null
  }
}

function quotaDelta(before, after) {
  if (!before || !after) return null
  const windows = {}
  for (const label of Object.keys(before.windows)) {
    if (label in after.windows) {
      windows[label] = Math.round((after.windows[label] - before.windows[label]) * 1000) / 1000
    }
  }
  return {
    available: before.available === null || after.available === null
      ? null
      : Math.round((after.available - before.available) * 1000) / 1000,
    windows,
  }
}

// --- one measured request ---------------------------------------------------

async function once(prompt, kind) {
  spend()
  const started = Date.now()
  const result = {
    kind,
    status: null,
    done: false,
    finish: null,
    chars: 0,
    ttft: null,
    ms: 0,
    error: null,
    code: null,
    endReason: null,
    attempts: 0,
    continues: 0,
    partial: false,
    retryAt: null,
    // Requirement 3: a cut that was repaired and a cut that ended the request are
    // different events. The plugin reports the true number of transport cuts in
    // the diagnostics record, so the report does not have to infer it from the
    // final end reason - which only ever shows the *last* attempt.
    upstreamCuts: 0,
    replays: 0,
    usageMissing: 0,
    extraInputTokens: 0,
    extraOutputTokens: 0,
    cooldownWaits: 0,
    cooldownMs: 0,
    // Requirement 3: a credential refresh and a Max Mode switch both open an
    // extra upstream request that the caller never asked for. They are counted
    // separately so the upstream request total can be reconciled.
    tokenRefreshes: 0,
    maxModeSwitches: 0,
    startedAt: Date.now(),
  }
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), TIMEOUT_MS)
  let records = 0
  try {
    const response = await fetch(HOST + "/v1/chat/completions", {
      method: "POST",
      headers: HEADERS,
      signal: controller.signal,
      body: JSON.stringify({
        model: MODEL,
        stream: true,
        messages: [{ role: "user", content: prompt }],
      }),
    })
    result.status = response.status
    if (response.status !== 200) {
      const text = await response.text()
      result.error = text.slice(0, 300)
      result.retryAt = cooldownUntil(text)
      try { result.code = JSON.parse(text).error.code } catch {}
      result.ms = Date.now() - started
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
            result.partial = !!record.partial
            result.endReason = record.endReason || null
            result.upstreamCuts = record.upstreamCuts || 0
            result.replays = record.replays || 0
            result.usageMissing = record.usageMissing || 0
            result.extraInputTokens = record.extraInputTokens || 0
            result.extraOutputTokens = record.extraOutputTokens || 0
            result.tokenRefreshes = record.tokenRefreshes || 0
            result.maxModeSwitches = record.maxModeSwitches || 0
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
  }
  return result
}

/**
 * Runs one logical task, waiting out a host routing cooldown when the host asks.
 *
 * Requirement 3 asks for two separate accounts here. A cooldown wait is host
 * throttling, not a provider failure and not recovery time, so it is added to
 * `cooldownWaits`/`cooldownMs` and subtracted from the reported task latency.
 * `ms` therefore stays the time the provider actually took, while
 * `wallMs` records the true end-to-end time the caller experienced.
 */
async function withCooldown(promptFactory, kind) {
  const startedAt = Date.now()
  let cooldownWaits = 0
  let cooldownMs = 0
  for (let attempt = 0; attempt < 4; attempt += 1) {
    const result = await once(promptFactory(), kind)
    result.cooldownWaits = cooldownWaits
    result.cooldownMs = cooldownMs
    if (!result.retryAt) {
      result.wallMs = Date.now() - startedAt
      result.ms = Math.max(0, result.wallMs - cooldownMs)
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
    kind,
    status: 429,
    done: false,
    finish: null,
    chars: 0,
    ttft: null,
    ms: 0,
    wallMs: Date.now() - startedAt,
    error: "routing cooldown",
    code: "routing_cooldown",
    endReason: null,
    attempts: 0,
    continues: 0,
    partial: false,
    upstreamCuts: 0,
    replays: 0,
    usageMissing: 0,
    extraInputTokens: 0,
    extraOutputTokens: 0,
    tokenRefreshes: 0,
    maxModeSwitches: 0,
    cooldownWaits,
    cooldownMs,
  }
}

function healthy(result) {
  return (
    result.status === 200 &&
    result.done &&
    ["stop", "length"].includes(result.finish) &&
    result.chars > 0 &&
    !result.partial
  )
}

function percentile(values, q) {
  if (!values.length) return null
  const sorted = [...values].sort((a, b) => a - b)
  const index = Math.min(sorted.length - 1, Math.floor(sorted.length * q))
  return sorted[index]
}

// --- phases -----------------------------------------------------------------

async function shortPhase() {
  const results = []
  const prompts = [
    "用一句话解释什么是幂等性。",
    "只回复两个字：收到",
    "用一句话说明 TCP 与 UDP 的区别。",
    "写一个 5 行的 Python 打印 1 到 5 的代码。",
  ]
  for (let index = 0; index < SHORT; index += 1) {
    const prompt = prompts[index % prompts.length]
    results.push(await withCooldown(() => prompt, "short"))
    if (index % 10 === 9) process.stderr.write("  short " + (index + 1) + "/" + SHORT + "\n")
    await sleep(300)
  }
  return results
}

async function burstPhase() {
  const results = []
  for (let round = 0; round < Math.max(1, Math.floor(SHORT / (CONCURRENCY * 5))); round += 1) {
    const wave = await Promise.all(
      Array.from({ length: CONCURRENCY }, (_, index) =>
        withCooldown(() => "只回复两个字：并发" + index, "burst"),
      ),
    )
    results.push(...wave)
    await sleep(1500)
  }
  return results
}

async function longPhase() {
  const results = []
  const targetChars = Math.max(1500, Math.round(LONG_SECONDS * 90))
  for (let index = 0; index < LONG; index += 1) {
    const prompt =
      "用中文写一篇约" + targetChars + "字的文章，主题是流式接口的超时设计：覆盖建连、首包、空闲、心跳、恢复与总预算，分小节展开；写到目标篇幅附近后立即总结并结束。"
    const result = await withCooldown(() => prompt, "long")
    results.push(result)
    process.stderr.write(
      "  long " + (index + 1) + "/" + LONG + " ms=" + result.ms +
      " attempts=" + result.attempts + " continues=" + result.continues +
      " endReason=" + result.endReason + "\n",
    )
    await sleep(1500)
  }
  return results
}

function summarise(label, results) {
  const total = results.length
  const ok = results.filter(healthy).length
  const ttfts = results.map((r) => r.ttft).filter((v) => typeof v === "number")
  const durations = results.map((r) => r.ms).filter((v) => v > 0)
  // Requirement 3: count the cuts upstream actually performed, not the requests
  // that ended on one. A request that was cut four times and repaired is a
  // success *and* four cuts; the old metric reported zero for it.
  const cut = results.reduce((sum, r) => sum + (r.upstreamCuts || 0), 0)
  const cutRequests = results.filter((r) => (r.upstreamCuts || 0) > 0).length
  const continued = results.filter((r) => r.continues > 0)
  const continuedOk = continued.filter(healthy).length
  const attempts = results.reduce((sum, r) => sum + (r.attempts || 0), 0)
  const replays = results.reduce((sum, r) => sum + (r.replays || 0), 0)
  const usageMissing = results.reduce((sum, r) => sum + (r.usageMissing || 0), 0)
  const extraInputTokens = results.reduce((sum, r) => sum + (r.extraInputTokens || 0), 0)
  const extraOutputTokens = results.reduce((sum, r) => sum + (r.extraOutputTokens || 0), 0)
  const cooldownWaits = results.reduce((sum, r) => sum + (r.cooldownWaits || 0), 0)
  const cooldownMs = results.reduce((sum, r) => sum + (r.cooldownMs || 0), 0)
  const tokenRefreshes = results.reduce((sum, r) => sum + (r.tokenRefreshes || 0), 0)
  const maxModeSwitches = results.reduce((sum, r) => sum + (r.maxModeSwitches || 0), 0)
  const resource = results.filter((r) => r.code === "cursor_plugin_resource_limit").length
  const codes = {}
  for (const result of results) {
    const code = result.code || (healthy(result) ? "ok" : "unclassified")
    codes[code] = (codes[code] || 0) + 1
  }
  return {
    label,
    total,
    ok,
    ttftP50: percentile(ttfts, 0.5),
    ttftP95: percentile(ttfts, 0.95),
    msP50: percentile(durations, 0.5),
    msP95: percentile(durations, 0.95),
    attempts,
    cut,
    cutRequests,
    replays,
    usageMissing,
    extraInputTokens,
    extraOutputTokens,
    cooldownWaits,
    cooldownMs,
    tokenRefreshes,
    maxModeSwitches,
    continued: continued.length,
    continuedOk,
    resource,
    codes,
  }
}

function row(summary) {
  const rate = summary.total ? ((summary.ok / summary.total) * 100).toFixed(1) + "%" : "n/a"
  const repair = summary.continued
    ? ((summary.continuedOk / summary.continued) * 100).toFixed(0) + "%"
    : "n/a"
  return [
    summary.label.padEnd(10),
    String(summary.total).padStart(4),
    rate.padStart(7),
    String(summary.ttftP50 ?? "-").padStart(6),
    String(summary.ttftP95 ?? "-").padStart(6),
    String(summary.msP50 ?? "-").padStart(7),
    String(summary.msP95 ?? "-").padStart(7),
    String(summary.attempts).padStart(9),
    String(summary.cut).padStart(5),
    String(summary.replays).padStart(7),
    String(summary.continued).padStart(6),
    repair.padStart(7),
    String(summary.resource).padStart(5),
  ].join(" ")
}

async function main() {
  console.log("host        : " + HOST)
  console.log("model       : " + MODEL)
  console.log("scale       : short=" + SHORT + " long=" + LONG + " concurrency=" + CONCURRENCY +
    " maxRequests=" + MAX_REQUESTS + " longSeconds=" + LONG_SECONDS)
  // Requirement 3: the client budget is not a spending cap. One client request can
  // open several upstream requests (replay, continuation, credential refresh,
  // Max Mode), so the real upstream request count is reported separately instead
  // of being implied by the client-side limit.
  console.log("budget      : " + MAX_REQUESTS + " client request(s) max; upstream requests are not bounded by this")
  console.log("")

  // Requirement 3: the account balance is read before and after the run so the
  // token accounting can be checked against what was actually deducted.
  const quotaBefore = await quota()
  const short = await shortPhase()
  const burst = await burstPhase()
  const long = await longPhase()
  const quotaAfter = await quota()

  const summaries = [summarise("short", short), summarise("burst", burst), summarise("long", long)]
  console.log("")
  console.log("phase        n   tasks  ttft50 ttft95    ms50    ms95  attempts   cut replays contin  repair  res")
  for (const summary of summaries) console.log(row(summary))

  const all = [...short, ...burst, ...long]
  const total = all.length
  const ok = all.filter(healthy).length
  // Requirement 3 asks for two different success numbers: the first-request
  // success rate (did the first upstream attempt deliver the task) and the final
  // task success rate (did the caller get a complete answer at all). Reporting
  // only the second hides how much of the result was paid for by recovery.
  const firstTry = all.filter((r) => healthy(r) && (r.attempts || 0) === 1).length
  const codes = {}
  for (const result of all) {
    const code = result.code || (healthy(result) ? "ok" : "unclassified")
    codes[code] = (codes[code] || 0) + 1
  }
  const ttfts = all.map((r) => r.ttft).filter((v) => typeof v === "number")
  console.log("")
  console.log("task success: " + ok + "/" + total + " (" + ((ok / total) * 100).toFixed(1) + "%)")
  console.log("first try   : " + firstTry + "/" + total + " (" + ((firstTry / total) * 100).toFixed(1) + "%) succeeded on one upstream attempt")
  console.log("ttft        : p50=" + percentile(ttfts, 0.5) + "ms p95=" + percentile(ttfts, 0.95) + "ms")
  const continued = all.filter((r) => r.continues > 0)
  console.log(
    "continuation: triggered " + continued.length + "/" + total +
    ", repaired " + continued.filter(healthy).length + "/" + continued.length,
  )
  // Requirement 3: report the two denominators separately. "Requests that ended
  // on a cut" was the old number and it under-reported, because a repaired cut
  // never appears in the final end reason.
  const cutTotal = all.reduce((sum, r) => sum + (r.upstreamCuts || 0), 0)
  const cutRequests = all.filter((r) => (r.upstreamCuts || 0) > 0).length
  const replays = all.reduce((sum, r) => sum + (r.replays || 0), 0)
  console.log("upstream cuts: " + cutTotal + " across " + cutRequests + "/" + total + " requests")
  console.log("replays      : " + replays + " (attempts that reached the caller with nothing)")
  // Requirement 3: the client request count is not a spending cap. Every replay,
  // continuation, credential refresh and Max Mode switch opens another upstream
  // request, so the real upstream total is reported explicitly.
  const upstreamRequests = all.reduce((sum, r) => sum + (r.attempts || 0), 0)
  const clientRequests = total
  console.log(
    "requests     : client=" + clientRequests + " upstream=" + upstreamRequests +
    " (" + (clientRequests ? (upstreamRequests / clientRequests).toFixed(2) : "n/a") + " upstream per client request)",
  )
  const usageMissing = all.reduce((sum, r) => sum + (r.usageMissing || 0), 0)
  const extraIn = all.reduce((sum, r) => sum + (r.extraInputTokens || 0), 0)
  const extraOut = all.reduce((sum, r) => sum + (r.extraOutputTokens || 0), 0)
  console.log("extra tokens : input=" + extraIn + " output=" + extraOut + " (spent on recovery, not on the answer)")
  if (usageMissing) console.log("usage missing: " + usageMissing + " attempt(s) without upstream token counts")
  const cooldownWaits = all.reduce((sum, r) => sum + (r.cooldownWaits || 0), 0)
  const cooldownMs = all.reduce((sum, r) => sum + (r.cooldownMs || 0), 0)
  if (cooldownWaits) {
    console.log("cooldown     : " + cooldownWaits + " host wait(s), " + cooldownMs + "ms excluded from provider latency")
  }
  const tokenRefreshes = all.reduce((sum, r) => sum + (r.tokenRefreshes || 0), 0)
  const maxModeSwitches = all.reduce((sum, r) => sum + (r.maxModeSwitches || 0), 0)
  // Requirement 3: these two open an extra upstream request that the caller did
  // not ask for, so they are listed next to the upstream request total instead of
  // being folded into it.
  console.log(
    "extra requests: credential refreshes=" + tokenRefreshes +
    " max-mode switches=" + maxModeSwitches,
  )
  const delta = quotaDelta(quotaBefore, quotaAfter)
  if (delta) {
    const windows = Object.keys(delta.windows)
      .map((label) => label + " " + delta.windows[label] + "pp")
      .join(", ")
    console.log(
      "account quota: available " + (delta.available === null ? "n/a" : delta.available) +
      (windows ? " (" + windows + ")" : "") +
      " - measured from the account snapshot, which the host caches",
    )
  } else {
    console.log("account quota: unavailable (snapshot missing) - not reported as zero")
  }
  console.log("resource     : " + all.filter((r) => r.code === "cursor_plugin_resource_limit").length + " limit hits")
  console.log("errors       : " + JSON.stringify(codes))
  console.log("")

  const failed = all.filter((result) => !healthy(result))
  if (failed.length) {
    const sample = failed.slice(0, 5).map((r) => r.kind + ":" + (r.code || "?") + ":" + (r.endReason || "-"))
    console.log("failed tasks (first 5): " + sample.join(", "))
    console.log("STABILITY: " + failed.length + " task(s) did not complete")
    process.exit(1)
  }
  console.log("STABILITY PASS")
}

main().catch((err) => die(String(err && err.stack ? err.stack : err)))
