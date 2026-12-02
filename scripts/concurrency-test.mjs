#!/usr/bin/env node
/**
 * Real concurrency acceptance for the Halo Cursor provider plugin.
 *
 * Requirement (production plan §7): prove that concurrent requests do not
 * cross-talk, do not lose or overwrite diagnostics, and release their resources.
 * The WASM integration tests already prove the per-dispatch logic against a stub
 * host; this script drives the real host and the real upstream with 1, 2, 4 and 8
 * parallel requests and checks each answer against its own diagnostics record.
 *
 * What is asserted per level:
 *   - every request completes with a 200 and a finish_reason;
 *   - every response carries exactly one diagnostics comment;
 *   - the request ids of a wave are unique (no record is shared or overwritten);
 *   - each record reports the model that was requested and attempts >= 1;
 *   - each answer is non empty.
 *
 * Prompts are single words plus an index, so nothing sensitive reaches the wire
 * and nothing is written to disk.
 *
 * Usage:
 *   node scripts/concurrency-test.mjs
 *   HALO_CURSOR_CONCURRENCY_LEVELS="1 2 4 8 16" node scripts/concurrency-test.mjs
 *
 * Exit codes: 0 all levels passed, 1 a level failed, 2 setup failed.
 */

import fs from "node:fs"
import os from "node:os"
import path from "node:path"

const HOST = (process.env.AGENT2API_HOST || "http://127.0.0.1:3065").replace(/\/+$/, "")
const MODEL = process.env.HALO_CURSOR_CONCURRENCY_MODEL || "cursor/auto"
const PROVIDER = "halo-cursor"
const TIMEOUT_MS = Number(process.env.HALO_CURSOR_CONCURRENCY_TIMEOUT_MS || 180000)
const LEVELS = (process.env.HALO_CURSOR_CONCURRENCY_LEVELS || "1 2 4 8")
  .split(/[\s,]+/)
  .filter(Boolean)
  .map(Number)
  .filter((value) => Number.isFinite(value) && value > 0)
const CLIENT_UA =
  process.env.HALO_CURSOR_CONCURRENCY_UA ||
  "cursor-agent/2026.09.26 (Halo-Cursor-concurrency; darwin)"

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

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

function cooldownUntil(text) {
  const match = String(text || "").match(/"reset_at"\s*:\s*(\d{12,})/)
  return match ? Number(match[1]) : null
}

// --- one streaming completion ----------------------------------------------

function wordFor(index) {
  return "conc" + index
}

async function complete(index) {
  const started = Date.now()
  const state = {
    index,
    status: null,
    content: "",
    finish: null,
    done: false,
    diagnostics: [],
    comments: 0,
    error: null,
    retryAt: null,
    headMs: null,
    ms: 0,
  }
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), TIMEOUT_MS)
  try {
    const response = await fetch(HOST + "/v1/chat/completions", {
      method: "POST",
      headers: HEADERS,
      signal: controller.signal,
      body: JSON.stringify({
        model: MODEL,
        stream: true,
        messages: [
          {
            role: "user",
            content: "Reply with exactly this one word and nothing else: " + wordFor(index),
          },
        ],
      }),
    })
    state.status = response.status
    if (response.status !== 200) {
      const text = await response.text()
      state.error = text.slice(0, 400)
      state.retryAt = cooldownUntil(text)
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
          try { state.diagnostics.push(JSON.parse(line.slice(DIAG_PREFIX.length))) } catch {}
          continue
        }
        if (line.startsWith(": ")) {
          state.comments += 1
          continue
        }
        if (!line.startsWith("data: ")) continue
        const payload = line.slice(6).trim()
        if (payload === "[DONE]") {
          state.done = true
          continue
        }
        let frame = null
        try { frame = JSON.parse(payload) } catch { continue }
        if (frame.error) {
          state.error = (frame.error.code || "error") + ": " + String(frame.error.message || "")
          continue
        }
        for (const choice of frame.choices || []) {
          const delta = choice.delta || {}
          if (typeof delta.content === "string") {
            if (state.headMs === null) state.headMs = Date.now() - started
            state.content += delta.content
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

function healthy(state) {
  return (
    state.status === 200 &&
    !state.error &&
    state.done === true &&
    ["stop", "length"].includes(state.finish) &&
    state.content.length > 0
  )
}

// --- one wave ---------------------------------------------------------------

async function wave(level) {
  const started = Date.now()
  const states = await Promise.all(
    Array.from({ length: level }, (_, index) => complete(index)),
  )
  const wall = Date.now() - started

  const failures = []
  const cooldown = states.map((state) => state.retryAt).filter(Boolean)
  if (cooldown.length) {
    const wait = Math.max(...cooldown) - Date.now() + 1500
    await sleep(Math.max(wait, 1000))
    failures.push("host routing cooldown hit; wave repeated")
    states.length = 0
    states.push(...(await Promise.all(Array.from({ length: level }, (_, index) => complete(index)))))
  }

  const records = states.flatMap((state) => state.diagnostics)
  const ids = records.map((record) => record.requestId)
  const uniqueIds = new Set(ids)
  const report = {
    level,
    wall,
    ok: states.filter(healthy).length,
    done: states.filter((state) => state.done).length,
    comments: states.map((state) => state.comments),
    records: states.map((state) => state.diagnostics.length),
    ids: ids.length,
    uniqueIds: uniqueIds.size,
    headMs: states.map((state) => state.headMs).filter((value) => value !== null),
    errors: states.map((state) => state.error).filter(Boolean),
    notes: failures,
  }

  const problems = []
  for (const state of states) {
    if (!healthy(state)) problems.push("request " + state.index + " unhealthy: " + (state.error || "status " + state.status))
    if (state.diagnostics.length !== 1) problems.push("request " + state.index + " carried " + state.diagnostics.length + " diagnostics records")
    const record = state.diagnostics[0]
    if (record) {
      // The record carries the upstream run the plugin resolved ("auto" for
      // "cursor/auto"), so compare the tail of the requested model.
      const expected = MODEL.includes("/") ? MODEL.slice(MODEL.indexOf("/") + 1) : MODEL
      if (record.model !== expected && record.model !== MODEL) {
        problems.push("request " + state.index + " record model " + record.model)
      }
      if (!(record.attempts >= 1)) problems.push("request " + state.index + " record attempts " + record.attempts)
      if (typeof record.requestId !== "string" || !record.requestId) problems.push("request " + state.index + " record has no requestId")
    }
  }
  if (ids.length !== states.length) problems.push("records " + ids.length + " for " + states.length + " requests")
  if (uniqueIds.size !== ids.length) problems.push("duplicate requestIds in one wave: " + (ids.length - uniqueIds.size))
  if (states.length !== level) problems.push("wave did not run " + level + " requests")

  return { report, problems }
}

// --- usage snapshot concurrency --------------------------------------------

async function usageWave(level) {
  const started = Date.now()
  const responses = await Promise.all(
    Array.from({ length: level }, () => json("GET", "/api/accounts/usage/snapshot")),
  )
  const wall = Date.now() - started
  const bad = responses.filter((response) => response.status !== 200)
  return {
    report: { level, wall, ok: responses.length - bad.length, statuses: responses.map((r) => r.status) },
    problems: bad.length ? ["usage snapshot failed: " + bad.map((r) => r.status).join(",")] : [],
  }
}

// --- runner -----------------------------------------------------------------

function pad(value, width) {
  const text = String(value)
  return text.length >= width ? text : " ".repeat(width - text.length) + text
}

async function main() {
  await resolveAccount()
  const settings = await json("GET", "/api/plugins/provider-settings")
  const rows = (settings.body && settings.body.data && settings.body.data.settings) || []
  const row = rows.find((item) => item.provider === PROVIDER)
  const continues = row && row.effective ? row.effective.maxStreamContinues : null
  console.log("host      : " + HOST)
  console.log("model     : " + MODEL + "  (maxStreamContinues=" + continues + ")")
  console.log("levels    : " + LEVELS.join(", "))
  console.log("")

  const results = []
  let failed = 0
  for (const level of LEVELS) {
    const outcome = await wave(level)
    results.push({ kind: "chat", ...outcome })
    if (outcome.problems.length) failed += 1
    await sleep(2000)
  }
  const usage = await usageWave(Math.max(...LEVELS))
  results.push({ kind: "usage", ...usage })
  if (usage.problems.length) failed += 1

  console.log(pad("kind", 6) + pad("n", 4) + pad("ok", 5) + pad("done", 6) + pad("records", 9) + pad("unique", 8) + pad("wall_ms", 9) + "  verdict")
  for (const item of results) {
    const r = item.report
    const verdict = item.problems.length ? "FAIL" : "PASS"
    const records = item.kind === "chat" ? r.records.join("+") : "n/a"
    const unique = item.kind === "chat" ? r.uniqueIds + "/" + r.ids : "n/a"
    console.log(
      pad(item.kind, 6) + pad(r.level, 4) + pad(r.ok, 5) +
      pad(item.kind === "chat" ? r.done : r.ok, 7) + pad(records, 10) +
      pad(unique, 9) + pad(r.wall, 9) + "  " + verdict,
    )
    for (const note of item.problems) console.log("      " + note)
  }

  const heads = results.filter((item) => item.kind === "chat").flatMap((item) => item.report.headMs)
  if (heads.length) {
    heads.sort((a, b) => a - b)
    const pick = (q) => heads[Math.min(heads.length - 1, Math.floor(heads.length * q))]
    console.log("")
    console.log("first byte ms: p50=" + pick(0.5) + " p95=" + pick(0.95) + " max=" + heads[heads.length - 1])
  }
  if (failed) {
    console.log("")
    console.log("CONCURRENCY FAIL: " + failed + " level(s) did not hold")
    process.exit(1)
  }
  console.log("")
  console.log("CONCURRENCY PASS")
}

main().catch((err) => die(String(err && err.stack ? err.stack : err)))
