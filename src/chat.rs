//! Cursor Agent RunSSE + BidiAppend chat forward (HTTP/1.1, Magpie-aligned).
//!
//! This module is the stream itself: it opens the RunSSE connection, reads
//! frames, writes SSE chunks to the caller, and runs the attempt loop that a cut
//! feeds back into. Request translation lives in request.rs, the tool channel in
//! tools.rs and the recovery verdicts in recovery.rs (requirement 8.1).

use super::{
    auth, client, codes, config, diagnostics, errors, models,
    proto::{self, Field, FrameDecoder, Pb},
    proto_fields as f, protocol,
    recovery::{
        decide_tracked, decision_error, is_resumable_transport_cut, may_refresh_on_401, outcome,
        partial_stream_error, with_note, AttemptEnd,
    },
    request::{conversation_blobs, conversation_id, model_params, RunContext},
    resume, stop,
    stream::{
        AttemptState, ConversationState, EndDecision, RecoveryState, StreamEnd, Timeouts,
        ToolCallState, UsageState,
    },
    tools::{handle_exec, handle_kv, tools_of, ExecOutcome, ToolDef},
};
use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

/// Deadlines and caps for one forward call. Requirement 3.4 keeps the six
/// deadlines independent; requirement 4 caps continuation at the configured
/// value rather than at a hard-coded 32.
fn timeouts() -> Timeouts {
    Timeouts::production().with_max_continues(config::max_stream_continues())
}

/// Soft-continue starts a new RunSSE after a recognized transport or host
/// stream-idle failure; this is a new generation request, not server-side resume.
/// The budget lives in the plugin settings (`maxStreamContinues`, default
/// `config::DEFAULT_MAX_STREAM_CONTINUES`) so it can be raised without a rebuild.
const CONTINUE_USER: &str = "请从断点处继续输出，不要重复已经写过的内容。";

pub(crate) fn bidi_append(
    headers: &Value,
    request_id: &str,
    msg: &[u8],
    seq: u64,
    append_timeout_ms: u64,
) -> Result<()> {
    let mut encoded = vec![0; msg.len() * 2];
    hex::encode_to_slice(msg, &mut encoded).expect("hex output is twice the input length");
    let body = Pb::new()
        .bytes(f::APPEND_DATA, &encoded)
        .nested(
            f::APPEND_REQUEST_ID,
            Pb::new().str(f::OPEN_REQUEST_ID, request_id),
        )
        .varint(f::APPEND_SEQ, seq)
        .done();
    let mut h = headers.clone();
    h["content-type"] = json!("application/proto");
    if let Some(values) = h.as_object_mut() {
        values.remove("connect-timeout-ms");
        values.remove("connect-accept-encoding");
    }
    let unconfirmed = |mut error: Error| {
        error.message = format!("Cursor BidiAppend 确认失败：{}", error.message);
        error.code = Some(codes::APPEND_UNCONFIRMED.into());
        error
    };
    let deadline = sdk::now().saturating_add(append_timeout_ms as i64);
    let response = http::open_raw_timeout(
        "POST",
        &format!("{}/aiserver.v1.BidiService/BidiAppend", client::API),
        h,
        Some(&body),
        append_timeout_ms,
    )
    .map_err(unconfirmed)?;
    if !(200..300).contains(&response.status) {
        return Err(errors::http_response("BidiAppend", response, deadline));
    }
    client::read_response_bytes(response, 64 << 10, deadline).map_err(unconfirmed)?;
    Ok(())
}

/// The downstream SSE writer. It owns presentation state only: what has been
/// emitted to the caller and with which id/model. Stream bookkeeping lives in
/// the typed states from `super::stream`, so a continuation can reset an
/// attempt without disturbing what was already sent.
struct StreamOut<'a> {
    model: &'a str,
    id: String,
    /// True once the HTTP/SSE head was sent. This is a transport fact, not a
    /// per-attempt one, and it must never gate a deadline.
    head_sent: bool,
    created: i64,
    /// When this generation started, in host clock milliseconds. Timings are
    /// recorded against it so a diagnostic answers "how long until the head"
    /// and "how long did output keep flowing" (requirement 9).
    started_at: i64,
    head_ms: Option<i64>,
    first_text_ms: Option<i64>,
    last_text_ms: Option<i64>,
    conversation: ConversationState,
    usage: UsageState,
    /// Hard ceiling on accumulated reply text (requirement 6).
    max_output_bytes: usize,
    /// Bounded duplicate filter for a resumed generation (requirement 6.5).
    /// Inactive for every normal request, so it costs nothing there.
    resume: resume::ResumeFilter,
    /// Bytes the resume filter has discarded so far, mirrored here because the
    /// filter is replaced at every continuation and the diagnostic record needs
    /// the running total rather than the last filter's count.
    resume_dropped: u64,
    /// The value `resume.dropped()` had the last time it was folded into
    /// `resume_dropped`. The filter reports a cumulative count, so the fold has
    /// to take the difference or the same bytes get counted again.
    resume_dropped_seen: u64,
    /// A one-off note attached to the first frame (for example "this model is
    /// not in the catalog"). OpenAI clients ignore unknown keys, so it is
    /// observable without changing the shape of `choices`.
    notice: Option<String>,
    /// Output-side stop sequences. The upstream RunSSE protocol has no stop
    /// support, so the plugin applies the caller's markers itself as the reply
    /// passes through. Inactive when the caller set none.
    stop: stop::StopFilter,
    /// Set once \u0060stop\u0060 matched. The reply is truncated at the marker, so
    /// every later delta must be discarded rather than delivered.
    stopped: bool,
    /// Set once the caller cancelled. A cancelled generation writes nothing
    /// further: the buffered tail is dropped instead of flushed, because the
    /// caller has already stopped reading and those bytes are exactly what the
    /// filters were holding back.
    cancelled: bool,
    /// `stream_options.include_usage` as the caller set it. `None` means the
    /// caller did not say, in which case usage keeps being attached to the final
    /// chunk (the pre-0.2.3 behaviour, so no existing client changes).
    include_usage: Option<bool>,
    /// Set once the closing chunk was written. Several paths decide the reply is
    /// over - the Connect end frame, a stop-sequence hit, a continuation that
    /// turns out to be unnecessary - and the caller must still see exactly one
    /// `finish_reason` frame, so a second close is a no-op rather than a
    /// duplicate chunk.
    finished: bool,
}

impl StreamOut<'_> {
    fn delta(&mut self, delta: Value) -> Result<()> {
        let mut delta = delta;
        // Read the clock once, before anything reaches the wire: the timestamps
        // describe when the delta arrived, and keeping the clock call ahead of
        // the head preserves the "head, then content" order on the stream.
        let now = sdk::now().saturating_sub(self.started_at);
        if !self.head_sent {
            sdk::stream_head(200)?;
            self.head_sent = true;
            self.head_ms = Some(now);
            self.emit(json!({"role":"assistant"}), Value::Null, None)?;
        }
        let mut visible = false;
        let mut held = false;
        if let Some(text) = delta["content"].as_str() {
            let had_text = !text.is_empty();
            let text = self.trim_resume(text, now);
            let text = self.trim_stop(&text);
            if text.is_empty() {
                // Either the delta carried no text at all, or one of the filters
                // is still deciding. Either way there is nothing to emit, and an
                // empty content frame would only add noise to the stream.
                held = had_text;
                delta["content"] = Value::Null;
            } else {
                delta["content"] = json!(text);
                self.conversation.text.push_str(&text);
                visible = true;
            }
        }
        if let Some(text) = delta["reasoning_content"].as_str() {
            self.conversation.reasoning.push_str(text);
            visible |= !text.is_empty();
        }
        if visible {
            self.first_text_ms.get_or_insert(now);
            self.last_text_ms = Some(now);
        }
        if delta.get("tool_calls").is_some() {
            self.conversation.tools_started = true;
        }
        // Nothing to say: every key this delta carried was filtered out while the
        // duplicate filter is still deciding.
        if held && delta["reasoning_content"].is_null() && delta.get("tool_calls").is_none() {
            return Ok(());
        }
        // Requirement 6: one generation may not grow the reply buffer without
        // bound. The cap is far above any real answer, so only a runaway
        // upstream loop can reach it, and reaching it is an explicit failure
        // rather than an out-of-memory abort.
        self.charge_output()?;
        self.emit(delta, Value::Null, None)
    }

    /// Feeds one content delta through the resume filter and returns the text
    /// that may be emitted now.
    ///
    /// The filter holds bytes while it is still deciding, so this may return an
    /// empty string even though the delta carried text: those bytes are not
    /// lost, they are released by a later delta or by the hold deadline.
    fn trim_resume(&mut self, text: &str, now: i64) -> String {
        let out = self.resume.push(text, now);
        self.fold_resume_dropped();
        out
    }

    /// Routes one content chunk through the caller stop sequences.
    ///
    /// Once a marker matches, the reply is truncated there and everything after
    /// it is discarded: that is what \u0060stop\u0060 means to an OpenAI caller, and
    /// returning the rest would be worse than not supporting it at all.
    fn trim_stop(&mut self, text: &str) -> String {
        if self.stopped {
            return String::new();
        }
        if !self.stop.is_active() {
            return text.to_string();
        }
        let out = self.stop.push(text);
        if self.stop.stopped() {
            self.stopped = true;
        }
        out
    }

    /// Move whatever the current filter has discarded into the running total.
    /// Called after every push and again right before the filter is replaced, so
    /// a continuation never loses the count of the filter it retires.
    fn fold_resume_dropped(&mut self) {
        let current = self.resume.dropped() as u64;
        self.resume_dropped = self
            .resume_dropped
            .saturating_add(current.saturating_sub(self.resume_dropped_seen));
        self.resume_dropped_seen = current;
    }

    /// Bytes the resume filter removed across every continuation of this
    /// generation. A script compares it with what it actually received to prove
    /// the filter only ever removed a repeat.
    fn resume_dropped(&self) -> u64 {
        self.resume_dropped
    }

    /// Forces the resume filter to a verdict and delivers whatever it was still
    /// holding.
    ///
    /// The filter holds bytes while it is deciding whether they repeat the tail
    /// of an earlier continuation, and those bytes are in neither the transcript
    /// nor the caller's stream. Any path that ends the filter - a finished
    /// attempt, or a continuation about to replace it - has to settle it first:
    /// settling can drop a confirmed repeat but never drops unique text, so
    /// waiting for a later delta is only useful while there still is one.
    fn settle_resume(&mut self) -> Result<String> {
        if self.cancelled {
            return Ok(String::new());
        }
        let released = self.resume.flush();
        self.fold_resume_dropped();
        let released = self.trim_stop(&released);
        if !released.is_empty() {
            self.conversation.text.push_str(&released);
            // Settling writes into the same buffer the deltas do, so it has to
            // answer to the same bound: flushing a held window is not a licence
            // to exceed the reply cap by one window.
            self.charge_output()?;
            self.emit(json!({ "content": released }), Value::Null, None)?;
        }
        Ok(released)
    }

    /// True once a caller stop sequence matched and the reply was truncated.
    fn stopped(&self) -> bool {
        self.stopped
    }

    /// Releases whatever the stop filter was still holding at the end of the
    /// generation. A filter that already matched holds nothing, so this only
    /// delivers a real tail; it never resurrects text from after a marker.
    fn settle_stop(&mut self) -> Result<()> {
        if self.cancelled || self.stopped || !self.stop.is_active() {
            return Ok(());
        }
        let released = self.stop.flush();
        if !released.is_empty() {
            self.conversation.text.push_str(&released);
            self.charge_output()?;
            self.emit(json!({ "content": released }), Value::Null, None)?;
        }
        Ok(())
    }

    /// Releases the text the stop filter is still holding when the generation is
    /// about to fail.
    ///
    /// A failure ends the reply, but it must not also swallow the bytes the
    /// matcher had not yet released: they are real output the caller would have
    /// received had the stream not been cut, and up to one marker's length of it
    /// can be sitting in the hold. They go out the same way the rest of the reply
    /// did, before the error is returned.
    ///
    /// Three cases skip it. A cancelled generation must write nothing at all. A
    /// stopped one already found its marker, so the hold is empty by definition.
    /// A generation whose head never reached the caller has no stream to append
    /// to, and opening one only to fail would be worse than the lost tail.
    fn deliver_held_tail(&mut self) {
        if self.cancelled || self.stopped || !self.stop.is_active() || !self.head_sent {
            return;
        }
        let released = self.stop.flush();
        if released.is_empty() {
            return;
        }
        self.conversation.text.push_str(&released);
        // The bound still applies: a reply that already hit it cannot be handed
        // more, and this path is failing anyway.
        if self.charge_output().is_err() {
            return;
        }
        // The stream is already being torn down, so a failed write here is
        // expected and must not mask the error that caused it.
        let _ = self.emit(json!({ "content": released }), Value::Null, None);
    }

    /// The one place the reply buffer bound is enforced.
    ///
    /// Both halves of the reply are held in memory for the whole generation, so
    /// both count: a reasoning-only loop grows exactly as fast as a text loop,
    /// and measuring only `text` let it run to the cap unobserved. The bound is
    /// checked after every write rather than before, so the failure names the
    /// real total instead of the last delta's size.
    fn charge_output(&self) -> Result<()> {
        let held = self.conversation.text.len() + self.conversation.reasoning.len();
        if held > self.max_output_bytes {
            return Err(Error::http(
                502,
                format!(
                    "Cursor 输出超过插件缓冲上限（{} MiB），已中止本次生成",
                    self.max_output_bytes / (1024 * 1024)
                ),
            )
            .with_code(codes::PLUGIN_RESOURCE_LIMIT));
        }
        Ok(())
    }

    /// Records that the caller cancelled. Nothing more may reach it: no buffered
    /// text, no closing chunk, no continuation.
    ///
    /// The two ways a cancel arrives - the host failing the next write with 499,
    /// and the upstream read reporting 499 which the recovery layer turns into
    /// `Fail(CANCELLED)` - used to be handled in different places, and only the
    /// first one skipped the buffer flush. Marking it on the generation makes
    /// both paths behave the same by construction.
    fn mark_cancelled(&mut self) {
        self.cancelled = true;
    }

    fn record_usage(&mut self, usage: Option<UsageState>) {
        if let Some(usage) = usage {
            self.usage.add(&usage);
        }
    }

    /// Closes the reply: settles both filters, records the usage and writes the
    /// single \`finish_reason\` frame.
    ///
    /// Idempotent. Two independent paths can decide the reply is over - the
    /// Connect end frame, and a stop-sequence hit which short-circuits the read
    /// loop - and the caller must still see exactly one closing chunk. A second
    /// call therefore settles nothing and emits nothing.
    ///
    /// A cancelled generation writes no closing chunk at all: the caller stopped
    /// reading, so a \`finish_reason\` for a reply it abandoned is noise.
    fn finish(&mut self, tools: bool, usage: Option<UsageState>) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if self.cancelled {
            return Ok(());
        }
        // The attempt is over, so any text the resume filter was still holding
        // has to be released now: holding it past the end of the stream would
        // drop real output. A qualifying repeat is still removed here.
        self.settle_resume()?;
        self.settle_stop()?;
        self.record_usage(usage);
        let payload = self.usage.openai();
        let reason = json!(if tools { "tool_calls" } else { "stop" });
        if self.include_usage == Some(false) {
            // Requirement 6: OpenAI omits the usage block entirely when the caller
            // turned it off. Sending it anyway would be harmless to most clients
            // but is still a lie about the negotiated shape, so it is honoured.
            return self.emit(json!({}), reason, None);
        }
        self.emit(json!({}), reason, Some(payload))
    }

    fn emit(&mut self, delta: Value, finish: Value, usage: Option<Value>) -> Result<()> {
        let mut frame = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "model": self.model,
            "created": self.created,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
        });
        if let Some(value) = usage {
            frame["usage"] = value;
        }
        if let Some(notice) = self.notice.take() {
            frame["notice"] = json!(notice);
        }
        sdk::stream_event(&frame)
    }
}

/// Most stop sequences one request may declare. OpenAI accepts at most four;
/// the ceiling here is deliberately looser than that so a client that sends a
/// few more is not refused for a rule it cannot read, while a caller that sends
/// thousands still cannot make the matcher scan them all per delta.
pub(crate) const MAX_STOP_SEQUENCES: usize = 16;
/// Longest single stop sequence, in bytes. The hold window is one byte shorter
/// than the longest marker, so this is also the bound on text the filter may
/// withhold from the caller.
pub(crate) const MAX_STOP_SEQUENCE_BYTES: usize = 256;
/// Ceiling on the summed length of every marker, so a request cannot reach the
/// per-marker bound on all of them at once and make every delta scan a large
/// matcher.
pub(crate) const MAX_STOP_TOTAL_BYTES: usize = 1_024;

/// The caller stop sequences, in either accepted OpenAI shape: one string or a
/// list of strings.
///
/// Empty markers are dropped because they would match everywhere, and a marker
/// the caller did not set is never invented. The shape and the bounds are
/// checked rather than trimmed silently: a marker list the plugin shortened
/// would truncate the reply at a different place than the caller asked for,
/// which is the same silent-contract change as ignoring `stop` altogether.
fn stop_sequences(body: &Value) -> Result<Vec<String>> {
    let raw = &body["stop"];
    let mut out = Vec::new();
    match raw {
        Value::Null => {}
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                match item.as_str() {
                    Some(text) => out.push(text.to_string()),
                    None => {
                        return Err(Error::http(
                            400,
                            "Halo Cursor 的 stop 只接受字符串或字符串数组；数组中的非字符串元素无法作为停止序列",
                        )
                        .with_code(codes::REQUEST_INVALID))
                    }
                }
            }
        }
        _ => {
            return Err(Error::http(
                400,
                "Halo Cursor 的 stop 只接受字符串或字符串数组；其他类型无法作为停止序列",
            )
            .with_code(codes::REQUEST_INVALID))
        }
    }
    out.retain(|text| !text.is_empty());
    if out.len() > MAX_STOP_SEQUENCES {
        return Err(Error::http(
            400,
            format!(
                "Halo Cursor 最多支持 {} 个 stop 停止序列，本次请求给了 {} 个",
                MAX_STOP_SEQUENCES,
                out.len()
            ),
        )
        .with_code(codes::REQUEST_INVALID));
    }
    if let Some(longest) = out.iter().max_by_key(|text| text.len()) {
        if longest.len() > MAX_STOP_SEQUENCE_BYTES {
            return Err(Error::http(
                400,
                format!(
                    "Halo Cursor 的单个 stop 停止序列最长 {} 字节，本次请求最长的一条为 {} 字节",
                    MAX_STOP_SEQUENCE_BYTES,
                    longest.len()
                ),
            )
            .with_code(codes::REQUEST_INVALID));
        }
    }
    let total: usize = out.iter().map(String::len).sum();
    if total > MAX_STOP_TOTAL_BYTES {
        return Err(Error::http(
            400,
            format!(
                "Halo Cursor 的 stop 停止序列累计最长 {} 字节，本次请求共 {} 字节",
                MAX_STOP_TOTAL_BYTES, total
            ),
        )
        .with_code(codes::REQUEST_INVALID));
    }
    Ok(out)
}

fn is_heartbeat(messages: &[Field]) -> bool {
    !messages.is_empty()
        && messages.iter().all(|message| {
            let updates = proto::fields(&message.data);
            message.num == f::MSG_UPDATE
                && !updates.is_empty()
                && updates
                    .iter()
                    .all(|update| update.num == f::UPDATE_HEARTBEAT)
        })
}

pub fn forward(body: Value) -> Result<()> {
    // Requirement 13: the ring record is owned here so every exit path,
    // success or failure, leaves one line behind. The host has no log channel
    // (C-02), so this is the only durable trace the SDK offers.
    let started = sdk::now();
    let mut diag = diagnostics::Record::default();
    let result = forward_inner(body, &mut diag);
    diag.elapsed_ms = sdk::now().saturating_sub(started);
    match &result {
        Ok(()) => {
            diag.outcome = diagnostics::OUTCOME_FINISHED.to_string();
            diag.code = diagnostics::CODE_OK.to_string();
        }
        Err(error) => {
            diag.outcome = diagnostics::outcome_for(diag.head_sent).to_string();
            diag.code = error.code.clone().unwrap_or_default();
        }
    }
    // Requirement 9: the record is published on the caller own stream, because
    // host session storage is not shared between two host dispatches (C-09), so a
    // later usage query cannot see this request ring entry. The comment is inert
    // for OpenAI clients and is emitted on the failure path too, so a cut
    // mid-reply still tells the caller how many attempts and continuations ran.
    diagnostics::emit_wire(&diag);
    diagnostics::record(diag);
    result?;
    sdk::stream_bytes(b"data: [DONE]\n\n")
}

fn forward_inner(body: Value, diag: &mut diagnostics::Record) -> Result<()> {
    let timeouts = timeouts();
    if http::json_exceeds(&body, timeouts.max_request_bytes)? {
        // Requirement 11/§8: a size refusal is a resource limit, not a malformed
        // request, so it carries the canonical code and names the actual bound.
        return Err(Error::http(
            413,
            format!(
                "Halo Cursor 请求正文超过 {} MiB 上限",
                timeouts.max_request_bytes / (1024 * 1024)
            ),
        )
        .with_code(codes::PLUGIN_RESOURCE_LIMIT));
    }
    // §5: three requests promise a reply shape the plugin cannot deliver, so they
    // are refused rather than quietly narrowed. The dividing line is whether the
    // caller's own code would read a field OpenAI guarantees but this plugin
    // leaves absent or different; parameters that only change style are
    // reported in the notice and diagnostics instead (see src/protocol.rs).
    //
    // \u0060json_schema.strict: true\u0060 is the one OpenAI field where the caller
    // explicitly declares that the reply must be schema-validated. The plugin
    // cannot validate or repair a schema, so accepting it would hand back a
    // reply that silently violates a guarantee the caller relied on. This is
    // narrower than rejecting every \u0060response_format\u0060: a plain \u0060json_object\u0060
    // request still runs, and continuation is already disabled for it so a
    // truncated document is never stitched together.
    if body.pointer("/response_format/json_schema/strict") == Some(&Value::Bool(true)) {
        return Err(Error::http(
            400,
            "Halo Cursor 无法保证 response_format.json_schema.strict 输出的结构合法性；请去掉 strict 或改由调用方校验",
        )
        .with_code(codes::REQUEST_INVALID));
    }
    // One generation is one choice; fanning it out would mean inventing content,
    // and a caller that indexes choices[1] would silently read nothing.
    if body["n"].as_u64().is_some_and(|n| n > 1) {
        return Err(Error::http(
            400,
            "Halo Cursor 每次生成只返回 1 个 choice，无法满足 n > 1；请改为多次请求",
        )
        .with_code(codes::REQUEST_INVALID));
    }
    // The upstream reports no token probabilities. Returning a reply without a
    // field the caller asked for is the same silent shape change as n > 1.
    if body["logprobs"] == Value::Bool(true) || body["top_logprobs"].as_u64().is_some_and(|n| n > 0)
    {
        return Err(Error::http(
            400,
            "Halo Cursor 不返回 token 概率，无法满足 logprobs；请去掉 logprobs 与 top_logprobs",
        )
        .with_code(codes::REQUEST_INVALID));
    }
    // The stop list is validated with the other refusals, before any upstream
    // call: a marker the plugin had to shorten or drop would end the reply in a
    // different place than the caller asked for.
    let stop_markers = stop_sequences(&body)?;
    let tools = if body["tool_choice"] == "none" {
        Vec::new()
    } else {
        tools_of(&body)
    };
    let (messages, mut last) = conversation_blobs(&body, &tools)?;
    let model_raw = body["model"].as_str().unwrap_or("claude-sonnet-4-6");
    let conv = conversation_id(&body);
    let (body_max, params) = model_params(&body);
    let account = auth::credentials(false)?;
    let access = account["accessToken"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Error::http(401, "Cursor 未登录"))?;

    let resolved = models::resolve(model_raw, &account);
    let model = resolved.run.clone();
    let catalog_max = resolved.max_mode;
    // Requirement 8.1: a model the catalog does not know is still forwarded
    // (an older catalog must not break a model upstream accepts), but the
    // caller is told, so the reply is never silently attributed to a model
    // the user did not pick.
    // Requirement 6: a parameter that cannot be forwarded must not be silently
    // ignored when ignoring it can change what the caller receives. Sampling
    // knobs only change style, so they are recorded but not surfaced; a length
    // limit, a stop sequence or a forced tool choice change the task itself.
    let limits = protocol::unsupported(&body);
    diag.unsupported_params = limits.iter().map(|item| item.name).collect();
    let parameter_note: Option<String> = {
        // The parameter name is part of the message: a caller told only that
        // "something" was downgraded cannot tell which constraint to drop.
        let blocking: Vec<String> = limits
            .iter()
            .filter(|item| item.affects_correctness)
            .map(|item| format!("{}（{}）", item.name, item.detail))
            .collect();
        (!blocking.is_empty()).then(|| {
            format!(
                "本次请求包含本插件无法支持的参数，已按上游能力降级执行：{}",
                blocking.join("；")
            )
        })
    };
    let include_usage = protocol::include_usage(&body);
    let model_note: Option<String> = resolved.unlisted.then(|| {
        format!("模型 {model_raw} 不在当前模型目录中，已按原样转发；若上游不识别该名称，可能返回错误或使用上游默认模型")
    });
    let mut max_mode = body_max || catalog_max;
    // Requirement 8: raising the billing tier is a user decision. When the
    // setting is off, an upstream "Max Mode required" answer is surfaced as-is
    // instead of being retried behind the caller's back.
    let auto_max_mode = config::auto_max_mode();
    let mut max_mode_note: Option<String> = None;
    let mut headers = cursor_stream_headers(access)?;
    let mut out = StreamOut {
        model: model_raw,
        id: format!("chatcmpl-{}", client::uuid_v4()?),
        head_sent: false,
        created: sdk::now() / 1000,
        started_at: sdk::now(),
        head_ms: None,
        first_text_ms: None,
        last_text_ms: None,
        conversation: ConversationState::default(),
        usage: UsageState::default(),
        max_output_bytes: timeouts.max_output_bytes,
        resume: resume::ResumeFilter::inactive(),
        resume_dropped: 0,
        resume_dropped_seen: 0,
        notice: match (model_note, parameter_note) {
            (Some(model), Some(params)) => Some(format!("{model}；{params}")),
            (Some(one), None) | (None, Some(one)) => Some(one),
            (None, None) => None,
        },
        stop: stop::StopFilter::new(stop_markers),
        stopped: false,
        cancelled: false,
        include_usage,
        finished: false,
    };
    let mut context = RunContext::new(messages, &tools);
    // Requirement 6.9: a resumed generation is a fresh sample, so it cannot be
    // trusted to keep a structured reply (JSON schema / JSON object mode) valid.
    // Structured requests therefore do not continue at all: a cut is reported as
    // a partial-output failure instead of returning malformed JSON.
    let structured = body.get("response_format").is_some() || body["text"]["format"].is_object();
    let mut recovery = RecoveryState::new(0)
        .starting_now(sdk::now())
        .restricting(structured);
    // Requirement 9.1: at most one credential refresh per generation, and only
    // while nothing has been streamed to the caller yet.
    let mut refreshed = false;

    loop {
        // Requirement 4.6: every pass through this loop opens one upstream
        // attempt, so the budget has to be charged here. Leaving it at zero
        // made `max_attempts` unenforceable.
        recovery.attempts += 1;
        // Requirement 3.4: the generation budget is a *continuation* gate. It is
        // charged here and never handed to the host as a download timeout, so a
        // healthy long stream is untouched while a runaway generation stops.
        recovery.note_now(&timeouts, sdk::now());
        // Requirement 4.3 (0.2.3): an exhausted budget must stop *opening* new
        // upstream requests, not merely refuse to label them continuations. The
        // first attempt is never blocked: the caller's own request is not
        // recovery. Every later one is, and it would be billed for nothing.
        if recovery.attempts > 1 && recovery.budget_exhausted {
            out.deliver_held_tail();
            return Err(with_note(
                partial_stream_error(&recovery, &timeouts),
                max_mode_note.as_deref(),
            ));
        }
        // Requirement 3 (0.2.3): each attempt is accounted for separately. The
        // label is cleared first so a decision taken by an earlier attempt cannot
        // be attributed to this one.
        let attempt_started_at = sdk::now();
        let text_before = out.conversation.text.len();
        let reasoning_before = out.conversation.reasoning.len();
        // Usage is folded into the generation total inside the attempt, so the
        // attempt's own share is the difference. Without this the final attempt of
        // a successful request would report no tokens at all.
        let usage_before = out.usage.clone();
        diag.end_reason.clear();
        let request_id = client::uuid_v4()?;
        headers["x-request-id"] = json!(&request_id);
        let first = context.build_run(&last, &model, &conv, max_mode, &params)?;
        if recovery.first_body_bytes == 0 {
            recovery.first_body_bytes = first.len();
        }
        diag.request_id = request_id.clone();
        diag.model = model_raw.to_string();
        diag.attempts = recovery.attempts;
        diag.continues = recovery.continues;
        let result = run_attempt(
            &mut out,
            AttemptRequest {
                headers: &headers,
                request_id: &request_id,
                first: &first,
                context: &context,
                tools: &tools,
                recovery: &recovery,
                timeouts: &timeouts,
                diag: &mut *diag,
            },
        );
        // Requirement 6.5: the duplicate filter holds bytes while it decides
        // whether they repeat an earlier tail, and those bytes are in neither
        // the transcript nor the caller stream. Settle it as soon as the attempt
        // ends, whatever the verdict: only the finished and continuing paths
        // used to flush it, so a failed attempt silently dropped up to one
        // window of real text.
        //
        // Requirement 3 (0.2.5): a cancellation is recognised on *both* of its
        // shapes. The host can fail the next write with 499, and the upstream
        // read can report 499 which the recovery layer turns into
        // \`Fail(CANCELLED)\`. Only the first used to skip the flush, so a cancel
        // arriving the other way still delivered the buffered tail. The flag is
        // set here, before any settling, and every later write consults it.
        if is_cancelled(&result) {
            out.mark_cancelled();
        }
        out.settle_resume()?;
        // Requirement 3 (no-progress gate): a continuation exists to make the
        // reply longer. When one delivers no new visible byte, the loop is
        // repeating the same request for the same empty answer, so the fact is
        // counted and two in a row end the generation early. The test is
        // *whether* something new appeared, never how much: a short but real
        // continuation resets the counter, so a slow answer is never cut for
        // being slow. Only continuation attempts are counted - the first attempt
        // is the caller request itself, not recovery.
        let delivered = out.conversation.text.len() > text_before
            || out.conversation.reasoning.len() > reasoning_before;
        if recovery.continues > 0 {
            if delivered {
                recovery.stalled = 0;
            } else {
                recovery.stalled = recovery.stalled.saturating_add(1);
            }
        }
        diag.stalled_continues = recovery.stalled;
        diag.head_sent = out.head_sent;
        diag.head_ms = out.head_ms;
        diag.first_text_ms = out.first_text_ms;
        diag.last_text_ms = out.last_text_ms;
        // The attempt is over, so its own line can be written now. Recording it
        // per attempt (rather than only at the end) is what lets a report tell a
        // one-attempt success from a five-attempt one that also ended cleanly.
        let attempt_usage = match &result {
            Ok(AttemptEnd::Continue(usage, _))
            | Ok(AttemptEnd::Restart(usage, _))
            | Ok(AttemptEnd::Ended(_, usage, _)) => usage.clone(),
            _ => {
                let delta = UsageState {
                    input: out.usage.input.saturating_sub(usage_before.input),
                    output: out.usage.output.saturating_sub(usage_before.output),
                    cache_read: out.usage.cache_read.saturating_sub(usage_before.cache_read),
                    cache_write: out
                        .usage
                        .cache_write
                        .saturating_sub(usage_before.cache_write),
                    reasoning: out.usage.reasoning.saturating_sub(usage_before.reasoning),
                };
                (delta != UsageState::default()).then_some(delta)
            }
        };
        let cut = matches!(
            diag.end_reason.as_str(),
            "transport_cut" | "eof_partial_frame" | "eof_complete_frames" | "host_idle_timeout"
        );
        diag.attempt_details.push(diagnostics::AttemptDetail {
            index: recovery.attempts,
            end_reason: if diag.end_reason.is_empty() {
                "error".to_string()
            } else {
                diag.end_reason.clone()
            },
            // Reasoning counts as delivered output: the caller receives it as
            // reasoning_content, so an attempt that only thought did reach the
            // caller even though it wrote no text.
            produced_output: out.conversation.text.len() > text_before
                || out.conversation.reasoning.len() > reasoning_before,
            ms: sdk::now().saturating_sub(attempt_started_at),
            input_tokens: attempt_usage
                .as_ref()
                .map(|usage| usage.prompt())
                .unwrap_or(0),
            output_tokens: attempt_usage
                .as_ref()
                .map(|usage| usage.output)
                .unwrap_or(0),
            cut,
            usage_reported: attempt_usage.is_some(),
        });
        if cut {
            diag.upstream_cuts = diag.upstream_cuts.saturating_add(1);
        }
        if attempt_usage.is_none() {
            diag.usage_missing = diag.usage_missing.saturating_add(1);
        }
        match result {
            // Requirement 8: Max Mode is never switched on behind the user's
            // back without leaving a trace. The retry is still automatic because
            // the upstream refuses the request otherwise, but it is recorded and
            // only ever happens once per generation.
            Err(mut error)
                if !max_mode
                    && !out.head_sent
                    && error.code.as_deref() == Some(codes::MAX_MODE_REQUIRED) =>
            {
                if !auto_max_mode {
                    error.message = format!(
                        "{}；该请求需要 Max Mode，但“自动重试 Max Mode”未开启（设置项 autoMaxMode），未自动切换计费档位",
                        error.message
                    );
                    return Err(error);
                }
                max_mode = true;
                diag.max_mode_switches += 1;
                max_mode_note = Some(
                    "本次生成已按设置自动切换为 Max Mode 重试一次（计费档位提高）".to_string(),
                );
            }
            // Requirement 9.1: an unverified `exp` is only a hint, so the
            // upstream 401 is the authoritative signal. Refresh once and retry
            // the same request, but never after bytes reached the caller (the
            // reply would restart mid-stream) and never twice (a second 401 is a
            // real auth failure, not a clock skew).
            Err(mut error) if may_refresh_on_401(&error, out.head_sent, refreshed, &recovery) => {
                refreshed = true;
                match auth::credentials(true) {
                    Ok(fresh) => {
                        diag.token_refreshes += 1;
                        match fresh["accessToken"]
                            .as_str()
                            .filter(|token| !token.is_empty())
                        {
                            Some(token) => headers = cursor_stream_headers(token)?,
                            None => {
                                error.message =
                                    format!("{}；凭据刷新后仍未返回 access token", error.message);
                                return Err(with_note(error, max_mode_note.as_deref()));
                            }
                        }
                    }
                    Err(refresh)
                        if refresh.code.as_deref() == Some(codes::REAUTHORIZATION_REQUIRED) =>
                    {
                        return Err(with_note(refresh, max_mode_note.as_deref()));
                    }
                    Err(refresh) => {
                        diag.token_refreshes += 1;
                        error.message =
                            format!("{}；强制刷新凭据失败：{}", error.message, refresh.message);
                        return Err(with_note(error, max_mode_note.as_deref()));
                    }
                }
            }
            // Nothing reached the caller, so the same request is replayed as-is:
            // no assistant text is folded back, no continuation prompt is added and
            // the continuation budget is untouched. Only `attempts` grows, which is
            // what bounds a peer that keeps closing the connection early.
            Ok(AttemptEnd::Restart(usage, diagnostic)) => {
                // Requirement 3: a replay is counted apart from a continuation.
                // The caller saw nothing, so this is not a resumed generation.
                diag.replays = diag.replays.saturating_add(1);
                out.record_usage(usage);
                if diagnostic.is_some() {
                    recovery.last_cut = diagnostic;
                }
                let wait_ms = recovery.backoff_ms();
                if wait_ms > 0 {
                    sdk::sleep(wait_ms as u64)?;
                    diag.recovery_waits_ms = diag.recovery_waits_ms.saturating_add(wait_ms);
                }
            }
            Ok(AttemptEnd::Continue(usage, diagnostic)) => {
                out.record_usage(usage);
                if diagnostic.is_some() {
                    recovery.last_cut = diagnostic;
                }
                if !recovery.can_continue(&timeouts) {
                    out.deliver_held_tail();
                    return Err(with_note(
                        partial_stream_error(&recovery, &timeouts),
                        max_mode_note.as_deref(),
                    ));
                }
                // The filter was already settled when this attempt ended, so
                // nothing it held can be lost by the replacement below.
                // Requirement 4.5: only the text produced since the last
                // checkpoint is folded back, so repeated continuations cannot
                // duplicate the transcript quadratically.
                let partial = out.conversation.pending().to_string();
                let thought = out.conversation.pending_reasoning().to_string();
                if !partial.is_empty() || !thought.is_empty() {
                    // Requirement 4.5: fold back exactly what this generation
                    // produced since the last checkpoint, reasoning included, so
                    // the continuation does not restart from a blank thought.
                    let mut content = Vec::new();
                    if !thought.is_empty() {
                        content.push(json!({"type": "reasoning", "text": thought}));
                    }
                    if !partial.is_empty() {
                        content.push(json!({"type": "text", "text": partial}));
                    }
                    context.push_message(json!({"role": "assistant", "content": content}))?;
                }
                context.push_message(json!({
                    "role": "user",
                    "content": [{"type": "text", "text": CONTINUE_USER}]
                }))?;
                last = CONTINUE_USER.to_string();
                out.conversation.checkpoint();
                // Requirement 6.5: the resumed generation can restart inside the
                // sentence it was handed, so hold the tail of what was already
                // emitted and drop the repeat before it reaches the caller.
                // Fold the retired filter's count in first: the new filter starts
                // from zero and would otherwise hide what this one discarded.
                out.fold_resume_dropped();
                diag.resume_dropped_bytes = out.resume_dropped;
                out.resume = resume::ResumeFilter::after_continuation(
                    out.conversation.tail(resume::RESUME_OVERLAP_LIMIT),
                );
                // Recorded so a script can tell a deduplicated resume from one that
                // had nothing to deduplicate.
                diag.resume_filter = out.resume.is_active();
                recovery.continues += 1;
                // Requirement 6.2: a bounded backoff between continuations. An
                // upstream that just closed the connection is more likely to
                // close again immediately, and retrying without a pause turns a
                // slow generation into a hot loop against it.
                let wait_ms = recovery.backoff_ms();
                if wait_ms > 0 {
                    sdk::sleep(wait_ms as u64)?;
                    diag.recovery_waits_ms = diag.recovery_waits_ms.saturating_add(wait_ms);
                }
                let next = context.build_run(&last, &model, &conv, max_mode, &params)?;
                if !recovery.body_allows(next.len(), &timeouts) {
                    out.deliver_held_tail();
                    return Err(Error::http(
                        502,
                        format!(
                            "Cursor 流已输出后中断：续写会使请求体超出上限（{} 字节，首次 {} 字节）",
                            next.len(),
                            recovery.first_body_bytes
                        ),
                    )
                    .with_code(codes::PARTIAL_STREAM));
                }
            }
            Ok(AttemptEnd::Finished) => {
                // A stop-sequence hit already closed the reply inside the read
                // loop. Calling finish again is a no-op rather than a second
                // closing chunk, so this path is safe to take either way.
                if !out.cancelled {
                    out.finish(out.conversation.tools_started, None)?;
                }
                return Ok(());
            }
            Ok(AttemptEnd::Ended(decision, usage, diagnostic)) => {
                out.record_usage(usage);
                // Requirement 13: the transport facts of the attempt that
                // actually failed belong in the caller-visible message, not only
                // in a note that is dropped when the verdict is a failure.
                let detail = diagnostic.clone();
                if diagnostic.is_some() {
                    recovery.last_cut = diagnostic;
                }
                let mut error = decision_error(decision, &recovery, &timeouts);
                if let Some(detail) = detail.as_deref() {
                    if !error.message.contains(detail) {
                        error.message = format!("{}；断流诊断：{detail}", error.message);
                    }
                }
                out.deliver_held_tail();
                return Err(with_note(error, max_mode_note.as_deref()));
            }
            Err(mut error) if out.head_sent && error.status != Some(499) => {
                if let Some(diagnostic) = recovery.last_cut.as_deref() {
                    error.message = format!(
                        "Cursor 流已输出后中断：{}；此前断流诊断：{diagnostic}",
                        error.message
                    );
                } else {
                    error.message = format!("Cursor 流已输出后中断：{}", error.message);
                }
                // A deliberate abort keeps its own code. Rewriting every failure
                // after the first byte into PARTIAL_STREAM hid the cause from the
                // caller: a reply stopped by the plugin resource bound or by an
                // invalid tool argument looked exactly like an upstream cut, and a
                // client could not tell "retry may help" from "retry will fail".
                let deliberate = matches!(
                    error.code.as_deref(),
                    Some(codes::PLUGIN_RESOURCE_LIMIT)
                        | Some(codes::INVALID_TOOL_ARGS)
                        | Some(codes::TOOL_CALLS_UNAVAILABLE)
                );
                if !deliberate {
                    error.code = Some(codes::PARTIAL_STREAM.into());
                }
                out.deliver_held_tail();
                return Err(with_note(error, max_mode_note.as_deref()));
            }
            Err(error) => {
                out.deliver_held_tail();
                return Err(with_note(error, max_mode_note.as_deref()));
            }
        }
    }
}

/// True when this attempt ended because the caller cancelled.
///
/// A cancellation reaches the forwarder in two different shapes and both have to
/// be recognised at the same point: the host fails the next write with status
/// 499, or the upstream read reports 499 and the recovery layer classifies it as
/// \`Fail(CANCELLED)\`. Treating them apart let a cancelled generation flush its
/// held buffer and close with a finish chunk, which is exactly what the caller
/// asked not to receive.
fn is_cancelled(result: &Result<AttemptEnd>) -> bool {
    match result {
        Err(error) => error.status == Some(499) || error.code.as_deref() == Some(codes::CANCELLED),
        Ok(AttemptEnd::Ended(EndDecision::Fail(code), _, _)) => *code == codes::CANCELLED,
        _ => false,
    }
}

fn cursor_stream_headers(access: &str) -> Result<Value> {
    // Magpie/cursor-agent RunSSE headers: no connect-timeout-ms. Host-side
    // timeout_ms would also install a hard total deadline on the download;
    // long streams rely on stream-idle instead (see open_raw below).
    let mut headers = json!({
        "content-type": "application/connect+proto",
        "connect-protocol-version": "1",
        "authorization": format!("Bearer {access}"),
        "x-cursor-client-version": config::client_version()?,
        "x-cursor-client-type": "cli",
        "x-ghost-mode": "true",
        "x-cursor-streaming": "true",
        "accept-encoding": "identity",
        "x-cursor-agent-allowed-tools": "mcp_tool_call,get_mcp_tools_tool_call",
    });
    if let Some(team) = config::team_id()? {
        headers["x-cursor-team-id"] = json!(team);
    }
    Ok(headers)
}

/// Everything one RunSSE attempt needs, grouped so the call site reads as a
/// single request rather than a positional argument soup.
struct AttemptRequest<'a> {
    headers: &'a Value,
    request_id: &'a str,
    first: &'a [u8],
    context: &'a RunContext,
    tools: &'a [ToolDef],
    recovery: &'a RecoveryState,
    timeouts: &'a Timeouts,
    /// Requirement 13: the attempt reports its transport counters here so the
    /// ring can record them even when the attempt ends in an error.
    diag: &'a mut diagnostics::Record,
}

fn run_attempt(out: &mut StreamOut<'_>, request: AttemptRequest<'_>) -> Result<AttemptEnd> {
    let AttemptRequest {
        headers,
        request_id,
        first,
        context,
        tools,
        recovery,
        timeouts,
        diag,
    } = request;
    // Requirement 13: the record is filled in place so an early return still
    // leaves the caller with the counters of the attempt that actually failed.
    diag.request_id = request_id.to_string();
    let open_body = proto::frame(&Pb::new().str(f::OPEN_REQUEST_ID, request_id).done());
    // Do not pass timeout_ms: Agent2API treats it as a hard total deadline on
    // the upstream download. Magpie's RunSSE fetch likewise has no wall-clock
    // AbortSignal; longevity is gated by stream-idle plus our own stall checks.
    let mut response = http::open_raw(
        "POST",
        &format!("{}/agent.v1.AgentService/RunSSE", client::API),
        headers.clone(),
        Some(&open_body),
    )
    .map_err(|mut error| {
        error.message = format!("Cursor RunSSE 建连失败：{}", error.message);
        error
    })?;
    if !(200..300).contains(&response.status) {
        let deadline = sdk::now().saturating_add(timeouts.connect_ms);
        return Err(errors::http_response("RunSSE", response, deadline));
    }

    bidi_append(headers, request_id, first, 0, timeouts.append_timeout_ms)?;
    let mut decoder = FrameDecoder::new(
        response
            .header_values("connect-content-encoding")
            .first()
            .copied()
            .unwrap_or("identity"),
    );
    let mut attempt = AttemptState::new(sdk::now());
    // Counters live in the record across attempts, so each attempt adds to the
    // total already there instead of overwriting it.
    let beats_before = diag.heartbeats;
    let heartbeat_failures_before = diag.heartbeat_failures;
    let mut batch = ToolCallState::default();
    let mut usage: Option<UsageState> = None;
    let mut empty_read_delay = client::EMPTY_READ_INITIAL_MS;

    loop {
        let now = sdk::now();
        let idle = attempt.stream_idle(now);

        // Requirement 5.2: the end of a tool batch is a protocol signal, never a
        // guess from silence. Only the declared count (field 27) can close a
        // batch; an undeclared batch keeps waiting for the end frame, and a
        // stream that goes quiet is reported as an error rather than finished
        // early with half a reply missing.
        // A batch settled purely by upstream-completed calls (field 3 with no
        // exec) hands the caller no tool call, so it must not end the turn: the
        // model is still writing an ordinary reply and its end frame decides.
        let batch_ready = !decoder.has_partial_frame() && batch.closes_turn();
        if batch_ready {
            let decision = decide_tracked(
                diag,
                StreamEnd::ToolBatchReady,
                &out.conversation,
                &attempt,
                &batch,
                recovery,
                timeouts,
            );
            match decision {
                EndDecision::FinishTools | EndDecision::Finish => {
                    out.finish(true, usage.take())?;
                    diag.resume_dropped_bytes = out.resume_dropped();
                    return Ok(AttemptEnd::Finished);
                }
                other => return Ok(outcome(other, usage.take(), None)),
            }
        }

        // Requirement 3.2: the first-output deadline is per attempt, so a
        // continuation gets its own full window.
        if attempt.first_output_expired(now, timeouts) {
            let decision = decide_tracked(
                diag,
                StreamEnd::FirstOutputTimeout,
                &out.conversation,
                &attempt,
                &batch,
                recovery,
                timeouts,
            );
            return Ok(outcome(decision, usage.take(), None));
        }
        if idle >= timeouts.stream_idle_ms {
            let decision = decide_tracked(
                diag,
                StreamEnd::StreamIdle,
                &out.conversation,
                &attempt,
                &batch,
                recovery,
                timeouts,
            );
            return Ok(outcome(decision, usage.take(), None));
        }

        // Requirement 3.3: a failed heartbeat is not a fatal stream error. It is
        // counted, retried, and only after the configured number of consecutive
        // failures does it become one. The counter resets on success.
        if now.saturating_sub(attempt.last_beat) >= timeouts.heartbeat_ms {
            match bidi_append(
                headers,
                request_id,
                &Pb::new().bytes(f::HEARTBEAT_PAYLOAD, &[]).done(),
                attempt.seq,
                timeouts.append_timeout_ms,
            ) {
                Ok(()) => {
                    attempt.seq += 1;
                    attempt.last_beat = sdk::now();
                    attempt.heartbeats += 1;
                    attempt.heartbeat_failures = 0;
                    diag.heartbeats = beats_before + attempt.heartbeats;
                }
                Err(error) => {
                    attempt.heartbeat_failures += 1;
                    attempt.last_beat = sdk::now();
                    diag.heartbeat_failures =
                        heartbeat_failures_before + attempt.heartbeat_failures;
                    if attempt.heartbeat_failures > timeouts.heartbeat_retries {
                        return Ok(AttemptEnd::Ended(
                            EndDecision::Fail(codes::STREAM_ERROR),
                            usage.take(),
                            Some(format!(
                                "{}；{} 次连续上行心跳失败",
                                error.message, attempt.heartbeat_failures
                            )),
                        ));
                    }
                }
            }
        }

        let cut_diagnostic = || {
            let failed_at = sdk::now();
            let elapsed = failed_at.saturating_sub(attempt.started_at);
            let idle = failed_at.saturating_sub(attempt.last_activity);
            let beat_gap = failed_at.saturating_sub(attempt.last_beat);
            let turn = if attempt.turn_ended {
                "已收到回合结束"
            } else {
                "未收到回合结束"
            };
            format!(
                "request_id={request_id}，总 {elapsed} ms，空闲 {idle} ms，已收 {bytes} 字节，{beats} 次上行心跳，距上次上行确认 {beat_gap} ms，{turn}",
                bytes = attempt.received_bytes,
                beats = attempt.heartbeats
            )
        };

        let chunk = match response.read() {
            Ok(chunk) => chunk,
            Err(mut error) => {
                let host_idle = error.code.as_deref() == Some("timeout")
                    && error.message.contains("脚本上游响应空闲超时");
                error.message = format!(
                    "Cursor RunSSE 读取失败（{}）：{}",
                    cut_diagnostic(),
                    error.message
                );
                // Requirement 3.5: distinguish the host's own idle timeout and a
                // resumable transport cut from a genuine transport error.
                let end = if error.status == Some(499) {
                    StreamEnd::Cancelled
                } else if host_idle {
                    StreamEnd::HostIdleTimeout
                } else if is_resumable_transport_cut(&error) {
                    StreamEnd::TransportCut
                } else {
                    StreamEnd::TransportError
                };
                let decision = decide_tracked(
                    diag,
                    end,
                    &out.conversation,
                    &attempt,
                    &batch,
                    recovery,
                    timeouts,
                );
                return Ok(outcome(decision, usage.take(), Some(error.message)));
            }
        };
        let Some(chunk) = chunk else {
            let partial_frame = decoder.has_partial_frame();
            let diagnostic = format!("Cursor RunSSE EOF 诊断（{}）", cut_diagnostic());
            let end = if partial_frame {
                StreamEnd::EofPartialFrame
            } else if attempt.turn_ended {
                StreamEnd::TurnEndedNoFrame
            } else {
                StreamEnd::EofCompleteFrames
            };
            let decision = decide_tracked(
                diag,
                end,
                &out.conversation,
                &attempt,
                &batch,
                recovery,
                timeouts,
            );
            return Ok(outcome(decision, usage.take(), Some(diagnostic)));
        };
        if chunk.is_empty() {
            // Empty reads do not replenish the host fuel window. Keep first-byte
            // latency low, then cap polling at 1 Hz so long thinking pauses do not
            // burn the whole window before Cursor produces its next event.
            client::back_off_empty_read(&mut empty_read_delay)?;
            continue;
        }
        empty_read_delay = client::EMPTY_READ_INITIAL_MS;
        attempt.received_bytes += chunk.len() as u64;
        diag.received_bytes = diag.received_bytes.saturating_add(chunk.len() as u64);

        let frames = decoder.push(&chunk).map_err(|error| {
            // §8: a frame that exceeds the buffer bound is a resource limit; any
            // other decode failure is a protocol error. Lumping both under
            // CONNECT_PROTOCOL hid the difference between "upstream is broken"
            // and "upstream sent more than this instance may buffer".
            let code = if error.contains("大小限制") {
                codes::PLUGIN_RESOURCE_LIMIT
            } else {
                codes::CONNECT_PROTOCOL
            };
            Error::http(502, error).with_code(code)
        })?;
        let mut frames = frames.into_iter().peekable();
        while let Some(frame) = frames.next() {
            if frame.end {
                if frames.peek().is_some() || decoder.has_partial_frame() {
                    return Err(Error::http(502, "Cursor Connect 结束帧后仍有数据"));
                }
                errors::connect_end(&frame.data)?;
                let decision = decide_tracked(
                    diag,
                    StreamEnd::EndFrame,
                    &out.conversation,
                    &attempt,
                    &batch,
                    recovery,
                    timeouts,
                );
                match decision {
                    EndDecision::Finish => {
                        out.finish(false, usage.take())?;
                        diag.resume_dropped_bytes = out.resume_dropped();
                        return Ok(AttemptEnd::Finished);
                    }
                    EndDecision::FinishTools => {
                        out.finish(true, usage.take())?;
                        diag.resume_dropped_bytes = out.resume_dropped();
                        return Ok(AttemptEnd::Finished);
                    }
                    other => return Ok(outcome(other, usage.take(), None)),
                }
            }

            let messages = proto::checked_fields_502(&frame.data)?;
            if !is_heartbeat(&messages) {
                attempt.last_activity = sdk::now();
                attempt.responded = true;
            }
            for message in messages {
                match message.num {
                    f::MSG_UPDATE => {
                        for update in proto::checked_fields_502(&message.data)? {
                            let fields = proto::checked_fields_502(&update.data)?;
                            match update.num {
                                f::UPDATE_TEXT | f::UPDATE_REASONING => {
                                    let text = proto::pb_str(&fields, f::TEXT_CONTENT);
                                    if !text.is_empty() {
                                        if update.num == f::UPDATE_TEXT {
                                            attempt.wrote = true;
                                        } else {
                                            attempt.reasoned = true;
                                        }
                                        out.delta(if update.num == f::UPDATE_TEXT {
                                            json!({"content":text})
                                        } else {
                                            json!({"reasoning_content":text})
                                        })?;
                                        if out.stopped() {
                                            // A stop sequence matched, so the reply is
                                            // already truncated. Reading on would only
                                            // pull bytes the caller asked never to see.
                                            // The reply stopped because a marker
                                            // matched, but if tool calls were already
                                            // sent the caller is still waiting on them,
                                            // so the reason has to say so.
                                            let tools = out.conversation.tools_started;
                                            out.finish(tools, usage.take())?;
                                            diag.resume_dropped_bytes = out.resume_dropped();
                                            return Ok(AttemptEnd::Finished);
                                        }
                                    }
                                }
                                f::UPDATE_TOOL_STARTED
                                | f::UPDATE_TOOL_COMPLETED
                                | f::UPDATE_TOOL_WRITING => batch.update(
                                    update.num,
                                    proto::pb_str(&fields, f::TOOL_EVENT_ID).replace('\n', "__"),
                                ),
                                f::UPDATE_TURN_ENDED => {
                                    attempt.turn_ended = true;
                                    usage
                                        .get_or_insert_with(UsageState::default)
                                        .update(&fields, 0);
                                }
                                f::UPDATE_TOOL_COUNT => {
                                    batch.expected = proto::pb_num(&fields, f::TOOL_COUNT_VALUE)
                                }
                                f::UPDATE_USAGE
                                    if fields.iter().any(|field| {
                                        (f::USAGE_OUTPUT..=f::USAGE_REASONING + 1)
                                            .contains(&field.num)
                                    }) =>
                                {
                                    usage
                                        .get_or_insert_with(UsageState::default)
                                        .update(&fields, 1);
                                }
                                _ => {}
                            }
                        }
                    }
                    f::MSG_EXEC => {
                        let exec = proto::checked_fields_502(&message.data)?;
                        match handle_exec(
                            &exec,
                            tools,
                            &mut attempt.seq,
                            headers,
                            request_id,
                            timeouts.append_timeout_ms,
                        )? {
                            ExecOutcome::Call(call) => {
                                // Requirement 4.4: the caller is about to hold a
                                // tool call, so recovery must never continue past
                                // this turn.
                                batch.observed = true;
                                let id = call["id"].as_str().unwrap_or_default().to_string();
                                // The index must be taken after the duplicate
                                // check: a repeated id used to claim the next slot
                                // and leave a hole in the caller's array.
                                if !batch.emitted.contains(&id) {
                                    let index = batch.emitted.len();
                                    batch.emitted.insert(id);
                                    diag.tool_calls = batch.emitted.len() as u32;
                                    out.delta(json!({"tool_calls":[{
                                        "index": index,
                                        "id": call["id"],
                                        "type":"function",
                                        "function":{"name":call["name"],"arguments":call["arguments"]}
                                    }]}))?;
                                }
                            }
                            // The plugin answered this exec itself: the MCP
                            // catalogue handshake and the environment probe are
                            // tool *protocol*, not a tool the caller asked for.
                            // Counting them as an answered call closed the batch
                            // before the model had produced any call (real
                            // single-tool turn, 2026-12-02: expected=1,
                            // answered=1, emitted=0 -> cursor_tool_calls_unavailable).
                            ExecOutcome::Served => {}
                            ExecOutcome::Refused => {
                                batch.observed = true;
                                batch.answered += 1;
                            }
                        }
                    }
                    f::MSG_KV => handle_kv(
                        &message.data,
                        context,
                        &mut attempt.seq,
                        headers,
                        request_id,
                        timeouts.append_timeout_ms,
                    )?,
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::parse_args;

    #[test]
    fn parse_args_accepts_objects_and_empty_input() {
        assert_eq!(parse_args(r#"{"a":1}"#).unwrap(), json!({"a": 1}));
        assert_eq!(parse_args("   ").unwrap(), json!({}));
    }

    #[test]
    fn parse_args_rejects_malformed_json_instead_of_inventing_an_object() {
        // Requirement 5.3: a truncated or invalid argument blob must not be
        // silently turned into {}.
        let error = parse_args(r#"{"a":"#).unwrap_err();
        assert_eq!(error.status, Some(400));
        assert_eq!(error.code.as_deref(), Some(codes::INVALID_TOOL_ARGS));
    }

    #[test]
    fn stop_sequences_accept_both_openai_shapes_and_drop_empty_markers() {
        // An empty marker matches everywhere and would truncate the reply at the
        // first byte, so it can never be honoured.
        assert_eq!(
            stop_sequences(&json!({"stop": "END"})).unwrap(),
            vec!["END"]
        );
        assert_eq!(
            stop_sequences(&json!({"stop": ["END", "STOP", ""]})).unwrap(),
            vec!["END", "STOP"]
        );
        assert!(stop_sequences(&json!({})).unwrap().is_empty());
        assert!(stop_sequences(&json!({"stop": null})).unwrap().is_empty());
        assert!(stop_sequences(&json!({"stop": []})).unwrap().is_empty());
    }

    #[test]
    fn a_stop_list_the_plugin_cannot_honour_is_refused_not_shortened() {
        // Requirement 5 (0.2.5): every bound that used to be missing is now a
        // refusal. Silently dropping one marker of a list, or truncating a long
        // one, would end the reply somewhere other than the caller asked for -
        // the same silent-contract change as ignoring stop altogether.
        let too_many: Vec<String> = (0..=MAX_STOP_SEQUENCES).map(|i| format!("m{i}")).collect();
        let error = stop_sequences(&json!({ "stop": too_many })).unwrap_err();
        assert_eq!(error.status, Some(400));
        assert_eq!(error.code.as_deref(), Some(codes::REQUEST_INVALID));
        assert!(error.message.contains("最多支持"));

        let long = "x".repeat(MAX_STOP_SEQUENCE_BYTES + 1);
        let error = stop_sequences(&json!({ "stop": long })).unwrap_err();
        assert_eq!(error.status, Some(400));
        assert!(error.message.contains("最长"));

        // Each marker is inside its own bound, but the sum is not: the matcher
        // scans every marker per delta, so the total is bounded separately.
        let many: Vec<String> = (0..MAX_STOP_SEQUENCES)
            .map(|i| format!("{i}").repeat(MAX_STOP_SEQUENCE_BYTES / 2))
            .collect();
        let error = stop_sequences(&json!({ "stop": many })).unwrap_err();
        assert_eq!(error.status, Some(400));
        assert!(error.message.contains("累计"));

        // A number or object is not a marker. Dropping it silently would leave
        // the caller believing the reply ends at a string it never sent.
        let error = stop_sequences(&json!({"stop": [7, "END"]})).unwrap_err();
        assert_eq!(error.status, Some(400));
        assert_eq!(error.code.as_deref(), Some(codes::REQUEST_INVALID));
        let error = stop_sequences(&json!({"stop": {"a": 1}})).unwrap_err();
        assert_eq!(error.status, Some(400));

        // Exactly at each bound is still accepted.
        let at_limit: Vec<String> = (0..MAX_STOP_SEQUENCES).map(|i| format!("m{i}")).collect();
        assert_eq!(
            stop_sequences(&json!({ "stop": at_limit })).unwrap().len(),
            MAX_STOP_SEQUENCES
        );
        let longest = "y".repeat(MAX_STOP_SEQUENCE_BYTES);
        assert_eq!(
            stop_sequences(&json!({ "stop": longest })).unwrap()[0].len(),
            MAX_STOP_SEQUENCE_BYTES
        );
    }

    #[test]
    fn timeouts_keep_the_six_deadlines_independent() {
        let t = timeouts();
        assert!(t.first_output_ms > 0);
        assert!(t.stream_idle_ms > t.heartbeat_ms);
        assert!(t.connect_ms < t.first_output_ms);
        // Requirement 4.2: the default continuation budget is 2, not 32.
        assert_eq!(Timeouts::production().max_continues, 2);
    }

    #[test]
    fn a_401_refreshes_at_most_once_and_only_before_the_first_byte() {
        // Requirement 9.1: the unverified `exp` cannot authorise a refresh, the
        // upstream 401 can - but only while the reply can still be replayed.
        let unauthorized = Error::http(401, "Cursor RunSSE：token expired");
        let recovery = RecoveryState::new(1024);
        assert!(may_refresh_on_401(&unauthorized, false, false, &recovery));
        assert!(!may_refresh_on_401(&unauthorized, true, false, &recovery));
        assert!(!may_refresh_on_401(&unauthorized, false, true, &recovery));
        let mut continued = RecoveryState::new(1024);
        continued.continues = 1;
        assert!(!may_refresh_on_401(&unauthorized, false, false, &continued));
        let quota = Error::http(429, "Cursor RunSSE：rate limited");
        assert!(!may_refresh_on_401(&quota, false, false, &recovery));
    }

    #[test]
    fn a_continuable_verdict_is_never_turned_into_a_failure() {
        // Requirement 3.5 / 4: "continue this generation" and "fail this
        // generation" must stay distinct, or a recoverable cut becomes a 502.
        match outcome(EndDecision::Continue, None, None) {
            AttemptEnd::Continue(..) => {}
            _ => panic!("Continue must map to AttemptEnd::Continue"),
        }
        match outcome(EndDecision::Fail(codes::STREAM_IDLE), None, None) {
            AttemptEnd::Ended(EndDecision::Fail(codes::STREAM_IDLE), ..) => {}
            _ => panic!("Fail must map to AttemptEnd::Ended"),
        }
    }
}
