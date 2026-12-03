#!/usr/bin/env node
/**
 * Output-integrity verification for the Halo Cursor provider plugin.
 *
 * Requirement 2 of the 0.2.3 plan: a reply is only "complete" if its *content*
 * is complete. `finish_reason` and a `[DONE]` terminator prove the transport
 * closed cleanly; they say nothing about whether a resumed generation dropped a
 * line, repeated a paragraph, or produced a program that no longer parses. Every
 * case below therefore asserts on the reply text itself.
 *
 * The generator prompt asks for output with a checkable structure: numbered
 * lines, a fixed length, a whole program. Each case then verifies that structure.
 *
 * What this script can and cannot prove:
 *
 *   A continuation is NOT a lossless resume. The upstream is re-sampled from a
 *   folded-back transcript, so the second sample can drop, repeat or reorder
 *   content at the seam. This script detects those failures when they happen; it
 *   cannot rule them out, and a passing run is evidence, not a guarantee.
 *
 * Usage:
 *   node scripts/output-integrity.mjs
 *   HALO_CURSOR_INTEGRITY_CASES=numbered,code node scripts/output-integrity.mjs
 *   HALO_CURSOR_INTEGRITY_MODEL=cursor/claude-4.5-sonnet node scripts/output-integrity.mjs
 *
 * Exit codes: 0 every case verified, 1 a case produced wrong content, 2 setup.
 */

import fs from "node:fs"
import os from "node:os"
import path from "node:path"

const HOST = (process.env.AGENT2API_HOST || "http://127.0.0.1:3065").replace(/\/+$/, "")
const MODEL = process.env.HALO_CURSOR_INTEGRITY_MODEL || "cursor/auto"
const TIMEOUT_MS = Number(process.env.HALO_CURSOR_INTEGRITY_TIMEOUT_MS || 600000)
const ONLY = (process.env.HALO_CURSOR_INTEGRITY_CASES || "").split(",").map((s) => s.trim()).filter(Boolean)
const CLIENT_UA = "cursor-agent/2026.09.26 (Halo-Cursor-integrity; darwin)"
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
  die("no API key: set AGENT2API_API_KEY")
}

const HEADERS = {
  "content-type": "application/json",
  authorization: "Bearer " + apiKey(),
  "user-agent": CLIENT_UA,
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

function cooldownUntil(text) {
  const match = text.match(/"reset_at"\s*:\s*(\d{12,})/)
  return match ? Number(match[1]) : null
}

/**
 * One streaming completion, collecting the reply text and the diagnostics record.
 *
 * Only visible content deltas are accumulated: reasoning is excluded because a
 * resumed generation may legitimately re-emit reasoning, and mixing the two
 * would make a repeat look like corrupted text.
 */
async function completionOnce(prompt) {
  const state = {
    text: "",
    reasoning: "",
    finish: null,
    done: false,
    status: 0,
    error: null,
    diagnostics: null,
    retryAt: null,
    frames: 0,
    startedAt: Date.now(),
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
        messages: [{ role: "user", content: prompt }],
      }),
    })
    state.status = response.status
    if (response.status !== 200) {
      const body = await response.text()
      state.error = body.slice(0, 300)
      state.retryAt = cooldownUntil(body)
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
            state.diagnostics = JSON.parse(line.slice(DIAG_PREFIX.length))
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
        try {
          frame = JSON.parse(payload)
        } catch {
          continue
        }
        state.frames += 1
        if (frame.error) {
          state.error = String(frame.error.message || "")
          continue
        }
        for (const choice of frame.choices || []) {
          const delta = choice.delta || {}
          if (typeof delta.content === "string") state.text += delta.content
          if (typeof delta.reasoning_content === "string") state.reasoning += delta.reasoning_content
          if (choice.finish_reason) state.finish = choice.finish_reason
        }
      }
    }
  } catch (err) {
    state.error = String(err && err.message ? err.message : err)
  } finally {
    clearTimeout(timer)
    state.ms = Date.now() - state.startedAt
  }
  return state
}

async function completion(prompt) {
  for (let attempt = 0; attempt < 4; attempt += 1) {
    const state = await completionOnce(prompt)
    if (!state.retryAt) return state
    const wait = state.retryAt - Date.now() + 1500
    if (wait > 0) await sleep(wait)
  }
  die("host routing cooldown never cleared")
}

// --- content checks ---------------------------------------------------------

/**
 * A numbered list is the sharpest test for a resumed generation: a dropped line,
 * a repeated line or an out-of-order line all break the arithmetic.
 */
function checkNumbered(text) {
  const numbers = [...text.matchAll(/^\s*(\d+)[.、)]/gm)].map((match) => Number(match[1]))
  if (numbers.length < 10) return { ok: false, detail: "expected at least 10 numbered lines, saw " + numbers.length }
  for (let index = 0; index < numbers.length; index += 1) {
    if (numbers[index] !== index + 1) {
      return {
        ok: false,
        detail: "line " + (index + 1) + " is numbered " + numbers[index] + " (repeat, gap or reorder)",
      }
    }
  }
  return { ok: true, detail: numbers.length + " consecutive lines" }
}

/**
 * A long body with explicit markers. The markers prove the whole body arrived
 * including its tail; the length proves no chunk was dropped in the middle.
 *
 * The bound is a floor, not an exact count. An "exactly N characters" task makes
 * the model count while it writes, and cursor/auto then reasons for minutes
 * without emitting a single character: measured at 186 s and 13 866 reasoning
 * characters across 6 attempts, ending with zero text. That is the model's
 * behaviour on a self-counting task, not a streaming defect, so the case asks
 * for a natural long article and checks that at least the requested amount
 * arrived instead of demanding a machine-precise count.
 */
function checkFixedLength(text, minimumChars) {
  const start = text.indexOf("BEGIN-BODY")
  const stop = text.indexOf("END-BODY")
  if (start < 0 || stop < 0) return { ok: false, detail: "missing BEGIN-BODY/END-BODY marker" }
  const body = text.slice(start + "BEGIN-BODY".length, stop)
  const length = [...body].length
  if (length < minimumChars) {
    return { ok: false, detail: "body is " + length + " chars, expected at least " + minimumChars }
  }
  return { ok: true, detail: length + " chars between markers (minimum " + minimumChars + ")" }
}

/**
 * A complete program is checked by parsing it, not by reading it: a resumed
 * generation that drops a brace produces text that looks fine and does not run.
 */
function checkProgram(text, language) {
  const fence = text.match(/```(?:js|javascript|python|py)?\n([\s\S]*?)```/)
  if (!fence) return { ok: false, detail: "no fenced code block found" }
  const code = fence[1]
  if (language === "javascript") {
    try {
      new Function(code)
    } catch (err) {
      return { ok: false, detail: "generated JavaScript does not parse: " + err.message }
    }
    return { ok: true, detail: code.split("\n").length + " lines parse" }
  }
  if (language === "python") {
    const braces = (code.match(/[()\[\]{}]/g) || []).length
    if (braces % 2 !== 0) return { ok: false, detail: "unbalanced brackets in generated Python" }
    if (!/def\s+\w+/.test(code)) return { ok: false, detail: "generated Python has no function definition" }
    return { ok: true, detail: code.split("\n").length + " lines balanced" }
  }
  return { ok: true, detail: "not parsed" }
}

/**
 * A Markdown document must keep its fence pairs: a resume that drops an opening
 * or closing fence turns the rest of the reply into code.
 */
function checkMarkdown(text) {
  const fences = (text.match(/^```/gm) || []).length
  if (fences < 2) return { ok: false, detail: "expected at least one fenced block, saw " + fences + " fence markers" }
  if (fences % 2 !== 0) return { ok: false, detail: "unbalanced code fences (" + fences + ")" }
  const headings = (text.match(/^#{1,3}\s+/gm) || []).length
  if (headings < 2) return { ok: false, detail: "expected at least 2 headings, saw " + headings }
  return { ok: true, detail: fences / 2 + " fenced blocks, " + headings + " headings" }
}

/**
 * Multi-language text: every marker has to appear exactly once, in order. A
 * repeat at the resume seam shows up as a marker appearing twice.
 */
function checkMultilingual(text, markers) {
  let cursor = 0
  for (const marker of markers) {
    const first = text.indexOf(marker)
    if (first < 0) return { ok: false, detail: "missing marker " + marker }
    const second = text.indexOf(marker, first + marker.length)
    if (second >= 0) return { ok: false, detail: "marker repeated at the seam: " + marker }
    if (first < cursor) return { ok: false, detail: "marker out of order: " + marker }
    cursor = first
  }
  return { ok: true, detail: markers.length + " markers in order, none repeated" }
}

// --- cases ------------------------------------------------------------------

const CASES = [
  {
    name: "numbered",
    title: "consecutive numbered lines",
    prompt:
      "请输出一个从 1 到 40 的编号列表，每行格式严格为“数字. 内容”，内容用一句话说明该数字的用途。不要输出任何其他文字，不要重复编号，不要跳号。",
    check: (state) => checkNumbered(state.text),
  },
  {
    name: "fixed",
    title: "long body between markers",
    prompt:
      "请先输出一行 BEGIN-BODY，然后写一篇不少于 1200 字的中文说明（主题：HTTP 流式传输的缓冲区管理），再输出一行 END-BODY。BEGIN-BODY 与 END-BODY 必须各自独占一行，中间不要出现这两个词。直接写正文，不要先规划字数。",
    check: (state) => checkFixedLength(state.text, 1200),
  },
  {
    name: "code",
    title: "complete runnable program",
    prompt:
      "请输出一个完整的 JavaScript 函数，函数名为 sumPrimes，接收 n 并返回小于 n 的所有质数之和，附带 module.exports。只输出一个 js 代码块，代码块内不要有省略号或占位注释，确保语法完整可运行。",
    check: (state) => checkProgram(state.text, "javascript"),
  },
  {
    name: "markdown",
    title: "Markdown document with balanced fences",
    prompt:
      "请写一篇 Markdown 技术笔记，主题是流式接口的错误处理。要求：至少两个二级或三级标题；至少一个完整代码块（成对围栏）；正文不少于 600 字。不要省略任何部分。",
    check: (state) => checkMarkdown(state.text),
  },
  {
    name: "multilingual",
    title: "multi-language text in order",
    prompt:
      "请依次用中文、英文、日文、法文各写一段 100 字左右的介绍（主题：软件可靠性），每段以 [ZH] [EN] [JA] [FR] 标记开头，四个标记各出现一次且顺序如此。不要重复任何段落。",
    check: (state) => checkMultilingual(state.text, ["[ZH]", "[EN]", "[JA]", "[FR]"]),
  },
  {
    name: "python",
    title: "complete Python program",
    prompt:
      "请输出一个完整的 Python 模块，包含函数 fib(n) 返回前 n 个斐波那契数，以及 if __name__ == '__main__' 的入口。只输出一个 python 代码块，不要省略号，确保括号配对完整。",
    check: (state) => checkProgram(state.text, "python"),
  },
]

function selected() {
  if (!ONLY.length) return CASES
  const byName = new Map(CASES.map((item) => [item.name, item]))
  return ONLY.map((name) => {
    const found = byName.get(name)
    if (!found) die("unknown case: " + name + " (known: " + [...byName.keys()].join(", ") + ")")
    return found
  })
}

async function main() {
  console.log("host   : " + HOST)
  console.log("model  : " + MODEL)
  console.log("cases  : " + selected().map((item) => item.name).join(", "))
  console.log("")
  const rows = []
  let failures = 0
  for (const item of selected()) {
    const state = await completion(item.prompt)
    let verdict
    if (state.status !== 200 || !state.done) {
      verdict = { ok: false, detail: "transport did not complete (status " + state.status + ", done " + state.done + ")" }
    } else if (!state.text.trim()) {
      verdict = { ok: false, detail: "empty reply" }
    } else {
      try {
        verdict = item.check(state)
      } catch (err) {
        verdict = { ok: false, detail: "check threw: " + String(err && err.message ? err.message : err) }
      }
    }
    if (!verdict.ok) failures += 1
    const record = state.diagnostics
    rows.push({
      name: item.name,
      ok: verdict.ok,
      detail: verdict.detail,
      chars: [...state.text].length,
      attempts: record ? record.attempts : null,
      continues: record ? record.continues : null,
      cuts: record ? record.upstreamCuts : null,
      endReason: record ? record.endReason : null,
      partial: record ? record.partial : null,
      ms: state.ms,
    })
    console.log(
      (verdict.ok ? "PASS " : "FAIL ") + item.name.padEnd(12) +
      " chars=" + String(rows.at(-1).chars).padStart(5) +
      " attempts=" + String(rows.at(-1).attempts).padStart(2) +
      " continues=" + String(rows.at(-1).continues).padStart(2) +
      "  " + verdict.detail,
    )
    await sleep(1500)
  }

  console.log("")
  const continued = rows.filter((row) => (row.continues || 0) > 0)
  console.log("cases        : " + (rows.length - failures) + "/" + rows.length + " verified")
  console.log(
    "continuation : " + continued.length + " case(s) needed it, " +
    continued.filter((row) => row.ok).length + " verified afterwards",
  )
  console.log("upstream cuts: " + rows.reduce((sum, row) => sum + (row.cuts || 0), 0))
  if (continued.length) {
    console.log("")
    console.log("NOTE: a continuation is not a lossless resume. The reply above was")
    console.log("      produced by more than one upstream sample, so its correctness is")
    console.log("      evidence from this run, not a guarantee for every run.")
  }
  console.log("")
  if (failures) {
    console.log("INTEGRITY: " + failures + " case(s) produced wrong content")
    process.exit(1)
  }
  console.log("INTEGRITY PASS")
}

main().catch((err) => die(String(err && err.stack ? err.stack : err)))
