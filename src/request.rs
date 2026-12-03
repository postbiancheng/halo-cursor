//! Request translation: an OpenAI chat request in, a Cursor RunSSE request out.
//!
//! Split out of chat.rs under requirement 8.1. This module owns the message
//! transcript (blobs, the dynamic-tool catalogue and the tool results folded back
//! into it), the model parameters and the conversation id. It knows nothing about
//! the stream it will feed.

use super::{
    client, codes, config,
    proto::{self, Pb},
    proto_fields as f,
    tools::{
        catalog, env_bytes, tool_def_bytes, tool_result, upstream_call_id, ToolDef, CALL,
        NO_RESULT, NS,
    },
};
use agent2api_wasm_sdk::{json, Error, Result, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(crate) fn text_of(content: &Value) -> String {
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

pub(crate) fn reasoning_of(message: &Value) -> String {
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
pub(crate) fn parse_args(raw: &str) -> Result<Value> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(raw).map_err(|_| {
        Error::http(400, "工具调用参数不是有效 JSON").with_code(codes::INVALID_TOOL_ARGS)
    })
}

pub(crate) fn conversation_blobs(
    body: &Value,
    tools: &[ToolDef],
) -> Result<(Vec<Vec<u8>>, String)> {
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
                        "toolCallId": upstream_call_id(&id),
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

type BlobMap = BTreeMap<String, Vec<u8>>;

fn put_blob(blobs: &mut BlobMap, bytes: Vec<u8>) -> [u8; 32] {
    let id = proto::sha256_raw(&bytes);
    blobs.insert(hex::encode(id), bytes);
    id
}

pub(crate) struct RunContext {
    pub(crate) messages: Vec<[u8; 32]>,
    pub(crate) blobs: BlobMap,
    pub(crate) turn_blobs: BlobMap,
    action: Vec<u8>,
    mcp: Vec<u8>,
}

impl RunContext {
    pub(crate) fn new(messages: Vec<Vec<u8>>, tools: &[ToolDef]) -> Self {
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

    pub(crate) fn push_message(&mut self, message: Value) -> Result<()> {
        let bytes =
            serde_json::to_vec(&message).map_err(|_| Error::http(500, "续写上下文编码失败"))?;
        self.messages.push(put_blob(&mut self.blobs, bytes));
        Ok(())
    }

    pub(crate) fn build_run(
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

pub(crate) fn conversation_id(body: &Value) -> String {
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

pub(crate) fn model_params(body: &Value) -> (bool, Vec<(String, String)>) {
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
