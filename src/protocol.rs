//! OpenAI request-parameter handling.
//!
//! Requirement 6 of the 0.2.3 plan asks for an explicit support boundary per
//! parameter instead of a silent ignore. The upstream RunSSE call has no field
//! for sampling knobs, so several OpenAI parameters cannot be forwarded at all.
//! Dropping them silently would let a caller believe a constraint is in force
//! when it is not, so this module classifies every parameter into one of three
//! groups and the forwarder reports the ones it cannot honour.
//!
//! The three groups:
//!
//! * **Honoured** - the parameter changes what the plugin does:
//!   `model`, `messages`, `tools`, `tool_choice` (the `none` case),
//!   `reasoning_effort`, `stream_options` (`include_usage`).
//! * **Forwarded as a hint** - passed to upstream as a requested parameter, but
//!   the plugin cannot verify it took effect.
//! * **Unsupported** - cannot be represented upstream. Each one is reported, and
//!   the subset that can change what the caller receives is surfaced on the
//!   first frame so a task cannot silently violate its own constraints.

use serde_json::Value;

/// A parameter the plugin cannot honour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported {
    /// The OpenAI field name, as the caller wrote it.
    pub name: &'static str,
    /// Whether ignoring it can change what the caller receives, as opposed to
    /// only changing style. Only these are surfaced on the stream, because a
    /// notice on every request that sets `temperature` would be pure noise.
    pub affects_correctness: bool,
    /// What the plugin does instead, in one sentence for the caller.
    pub detail: &'static str,
}

/// Which parameters this request sets that the plugin cannot honour.
///
/// Only parameters that are actually present are reported: a caller who never
/// sets `stop` does not need to be told that `stop` is unsupported.
pub fn unsupported(body: &Value) -> Vec<Unsupported> {
    let mut out = Vec::new();
    let present = |key: &str| body.get(key).is_some_and(|value| !value.is_null());

    if present("max_tokens") {
        out.push(Unsupported {
            name: "max_tokens",
            affects_correctness: true,
            detail: "上游不提供输出长度上限，回复不会被截断在该值上",
        });
    }
    // Reported under the name the caller actually wrote: a caller told that
    // "max_tokens" was dropped cannot find the field it set in its own request.
    if present("max_completion_tokens") {
        out.push(Unsupported {
            name: "max_completion_tokens",
            affects_correctness: true,
            detail: "上游不提供输出长度上限，回复不会被截断在该值上",
        });
    }
    if present("stop") && body["stop"] != Value::Null {
        // Partially supported: the upstream has no stop support, but the plugin
        // applies the markers itself as the reply passes through, so the caller
        // does get a truncated reply and a normal \u0060finish_reason: "stop"\u0060.
        // What it cannot do is stop the upstream billing or token use at the
        // marker, so this is reported without claiming the cost is bounded.
        out.push(Unsupported {
            name: "stop",
            affects_correctness: false,
            detail: "停止序列由本插件在输出侧截断实现，回复会在该字符串处终止；但上游仍会继续生成到结束，token 用量不会在截断处停止",
        });
    }
    if present("temperature") || present("top_p") {
        out.push(Unsupported {
            name: "temperature",
            affects_correctness: false,
            detail: "采样参数由上游固定策略决定，本插件无法转发",
        });
    }
    if present("response_format") || body["text"]["format"].is_object() {
        // The plugin never forwards the schema, and it uses the field only to
        // stop the reply from being continued into a second JSON document. A
        // caller that believes its schema is enforced would be misled, so this
        // is reported like any other constraint the plugin cannot keep.
        out.push(Unsupported {
            name: "response_format",
            affects_correctness: true,
            detail: "上游不保证按给定 schema 输出；本插件只据此禁止续接，避免把截断的 JSON 拼接后交给调用方",
        });
    }
    if present("parallel_tool_calls") && body["parallel_tool_calls"] == Value::Bool(false) {
        out.push(Unsupported {
            name: "parallel_tool_calls",
            affects_correctness: true,
            detail: "上游可能在同一回合返回多个工具调用，本插件不会丢弃其中的调用",
        });
    }
    match body["tool_choice"].as_str() {
        Some("required") => out.push(Unsupported {
            name: "tool_choice",
            affects_correctness: true,
            detail: "上游不保证一定返回工具调用，本插件无法强制",
        }),
        _ => {
            if body["tool_choice"].is_object() {
                out.push(Unsupported {
                    name: "tool_choice",
                    affects_correctness: true,
                    detail: "上游不支持指定具体工具，本插件只传递工具目录",
                });
            }
        }
    }
    out
}

/// `stream_options.include_usage`, when the caller set it explicitly.
///
/// OpenAI only includes a usage block when this is true. The plugin used to
/// attach usage to the final content chunk unconditionally, which is friendlier
/// for clients that never set the flag but does not match the specification when
/// a caller turns it off. The distinction is kept rather than resolved one way,
/// so an existing caller keeps its current behaviour.
pub fn include_usage(body: &Value) -> Option<bool> {
    body.pointer("/stream_options/include_usage")
        .and_then(Value::as_bool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_plain_request_has_nothing_to_report() {
        let body = json!({"model": "auto", "messages": []});
        assert!(unsupported(&body).is_empty());
        assert_eq!(include_usage(&body), None);
    }

    #[test]
    fn a_length_limit_is_reported_as_correctness_relevant() {
        let body = json!({"max_tokens": 100});
        let found = unsupported(&body);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "max_tokens");
        assert!(found[0].affects_correctness);
    }

    #[test]
    fn each_length_limit_is_reported_under_the_name_the_caller_used() {
        // §5: a caller told that "max_tokens" was dropped, when it sent
        // "max_completion_tokens", cannot find the field in its own request.
        let newer = unsupported(&json!({"max_completion_tokens": 100}));
        assert_eq!(newer.len(), 1);
        assert_eq!(newer[0].name, "max_completion_tokens");

        let both = unsupported(&json!({"max_tokens": 100, "max_completion_tokens": 100}));
        let names: Vec<&str> = both.iter().map(|item| item.name).collect();
        assert_eq!(names, vec!["max_tokens", "max_completion_tokens"]);
    }

    #[test]
    fn a_stop_sequence_is_partially_supported_by_output_side_truncation() {
        // §5: the plugin does honour the markers itself, so a stop request is no
        // longer a correctness hazard; what it cannot do is end upstream billing
        // at the marker, and the detail has to say so plainly.
        let found = unsupported(&json!({"stop": ["END"]}));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "stop");
        assert!(!found[0].affects_correctness);
        assert!(found[0].detail.contains("截断"));
        assert!(found[0].detail.contains("token"));
        // An explicit null is not a stop request.
        assert!(unsupported(&json!({"stop": null})).is_empty());
    }

    #[test]
    fn sampling_knobs_are_reported_but_never_surfaced_on_the_stream() {
        // A notice for every request that sets temperature would be noise: the
        // value cannot change whether the task succeeds.
        let body = json!({"temperature": 0.2, "top_p": 0.9});
        let found = unsupported(&body);
        assert_eq!(found.len(), 1);
        assert!(!found[0].affects_correctness);
    }

    #[test]
    fn a_forced_tool_choice_is_reported_but_none_is_honoured() {
        assert!(unsupported(&json!({"tool_choice": "none"})).is_empty());
        assert!(unsupported(&json!({"tool_choice": "auto"})).is_empty());
        let required = unsupported(&json!({"tool_choice": "required"}));
        assert_eq!(required.len(), 1);
        assert!(required[0].affects_correctness);
        let specific = unsupported(&json!({"tool_choice": {"type": "function"}}));
        assert_eq!(specific.len(), 1);
    }

    #[test]
    fn disabling_parallel_calls_is_reported_because_calls_are_not_dropped() {
        let found = unsupported(&json!({"parallel_tool_calls": false}));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "parallel_tool_calls");
        assert!(unsupported(&json!({"parallel_tool_calls": true})).is_empty());
    }

    #[test]
    fn a_structured_request_is_reported_because_the_schema_is_not_enforced() {
        let found = unsupported(&json!({"response_format": {"type": "json_object"}}));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "response_format");
        assert!(found[0].affects_correctness);
        let via_text = unsupported(&json!({"text": {"format": {"type": "json_schema"}}}));
        assert_eq!(via_text.len(), 1);
        assert_eq!(via_text[0].name, "response_format");
    }

    #[test]
    fn include_usage_is_read_only_when_set_explicitly() {
        assert_eq!(include_usage(&json!({})), None);
        assert_eq!(
            include_usage(&json!({"stream_options": {"include_usage": true}})),
            Some(true)
        );
        assert_eq!(
            include_usage(&json!({"stream_options": {"include_usage": false}})),
            Some(false)
        );
    }
}
