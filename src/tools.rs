//! Tool protocol: the declared tools, the MCP catalogue handshake, the KV blob
//! service and the exec messages that carry a call.
//!
//! Split out of chat.rs under requirement 8.1. Everything here is about the tool
//! channel: what the caller declared, what the upstream asked the plugin to serve
//! on its own, and what came back for the caller. The streaming forward loop
//! stays in chat.rs, so a tool decision never sits far from the stream state it
//! reads.

use super::{
    chat::bidi_append,
    proto::{self, Field, Pb},
    proto_fields as f,
    request::RunContext,
};
use agent2api_wasm_sdk::{json, Error, Result, Value};

pub(crate) const NS: &str = "tools";
pub(crate) const CALL: &str = "CallDynamicTool";
pub(crate) const NO_RESULT: &str = "Tool use was interrupted and did not produce a result.";

pub(crate) struct ToolDef {
    name: String,
    description: String,
    schema: Value,
    schema_text: String,
}

pub(crate) fn tools_of(body: &Value) -> Vec<ToolDef> {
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

pub(crate) fn catalog(tools: &[ToolDef]) -> String {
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

pub(crate) fn tool_result(id: &str, text: &str, is_error: bool) -> Value {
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

pub(crate) fn tool_def_bytes(t: &ToolDef) -> Vec<u8> {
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

pub(crate) fn env_bytes() -> Vec<u8> {
    Pb::new()
        .str(f::ENV_OS, "macos")
        .str(f::ENV_CWD, "/tmp")
        .str(f::ENV_TIMEZONE, "UTC")
        .done()
}

pub(crate) fn handle_kv(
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
pub(crate) enum ExecOutcome {
    /// A tool call for the caller, to be emitted as a tool_calls delta.
    Call(Value),
    /// The plugin answered the exec itself: the MCP catalogue handshake and the
    /// environment probe are tool-protocol traffic, not a call the caller asked
    /// for, so they never count towards the declared batch.
    Served,
    /// The upstream asked for a tool this plugin cannot run.
    Refused,
}

pub(crate) fn handle_exec(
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
