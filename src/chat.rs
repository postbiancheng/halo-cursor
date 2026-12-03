//! Cursor Agent RunSSE + BidiAppend chat forward (HTTP/1.1, Magpie-aligned).

use super::{
    auth, client, codes, config, errors, models,
    proto::{self, Field, FrameDecoder, Pb},
    proto_fields as f, protocol,
    stream::{
        self, decide_end, AttemptState, ConversationState, EndDecision, RecoveryState, StreamEnd,
        Timeouts, ToolCallState, UsageState,
    },
};
use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

use super::diagnostics;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const NS: &str = "tools";
const CALL: &str = "CallDynamicTool";
const NO_RESULT: &str = "Tool use was interrupted and did not produce a result.";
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

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn reasoning_of(message: &Value) -> String {
    message["reasoning_content"]
        .as_str()
        .or_else(|| message["reasoning"].as_str())
        .unwrap_or("")
        .to_string()
}

/// Parses tool-call arguments without inventing a value.
///
/// Requirement 5.3 forbids falling back to `{}`: silently substituting an empty
/// object makes a malformed call look like a call with no parameters, which the
/// upstream then executes with the wrong shape. Unparsable arguments are
/// reported to the caller as an invalid request instead.
fn parse_args(raw: &str) -> Result<Value> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(raw).map_err(|_| {
        Error::http(400, "工具调用参数不是有效 JSON").with_code(codes::INVALID_TOOL_ARGS)
    })
}

struct ToolDef {
    name: String,
    description: String,
    schema: Value,
    schema_text: String,
}

fn tools_of(body: &Value) -> Vec<ToolDef> {
    let mut out = Vec::new();
    for tool in body["tools"].as_array().into_iter().flatten() {
        let function = if tool["type"] == "function" || tool.get("function").is_some() {
            tool.get("function").unwrap_or(tool)
        } else {
            tool
        };
        let name = function["name"].as_str().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let description = function["description"].as_str().unwrap_or("").to_string();
        let schema = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type":"object","properties":{}}));
        let schema_text = schema.to_string();
        out.push(ToolDef {
            name: name.to_string(),
            description,
            schema,
            schema_text,
        });
    }
    out
}

fn catalog(tools: &[ToolDef]) -> String {
    if tools.is_empty() {
        return String::new();
    }
    let mut s = format!(
        "\n\n<dynamic_tool_catalog>\nThe MCP namespace \"{NS}\" has the tools below. They are reached only through `{CALL}`, never as tools of their own. Each entry is the exact call to make; its arguments must match the schema given.\n"
    );
    for t in tools {
        s.push_str(&format!(
            "<call>{CALL}({{\"namespace\":\"{NS}\",\"toolName\":\"{}\",\"arguments\":{{...}}}})\n{}\narguments schema: {}\n</call>\n",
            t.name, t.description, t.schema_text
        ));
    }
    s.push_str("</dynamic_tool_catalog>");
    s
}

fn tool_result(id: &str, text: &str, is_error: bool) -> Value {
    let result = serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!(text));
    let mut row = json!({
        "type": "tool-result",
        "toolCallId": id,
        "toolName": CALL,
        "result": result,
        "experimental_content": [{ "type": "text", "text": text }],
    });
    if is_error {
        row["isError"] = json!(true);
    }
    row
}

fn conversation_blobs(body: &Value, tools: &[ToolDef]) -> Result<(Vec<Vec<u8>>, String)> {
    let messages = body["messages"]
        .as_array()
        .ok_or_else(|| Error::http(400, "缺少 messages"))?;
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut last = ".".to_string();
    let mut system = Vec::new();
    for m in messages {
        if m["content"].as_array().is_some_and(|parts| {
            parts.iter().any(|part| {
                !matches!(
                    part["type"].as_str(),
                    None | Some("text" | "input_text" | "output_text")
                )
            })
        }) {
            return Err(Error::http(400, "Halo Cursor 仅支持文本消息内容"));
        }
        let role = m["role"].as_str().unwrap_or("");
        if role == "system" || role == "developer" {
            system.push(text_of(&m["content"]));
        }
    }
    let sys = {
        let mut s = system
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        s.push_str(&catalog(tools));
        s
    };
    if !sys.is_empty() {
        out.push(serde_json::to_vec(&json!({"role":"system","content":sys})).unwrap_or_default());
    }

    let mut pending: Vec<String> = Vec::new();
    let mut results: Vec<Value> = Vec::new();
    let flush_results =
        |pending: &mut Vec<String>, results: &mut Vec<Value>, out: &mut Vec<Vec<u8>>| {
            for id in pending.drain(..) {
                results.push(tool_result(&id, NO_RESULT, true));
            }
            if !results.is_empty() {
                out.push(
                    serde_json::to_vec(&json!({"role":"tool","content":results.clone()}))
                        .unwrap_or_default(),
                );
                results.clear();
            }
        };

    for m in messages {
        let role = m["role"].as_str().unwrap_or("");
        match role {
            "system" | "developer" => {}
            "tool" => {
                let id = m["tool_call_id"].as_str().unwrap_or("").to_string();
                if let Some(pos) = pending.iter().position(|p| p == &id) {
                    pending.remove(pos);
                    let text = text_of(&m["content"]);

                    let is_error = m["is_error"] == true || m["isError"] == true;
                    results.push(tool_result(&id, &text, is_error));
                }
            }
            "assistant" => {
                flush_results(&mut pending, &mut results, &mut out);
                let mut content = Vec::new();
                let reasoning = reasoning_of(m);
                if !reasoning.is_empty() {
                    content.push(json!({"type":"reasoning","text":reasoning}));
                }
                let text = text_of(&m["content"]);
                if !text.is_empty() {
                    content.push(json!({"type":"text","text":text}));
                }
                for call in m["tool_calls"].as_array().into_iter().flatten() {
                    let name = call["function"]["name"].as_str().unwrap_or("");
                    let args_raw = call["function"]["arguments"].as_str().unwrap_or("{}");
                    let args = parse_args(args_raw)?;

                    let id = call["id"].as_str().unwrap_or("").to_string();
                    content.push(json!({
                        "type": "tool-call",
                        "toolCallId": id,
                        "toolName": CALL,
                        "args": { "namespace": NS, "toolName": name, "arguments": args }
                    }));
                    pending.push(call["id"].as_str().unwrap_or("").to_string());
                }
                if !content.is_empty() {
                    out.push(
                        serde_json::to_vec(&json!({"role":"assistant","content":content}))
                            .unwrap_or_default(),
                    );
                }
            }
            "user" => {
                flush_results(&mut pending, &mut results, &mut out);
                let mut content = Vec::new();
                let mut first = String::new();
                match &m["content"] {
                    Value::String(s) if !s.is_empty() => {
                        content.push(json!({"type":"text","text":s}));
                        first = s.clone();
                    }
                    Value::Array(parts) => {
                        for p in parts {
                            match p["type"].as_str().unwrap_or("text") {
                                "text" | "input_text" | "output_text" => {
                                    if let Some(t) = p["text"].as_str() {
                                        content.push(json!({"type":"text","text":t}));
                                        if first.is_empty() {
                                            first = t.to_string();
                                        }
                                    }
                                }
                                _ => {
                                    return Err(Error::http(400, "Halo Cursor 仅支持文本消息内容"))
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if !first.is_empty() {
                    last = first;
                }
                if !content.is_empty() {
                    out.push(
                        serde_json::to_vec(&json!({"role":"user","content":content}))
                            .unwrap_or_default(),
                    );
                }
            }
            _ => return Err(Error::http(400, "Halo Cursor 不支持该消息角色")),
        }
    }
    flush_results(&mut pending, &mut results, &mut out);
    Ok((out, last))
}

fn tool_def_bytes(t: &ToolDef) -> Vec<u8> {
    let mut d = Pb::new().str(f::TOOL_NAME, &t.name);
    if !t.description.is_empty() {
        d = d.str(f::TOOL_DESCRIPTION, &t.description);
    }
    d.bytes(f::TOOL_SCHEMA, &proto::pb_value(&t.schema))
        .str(f::TOOL_NAMESPACE, NS)
        .str(f::TOOL_NAME_ALIAS, &t.name)
        .str(f::TOOL_SCHEMA_TEXT, &t.schema_text)
        .done()
}

fn env_bytes() -> Vec<u8> {
    Pb::new()
        .str(f::ENV_OS, "macos")
        .str(f::ENV_CWD, "/tmp")
        .str(f::ENV_TIMEZONE, "UTC")
        .done()
}

type BlobMap = BTreeMap<String, Vec<u8>>;

fn put_blob(blobs: &mut BlobMap, bytes: Vec<u8>) -> [u8; 32] {
    let id = proto::sha256_raw(&bytes);
    blobs.insert(hex::encode(id), bytes);
    id
}

struct RunContext {
    messages: Vec<[u8; 32]>,
    blobs: BlobMap,
    turn_blobs: BlobMap,
    action: Vec<u8>,
    mcp: Vec<u8>,
}

impl RunContext {
    fn new(messages: Vec<Vec<u8>>, tools: &[ToolDef]) -> Self {
        let mut blobs = BlobMap::new();
        let messages = messages
            .into_iter()
            .map(|message| put_blob(&mut blobs, message))
            .collect();

        let mut rc = Pb::new().bytes(f::RC_ENVIRONMENT, &env_bytes());
        let mut mcp = Pb::new();
        for tool in tools {
            let definition = tool_def_bytes(tool);
            rc = rc.bytes(f::RC_TOOLS, &definition);
            mcp = mcp.bytes(f::MCP_TOOL, &definition);
        }
        Self {
            messages,
            blobs,
            turn_blobs: BlobMap::new(),
            action: Pb::new()
                .nested(f::ACTION_RUN, Pb::new().nested(f::ACTION_RUN_CONTEXT, rc))
                .done(),
            mcp: mcp.done(),
        }
    }

    fn push_message(&mut self, message: Value) -> Result<()> {
        let bytes =
            serde_json::to_vec(&message).map_err(|_| Error::http(500, "续写上下文编码失败"))?;
        self.messages.push(put_blob(&mut self.blobs, bytes));
        Ok(())
    }

    fn build_run(
        &mut self,
        last_user: &str,
        model: &str,
        conv: &str,
        max_mode: bool,
        params: &[(String, String)],
    ) -> Result<Vec<u8>> {
        self.turn_blobs.clear();
        let mut state = Pb::new();
        for id in &self.messages {
            state = state.bytes(f::STATE_BLOB, id);
        }
        let mid = client::uuid_v4()?;
        let user = Pb::new()
            .str(f::USER_TEXT, last_user)
            .str(f::USER_ID, &mid)
            .varint(f::USER_KIND, 1)
            .done();
        let user_id = put_blob(&mut self.turn_blobs, user);
        let turn_inner = Pb::new()
            .bytes(f::TURN_USER, &user_id)
            .str(f::TURN_ID, &mid)
            .done();
        let turn = Pb::new().bytes(f::TURN_WRAPPER, &turn_inner).done();
        let turn_id = put_blob(&mut self.turn_blobs, turn);
        state = state
            .bytes(f::STATE_TURN, &turn_id)
            .varint(f::STATE_MODE, 1)
            .str(f::STATE_CLIENT, "cli");

        let mut details = Pb::new()
            .str(f::DETAILS_MODEL, model)
            .str(f::DETAILS_MODEL_SLUG, model)
            .str(f::DETAILS_MODEL_DISPLAY, model);
        let mut requested = Pb::new().str(f::REQUESTED_MODEL, model);
        if max_mode {
            details = details.varint(f::DETAILS_MAX_MODE, 1);
            requested = requested.varint(f::REQUESTED_MAX_MODE, 1);
        }
        for (id, value) in params {
            requested = requested.nested(
                f::REQUESTED_PARAM,
                Pb::new().str(f::PARAM_ID, id).str(f::PARAM_VALUE, value),
            );
        }

        let cid = if conv.is_empty() {
            client::uuid_v4()?
        } else {
            conv.to_string()
        };

        let rr = Pb::new()
            .nested(f::RUN_STATE, state)
            .bytes(f::RUN_ACTION, &self.action)
            .nested(f::RUN_MODEL_DETAILS, details)
            .bytes(f::RUN_MCP, &self.mcp)
            .str(f::RUN_CONVERSATION, &cid)
            .nested(f::RUN_REQUESTED_MODEL, requested)
            .varint(f::RUN_MODE, 1)
            .varint(f::RUN_STREAM, 1);

        Ok(Pb::new().nested(f::RUN_WRAPPER, rr).done())
    }
}

fn conversation_id(body: &Value) -> String {
    let key = body["prompt_cache_key"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    if key.is_empty() {
        return String::new();
    }
    let first = body["messages"]
        .as_array()
        .and_then(|msgs| {
            msgs.iter()
                .find(|m| m["role"] == "user")
                .or_else(|| msgs.first())
        })
        .cloned()
        .unwrap_or(Value::Null);
    let mut hasher = Sha256::new();
    hasher.update(b"cursor conversation\0");
    hasher.update(key.as_bytes());
    hasher.update(b"\0");
    hasher.update(first.to_string().as_bytes());
    let sum = hasher.finalize();
    let mut b = sum[..16].to_vec();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    client::format_uuid(&b)
}

fn model_params(body: &Value) -> (bool, Vec<(String, String)>) {
    let mut params = Vec::new();
    let mut max_mode = body["model"]
        .as_str()
        .map(|m| m.split(['@', '-']).any(|part| part == "1m"))
        .unwrap_or(false);

    let default_effort = config::reasoning_effort().ok().flatten();
    if let Some(effort) = body["reasoning_effort"]
        .as_str()
        .or_else(|| body.pointer("/reasoning/effort").and_then(Value::as_str))
        .or(default_effort.as_deref())
    {
        params.push(("effort".into(), effort.to_string()));
    }

    if let Some(ctx) = body["model"].as_str().and_then(|m| m.split('@').nth(1)) {
        params.push(("context".into(), ctx.to_string()));
        if ctx == "1m" {
            max_mode = true;
        }
    }
    (max_mode, params)
}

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
    resume: stream::ResumeFilter,
    /// A one-off note attached to the first frame (for example "this model is
    /// not in the catalog"). OpenAI clients ignore unknown keys, so it is
    /// observable without changing the shape of `choices`.
    notice: Option<String>,
    /// `stream_options.include_usage` as the caller set it. `None` means the
    /// caller did not say, in which case usage keeps being attached to the final
    /// chunk (the pre-0.2.3 behaviour, so no existing client changes).
    include_usage: Option<bool>,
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
            let text = self.trim_resume(text, now);
            if text.is_empty() {
                // Either the delta carried no text at all, or the resume filter
                // is still deciding. Either way there is nothing to emit, and an
                // empty content frame would only add noise to the stream.
                held = !delta["content"].as_str().unwrap_or("").is_empty();
                delta["content"] = Value::Null;
            } else {
                if text.len() != delta["content"].as_str().unwrap_or("").len() {
                    delta["content"] = json!(text);
                }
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
        if self.conversation.text.len() > self.max_output_bytes {
            return Err(Error::http(
                502,
                format!(
                    "Cursor 输出超过插件缓冲上限（{} MiB），已中止本次生成",
                    self.max_output_bytes / (1024 * 1024)
                ),
            )
            .with_code(codes::PLUGIN_RESOURCE_LIMIT));
        }
        self.emit(delta, Value::Null, None)
    }

    /// Feeds one content delta through the resume filter and returns the text
    /// that may be emitted now.
    ///
    /// The filter holds bytes while it is still deciding, so this may return an
    /// empty string even though the delta carried text: those bytes are not
    /// lost, they are released by a later delta or by the hold deadline.
    fn trim_resume(&mut self, text: &str, now: i64) -> String {
        self.resume.push(text, now)
    }

    fn record_usage(&mut self, usage: Option<UsageState>) {
        if let Some(usage) = usage {
            self.usage.add(&usage);
        }
    }

    fn finish(&mut self, tools: bool, usage: Option<UsageState>) -> Result<()> {
        // The attempt is over, so any text the resume filter was still holding
        // has to be released now: holding it past the end of the stream would
        // drop real output. A qualifying repeat is still removed here.
        let released = self.resume.flush();
        if !released.is_empty() {
            self.conversation.text.push_str(&released);
            self.emit(json!({"content": released}), Value::Null, None)?;
        }
        self.record_usage(usage);
        let payload = self.usage.openai();
        if self.include_usage == Some(false) {
            // Requirement 6: OpenAI omits the usage block entirely when the caller
            // turned it off. Sending it anyway would be harmless to most clients
            // but is still a lie about the negotiated shape, so it is honoured.
            return self.emit(
                json!({}),
                json!(if tools { "tool_calls" } else { "stop" }),
                None,
            );
        }
        self.emit(
            json!({}),
            json!(if tools { "tool_calls" } else { "stop" }),
            Some(payload),
        )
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

/// Host reqwest/rustls cuts that Magpie (Node fetch) does not see on the same API.
fn is_resumable_transport_cut(error: &Error) -> bool {
    let message = error.message.to_ascii_lowercase();
    [
        "peer closed",
        "error decoding response body",
        "incomplete chunked",
        "connection reset",
        "connection interrupted",
        "tls close_notify",
        "unexpected eof",
    ]
    .iter()
    .any(|part| message.contains(part))
        || (error.code.as_deref() == Some("timeout")
            && error.message.contains("脚本上游响应空闲超时"))
}

/// One attempt's outcome, expressed in the typed vocabulary of `super::stream`.
enum AttemptEnd {
    /// The generation is finished; the stream is closed by the caller.
    Finished,
    /// The attempt produced visible text and may be continued.
    Continue(Option<UsageState>, Option<String>),
    /// The attempt died before reaching the caller, so the same request is
    /// replayed unchanged (no transcript is folded back).
    Restart(Option<UsageState>, Option<String>),
    /// The attempt ended with a decision that is not "continue": the caller
    /// closes the stream or fails the request. The decision is computed inside
    /// the attempt because only it can see the live tool batch.
    Ended(EndDecision, Option<UsageState>, Option<String>),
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
        resume: stream::ResumeFilter::inactive(),
        notice: match (model_note, parameter_note) {
            (Some(model), Some(params)) => Some(format!("{model}；{params}")),
            (Some(one), None) | (None, Some(one)) => Some(one),
            (None, None) => None,
        },
        include_usage,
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
                diag.token_refreshes += 1;
                match auth::credentials(true) {
                    Ok(fresh) => {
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
                    Err(refresh) => {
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
                    return Err(with_note(
                        partial_stream_error(&recovery, &timeouts),
                        max_mode_note.as_deref(),
                    ));
                }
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
                out.resume = stream::ResumeFilter::after_continuation(
                    out.conversation.tail(stream::RESUME_OVERLAP_LIMIT),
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
            Ok(AttemptEnd::Finished) => return Ok(()),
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
                return Err(with_note(error, max_mode_note.as_deref()));
            }
            Err(error) => return Err(with_note(error, max_mode_note.as_deref())),
        }
    }
}

/// Requirement 9.1: an unverified JWT `exp` cannot decide whether a credential
/// is valid, so the upstream 401 is what triggers a refresh. The retry is still
/// bounded: only before the first byte reached the caller (otherwise the reply
/// would restart mid-stream), only once per generation, and never after a
/// continuation (the transcript has already been folded back).
fn may_refresh_on_401(
    error: &Error,
    head_sent: bool,
    refreshed: bool,
    recovery: &RecoveryState,
) -> bool {
    error.status == Some(401) && !head_sent && !refreshed && recovery.continues == 0
}

/// Appends a one-off diagnostic note (for example the Max Mode switch) to an
/// error so the caller can see what the plugin did on its behalf.
fn with_note(mut error: Error, note: Option<&str>) -> Error {
    if let Some(note) = note {
        error.message = format!("{}；{note}", error.message);
    }
    error
}

fn partial_stream_error(recovery: &RecoveryState, timeouts: &Timeouts) -> Error {
    // Requirement 4.2: the caller must be able to tell how much of the
    // continuation budget was spent before the generation was abandoned.
    let detail = recovery
        .last_cut
        .as_deref()
        .map(|value| format!("；此前断流诊断：{value}"))
        .unwrap_or_default();
    let budget = if recovery.budget_exhausted {
        "；已达到单次生成的时间预算，不再续写（进行中的下载从未被该预算截断）"
    } else {
        ""
    };
    // The upstream closes each connection after roughly 30 s, so a long reply
    // needs more continuations than the historical default. When the budget is
    // what stopped the reply, say which setting raises it: a caller that only
    // sees "已续写 2 次" cannot tell whether the plugin gave up too early.
    let advice = if !recovery.budget_exhausted && recovery.continues >= timeouts.max_continues {
        format!(
            "；上游每条约 30 秒结束一次连接，长回复需要更多续接，可在插件设置中把 maxStreamContinues 调到上限 {} 后重试",
            config::MAX_STREAM_CONTINUES_LIMIT
        )
    } else {
        String::new()
    };
    Error::http(
        502,
        format!(
            "Cursor 流已输出后中断：已续写 {} 次（配置上限 {} 次）{detail}{budget}{advice}",
            recovery.continues, timeouts.max_continues
        ),
    )
    .with_code(codes::PARTIAL_STREAM)
}

/// `decide_end` plus the label of the end that produced the verdict.
///
/// Requirement 9 asks a test to assert *how* a stream ended, so every decision
/// point records the typed end before it decides. Keeping this next to
/// `decide_end` is what stops a new call site from silently omitting the label.
fn decide_tracked(
    diag: &mut diagnostics::Record,
    end: StreamEnd,
    conversation: &ConversationState,
    attempt: &AttemptState,
    batch: &ToolCallState,
    recovery: &RecoveryState,
    timeouts: &Timeouts,
) -> EndDecision {
    diag.end_reason = end.label().to_string();
    decide_end(end, conversation, attempt, batch, recovery, timeouts)
}

/// Turns a `decide_end` verdict into the attempt outcome, keeping "continue
/// this generation" distinct from "fail the generation". Collapsing the two is
/// how a recoverable cut silently turns into a 502.
fn outcome(
    decision: EndDecision,
    usage: Option<UsageState>,
    diagnostic: Option<String>,
) -> AttemptEnd {
    match decision {
        EndDecision::Continue => AttemptEnd::Continue(usage, diagnostic),
        EndDecision::Restart => AttemptEnd::Restart(usage, diagnostic),
        other => AttemptEnd::Ended(other, usage, diagnostic),
    }
}

fn decision_error(decision: EndDecision, recovery: &RecoveryState, timeouts: &Timeouts) -> Error {
    match decision {
        // Neither is a terminal verdict: both open another attempt, so reaching
        // here means the caller closed the loop instead.
        EndDecision::Continue | EndDecision::Restart => partial_stream_error(recovery, timeouts),
        EndDecision::Finish | EndDecision::FinishTools => {
            Error::http(502, "Cursor 回复提前结束").with_code(codes::STREAM_EOF)
        }
        EndDecision::Fail(code) => {
            let message = match code {
                codes::TOOL_BATCH_INCOMPLETE => "Cursor 工具调用批次未收全",
                codes::EMPTY_REPLY => "Cursor 返回空回复",
                codes::STREAM_EOF => "Cursor 回复中断（EOF，缺少结束帧）",
                codes::STREAM_IDLE => "Cursor 流长时间没有有效事件",
                codes::FIRST_OUTPUT_TIMEOUT => "Cursor 流等待首个有效输出超时",
                codes::CANCELLED => "Cursor 请求已取消",
                codes::STREAM_ERROR => "Cursor 流读取失败",
                // Requirement 3.5: a cut after the caller already saw bytes is
                // one condition, whatever the transport detail was. The detail
                // belongs in the message, not in a second code.
                codes::PARTIAL_STREAM => {
                    return partial_stream_error(recovery, timeouts);
                }
                _ => "Cursor 流已输出后中断",
            };
            // Only the two deadline codes are a gateway timeout; everything else
            // is a bad-gateway condition. Requirement 11: the mapping lives here,
            // once, instead of at each call site.
            let status = match codes::category(code) {
                "timeout" => 504,
                // Requirement 11: a cancelled request is not a gateway fault;
                // the caller cancelled it and must see 499, not a 502.
                "cancel" => 499,
                _ => 502,
            };
            Error::http(status, message).with_code(code)
        }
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
        let batch_ready = !decoder.has_partial_frame() && batch.settled();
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
                        return Ok(AttemptEnd::Finished);
                    }
                    EndDecision::FinishTools => {
                        out.finish(true, usage.take())?;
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
fn handle_kv(
    data: &[u8],
    context: &RunContext,
    seq: &mut u64,
    headers: &Value,
    request_id: &str,
    append_timeout_ms: u64,
) -> Result<()> {
    let kv = proto::checked_fields_502(data)?;
    let id = proto::pb_num(&kv, f::KV_ID);
    for k in &kv {
        if k.num == f::KV_GET {
            let fields = proto::checked_fields_502(&k.data)?;
            let want = proto::field(&fields, f::KV_KEY)
                .map(|field| hex::encode(&field.data))
                .unwrap_or_default();
            let blob = context
                .turn_blobs
                .get(&want)
                .or_else(|| context.blobs.get(&want));
            let res = if let Some(b) = blob {
                Pb::new().bytes(f::KV_RESULT, b).done()
            } else {
                Pb::new()
                    .nested(
                        f::KV_RESULT_ERROR,
                        Pb::new().str(f::KV_ERROR_MESSAGE, "blob not found"),
                    )
                    .done()
            };
            let msg = Pb::new()
                .nested(
                    f::KV_REPLY,
                    Pb::new()
                        .varint(f::KV_REPLY_ID, id)
                        .bytes(f::KV_REPLY_BODY, &res),
                )
                .done();
            bidi_append(headers, request_id, &msg, *seq, append_timeout_ms)?;
            *seq += 1;
        } else if k.num == f::KV_EXISTS {
            let msg = Pb::new()
                .nested(
                    f::KV_REPLY,
                    Pb::new()
                        .varint(f::KV_REPLY_ID, id)
                        .bytes(f::KV_REPLY_EXISTS, &[]),
                )
                .done();
            bidi_append(headers, request_id, &msg, *seq, append_timeout_ms)?;
            *seq += 1;
        }
    }
    Ok(())
}

/// What the plugin did with one upstream exec message.
///
/// The previous signature returned `Option<Value>`, so "I answered this exec
/// myself" and "I cannot run this tool" were both `None`. The caller then counted
/// both as an answered tool call, which closed the declared batch before the model
/// had produced any call: a single-tool turn whose only exec was the MCP catalogue
/// handshake ended with `expected=1 answered=1 emitted=0` and a
/// `cursor_tool_calls_unavailable` failure (real request, 2026-12-02).
enum ExecOutcome {
    /// A tool call for the caller, to be emitted as a tool_calls delta.
    Call(Value),
    /// The plugin answered the exec itself: the MCP catalogue handshake and the
    /// environment probe are tool-protocol traffic, not a call the caller asked
    /// for, so they never count towards the declared batch.
    Served,
    /// The upstream asked for a tool this plugin cannot run.
    Refused,
}

fn handle_exec(
    es: &[Field],
    tools: &[ToolDef],
    seq: &mut u64,
    headers: &Value,
    request_id: &str,
    append_timeout_ms: u64,
) -> Result<ExecOutcome> {
    let id = proto::pb_num(es, f::EXEC_ID);
    let exec_id = proto::pb_str(es, f::EXEC_CALL_ID);

    let close_exec = |seq: &mut u64| -> Result<()> {
        let msg = Pb::new()
            .nested(
                f::EXEC_REPLY,
                Pb::new().nested(f::EXEC_REPLY_CLOSE, Pb::new().varint(f::EXEC_REPLY_ID, id)),
            )
            .done();
        bidi_append(headers, request_id, &msg, *seq, append_timeout_ms)?;
        *seq += 1;
        Ok(())
    };

    let unavailable = |seq: &mut u64| -> Result<ExecOutcome> {
        let msg = Pb::new()
            .nested(
                f::EXEC_REPLY,
                Pb::new().nested(
                    f::EXEC_REPLY_UNAVAILABLE,
                    Pb::new()
                        .varint(f::EXEC_REPLY_ID, id)
                        .str(f::EXEC_REPLY_TEXT, "not available"),
                ),
            )
            .done();
        bidi_append(headers, request_id, &msg, *seq, append_timeout_ms)?;
        *seq += 1;
        close_exec(seq)?;
        Ok(ExecOutcome::Refused)
    };

    for e in es {
        match e.num {
            f::EXEC_TOOL_CALL => {
                let a = proto::checked_fields_502(&e.data)?;
                let mut args = serde_json::Map::new();
                for kv in &a {
                    if kv.num != f::CALL_ARGUMENTS {
                        continue;
                    }
                    let ef = proto::checked_fields_502(&kv.data)?;
                    let key = proto::pb_str(&ef, f::PARAM_ID);
                    let value = match proto::field(&ef, f::PARAM_VALUE) {
                        Some(value) => proto::pb_any(&value.data)
                            .ok_or_else(|| Error::http(502, "Cursor 返回无效工具参数"))?,
                        None => Value::Null,
                    };
                    args.insert(key, value);
                }
                let name = {
                    let bare = proto::pb_str(&a, f::CALL_NAMESPACE);
                    if bare.is_empty() {
                        let full = proto::pb_str(&a, f::CALL_NAME);
                        full.strip_prefix(&format!("{NS}-"))
                            .unwrap_or(&full)
                            .to_string()
                    } else {
                        bare
                    }
                };
                let cid = {
                    let raw = proto::pb_str(&a, f::CALL_ID).replace('\n', "__");
                    if raw.is_empty() {
                        // Requirement 5.4: the id the caller echoes back must map
                        // one-to-one onto this call. The exec id is unique within
                        // the request, so deriving from it keeps the mapping
                        // reproducible; a random id could not be matched up.
                        format!("call_{id}")
                    } else {
                        raw
                    }
                };
                let (tool_name, tool_args) =
                    if name == CALL && !tools.iter().any(|tool| tool.name == CALL) {
                        let wrapper = Value::Object(args);
                        if wrapper["namespace"]
                            .as_str()
                            .is_some_and(|namespace| namespace != NS)
                        {
                            return unavailable(seq);
                        }
                        let Some(tool_name) = wrapper["toolName"].as_str() else {
                            return unavailable(seq);
                        };
                        let tool_args = wrapper["arguments"]
                            .as_object()
                            .ok_or_else(|| Error::http(502, "Cursor 返回无效工具参数"))?;
                        (tool_name.to_string(), Value::Object(tool_args.clone()))
                    } else {
                        (name, Value::Object(args))
                    };
                if !tools.iter().any(|tool| tool.name == tool_name) {
                    return unavailable(seq);
                }
                return Ok(ExecOutcome::Call(json!({
                    "id": cid,
                    "name": tool_name,
                    "arguments": tool_args.to_string()
                })));
            }
            f::EXEC_MCP => {
                let mut srv = Pb::new()
                    .str(f::MCP_SERVER_NAMESPACE, NS)
                    .str(f::MCP_SERVER_NAME, NS)
                    .str(f::MCP_SERVER_STATUS, "connected");
                for t in tools {
                    srv = srv.bytes(f::MCP_SERVER_TOOLS, &tool_def_bytes(t));
                }
                let res = Pb::new()
                    .nested(
                        f::MCP_RESULT_WRAPPER,
                        Pb::new().nested(f::MCP_RESULT_INNER, srv),
                    )
                    .done();
                let msg = Pb::new()
                    .nested(
                        f::MSG_EXEC,
                        Pb::new()
                            .varint(f::EXEC_ID, id)
                            .str(f::EXEC_CALL_ID, &exec_id)
                            .bytes(f::EXEC_MCP, &res),
                    )
                    .done();
                bidi_append(headers, request_id, &msg, *seq, append_timeout_ms)?;
                *seq += 1;
                close_exec(seq)?;
                return Ok(ExecOutcome::Served);
            }
            f::EXEC_ENVIRONMENT => {
                let res = Pb::new()
                    .nested(
                        f::MCP_RESULT_WRAPPER,
                        Pb::new().nested(
                            f::MCP_RESULT_INNER,
                            Pb::new().bytes(f::RC_ENVIRONMENT, &env_bytes()),
                        ),
                    )
                    .done();
                let msg = Pb::new()
                    .nested(
                        f::MSG_EXEC,
                        Pb::new()
                            .varint(f::EXEC_ID, id)
                            .str(f::EXEC_CALL_ID, &exec_id)
                            .bytes(f::EXEC_ENVIRONMENT, &res),
                    )
                    .done();
                bidi_append(headers, request_id, &msg, *seq, append_timeout_ms)?;
                *seq += 1;
                close_exec(seq)?;
                return Ok(ExecOutcome::Served);
            }
            _ => {}
        }
    }
    unavailable(seq)
}

#[cfg(test)]
mod tests {
    use super::*;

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
