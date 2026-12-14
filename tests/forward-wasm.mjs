import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"
import { gzipSync } from "node:zlib"

const wasm = new WebAssembly.Module(readFileSync(process.argv[2] ??
  "target/wasm32-unknown-unknown/release/agent2api_halo_cursor.wasm"))
const concat = (...parts) => Buffer.concat(parts)
function varint(value) {
  const bytes = []
  while (value >= 128) {
    bytes.push(value % 128 + 128)
    value = Math.floor(value / 128)
  }
  bytes.push(value)
  return Buffer.from(bytes)
}

function field(num, value) {
  if (typeof value === "number") return concat(varint(num * 8), varint(value))
  const bytes = Buffer.from(value)
  return concat(varint(num * 8 + 2), varint(bytes.length), bytes)
}
function frame(bytes, flags = 0) {
  const header = Buffer.alloc(5)
  header[0] = flags
  header.writeUInt32BE(bytes.length, 1)
  return concat(header, bytes)
}

const update = (num, value) => frame(field(1, field(num, value)))
const content = (text) => update(1, field(1, text))
const usage = update(14, concat(field(1, 4), field(2, 2)))
const toolCount = (count) => update(27, field(1, count))
const end = (data = {}) => frame(Buffer.from(JSON.stringify(data)), 2)
const failedEnd = end({error: {code: "unavailable", message: "test unavailable"}})
const maxRequired = {error: {code: "failed_precondition", details: [
  {debug: {details: {title: "Max Mode Required"}}},
]}}
const tool = (id) => frame(field(2, concat(field(1, 1), field(11, concat(field(3, id), field(5, "lookup"))))))
// The MCP catalogue handshake: an exec that carries no tool call, only the
// plugin's own tool-catalogue service (exec field 36).
const mcpHandshake = (id = 3) => frame(field(2, concat(field(1, id), field(36, Buffer.alloc(0)))))

function requestLength(bytes) {
  assert.equal(bytes[0], 10)
  let value = 0
  let offset = 1
  for (let scale = 1; ; scale *= 128) {
    const byte = bytes[offset++]
    value += (byte & 127) * scale
    if (byte < 128) return [offset, value]
  }
}

function hostRun(scenario) {
  let instance
  let reply
  let random = 0
  let attempt = -1
  let tick = 0
  const streams = new Map()
  // Requirement 13: the plugin keeps a bounded diagnostics ring in host session
  // storage, which is the only durable channel the SDK exposes (no log method).
  const session = new Map()
  // `active` is the scenario of the request currently running, so a second
  // invocation on the same instance can supply its own attempts and settings.
  let active = scenario
  let accountSecret = scenario.secret ?? {accessToken: "test-token", expiresAt: 2_000_000_000_000, identity: "cursor:test"}
  let scenarioAttempts = []
  let snapshot = scenario.snapshot ?? {revision: 0, schema: 1, compatible: true, value: null}
  const events = []
  const calls = []
  const sleeps = []
  const appended = []
  const runAuthorizations = []
  const memory = () => Buffer.from(instance.exports.memory.buffer)
  const base64 = (data) => Buffer.from(data).toString("base64")
  function call(pointer, length) {
    const {method, params} = JSON.parse(memory().subarray(pointer, pointer + length).toString())
    calls.push(method)
    let result = null
    let error
    switch (method) {
      case "account.get":
        result = {secret: accountSecret}
        if (active.accountError) error = active.accountError
        break
      case "account.update":
        assert.deepEqual(params.expect, accountSecret)
        accountSecret = params.secret
        result = {updated: true}
        break
      case "clock.now":
        result = 1_700_000_000_000 + tick
        break
      case "clock.sleep":
        sleeps.push(params.milliseconds)
        tick += params.milliseconds
        break
      case "state.get":
        result = snapshot
        break
      case "state.compare_exchange":
        assert.equal(params.revision, snapshot.revision)
        snapshot = {...snapshot, value: params.value, revision: snapshot.revision + 1}
        result = {updated: true}
        break
      case "lock.acquire":
        result = "test-lock"
        break
      case "session.get":
        result = session.has(params.id) ? session.get(params.id) : null
        break
      case "session.put":
        session.set(params.id, params.value)
        break
      case "session.remove":
        session.delete(params.id)
        break
      case "lock.release":
      case "catalog.get":
      case "stream.head":
      case "http.close":
        break
      case "settings.get":
        if (active.settings && params.key in active.settings) result = active.settings[params.key]
        else if (active.settingsErrors && params.key in active.settingsErrors) error = active.settingsErrors[params.key]
        else error = active.settingsError
        break
      case "random.bytes":
        result = base64(Buffer.alloc(params.length, ++random))
        break
      case "stream.chunk":
        if (active.cancelOnChunk && events.length === 1) {
          error = {message: "test cancel", status: 499}
          break
        }
        events.push(Buffer.from(params.data, "base64").toString())
        break
      case "http.open": {
        const path = new URL(params.url).pathname
        const configured = active.httpResponses?.[path]
        if (configured) {
          streams.set(path, configured.chunks ?? [])
          result = {status: configured.status ?? 200, id: path, headers: {}}
        } else if (path.endsWith("/RunSSE")) {
          runAuthorizations.push(params.headers.authorization)
          assert.equal(params.headers["connect-timeout-ms"], undefined)
          assert.equal(params.timeout_ms, undefined)
          const config = scenarioAttempts[++attempt]
          assert.ok(config, "unexpected replay")
          const id = "run-" + attempt
          streams.set(id, config.chunks)
          result = {status: config.status ?? 200, id, headers: config.headers ?? {}}
        } else {
          assert.ok(params.url.endsWith("/BidiAppend"), "chat must not fetch model discovery")
          assert.equal(params.headers["connect-timeout-ms"], undefined)
          const config = scenarioAttempts[attempt]
          const bytes = Buffer.from(params.body, "base64")
          const [start, length] = requestLength(bytes)
          const message = Buffer.from(bytes.subarray(start, start + length).toString(), "hex")
          const id = "append-" + appended.length
          const initial = !appended.some((row) => row.attempt === attempt)
          appended.push({attempt, message})
          if (initial && config.appendTransportError) {
            error = {message: "test append connection interrupted", status: 502}
            break
          }
          if (initial && config.kvLookup) {
            let state = message
            for (let i = 0; i < 2; i++) {
              const [start, length] = requestLength(state)
              state = state.subarray(start, start + length)
            }
            if (config.kvLookup === "all") {
              // Ask for every blob the request's state names, so a test can see
              // what the plugin folded back into the transcript. The blob bytes
              // never travel in the request body itself: the upstream has to ask.
              for (let at = 0; at + 34 <= state.length; at++) {
                if (state[at] !== 0x0a || state[at + 1] !== 0x20) continue
                const hash = state.subarray(at + 2, at + 34)
                config.chunks.unshift(frame(field(4, concat(field(1, 1), field(2, field(1, hash))))))
                at += 33
              }
            } else {
              const tag = config.kvLookup === "history" ? 0x0a : 0x42
              const offset = state.indexOf(Buffer.from([tag, 0x20]))
              assert.notEqual(offset, -1)
              const hash = state.subarray(offset + 2, offset + 34)
              config.chunks.unshift(frame(field(4, concat(field(1, 1), field(2, field(1, hash))))))
            }
          }
          if (initial) {
            const chunks = config.appendError ? [JSON.stringify(config.appendError)] : config.appendChunks
            streams.set(id, [...(chunks ?? [])])
          } else {
            streams.set(id, [])
          }
          result = {status: initial && config.appendError ? 400 : 200, id, headers: {}}
        }
        break
      }
      case "http.read": {
        const source = streams.get(params.id)
        assert.ok(source, "unknown response id")
        tick += active.readStep ?? 0
        const config = scenarioAttempts[attempt]
        // readError is for the RunSSE download only; BidiAppend bodies are empty OK.
        if (String(params.id).startsWith("run-") && !source.length && config?.readError) {
          error = config.readError
          break
        }
        if (String(params.id).startsWith("run-") && !source.length) tick += config?.eofDelay ?? 0
        result = source.length ? {data: base64(source.shift())} : {done: true}
        break
      }
      default:
        throw Error("unexpected host call " + method)
    }
    reply = Buffer.from(JSON.stringify(error ? {error} : {result}))
    return reply.length
  }
  // The instance is created before the first request so the host helpers can
  // address its memory; `invoke` then runs each request against the same
  // instance, which is what lets a regression test prove that per-request state
  // (counters, continuation budget, diagnostics) does not leak between calls.
  instance = new WebAssembly.Instance(wasm, {agent2api: {
    call,
    read(pointer) {
      reply.copy(memory(), pointer)
      return reply.length
    },
  }})
  function invoke(scenario) {
    active = scenario
    attempt = -1
    // Transport activity belongs to one request; session and snapshot stay
    // cumulative because they model host-side durable state.
    events.length = 0
    calls.length = 0
    appended.length = 0
    runAuthorizations.length = 0
    sleeps.length = 0
    scenarioAttempts = (scenario.attempts ?? []).map((config) => ({...config, chunks: [...config.chunks]}))
    const body = scenario.body ?? {
      model: "auto", messages: [{role: "user", content: "fixture"}],
      tools: [{type: "function", function: {name: "lookup"}}],
    }
    const data = Buffer.from(JSON.stringify({
      method: scenario.method ?? "conversation",
      params: scenario.params ?? {body},
    }))
    const pointer = instance.exports.a2a_alloc(data.length)
    data.copy(memory(), pointer)
    const packed = instance.exports.a2a_call(pointer, data.length)
    const start = Number(packed & 0xffffffffn)
    const output = JSON.parse(memory().subarray(start, start + Number(packed >> 32n)).toString())
    return output
  }
  const output = invoke(scenario)
  return {
    invoke,
    output, calls, sleeps, appended, snapshot, session, runAuthorizations,
    // Getters, not snapshots: a test that runs a second request on the same
    // instance must observe the second request's transport activity, not the
    // first one's.
    get elapsed() {
      return tick
    },
    get attempts() {
      return attempt + 1
    },
    get done() {
      return events.some((line) => line === "data: [DONE]\n\n")
    },
    // SSE framing, not string slicing: comments are legal events that carry no
    // JSON payload (the plugin puts its per-request diagnostics there).
    get frames() {
      return events
        .filter((line) => line.startsWith("data: ") && !line.includes("[DONE]"))
        .map((line) => JSON.parse(line.slice(6)))
    },
    get comments() {
      return events.filter((line) => line.startsWith(": ")).map((line) => line.slice(2).trim())
    },
    get raw() {
      return events.join("")
    },
    get diagnostics() {
      const prefix = "halo-cursor-diagnostics "
      const line = this.comments.filter((entry) => entry.startsWith(prefix)).at(-1)
      return line ? JSON.parse(line.slice(prefix.length)) : null
    },
    // Requirement §8: the linear memory the module actually reserves, so a test
    // can bound growth instead of trusting a compile-time assertion.
    get memoryBytes() {
      return instance.exports.memory.buffer.byteLength
    },
  }
}

// Requirement §8: the resource bounds are enforced, carry the canonical code,
// and do not let one request inflate the instance without limit. These are
// measurements of the module own linear memory, not of host RSS.
test("a request body beyond the limit is refused before any upstream call", () => {
  const run = hostRun({
    body: {model: "auto", messages: [{role: "user", content: "x".repeat(5 * 1024 * 1024)}]},
    attempts: [],
  })
  assert.equal(run.output.error.code, "cursor_plugin_resource_limit")
  assert.match(run.output.error.message, /4 MiB/)
  assert.equal(run.attempts, 0)
  assert.equal(run.calls.filter((call) => call === "http.open").length, 0)
})

test("a frame that declares more than the frame limit is a resource limit", () => {
  const header = Buffer.alloc(5)
  header[0] = 0
  header.writeUInt32BE(2 * 1024 * 1024 + 1, 1)
  const run = hostRun({attempts: [{chunks: [header]}]})
  assert.equal(run.output.error.code, "cursor_plugin_resource_limit")
  assert.match(run.output.error.message, /大小限制/)
})

test("a runaway upstream hits the reply buffer bound instead of growing forever", () => {
  const chunk = "y".repeat(1024 * 1024)
  const run = hostRun({
    attempts: [{chunks: Array.from({length: 9}, (_, index) => content(chunk + index))}],
  })
  assert.equal(run.output.error.code, "cursor_plugin_resource_limit")
  assert.match(run.output.error.message, /缓冲上限/)
  assert.equal(run.done, false)
})

test("repeated large requests keep the module memory bounded", (t) => {
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "z".repeat(3 * 1024 * 1024)}],
    },
    attempts: [{chunks: [content("one"), end()]}],
  })
  const after = [run.memoryBytes]
  for (let index = 0; index < 2; index += 1) {
    // Each replay is a full request against the same instance, which is what a
    // long-lived plugin instance actually sees.
    run.invoke({
      body: {
        model: "auto",
        messages: [{role: "user", content: "z".repeat(3 * 1024 * 1024)}],
      },
      attempts: [{chunks: [content("again"), end()]}],
    })
    after.push(run.memoryBytes)
  }
  // The declaration is 128 MiB; one 3 MiB request may not push the module past
  // a third of it, and repeating the request must not keep growing.
  assert.ok(after[0] > 0)
  assert.ok(after[0] < 48 * 1024 * 1024, "first run grew to " + after[0])
  assert.ok(after[2] <= after[0] * 2, "memory kept growing: " + after.join(","))
  t.diagnostic("linear memory after each request (bytes): " + after.join(", "))
})

test("empty reads back off instead of spinning until the fuel window is exhausted", () => {
  const run = hostRun({attempts: [{chunks: [Buffer.alloc(0), Buffer.alloc(0), content("ok"), end()]}]})
  assert.equal(run.done, true)
  assert.equal(run.frames.at(-1).choices[0].finish_reason, "stop")
  assert.equal(run.calls.filter((method) => method === "clock.sleep").length, 2)
  assert.equal(run.elapsed, 150)
})

test("sustained empty reads cap at one second and real data resets the delay", () => {
  const run = hostRun({attempts: [{chunks: [
    ...Array.from({length: 7}, () => Buffer.alloc(0)),
    content("ok"), Buffer.alloc(0), Buffer.alloc(0), end(),
  ]}]})
  assert.equal(run.done, true)
  assert.deepEqual(run.sleeps, [50, 100, 200, 400, 800, 1000, 1000, 50, 100])
})

test("normal completion preserves trailing usage and supports arbitrary framing", () => {
  const data = concat(content("hello"), usage, end({metadata: {}}))
  const run = hostRun({attempts: [{chunks: [data.subarray(0, 3), data.subarray(3, 12), data.subarray(12)]}]})
  assert.equal(run.output.result, null)
  assert.equal(run.done, true)
  assert.equal(run.frames.at(-1).choices[0].finish_reason, "stop")
  assert.equal(run.frames.at(-1).usage.total_tokens, 6)
  assert.equal(run.frames[1].choices[0].delta.content, "hello")
  assert.equal(run.calls.filter((call) => call === "stream.head").length, 1)
  assert.equal(run.calls.indexOf("stream.head") + 1, run.calls.indexOf("stream.chunk"))
  assert.ok(run.calls.indexOf("stream.head") > run.calls.indexOf("http.read"))
})

for (const [label, tail] of [
  ["after upstream error", [failedEnd]],
  ["after turn usage followed by EOF", [usage]],
  ["after a truncated envelope", [failedEnd.subarray(0, 8)]],
  ["after usage followed by a later upstream error", [usage, failedEnd]],
]) {
  test("partial output is not completed " + label, () => {
    const run = hostRun({attempts: [{chunks: [content("partial"), ...tail]}]})
    assert.equal(run.output.error.code, "cursor_partial_stream")
    assert.equal(run.done, false)
    assert.equal(run.attempts, 1)
  })
}

for (const [label, config] of Object.entries({
  append: {chunks: [], appendError: maxRequired},
  HTTP: {status: 400, chunks: [JSON.stringify(maxRequired)]},
  terminal: {chunks: [end(maxRequired)]},
})) {
  test("Max Mode " + label + " retry uses the matching blob table", () => {
    // Requirement 8.2: the automatic Max Mode retry is opt-in, so the setting
    // must be on for the retry to happen at all.
    const run = hostRun({
      settings: {autoMaxMode: true},
      attempts: [config, {chunks: [content("ok"), end()], kvLookup: true}],
    })
    assert.equal(run.attempts, 2)
    assert.equal(run.done, true)
    const second = run.appended.filter(({attempt}) => attempt === 1)
    assert.equal(second.length, 2)
    assert.ok(!second[1].message.includes(Buffer.from("blob not found")))
  })
}

test("explicit Max Mode refusals after output do not replay", () => {
  const run = hostRun({attempts: [{chunks: [content("partial"), end(maxRequired)]}]})
  assert.equal(run.attempts, 1)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.equal(run.done, false)
})

test("transport peer-closed mid-stream continues on a new RunSSE", () => {
  const run = hostRun({
    body: {model: "auto", messages: [{role: "user", content: "fixture"}]},
    attempts: [
      {
        chunks: [content("hello ")],
        readError: {message: "error decoding response body → peer closed connection without sending TLS close_notify", status: 502},
        kvLookup: "history",
      },
      {chunks: [content("world"), end()], kvLookup: "history"},
    ],
  })
  assert.equal(run.attempts, 2)
  assert.equal(run.done, true)
  const texts = run.frames.map((item) => item.choices[0].delta.content).filter(Boolean)
  assert.deepEqual(texts, ["hello ", "world"])
  assert.equal(run.frames.at(-1).choices[0].finish_reason, "stop")
  const [first, resumed] = [0, 1].map((attempt) =>
    run.appended.filter((entry) => entry.attempt === attempt)[1].message)
  assert.ok(first.includes(Buffer.from("fixture")))
  assert.deepEqual(resumed, first)
})

test("parallel tool calls across reads are forwarded before closing the batch", () => {
  const checkpoint = frame(field(3, field(4, "first")))
  const run = hostRun({attempts: [{
    chunks: [tool("first"), toolCount(2), checkpoint, tool("first"), tool("second")],
  }]})
  assert.equal(run.done, true)
  const calls = run.frames.flatMap((item) => item.choices[0].delta.tool_calls ?? [])
  assert.deepEqual(calls.map(({id, index}) => [id, index]), [["first", 0], ["second", 1]])
  assert.equal(run.frames.at(-1).choices[0].finish_reason, "tool_calls")
})

test("declared incomplete tool batch is reported as an error", () => {
  const run = hostRun({attempts: [{chunks: [toolCount(2), tool("first"), end()]}]})
  assert.equal(run.done, false)
  assert.match(run.output.error.message, /批次未收全/)
})

test("a batch whose every call was refused never reports tool_calls", () => {
  // Audit A-02: the plugin answered "unsupported" to every call, so the caller
  // received no tool call at all. Finishing with finish_reason "tool_calls"
  // would hand it an empty tool turn, so this must be an explicit failure.
  // A request that declares no tools: every upstream call must be refused.
  const run = hostRun({
    body: {model: "auto", messages: [{role: "user", content: "fixture"}]},
    attempts: [{chunks: [toolCount(1), tool("nope"), end()]}],
  })
  assert.equal(run.done, false)
  assert.equal(run.output.error.code, "cursor_tool_calls_unavailable")
  assert.ok(!run.frames.some((row) => row.choices[0].finish_reason === "tool_calls"))
  assert.ok(!run.frames.some((row) => row.choices[0].delta.tool_calls))
})

test("a refused tool batch is never continued after a transport cut", () => {
  // Audit A-01: the refused call used to be forgotten by a state reset, which
  // re-enabled continuation on a turn that already answered tool semantics.
  const run = hostRun({body: {model: "auto", messages: [{role: "user", content: "fixture"}]}, attempts: [{
    chunks: [toolCount(2), tool("nope")],
    readError: {message: "error decoding response body → peer closed connection without sending TLS close_notify", status: 502},
    kvLookup: "history",
  }]})
  assert.equal(run.attempts, 1)
  assert.equal(run.done, false)
  assert.equal(run.output.error.code, "cursor_tool_calls_unavailable")
})

test("gzip frames are supported and unknown compression is rejected", () => {
  const zipped = frame(gzipSync(content("gzip").subarray(5)), 1)
  const success = hostRun({attempts: [{headers: {"connect-content-encoding": "gzip"}, chunks: [zipped, end()]}]})
  assert.equal(success.done, true)
  const failure = hostRun({attempts: [{chunks: [zipped, end()]}]})
  assert.equal(failure.done, false)
  assert.equal(failure.output.error.code, "cursor_connect_protocol")
})

test("five-second heartbeat cadence avoids extra appends during shorter read cycles", () => {
  const run = hostRun({readStep: 3000, attempts: [{chunks: [content("one"), content("two"), end()]}]})
  assert.equal(run.done, true)
  // Initial append plus one heartbeat after six simulated seconds.
  assert.equal(run.appended.length, 2)
})

test("one stream remains live across forty simulated seconds of active output", () => {
  const chunks = Array.from({length: 15}, (_, index) => content(String(index)))
  const run = hostRun({readStep: 3000, attempts: [{chunks: [...chunks, end()]}]})
  assert.equal(run.done, true)
  assert.equal(run.frames.filter((row) => row.choices[0].delta.content).length, 15)
  assert.ok(run.elapsed > 40_000)
  assert.ok(run.appended.length > 1)
})

test("an ambiguous initial append is not replayed", () => {
  const run = hostRun({attempts: [{chunks: [], appendTransportError: true}]})
  assert.equal(run.attempts, 1)
  assert.equal(run.done, false)
  assert.equal(run.output.error.code, "cursor_append_unconfirmed")
})

test("heartbeat-only streams report a first-output timeout", () => {
  const heartbeat = update(13, Buffer.alloc(0))
  const run = hostRun({readStep: 11_000, attempts: [{chunks: Array(10).fill(heartbeat)}]})
  assert.equal(run.output.error.code, "cursor_first_output_timeout")
  assert.equal(run.done, false)
  assert.equal(run.frames.length, 0)
})

test("a tool batch without a declared count is never closed by silence", () => {
  // Requirement 5.2: the end of a batch is a protocol signal. A quiet interval
  // is not one, so the request must fail loudly instead of inventing a finish.
  const heartbeat = update(13, Buffer.alloc(0))
  const run = hostRun({readStep: 6_000, attempts: [{chunks: [tool("first"), ...Array(8).fill(heartbeat)]}]})
  assert.equal(run.done, false)
  assert.equal(run.output.error.code, "cursor_stream_idle")
  assert.ok(!run.frames.some((row) => row.choices[0].finish_reason === "tool_calls"))
})

test("client cancellation stops forwarding and closes the upstream connection", () => {
  const run = hostRun({cancelOnChunk: true, attempts: [{chunks: [content("test"), end()]}]})
  assert.equal(run.done, false)
  assert.equal(run.output.error.status, 499)
  assert.ok(run.calls.includes("http.close"))
})

test("a cancellation in either shape never delivers the held tail or a closing frame", () => {
  // Requirement 2/3 (0.2.5): a cancellation reaches the forwarder two ways - the
  // host failing the next write with 499, and the upstream read reporting 499
  // which recovery classifies as Fail(CANCELLED). Both must leave the filters
  // unsettled: the caller stopped reading, so flushing the hold would write
  // bytes nobody asked for, and a finish_reason for an abandoned reply is noise.
  const stopBody = {
    model: "auto",
    messages: [{role: "user", content: "fixture"}],
    stop: ["END"],
  }
  // Shape 1: the read itself fails with 499 while the stop filter holds " EN".
  const readCancel = hostRun({
    body: stopBody,
    attempts: [{
      chunks: [content("hello EN")],
      readError: {status: 499, message: "peer closed on client cancellation"},
    }],
  })
  assert.equal(readCancel.output.error.status, 499)
  assert.equal(readCancel.attempts, 1)
  assert.deepEqual(
    readCancel.frames.flatMap((frame) => frame.choices[0].delta.content ?? []),
    ["hello "],
    "the held tail must not be flushed on a read-side cancellation",
  )
  assert.equal(
    readCancel.frames.filter((frame) => frame.choices[0].finish_reason !== null).length,
    0,
    "a cancelled reply has no closing frame",
  )

  // Shape 2: the host rejects the next write with 499. The chunk that would have
  // carried "hello " is the one that fails, so nothing after the role frame may
  // appear - neither content nor a close.
  const writeCancel = hostRun({
    cancelOnChunk: true,
    body: stopBody,
    attempts: [{chunks: [content("hello EN"), end()]}],
  })
  assert.equal(writeCancel.output.error.status, 499)
  assert.deepEqual(
    writeCancel.frames.flatMap((frame) => frame.choices[0].delta.content ?? []),
    [],
  )
  assert.equal(
    writeCancel.frames.filter((frame) => frame.choices[0].finish_reason !== null).length,
    0,
  )
})

test("a failed generation delivers the tail the stop filter was holding", () => {
  // Requirement 2 (0.2.5): the stop filter withholds up to one marker length of
  // real text while it decides. A failure ends the reply but must not also eat
  // that text: the caller already has "hello ", and " EN" is what the upstream
  // actually wrote before the connection died.
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      stop: ["END"],
    },
    attempts: [{
      chunks: [content("hello EN")],
      readError: {status: 502, message: "upstream boom"},
    }],
  })
  assert.equal(run.done, false)
  // A transport error is reported as itself, not rewritten into a partial-stream
  // code: the caller can tell "the connection broke" from "the reply was cut".
  assert.equal(run.output.error.code, "cursor_stream_error")
  assert.deepEqual(
    run.frames.flatMap((frame) => frame.choices[0].delta.content ?? []),
    // The space was already past the hold window, so only "EN" is still held.
    ["hello ", "EN"],
  )
  assert.equal(
    run.frames.filter((frame) => frame.choices[0].finish_reason !== null).length,
    0,
  )
})

test("a stop hit closes the reply once and never starts a continuation", () => {
  // Requirement 2 (0.2.5): the hit short-circuits the read loop, so the end
  // frame that follows is never read and the generation must not be continued
  // either - continuing would generate past the marker the caller set.
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      stop: ["END"],
    },
    attempts: [{chunks: [content("hello END more"), end()]}],
  })
  assert.equal(run.done, true)
  assert.equal(run.attempts, 1, "a stop hit is not a recovery case")
  assert.equal(run.raw.includes("more"), false)
  assert.deepEqual(
    run.frames.flatMap((frame) => frame.choices[0].delta.content ?? []),
    ["hello "],
  )
  assert.equal(
    run.frames.filter((frame) => frame.choices[0].finish_reason !== null).length,
    1,
    "exactly one closing frame, whichever path decided the reply was over",
  )
})

test("a stop marker split across a continuation is still recognised", () => {
  // Requirement 2 (0.2.5): the stop filter belongs to the generation, not to one
  // connection. A marker whose first half arrived before the cut must still
  // complete after the resume, otherwise the resumed reply runs past a marker
  // the caller set.
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      stop: ["END"],
    },
    attempts: [
      {chunks: [content("hello EN")]},
      {chunks: [content("D world"), end()]},
    ],
  })
  assert.equal(run.attempts, 2)
  assert.equal(run.done, true)
  assert.equal(run.raw.includes("world"), false)
})

test("oversized requests and attachments fail before any outbound network call", () => {
  for (const [body, status] of [
    [{messages: [{role: "user", content: "x".repeat(4 * 1024 * 1024)}]}, 413],
    [{messages: [{role: "user", content: [{type: "image_url", image_url: {url: "example"}}]}]}, 400],
  ]) {
    const run = hostRun({attempts: [], body})
    assert.equal(run.output.error.status, status)
    assert.equal(run.attempts, 0)
  }
})

test("a constraint the plugin cannot keep is refused instead of quietly narrowed", () => {
  // Requirement 5: two fields promise a shape the plugin cannot deliver. A
  // caller that indexes choices[1], or trusts a validated tool-argument
  // schema, would silently get a different contract, so these are 400s.
  for (const [body, pattern] of [
    [{response_format: {type: "json_schema", json_schema: {name: "r", strict: true, schema: {type: "object"}}}}, /strict/],
    [{n: 2}, /n > 1/],
    [{logprobs: true}, /logprobs/],
    [{logprobs: true, top_logprobs: 3}, /logprobs/],
  ]) {
    const run = hostRun({attempts: [], body})
    assert.equal(run.output.error.status, 400)
    assert.equal(run.output.error.code, "cursor_request_invalid")
    assert.match(run.output.error.message, pattern)
    assert.equal(run.attempts, 0)
    assert.ok(!run.calls.includes("stream.head"))
  }
})

test("account and upstream auth failures retain their status before opening a stream", () => {
  const account = hostRun({accountError: {status: 401, message: "account expired"}})
  assert.equal(account.output.error.status, 401)
  assert.ok(!account.calls.includes("stream.head"))

  // Requirement 9.1: a 401 before the first byte refreshes the credential once.
  // If the refreshed credential is rejected too, the 401 is the real answer and
  // must not be rewritten into a stream error.
  const upstream = hostRun({
    secret: {authKind: "api", apiKey: "fixture-key", accessToken: "original-token",
      expiresAt: 2_000_000_000_000, identity: "cursor:test"},
    httpResponses: {"/auth/exchange_user_api_key": {chunks: [JSON.stringify({accessToken: "renewed-token"})]}},
    attempts: [{status: 401, chunks: []}, {status: 401, chunks: []}],
  })
  assert.equal(upstream.attempts, 2)
  assert.deepEqual(upstream.runAuthorizations, ["Bearer original-token", "Bearer renewed-token"])
  assert.equal(upstream.calls.filter((call) => call === "account.update").length, 1)
  assert.equal(upstream.output.error.status, 401)
  assert.ok(!upstream.calls.includes("stream.head"))
})

test("browser OAuth waits for reauthorization after expiry or an upstream 401", () => {
  const secret = {authKind: "oauth", accessToken: "browser-token", refreshToken: "fixture-poll-token",
    expiresAt: 2_000_000_000_000, identity: "cursor:test"}
  const code = "account_origin_authorization_required"
  const valid = hostRun({method: "token.ensure", params: {}, secret})
  assert.equal(valid.output.result, "browser-token")

  const expired = hostRun({method: "token.ensure", params: {}, secret: {...secret, expiresAt: 1}})
  assert.equal(expired.output.error.status, 401)
  assert.equal(expired.output.error.code, code)
  assert.match(expired.output.error.message, /重新授权.*自动续期.*API Key/)
  assert.ok(!expired.calls.includes("http.open"))

  const forced = hostRun({method: "token.refresh", params: {}, secret})
  assert.equal(forced.output.error.code, code)
  assert.ok(!forced.calls.includes("http.open"))

  const rejected = hostRun({secret, attempts: [{status: 401, chunks: []}]})
  assert.equal(rejected.output.error.code, code)
  assert.equal(rejected.attempts, 1)
  assert.ok(!rejected.calls.includes("stream.head"))
})

test("usage.query requests reauthorization only for nonrenewable credentials on 401", () => {
  const browser = {authKind: "oauth", accessToken: "browser-token", expiresAt: 2_000_000_000_000}
  const api = {...browser, authKind: "api", apiKey: "fixture-key"}
  const code = "account_origin_authorization_required"
  for (const [secret, status, expected] of [[browser, 401, code], [browser, 503, undefined], [api, 401, undefined]]) {
    const run = hostRun({
      method: "usage.query", params: {}, secret,
      httpResponses: {"/aiserver.v1.DashboardService/GetCurrentPeriodUsage": {status, chunks: []}},
    })
    assert.equal(run.output.error.status, status)
    assert.equal(run.output.error.code, expected)
    assert.equal(run.calls.filter(call => call === "http.open").length, 1)
  }
})

test("proactive renewal requires a nonempty API key for an API account", () => {
  const soon = {accessToken: "token", expiresAt: 1_700_000_001_000}
  for (const [authKind, key, expected] of [["oauth", "legacy", false], ["api", "  ", false], ["api", "key", true]]) {
    const run = hostRun({method: "token.expiring", params: {}, secret: {...soon, authKind, apiKey: key}})
    assert.equal(run.output.result, expected)
    assert.ok(!run.calls.includes("http.open"))
  }
})

test("BidiAppend backs off on empty reads and resets the delay after data", () => {
  const empty = Buffer.alloc(0)
  const run = hostRun({attempts: [{
    appendChunks: [empty, empty, Buffer.from("ack"), empty],
    chunks: [content("ok"), end()],
  }]})
  assert.equal(run.done, true)
  assert.deepEqual(run.sleeps, [50, 100, 50])
})

test("BidiAppend stops waiting for an empty acknowledgement at its deadline", () => {
  const run = hostRun({attempts: [{
    appendChunks: Array(300).fill(Buffer.alloc(0)),
    chunks: [content("unexpected")],
  }]})
  assert.equal(run.output.error.code, "cursor_append_unconfirmed")
  assert.equal(run.output.error.status, 504)
  assert.equal(run.elapsed, 60_000)
  assert.ok(run.sleeps.length < 70)
  assert.equal(run.attempts, 1)
  assert.ok(!run.calls.includes("stream.head"))
})

test("EOF at a frame boundary resumes partial text once without reopening client headers", () => {
  const run = hostRun({attempts: [
    {chunks: [content("prefix ")]},
    {chunks: [content("suffix"), end()]},
  ]})
  assert.equal(run.attempts, 2)
  assert.equal(run.done, true)
  assert.deepEqual(run.frames.flatMap((frame) => frame.choices[0].delta.content ?? []), ["prefix ", "suffix"])
  assert.equal(run.calls.filter((call) => call === "stream.head").length, 1)
})

test("repeated EOFs stop at the default continuation limit of 5", () => {
  // The default budget is five continuations, and the very
  // first attempt is not one of them.
  const run = hostRun({attempts: Array.from({length: 7}, (_, index) => ({
    chunks: [content(String(index))],
  }))})
  assert.equal(run.attempts, 6)
  assert.equal(run.done, false)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.match(run.output.error.message, /已续写 5 次（配置上限 5 次）/)
  assert.doesNotMatch(run.output.error.message, /调到上限/)
  assert.equal(run.calls.filter((call) => call === "stream.head").length, 1)
})

test("the continuation limit honours the maxStreamContinues setting", () => {
  const limited = hostRun({
    settings: {maxStreamContinues: 2},
    attempts: Array.from({length: 3}, (_, index) => ({chunks: [content(String(index))]})),
  })
  assert.equal(limited.attempts, 3)
  assert.equal(limited.output.error.code, "cursor_partial_stream")
  assert.match(limited.output.error.message, /配置上限 2 次.*调到上限 5/)

  const disabled = hostRun({
    settings: {maxStreamContinues: 0},
    attempts: [{chunks: [content("only")]}],
  })
  assert.equal(disabled.attempts, 1)
  assert.equal(disabled.output.error.code, "cursor_partial_stream")
  assert.match(disabled.output.error.message, /0 次/)

  const textual = hostRun({
    settings: {maxStreamContinues: "3"},
    attempts: Array.from({length: 5}, (_, index) => ({chunks: [content(String(index))]})),
  })
  assert.equal(textual.attempts, 4)
  assert.match(textual.output.error.message, /已续写 3 次（配置上限 3 次）/)

  // Requirement 4.2: an out-of-range value falls back to the default budget
  // instead of silently granting an unbounded number of continuations.
  const invalid = hostRun({
    settings: {maxStreamContinues: 999},
    attempts: Array.from({length: 7}, (_, index) => ({chunks: [content(String(index))]})),
  })
  assert.equal(invalid.attempts, 6)
  assert.match(invalid.output.error.message, /配置上限 5 次/)

  const unavailable = hostRun({
    settingsErrors: {maxStreamContinues: {status: 503, message: "settings unavailable"}},
    attempts: Array.from({length: 7}, (_, index) => ({chunks: [content(String(index))]})),
  })
  assert.equal(unavailable.attempts, 6)
  assert.match(unavailable.output.error.message, /配置上限 5 次/)
})

test("an empty successful continuation is reported distinctly and not retried", () => {
  // Requirement 3.5: the caller already holds "partial", so a continuation that
  // adds nothing is a partial reply, never an empty one and never a success.
  const run = hostRun({attempts: [
    {chunks: [content("partial")]},
    {chunks: [end()]},
  ]})
  assert.equal(run.done, false)
  assert.equal(run.attempts, 2)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.match(run.output.error.message, /已续写 1 次（配置上限 5 次）/)
  assert.doesNotMatch(run.output.error.message, /返回空回复/)
  assert.equal(run.calls.filter((call) => call === "stream.head").length, 1)
})

test("an empty continuation keeps the preceding transport-cut diagnostic", () => {
  const run = hostRun({attempts: [
    {chunks: [content("partial")], readError: {
      message: "peer closed connection without sending TLS close_notify", status: 502,
    }},
    {chunks: [end()]},
  ]})
  assert.equal(run.done, false)
  assert.equal(run.attempts, 2)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.match(run.output.error.message, /已续写 1 次（配置上限 5 次）/)
  assert.match(run.output.error.message, /peer closed connection without sending TLS close_notify/)
})

test("EOF continuation keeps request ID, elapsed, idle and heartbeat diagnostics", () => {
  const run = hostRun({attempts: [
    {chunks: [content("partial")]},
    {chunks: [end()]},
  ]})
  assert.equal(run.done, false)
  assert.equal(run.attempts, 2)
  assert.match(run.output.error.message, /Cursor RunSSE EOF 诊断（request_id=[0-9a-f-]+，总 [0-9]+ ms，空闲 [0-9]+ ms，已收 [0-9]+ 字节，[0-9]+ 次上行心跳，距上次上行确认 [0-9]+ ms，未收到回合结束）/)
})

test("read diagnostics distinguish a silent downlink from confirmed uplink heartbeats", () => {
  const run = hostRun({
    settings: {maxStreamContinues: 0},
    attempts: [{chunks: [content("partial")], eofDelay: 30_000}],
  })
  assert.equal(run.done, false)
  assert.equal(run.attempts, 1)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.match(run.output.error.message, /总 30000 ms，空闲 30000 ms，已收 [1-9][0-9]* 字节，0 次上行心跳，距上次上行确认 30000 ms/)
})

test("EOF before output or after tool calls never continues text", () => {
  // A cut that carried nothing is replayed as a restart (not a continuation), so
  // it must stop at the attempt budget instead of looping: one attempt per
  // configured continuation, capped.
  const noOutput = hostRun({
    settings: {maxStreamContinues: 0},
    attempts: [{chunks: []}],
  })
  assert.equal(noOutput.output.error.code, "cursor_stream_eof")
  assert.match(noOutput.output.error.message, /EOF 诊断（request_id=[0-9a-f-]+，总 0 ms，空闲 0 ms，已收 0 字节/)
  assert.equal(noOutput.attempts, 1)
  assert.ok(!noOutput.calls.includes("stream.head"))
  const tools = hostRun({attempts: [{chunks: [toolCount(2), tool("first")]}]})
  assert.equal(tools.output.error.code, "cursor_partial_stream")
  assert.equal(tools.done, false)
  assert.equal(tools.attempts, 1)
})

test("a cut before any output replays the request instead of failing it", () => {
  // Measured: the cursor/auto peer closes the RunSSE connection after ~30 s
  // (docs/10-real-request-report.md). A slow first token therefore ended a whole
  // request as a 502 even though the caller had received nothing at all.
  const run = hostRun({attempts: [
    {chunks: [], readError: {message: "peer closed connection without sending TLS close_notify", status: 502}},
    {chunks: [content("hello"), end()]},
  ]})
  assert.equal(run.done, true)
  assert.equal(run.attempts, 2)
  assert.deepEqual(run.frames.map((frame) => frame.choices[0].delta.content).filter(Boolean), ["hello"])
  const record = run.diagnostics
  assert.equal(record.attempts, 2)
  // Nothing was streamed, so this is not a continuation: no transcript is folded
  // back and the continuation budget stays untouched.
  assert.equal(record.continues, 0)
  assert.equal(record.partial, false)
  for (const entry of run.appended) {
    assert.ok(!entry.message.includes(Buffer.from("请从断点处继续输出")))
  }
})

test("a tool call the caller never received may also be replayed", () => {
  // A real single-tool turn failed at 30 s with cursor_tool_calls_unavailable:
  // the upstream had been cut while still composing the call, so the batch was
  // "touched" but nothing reached the caller. Refusing outright threw away a turn
  // that a replay answers correctly.
  const run = hostRun({attempts: [
    {chunks: [toolCount(1)], readError: {message: "peer closed connection without sending TLS close_notify", status: 502}},
    {chunks: [toolCount(1), tool("first"), end()]},
  ]})
  assert.equal(run.done, true)
  assert.equal(run.attempts, 2)
  assert.equal(run.diagnostics.continues, 0)
  assert.equal(run.frames.at(-1).choices[0].finish_reason, "tool_calls")
  assert.equal(run.frames.flatMap((frame) => frame.choices[0].delta.tool_calls ?? []).length, 1)
})

test("the MCP handshake never counts as an answered tool call", () => {
  // Real single-tool turn (2026-12-02): the upstream asked for the tool
  // catalogue, the plugin answered it, and the declared batch was then treated as
  // satisfied (expected=1 answered=1 emitted=0). The turn failed with
  // cursor_tool_calls_unavailable before the model had produced any call at all.
  const run = hostRun({attempts: [{chunks: [toolCount(1), mcpHandshake(), tool("first"), end()]}]})
  assert.equal(run.done, true)
  assert.equal(run.attempts, 1)
  assert.equal(run.frames.at(-1).choices[0].finish_reason, "tool_calls")
  assert.equal(run.frames.flatMap((frame) => frame.choices[0].delta.tool_calls ?? []).length, 1)
})

test("a handshake-only cut replays instead of failing the tool turn", () => {
  // Same root cause on the cut path: with the handshake counted as an answer the
  // attempt looked like a refused batch. The caller held nothing, so the request
  // must be replayed within the attempt budget.
  const run = hostRun({attempts: [
    {chunks: [toolCount(1), mcpHandshake()], readError: {message: "peer closed connection without sending TLS close_notify", status: 502}},
    {chunks: [toolCount(1), mcpHandshake(), tool("first"), end()]},
  ]})
  assert.equal(run.done, true)
  assert.equal(run.attempts, 2)
  assert.equal(run.diagnostics.continues, 0)
  assert.equal(run.frames.at(-1).choices[0].finish_reason, "tool_calls")
})

test("a host stream-idle timeout resumes partial text", () => {
  const run = hostRun({attempts: [
    {chunks: [content("partial")], readError: {status: 504, code: "timeout", message: "脚本上游响应空闲超时"}},
    {chunks: [content("continued"), end()]},
  ]})
  assert.equal(run.attempts, 2)
  assert.equal(run.done, true)
  assert.deepEqual(run.frames.flatMap((frame) => frame.choices[0].delta.content ?? []), ["partial", "continued"])
})

test("a read error reports elapsed, idle and received bytes for cut diagnosis", () => {
  const run = hostRun({
    settings: {maxStreamContinues: 1},
    attempts: [
      {chunks: [content("partial")], readError: {message: "error decoding response body → peer closed connection without sending TLS close_notify", status: 502}},
      {chunks: [content("more")], readError: {message: "peer closed connection", status: 502}},
    ],
  })
  assert.equal(run.done, false)
  assert.equal(run.attempts, 2)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.match(run.output.error.message, /request_id=[0-9a-f-]+，总 [0-9]+ ms，空闲 [0-9]+ ms，已收 [0-9]+ 字节/)
})

test("a cancelled upstream read never starts continuation", () => {
  const run = hostRun({attempts: [{
    chunks: [content("partial")],
    readError: {status: 499, message: "peer closed on client cancellation"},
  }]})
  assert.equal(run.output.error.status, 499)
  assert.equal(run.attempts, 1)
  assert.equal(run.done, false)
})

test("usage snapshots replace counters within an attempt and sum across continuation", () => {
  const run = hostRun({attempts: [
    {
      chunks: [content("first"), update(31, concat(field(3, 1), field(4, 4)))],
    },
    {
      chunks: [
        content("second"),
        update(31, concat(field(2, 10), field(3, 19), field(6, 3))),
        update(14, concat(field(1, 10), field(2, 20))),
        end(),
      ],
    },
  ]})
  assert.equal(run.done, true)
  assert.deepEqual(run.frames.at(-1).usage, {
    prompt_tokens: 14,
    completion_tokens: 21,
    total_tokens: 35,
    prompt_tokens_details: {cached_tokens: 4, cache_write_tokens: 0},
    completion_tokens_details: {reasoning_tokens: 3},
  })
})

test("browser login reports JWT expiry up to 90 days and respects an earlier rejection", () => {
  const now = 1_700_000_000_000
  const day = 86_400_000
  for (const days of [0, 0.5, 50, 90, 120, null]) {
    const claims = {exp: (now + days * day) / 1000}
    const payload = Buffer.from(JSON.stringify(claims)).toString("base64url")
    const accessToken = days === null ? "opaque" : `header.${payload}.signature`
    const {output} = hostRun({
      method: "login.poll", params: {},
      snapshot: {revision: 1, schema: 1, compatible: true,
        value: {expiresAt: now + 900_000, uuid: "fake", verifier: "fake"}},
      httpResponses: {
        "/auth/poll": {chunks: [JSON.stringify({accessToken, refreshToken: "fixture"})]},
        "/aiserver.v1.DashboardService/GetMe": {chunks: ["{}"]},
        "/aiserver.v1.DashboardService/GetPlanInfo": {chunks: ["{}"]},
      },
    })
    const {secret, public: view} = output.result.account
    const expected = now + Math.min(days ?? 60, 90) * day
    assert.equal(secret.expiresAt, expected)
    assert.equal(view.expiresAt, expected)
    assert.equal(view.tokenExpiresAt, expected)
    if (days === 50) {
      const rejected = hostRun({secret, attempts: [{status: 401, chunks: []}]})
      assert.equal(rejected.output.error.code, "account_origin_authorization_required")
      assert.equal(rejected.attempts, 1)
    }
  }
})

test("login polling can recover from a settings failure and an expired reservation", () => {
  const snapshot = {
    revision: 1, schema: 1, compatible: true,
    value: {
      expiresAt: 1_700_000_900_000, nextAt: 0, uuid: "fake", verifier: "fake",
    },
  }
  const poll = {
    method: "login.poll", params: {},
    httpResponses: {"/auth/poll": {status: 404}},
  }
  const failure = hostRun({...poll, snapshot, settingsError: {status: 503, message: "unavailable"}})
  assert.equal(failure.output.error.status, 503)
  assert.deepEqual(failure.snapshot, snapshot)
  const recovered = hostRun({...poll, snapshot: failure.snapshot})
  assert.equal(recovered.output.result.state, "pending")
  assert.ok(recovered.calls.includes("http.open"))
  assert.equal(recovered.snapshot.value.busyUntil, 0)

  const reserved = hostRun({
    ...poll, snapshot: {...snapshot, value: {...snapshot.value, busyUntil: 1_700_000_020_000}},
  })
  assert.ok(!reserved.calls.includes("http.open"))
  const expired = hostRun({
    ...poll, snapshot: {...snapshot, value: {...snapshot.value, busyUntil: 1_699_999_999_000}},
  })
  assert.ok(expired.calls.includes("http.open"))
})

test("empty model refresh preserves the previously discovered catalog", () => {
  const snapshot = {
    revision: 1, schema: 1, compatible: true,
    value: {source: "cursor:test", catalog: {
      meta: {remote: true, refreshed_at: 1_699_999_000_000},
      models: [{id: "auto"}, {id: "saved-model"}],
    }},
  }
  const run = hostRun({
    method: "models.refresh", params: {force: true}, snapshot,
    httpResponses: {
      "/aiserver.v1.AiService/AvailableModels": {chunks: ['{"models":[]}']},
      "/agent.v1.AgentService/GetUsableModels": {chunks: ['{"models":[]}']},
    },
  })
  assert.equal(run.output.result.refreshed, false)
  assert.equal(run.output.result.count, 2)
  assert.deepEqual(run.snapshot, snapshot)
})

test("a completed request leaves one diagnostic record without credentials or prompts", () => {
  const run = hostRun({attempts: [{chunks: [content("hello"), end()]}]})
  assert.equal(run.done, true)
  const ring = run.session.get("diagnostics.recent")
  assert.ok(ring, "the ring must be written even though the host has no log channel")
  assert.equal(ring.records.length, 1)
  const record = ring.records[0]
  assert.equal(record.outcome, "finished")
  assert.equal(record.code, "")
  assert.equal(record.headSent, true)
  assert.match(record.requestId, /^[0-9a-f-]{36}$/)
  assert.equal(record.model, "auto")
  const text = JSON.stringify(ring)
  assert.doesNotMatch(text, /test-token/)
  assert.doesNotMatch(text, /fixture/)
})

test("a rejected request is recorded as rejected, not as a partial reply", () => {
  const run = hostRun({attempts: [{status: 500, chunks: []}]})
  // An upstream 500 before the head is passed through unchanged; what matters
  // here is that the record says "rejected", not "partial".
  assert.equal(run.output.error.status, 500)
  const record = run.session.get("diagnostics.recent").records.at(-1)
  assert.equal(record.outcome, "rejected")
  assert.equal(record.headSent, false)
  assert.match(record.code, /^cursor_/)
})

test("the diagnostic ring is bounded and keeps the newest records", () => {
  // Requirement 12/13: an unbounded trace would be a memory leak in a 128 MiB
  // instance, so the ring drops the oldest entries.
  const records = Array.from({length: 25}, (_, index) => ({
    requestId: "chatcmpl-" + index, model: "auto", attempts: 1, continues: 0,
    receivedBytes: 0, heartbeats: 0, elapsedMs: 1, outcome: "finished",
    code: "", headSent: true,
  }))
  const run = hostRun({
    method: "admin.action",
    params: {action: "diagnostics.recent"},
    snapshot: {revision: 0, schema: 1, compatible: true, value: {diagnostics: {recent: {records}}}},
  })
  assert.equal(run.output.error, undefined)
  assert.ok(run.output.result.records.length <= 20)
})
test("two requests on one instance do not share counters or a continuation budget", () => {
  // Requirement 15.4 (concurrency/regression): the WASM instance is reused
  // across requests, so per-request state must be rebuilt each call. The first
  // request exhausts its continuation budget and fails; the second must still
  // be allowed all five continuations and complete.
  const run = hostRun({attempts: Array.from("abcdef", ch => ({chunks: [content(ch)]}))})
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.equal(run.attempts, 6)
  const second = run.invoke({attempts: [
    ...Array.from("ghijk", ch => ({chunks: [content(ch)]})),
    {chunks: [content("l"), end()]},
  ]})
  assert.equal(second.result, null)
  assert.equal(run.attempts, 6)
  assert.equal(run.done, true)
  assert.deepEqual(
    run.frames.flatMap((frame) => frame.choices[0].delta.content ?? []),
    Array.from("ghijkl"),
  )
})

test("a second request keeps its own diagnostics record and model", () => {
  const run = hostRun({body: {model: "auto", messages: [{role: "user", content: "one"}]},
    attempts: [{chunks: [content("one"), end()]}]})
  assert.equal(run.done, true)
  run.invoke({body: {model: "gpt-5", messages: [{role: "user", content: "two"}]},
    attempts: [{chunks: [content("two"), end()]}]})
  const records = run.session.get("diagnostics.recent").records
  assert.equal(records.length, 2)
  assert.equal(records[0].model, "auto")
  assert.equal(records[1].model, "gpt-5")
  assert.ok(records.every((record) => record.outcome === "finished"))
})
test("a continued reply records the continuation and the typed end that closed it", () => {
  // Requirement 6/9: a generation-level continuation must be counted and the
  // end reason recorded, so a report can say "one continuation, closed on an
  // end frame" instead of only "no error".
  const run = hostRun({attempts: [
    {chunks: [content("a")], readError: {message: "connection interrupted", status: 502}},
    {chunks: [content("b"), end()]},
  ]})
  assert.equal(run.done, true)
  const record = run.session.get("diagnostics.recent").records.at(-1)
  assert.equal(record.attempts, 2)
  assert.equal(record.continues, 1)
  assert.equal(record.endReason, "end_frame")
  assert.equal(record.partial, false)
  assert.equal(typeof record.headMs, "number")
  assert.equal(typeof record.firstTextMs, "number")
  assert.equal(typeof record.outputMs, "number")
  assert.deepEqual(
    run.frames.flatMap((frame) => frame.choices[0].delta.content ?? []),
    ["a", "b"],
  )
})

test("usage.query publishes the diagnostics ring for a real-request reader", () => {
  // Requirement 9: the host has no route that invokes a pack method (C-02), so
  // the ring travels with the usage report, whose JSON the host forwards
  // unchanged to GET /api/accounts/usage/snapshot.
  const run = hostRun({attempts: [{chunks: [content("hi"), end()]}]})
  assert.equal(run.done, true)
  const usage = run.invoke({
    method: "usage.query",
    params: {},
    httpResponses: {
      "/aiserver.v1.DashboardService/GetCurrentPeriodUsage": {chunks: [
        '{"billingCycleEnd":"1796200000000","planUsage":{"totalSpend":100,"includedSpend":100,',
        '"bonusSpend":0,"limit":2000,"remaining":1900}}',
      ]},
      "/aiserver.v1.DashboardService/GetHardLimit": {chunks: ['{"noUsageBasedAllowed":true}']},
      "/aiserver.v1.DashboardService/GetUsageLimitStatusAndActiveGrants": {chunks: ['{"activeGrants":[]}']},
      "/aiserver.v1.DashboardService/GetPlanInfo": {chunks: ['{"planInfo":{"planName":"Pro"}}']},
    },
  })
  assert.equal(usage.error, undefined)
  const diagnostics = usage.result.diagnostics
  assert.ok(diagnostics, "the usage report must carry the diagnostics snapshot")
  assert.equal(diagnostics.clientRequests, 1)
  assert.equal(diagnostics.upstreamRequests, 1)
  assert.equal(diagnostics.continues, 0)
  assert.equal(diagnostics.capacity, 20)
  const record = diagnostics.records.at(-1)
  assert.equal(record.endReason, "end_frame")
  assert.equal(record.attempts, 1)
  assert.equal(record.partial, false)
  assert.doesNotMatch(JSON.stringify(diagnostics), /test-token/)
  // Reading the ring is not a request, so it must not add a record of its own.
  assert.equal(run.session.get("diagnostics.recent").records.length, 1)
})

test("classify returns the host envelope types, never a string code", () => {
  // Host contract: it deserialises the classification into a struct whose
  // upstream_code and reset_at are Option<i64>. Emitting the gRPC status *name*
  // there made the host drop the whole classification and report
  // "插件返回的错误分类无法解析：invalid type: string \"\", expected i64"
  // (host request log 2026-12-02 18:16:01, model cursor/auto).
  const cases = [
    {status: 502, body: {error: {code: "resource_exhausted", message: "Error"}}},
    {status: 429, body: {error: {message: "slow down"}, reset_at: 1796206727207}},
    {status: 502, body: {error: {message: "no code at all"}}},
  ]
  for (const params of cases) {
    const {result} = hostRun({method: "classify", params}).output
    assert.ok(
      result.upstream_code === null || Number.isInteger(result.upstream_code),
      `upstream_code must be an integer or null, got ${JSON.stringify(result.upstream_code)}`,
    )
    assert.ok(
      result.reset_at === null || Number.isInteger(result.reset_at),
      `reset_at must be an integer or null, got ${JSON.stringify(result.reset_at)}`,
    )
    assert.equal(typeof result.message, "string")
    assert.equal(typeof result.kind, "string")
    assert.equal(typeof result.status, "number")
  }
  // resource_exhausted is gRPC status 8; a body without a code stays null.
  assert.equal(hostRun({method: "classify", params: cases[0]}).output.result.upstream_code, 8)
  assert.equal(hostRun({method: "classify", params: cases[2]}).output.result.upstream_code, null)
  assert.equal(hostRun({method: "classify", params: cases[1]}).output.result.reset_at, 1796206727207)
})

test("a configured continuation budget above three is actually granted", () => {
  // Requirement 6.3: the attempt budget used to be a fixed constant of three, so
  // a configured maxStreamContinues of five stopped after three continuations
  // and the setting was dead. The budget now derives from the setting.
  const run = hostRun({
    settings: {maxStreamContinues: 5},
    attempts: Array.from({length: 9}, (_, index) => ({chunks: [content(String(index))]})),
  })
  assert.equal(run.attempts, 6)
  assert.equal(run.done, false)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.match(run.output.error.message, /已续写 5 次（配置上限 5 次）/)
})

test("a resumed generation does not repeat the text the caller already has", () => {
  // Requirement 6.5: the resumed generation is handed the text so far and often
  // restarts mid-sentence, so an untrimmed prefix would be printed twice.
  const first = "配置续写验证：前一段输出到这里"
  const run = hostRun({
    attempts: [
      {chunks: [content(first)]},
      {chunks: [content("输出到这里，然后继续写新的内容"), end()]},
    ],
  })
  assert.equal(run.attempts, 2)
  assert.equal(run.done, true)
  const text = run.frames
    .map((row) => row.choices[0].delta.content)
    .filter(Boolean)
    .join("")
  assert.equal(text, first + "，然后继续写新的内容")
  assert.equal(text.split("输出到这里").length - 1, 1)
})

test("continuations wait a bounded backoff before reopening the upstream", () => {
  const run = hostRun({
    attempts: [
      {chunks: [content("first")]},
      {chunks: [content("second")]},
      {chunks: [content("third"), end()]},
    ],
  })
  assert.equal(run.attempts, 3)
  assert.equal(run.done, true)
  assert.deepEqual(run.sleeps, [250, 500])
})

test("a completed request publishes its diagnostics on the caller stream", () => {
  // Requirement 9: the host gives the plugin no log channel, and host session
  // storage is not shared between two dispatches (C-09), so the only place a real
  // request script can read a record is the stream itself. The record travels as
  // an SSE comment, which is inert for every OpenAI client.
  const run = hostRun({attempts: [{chunks: [content("hi"), end()]}]})
  assert.equal(run.done, true)
  const record = run.diagnostics
  assert.equal(record.attempts, 1)
  assert.equal(record.continues, 0)
  assert.equal(record.outcome, "finished")
  // A successful request has no error code, by design.
  assert.equal(record.code, "")
  assert.equal(record.endReason, "end_frame")
  assert.equal(record.partial, false)
  assert.equal(record.headSent, true)
  assert.match(record.requestId, /^[0-9a-f-]{36}$/)
  assert.equal(typeof record.headMs, "number")
  // The comment arrives before the terminator, so a stream reader that stops at
  // [DONE] has already seen it.
  assert.ok(
    run.raw.indexOf(": halo-cursor-diagnostics ") < run.raw.indexOf("data: [DONE]"),
    "the record must arrive before the terminator",
  )
})

test("the wire record never carries the prompt or a credential", () => {
  const run = hostRun({attempts: [{chunks: [content("hi"), end()]}]})
  const raw = run.raw
  assert.equal(raw.includes("test-token"), false)
  assert.equal(raw.includes("fixture prompt"), false)
  assert.equal(raw.includes("accessToken"), false)
})

test("a cut mid-reply still publishes diagnostics to the caller", () => {
  // The failure path matters most: this is the shape a real 30-second upstream
  // cut produces, and the caller must still learn how many attempts ran. The
  // stream is closed by an error event, so there is no [DONE] terminator.
  const run = hostRun({
    settings: {maxStreamContinues: 0},
    attempts: [{chunks: [content("partial")]}],
  })
  assert.equal(run.done, false)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  const record = run.diagnostics
  assert.equal(record.attempts, 1)
  assert.equal(record.continues, 0)
  assert.equal(record.partial, true)
  assert.equal(record.outcome, "partial")
  assert.equal(record.code, "cursor_partial_stream")
})
test("a structured reply is never continued", () => {
  // Requirement 6.9: a resumed generation is a new sample, so it cannot be
  // trusted to keep a JSON-schema reply valid. The cut is reported as partial
  // output instead of returning malformed JSON.
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      response_format: {type: "json_schema", json_schema: {name: "reply", schema: {type: "object"}}},
    },
    attempts: [{chunks: [content("{\"a\":")]}],
  })
  assert.equal(run.attempts, 1)
  assert.equal(run.done, false)
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.match(run.output.error.message, /已续写 0 次/)
})

// v0.2.3 §1: the resume filter must deduplicate a repeat that arrives over
// several deltas, not only one that fits in the first delta.
const replyText = (run) =>
  run.frames
    .flatMap((frame) => frame.choices ?? [])
    .map((choice) => (choice.delta && choice.delta.content) || "")
    .join("")

test("a repeat split across deltas is not streamed twice", () => {
  const run = hostRun({
    attempts: [
      {
        chunks: [content("the quick brown fox jumps over the lazy dog")],
        readError: {message: "peer closed connection without sending TLS close_notify", status: 502},
      },
      {
        chunks: [
          content("the quick "),
          content("brown fox "),
          content("jumps over the lazy dog and then some new words"),
          end(),
        ],
      },
    ],
  })
  assert.equal(replyText(run), "the quick brown fox jumps over the lazy dog and then some new words")
  assert.equal(run.diagnostics.continues, 1)
  assert.equal(run.diagnostics.resumeFilter, true)
})

test("a repeat split across frames is not streamed twice", () => {
  // The same repeat, but arriving in separate Connect frames rather than
  // separate deltas: framing must not change the verdict.
  const run = hostRun({
    attempts: [
      {chunks: [content("alpha beta gamma delta epsilon")], readError: {message: "peer closed", status: 502}},
      {chunks: [content("alpha beta "), content("gamma delta epsilon plus new"), end()]},
    ],
  })
  assert.equal(replyText(run), "alpha beta gamma delta epsilon plus new")
})

test("the dropped-byte counter matches the repeat the filter removed", () => {
  // Requirement 1 asks for a bounded filter; a report also has to be able to
  // prove the filter only ever removed a repeat. The record therefore carries
  // how many bytes it dropped, and here that number is exactly the tail that was
  // sent twice.
  const run = hostRun({
    attempts: [
      {chunks: [content("the quick brown fox jumps over the lazy dog")], readError: {message: "peer closed", status: 502}},
      {chunks: [content("the quick brown fox jumps over the lazy dog and then new words"), end()]},
    ],
  })
  assert.equal(replyText(run), "the quick brown fox jumps over the lazy dog and then new words")
  assert.equal(run.diagnostics.continues, 1)
  assert.equal(run.diagnostics.resumeDroppedBytes, "the quick brown fox jumps over the lazy dog".length)
})

test("a resume that dropped nothing reports zero dropped bytes", () => {
  const run = hostRun({
    attempts: [
      {chunks: [content("first half of the answer")], readError: {message: "peer closed", status: 502}},
      {chunks: [content("a completely different continuation"), end()]},
    ],
  })
  assert.equal(run.diagnostics.resumeDroppedBytes, 0)
})

test("a resumed reply that repeats nothing is emitted untouched", () => {
  const run = hostRun({
    attempts: [
      {chunks: [content("first half of the answer")], readError: {message: "peer closed", status: 502}},
      {chunks: [content("a completely different continuation"), end()]},
    ],
  })
  assert.equal(replyText(run), "first half of the answera completely different continuation")
})

test("a legitimate short repeat survives a resume", () => {
  // "the " appears all over prose. Dropping it would delete real output, so a
  // short match must never be treated as a restart.
  const run = hostRun({
    attempts: [
      {chunks: [content("and then the end of the sentence")], readError: {message: "peer closed", status: 502}},
      {chunks: [content("the next part follows"), end()]},
    ],
  })
  assert.equal(replyText(run), "and then the end of the sentencethe next part follows")
})

test("a Chinese repeat split across deltas is dropped on character boundaries", () => {
  const run = hostRun({
    attempts: [
      {chunks: [content("这是已经输出过的中文内容")], readError: {message: "peer closed", status: 502}},
      {chunks: [content("这是已经"), content("输出过的中文内容后面继续写"), end()]},
    ],
  })
  assert.equal(replyText(run), "这是已经输出过的中文内容后面继续写")
})

test("every attempt is accounted for on its own line", () => {
  // Requirement 3 (0.2.3): a request-level record cannot tell a one-attempt
  // success from a two-attempt one that also ended cleanly. Each attempt gets its
  // own entry, and a cut that was repaired still counts as a cut.
  //
  // A turn-ended event without an end frame is a different end
  // (turn_ended_no_frame) and is deliberately not a cut, so the first attempt
  // here is cut by the transport, which is the shape a real 30-second upstream
  // close produces.
  const run = hostRun({
    attempts: [
      {
        chunks: [content("first"), update(14, concat(field(1, 100), field(2, 10)))],
        readError: {message: "peer closed connection without sending TLS close_notify", status: 502},
      },
      {chunks: [content("second"), update(14, concat(field(1, 120), field(2, 30))), end()]},
    ],
  })
  assert.equal(run.done, true)
  const record = run.diagnostics
  assert.equal(record.attempts, 2)
  assert.equal(record.continues, 1)
  assert.equal(record.attemptDetails.length, 2)
  const [first, second] = record.attemptDetails
  assert.equal(first.index, 1)
  assert.equal(first.producedOutput, true)
  assert.equal(first.cut, true, "an attempt that ended on a cut must say so")
  assert.equal(first.usageReported, true)
  assert.equal(second.index, 2)
  assert.equal(second.endReason, "end_frame")
  assert.equal(second.cut, false)
  // The true cut count is one even though the request succeeded: the old report
  // counted only requests whose *last* end reason was a cut and so reported zero.
  assert.equal(record.upstreamCuts, 1)
  assert.equal(record.replays, 0)
})

test("a replay is counted apart from a continuation", () => {
  // Requirement 3: nothing reached the caller, so the second attempt re-runs the
  // same request instead of continuing text. That is a replay, not a
  // continuation, and the two must not share a counter.
  const run = hostRun({
    attempts: [
      {chunks: [], readError: {message: "peer closed connection without sending TLS close_notify", status: 502}},
      {chunks: [content("ok"), update(14, concat(field(1, 40), field(2, 2))), end()]},
    ],
  })
  assert.equal(run.done, true)
  const record = run.diagnostics
  assert.equal(record.attempts, 2)
  assert.equal(record.replays, 1)
  assert.equal(record.continues, 0)
  assert.equal(record.upstreamCuts, 1)
  assert.equal(record.attemptDetails[0].producedOutput, false)
  // The cut attempt was billed for nothing it could report, so its cost is
  // recorded as missing rather than as zero. The replay reported its own usage.
  assert.equal(record.attemptDetails[0].usageReported, false)
  assert.equal(record.attemptDetails[1].usageReported, true)
  assert.equal(record.usageMissing, 1)
})

test("recovery cost is reported separately from the answer cost", () => {
  // Requirement 3: the tokens spent reopening the upstream are not part of the
  // answer, so a budget decision can see what recovery actually costs.
  const run = hostRun({
    attempts: [
      {
        chunks: [content("first"), update(14, concat(field(1, 1000), field(2, 10)))],
        readError: {message: "peer closed connection without sending TLS close_notify", status: 502},
      },
      {chunks: [content("second"), update(14, concat(field(1, 1200), field(2, 300))), end()]},
    ],
  })
  assert.equal(run.done, true)
  const record = run.diagnostics
  assert.equal(record.extraInputTokens, 1200)
  assert.equal(record.extraOutputTokens, 300)
  assert.equal(record.usageMissing, 0)
  assert.equal(typeof record.upstreamCuts, "number")
  assert.equal(typeof record.replays, "number")
})

test("a parameter the plugin cannot honour is disclosed instead of silently ignored", () => {
  // Requirement 6: dropping max_tokens on the floor would let a caller believe the
  // reply is bounded when it is not. The notice rides on the first frame, which
  // OpenAI clients ignore, so nothing about the reply shape changes.
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      max_tokens: 32,
      stop: ["SECRET-STOP-SEQUENCE"],
    },
    attempts: [{chunks: [content("hi"), end()]}],
  })
  assert.equal(run.done, true)
  const notice = run.frames.find((f) => f.notice)
  assert.ok(notice, "the first frame must disclose the unsupported parameter")
  assert.match(notice.notice, /max_tokens/)
  // §5: stop is now honoured by output-side truncation, so it is recorded as a
  // downgrade rather than announced as a correctness hazard. Saying "stop is
  // ignored" here would be the false claim, in the opposite direction.
  assert.doesNotMatch(notice.notice, /stop/)
  // The value itself is never echoed: a stop sequence can be a prompt fragment.
  assert.equal(run.raw.includes("SECRET-STOP-SEQUENCE"), false)
  const record = run.diagnostics
  assert.deepEqual(record.unsupportedParams.sort(), ["max_tokens", "stop"])
})

test("a stop sequence truncates the reply instead of being ignored", () => {
  // §5: the upstream has no stop support, so the plugin applies the marker
  // itself. The caller must see a reply cut at the marker and a normal
  // finish_reason, never the bytes that follow it.
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      stop: ["END"],
    },
    attempts: [{chunks: [content("hello EN"), content("D world"), end()]}],
  })
  assert.equal(run.done, true)
  assert.deepEqual(
    run.frames.flatMap((frame) => frame.choices[0].delta.content ?? []),
    ["hello "],
  )
  assert.equal(run.frames.at(-1).choices[0].finish_reason, "stop")
  assert.equal(run.raw.includes("world"), false)
})

test("a sampling parameter is recorded without spamming the caller", () => {
  // temperature cannot change whether a task succeeds, so it is recorded in the
  // diagnostics but not surfaced on the stream.
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      temperature: 0.1,
      top_p: 0.5,
    },
    attempts: [{chunks: [content("hi"), end()]}],
  })
  assert.equal(run.done, true)
  assert.equal(run.frames.some((f) => f.notice), false)
  assert.deepEqual(run.diagnostics.unsupportedParams, ["temperature"])
})

test("include_usage false drops the usage block, true keeps it", () => {
  // Requirement 6: the flag is part of the negotiated response shape.
  const off = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      stream_options: {include_usage: false},
    },
    attempts: [{chunks: [content("hi"), usage, end()]}],
  })
  assert.equal(off.done, true)
  assert.equal(off.frames.at(-1).usage, undefined)

  const on = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      stream_options: {include_usage: true},
    },
    attempts: [{chunks: [content("hi"), usage, end()]}],
  })
  assert.equal(on.done, true)
  assert.equal(typeof on.frames.at(-1).usage.total_tokens, "number")
})

test("a cut during reasoning is resumed as thought instead of replayed cold", () => {
  // Requirement 4: a model that needs more than the 30 s upstream connection
  // lifetime to think used to be replayed from scratch, throw the thought away
  // and fail with no text at all. The thought is folded back and the turn
  // continues from it, which is a continuation, not a replay.
  const run = hostRun({
    attempts: [
      {
        chunks: [update(4, field(1, "先想清楚再写"))],
        readError: {message: "peer closed connection without sending TLS close_notify", status: 502},
      },
      {chunks: [content("正文"), end()], kvLookup: "all"},
    ],
  })
  assert.equal(run.done, true)
  assert.equal(run.attempts, 2)
  const record = run.diagnostics
  assert.equal(record.continues, 1, "a thought is resumed, not replayed")
  assert.equal(record.replays, 0)
  assert.equal(record.upstreamCuts, 1)
  assert.equal(record.attemptDetails[0].producedOutput, true)
  assert.equal(record.partial, false)
  // The caller keeps the reasoning it already received and gets the text after it.
  assert.equal(run.frames.filter((f) => f.choices[0].delta.reasoning_content).length, 1)
  assert.equal(run.frames.map((f) => f.choices[0].delta.content).filter(Boolean).join(""), "正文")
  // The reopened request names the thought's blob, and the upstream reads it back
  // through the KV channel, so the model continues its reasoning instead of
  // starting over.
  const served = run.appended.filter(({attempt}) => attempt === 1)
  assert.ok(
    served.some(({message}) => message.includes(Buffer.from("先想清楚再写"))),
    "the thought must reach the reopened request",
  )
})

test("an exhausted continuation budget stops a thinking turn instead of looping", () => {
  // Requirement 4: the continuation cap, not the attempt cap, bounds a thought
  // that never produces text. Once it is reached the turn fails honestly.
  const run = hostRun({
    settings: {maxStreamContinues: 0},
    attempts: [
      {
        chunks: [update(4, field(1, "想了很久"))],
        readError: {message: "peer closed connection without sending TLS close_notify", status: 502},
      },
      {chunks: [content("never reached"), end()]},
    ],
  })
  assert.equal(run.done, false)
  assert.equal(run.attempts, 1, "no budget means no second upstream request")
  assert.equal(run.output.error.code, "cursor_partial_stream")
  assert.match(run.output.error.message, /已续写 0 次/)
  assert.equal(run.diagnostics.continues, 0)
})

test("a call id the upstream issues with a newline is restored when the result returns", () => {
  // GPT models issue ids such as "call_<hex>" + newline + "fc_<hex>". Handing that
  // to a caller verbatim puts a control character into a value that ends up in
  // client logs, so the plugin escapes it. The upstream still matches a tool result
  // against the id it issued, so the escape must be exactly reversible: the lossy
  // rewrite shipped since 0.1.0 made every GPT second tool round fail with
  // "invalid_argument: Unable to reach the model provider".
  const rawId = "call_abc\nfc_def"
  const body = (messages) => ({
    model: "gpt-5.1",
    messages,
    tools: [{type: "function", function: {name: "lookup"}}],
  })
  const first = hostRun({
    body: body([{role: "user", content: "fixture"}]),
    attempts: [{chunks: [tool(rawId), toolCount(1), end()]}],
  })
  const call = first.frames.flatMap((row) => row.choices[0].delta.tool_calls ?? [])[0]
  assert.equal(call.function.name, "lookup")
  assert.ok(!call.id.includes(String.fromCharCode(10)), "the caller never sees a control character in an id")
  assert.ok(call.id.startsWith("halo_id_"))

  const second = hostRun({
    body: body([
      {role: "user", content: "fixture"},
      {role: "assistant", content: null, tool_calls: [{
        id: call.id, type: "function",
        function: {name: "lookup", arguments: JSON.stringify({key: "alpha"})},
      }]},
      {role: "tool", tool_call_id: call.id, content: "42"},
    ]),
    // The transcript never travels in the request body: the upstream has to ask
    // for each blob, so the test asks for all of them and then inspects what came
    // back. That is the only place the restored id is observable.
    attempts: [{chunks: [content("42"), end()], kvLookup: "all"}],
  })
  assert.equal(second.done, true)
  const sent = second.appended.map((entry) => entry.message.toString("utf8")).join("")
  // The transcript is JSON, so a newline inside an id travels escaped.
  const escaped = JSON.stringify(rawId).slice(1, -1)
  assert.ok(sent.includes(escaped), "the upstream id is restored byte for byte")
  assert.ok(!sent.includes(call.id), "the escaped form never reaches the upstream")
})

test("tool_choice none still disables the tool catalogue", () => {
  const run = hostRun({
    body: {
      model: "auto",
      messages: [{role: "user", content: "fixture"}],
      tools: [{type: "function", function: {name: "lookup", parameters: {type: "object"}}}],
      tool_choice: "none",
    },
    attempts: [{chunks: [content("hi"), end()]}],
  })
  assert.equal(run.done, true)
  assert.equal(run.diagnostics.unsupportedParams.length, 0)
})

