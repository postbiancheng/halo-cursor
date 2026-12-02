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

async function withCooldown(promptFactory, kind) {
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const result = await once(promptFactory(), kind)
    if (!result.retryAt) return result
    const wait = result.retryAt - Date.now() + 1500
    if (wait > 0) await sleep(wait)
  }
  return { kind, status: 429, done: false, finish: null, chars: 0, ttft: null, ms: 0, error: "routing cooldown", code: "routing_cooldown", endReason: null, attempts: 0, continues: 0, partial: false }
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
  const cut = results.filter((r) => r.endReason === "transport_cut").length
  const continued = results.filter((r) => r.continues > 0)
  const continuedOk = continued.filter(healthy).length
  const attempts = results.reduce((sum, r) => sum + (r.attempts || 0), 0)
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
  console.log("")

  const short = await shortPhase()
  const burst = await burstPhase()
  const long = await longPhase()

  const summaries = [summarise("short", short), summarise("burst", burst), summarise("long", long)]
  console.log("")
  console.log("phase        n   tasks  ttft50 ttft95    ms50    ms95  attempts   cut contin  repair  res")
  for (const summary of summaries) console.log(row(summary))

  const all = [...short, ...burst, ...long]
  const total = all.length
  const ok = all.filter(healthy).length
  const codes = {}
  for (const result of all) {
    const code = result.code || (healthy(result) ? "ok" : "unclassified")
    codes[code] = (codes[code] || 0) + 1
  }
  const ttfts = all.map((r) => r.ttft).filter((v) => typeof v === "number")
  console.log("")
  console.log("task success: " + ok + "/" + total + " (" + ((ok / total) * 100).toFixed(1) + "%)")
  console.log("ttft        : p50=" + percentile(ttfts, 0.5) + "ms p95=" + percentile(ttfts, 0.95) + "ms")
  const continued = all.filter((r) => r.continues > 0)
  console.log(
    "continuation: triggered " + continued.length + "/" + total +
    ", repaired " + continued.filter(healthy).length + "/" + continued.length,
  )
  console.log("upstream cut: " + all.filter((r) => r.endReason === "transport_cut").length + "/" + total)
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
