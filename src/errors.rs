//! Cursor upstream error classification for the Agent2API host.

use super::codes;
use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};
use time::{format_description::well_known::Rfc2822, OffsetDateTime};

fn detail_from_connect(body: &Value) -> Option<String> {
    // Magpie: Connect errors often put the useful text under details[].debug.details.
    let details = body
        .pointer("/error/details")
        .or_else(|| body.get("details"))
        .and_then(Value::as_array)?;
    for row in details {
        let title = row
            .pointer("/debug/details/title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let detail = row
            .pointer("/debug/details/detail")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let combined = format!("{title}: {detail}")
            .trim_matches(|c: char| c == ':' || c.is_whitespace())
            .to_string();
        if !combined.is_empty() {
            return Some(combined);
        }
        if let Some(text) = row
            .pointer("/debug/error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(text.to_string());
        }
    }
    None
}

fn message(body: &Value) -> String {
    detail_from_connect(body)
        .or_else(|| {
            [
                "/error/message",
                "/message",
                "/error",
                "/detail",
                "/debug/details/detail",
                "/debug/details/title",
            ]
            .iter()
            .find_map(|path| {
                body.pointer(path)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty() && !text.eq_ignore_ascii_case("error"))
                    .map(str::to_string)
            })
        })
        .or_else(|| {
            // Fall back to bare "Error" only when nothing better exists.
            ["/error/message", "/message"].iter().find_map(|path| {
                body.pointer(path)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
            })
        })
        .or_else(|| {
            body.as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Cursor 上游未返回错误说明".into())
}

fn code_text(body: &Value) -> String {
    [
        body.get("code"),
        body.pointer("/error/code"),
        body.pointer("/response/error/code"),
    ]
    .into_iter()
    .flatten()
    .find_map(|value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    })
    .unwrap_or("")
    .to_ascii_lowercase()
}

fn retry_after(header: &str) -> Option<i64> {
    let header = header.trim();
    let now = sdk::now();
    header
        .parse::<i64>()
        .ok()
        .filter(|seconds| *seconds >= 0)
        .map(|seconds| now.saturating_add(seconds.saturating_mul(1_000)))
        .or_else(|| {
            OffsetDateTime::parse(header, &Rfc2822)
                .ok()
                .and_then(|date| date.unix_timestamp().checked_mul(1_000))
        })
        .filter(|time| *time >= now)
}

fn max_mode_required(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    (lower.contains("max mode") && lower.contains("required")) || lower.contains("请开启 max mode")
}

pub fn http_response(operation: &str, response: http::Response, deadline: i64) -> Error {
    let status = response.status;
    let reset = response
        .header_values("Retry-After")
        .into_iter()
        .find_map(retry_after);
    let body = match super::client::read_response_bytes(response, 256 << 10, deadline) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"message": String::from_utf8_lossy(&bytes)})),
        Err(error) => json!({ "message": error.message }),
    };
    upstream_error(operation, status, &body, reset)
}

pub fn connect_end(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let body: Value = serde_json::from_slice(bytes)
        .map_err(|_| Error::http(502, "Cursor Connect 结束帧不是有效 JSON"))?;
    if !body.is_object() {
        return Err(Error::http(502, "Cursor Connect 结束帧格式无效"));
    }
    if body.get("error").is_some() || body.get("code").is_some() {
        let reset = body["metadata"]
            .as_object()
            .into_iter()
            .flat_map(|headers| headers.iter())
            .find(|(key, _)| key.eq_ignore_ascii_case("retry-after"))
            .and_then(|(_, values)| values.as_array())
            .and_then(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .find_map(retry_after)
            });
        return Err(upstream_error("RunSSE", 200, &body, reset));
    }
    Ok(())
}

fn upstream_error(operation: &str, status: u16, body: &Value, reset: Option<i64>) -> Error {
    let class = classify(status, body);
    let classified = class["status"].as_u64().unwrap_or(502) as u16;
    let detail: String = class["message"]
        .as_str()
        .unwrap_or("Cursor 请求失败")
        .chars()
        .take(512)
        .collect();
    let kind = class["kind"].as_str().unwrap_or("fatal");
    // Requirement 11: the code comes from the single table in `codes`, never
    // from formatting the kind name at the call site.
    let code = if matches!(kind, "fatal" | "request_invalid" | "capacity")
        && max_mode_required(&message(body))
    {
        codes::MAX_MODE_REQUIRED
    } else {
        codes::for_kind(kind)
    };
    Error::http(classified, format!("Cursor {operation}：{detail}"))
        .with_code(code)
        .with_reset(reset)
}

pub fn classify(status: u16, body: &Value) -> Value {
    let raw = message(body);
    let lower = raw.to_ascii_lowercase();
    let code = code_text(body);
    let failed = if (400..600).contains(&status) {
        status
    } else {
        match code.as_str() {
            "invalid_argument" | "failed_precondition" | "out_of_range" => 400,
            "permission_denied" => 403,
            "not_found" => 404,
            "unavailable" => 503,
            "deadline_exceeded" => 504,
            _ => 502,
        }
    };

    // Compare against canonical codes so a caller can report either the
    // prefixed form or the bare kind without changing the classification.
    let reported = codes::canonical(&code);
    if reported == codes::PARTIAL_STREAM || raw.contains("Cursor 流已输出后中断") {
        return class("partial_stream", failed, raw, &code, body);
    }
    if reported == codes::APPEND_UNCONFIRMED || raw.contains("Cursor BidiAppend 确认失败") {
        return class("append_unconfirmed", failed, raw, &code, body);
    }
    if reported == codes::PLUGIN_RESOURCE_LIMIT || lower.contains("wasm 插件计算额度耗尽") {
        return class("plugin_resource_limit", failed, raw, &code, body);
    }

    if status == 401
        || matches!(
            code.as_str(),
            "unauthenticated" | "unauthorized" | "token_expired" | "authentication_error"
        )
        || lower.contains("sign in")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
        || lower.contains("access token") && (lower.contains("expir") || lower.contains("invalid"))
    {
        return class(
            "token_expired",
            401,
            format!("Cursor 登录已失效：{raw}"),
            &code,
            body,
        );
    }

    // Cursor sometimes wraps client-version gates as resource_exhausted.
    if lower.contains("update required")
        || lower.contains("no longer supported")
        || lower.contains("please update")
    {
        return class(
            "client_version",
            failed,
            format!("Cursor 要求更新客户端版本：{raw}"),
            &code,
            body,
        );
    }

    let contains_any = |parts: &[&str]| parts.iter().any(|part| lower.contains(part));
    let quota = matches!(code.as_str(), "usage_limit" | "quota_exceeded")
        || contains_any(&[
            "usage limit",
            "quota",
            "budget limit",
            "spend limit",
            "额度",
            "用量已用完",
        ]);
    let rate = status == 429
        || code == "rate_limit_exceeded"
        || contains_any(&["rate limit", "too many requests"]);
    let overloaded = (code == "resource_exhausted" && !quota && !rate)
        || contains_any(&["model is overloaded", "at capacity", "capacity exhausted"]);
    if quota || rate || overloaded {
        return class(
            if quota {
                "quota_limited"
            } else if rate {
                "rate_limited"
            } else {
                "capacity"
            },
            if overloaded { 503 } else { 429 },
            format!("Cursor 上游限制：{raw}"),
            &code,
            body,
        );
    }

    let blocked = ["content", "safety", "refused to serve", "policy", "blocked"]
        .iter()
        .any(|part| lower.contains(part))
        && (lower.contains("refus")
            || lower.contains("block")
            || lower.contains("policy")
            || lower.contains("safety"));

    if blocked || code == "invalid_argument" && lower.contains("content") {
        return class(
            "content_blocked",
            failed,
            format!("Cursor 内容策略拒绝：{raw}"),
            &code,
            body,
        );
    }

    let detail = if code.is_empty() {
        raw
    } else {
        format!("{code}: {raw}")
    };
    class(
        if matches!(failed, 400 | 403 | 404 | 413 | 422) {
            "request_invalid"
        } else {
            "fatal"
        },
        failed,
        format!("Cursor 上游请求失败：{detail}"),
        &code,
        body,
    )
}

/// Builds the classification envelope the host deserialises.
///
/// The host models it as RawClassification with upstream_code: Option<i64> and
/// reset_at: Option<i64>. Reporting the gRPC status name in upstream_code made
/// the host reject the whole classification with
/// "插件返回的错误分类无法解析：invalid type: string "", expected i64", which
/// replaced every real error with a generic wrapper and then retried three
/// times. Numbers or null only.
fn class(kind: &str, status: u16, message: String, code: &str, body: &Value) -> Value {
    json!({
        "kind": kind,
        "status": status,
        "message": message,
        "upstream_code": grpc_code(code),
        "reset_at": reset_hint(body),
    })
}

/// Canonical gRPC status numbers for the names Cursor puts in its error bodies.
/// Names we do not recognise stay null: we never invent a code upstream did not
/// send, and the raw body still reaches the host for diagnosis.
fn grpc_code(code: &str) -> Option<i64> {
    Some(match code.trim().to_ascii_lowercase().as_str() {
        "canceled" | "cancelled" => 1,
        "unknown" => 2,
        "invalid_argument" => 3,
        "deadline_exceeded" => 4,
        "not_found" => 5,
        "already_exists" => 6,
        "permission_denied" => 7,
        "resource_exhausted" => 8,
        "failed_precondition" => 9,
        "aborted" => 10,
        "out_of_range" => 11,
        "unimplemented" => 12,
        "internal" => 13,
        "unavailable" => 14,
        "data_loss" => 15,
        "unauthenticated" => 16,
        _ => return None,
    })
}

fn reset_hint(body: &Value) -> Option<i64> {
    ["/reset_at", "/resetAt", "/error/reset_at", "/error/resetAt"]
        .iter()
        .find_map(|path| body.pointer(path).and_then(Value::as_i64))
}

fn reported_code(params: &Value) -> &str {
    params["code"]
        .as_str()
        .or_else(|| params.pointer("/error/code").and_then(Value::as_str))
        .or_else(|| params.pointer("/body/error/code").and_then(Value::as_str))
        .or_else(|| params.pointer("/body/code").and_then(Value::as_str))
        .unwrap_or_default()
}

/// The four kinds the host models in `RawClassification`.
///
/// Verified against the shipped host: it deserialises `kind` into a strict enum
/// with exactly these variants. Any other string makes it discard the whole
/// classification and answer
/// "插件返回的错误分类无法解析：unknown variant `partial_stream`, expected one of
/// `quota_limited`, `token_expired`, `content_blocked`, `fatal`"
/// in place of the real message (observed on a real cursor/auto request that
/// failed with a refused tool batch, 2026-12-02). The precise kind therefore
/// travels in `detailKind` and in the canonical `code`, never in `kind`.
pub fn host_kind(kind: &str) -> &'static str {
    match kind {
        "token_expired" => "token_expired",
        "content_blocked" => "content_blocked",
        // Everything the host should wait out or retry after a pause. The
        // plugin publishes its own `stop` decision for the rest.
        "quota_limited" | "rate_limited" | "capacity" => "quota_limited",
        _ => "fatal",
    }
}

/// Rewrites a classification into the host envelope: exactly the five fields the
/// host deserialises, with `kind` restricted to `host_kind`.
pub fn host_view(class: &Value) -> Value {
    json!({
        "kind": host_kind(class["kind"].as_str().unwrap_or("fatal")),
        "status": class["status"],
        "message": class["message"],
        "upstream_code": class["upstream_code"],
        "reset_at": class["reset_at"],
    })
}

pub fn policy(status: u16, body: &Value) -> Value {
    let class = classify(status, body);
    let kind = class["kind"].as_str().unwrap_or("fatal");
    let stopped = matches!(
        code_text(body).as_str(),
        codes::PARTIAL_STREAM | codes::APPEND_UNCONFIRMED
    );
    json!({
        "stop": stopped || matches!(kind, "token_expired" | "content_blocked" | "request_invalid" | "client_version" | "partial_stream" | "append_unconfirmed" | "plugin_resource_limit"),
        // Host-visible enum first, precise kind second: the host rejects an
        // envelope whose `kind` is outside its four variants.
        "kind": host_kind(kind),
        "detailKind": kind,
        // Requirement 11: callers get the category, not just the raw kind, so a
        // host can group failures without knowing every kind name.
        "code": codes::for_kind(kind),
        "category": codes::category(codes::for_kind(kind)),
    })
}

pub fn retry(params: &Value) -> Value {
    let attempt = params["attempt"].as_u64().unwrap_or(0);
    let budget = params["budget"]
        .as_u64()
        .filter(|budget| *budget > 0)
        .unwrap_or(2)
        .min(2);
    if attempt >= budget {
        return json!({ "action": "stop", "reason": "已达到重试上限" });
    }
    let status = params["status"]
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .unwrap_or(502);
    let class = classify(status, &params["body"]);
    // Normalise before matching: callers hand us either form.
    let code = codes::canonical(reported_code(params));
    let kind = match code {
        codes::QUOTA_LIMITED => "quota_limited",
        codes::RATE_LIMITED => "rate_limited",
        codes::CAPACITY => "capacity",
        _ => class["kind"].as_str().unwrap_or("fatal"),
    };
    if matches!(
        code,
        codes::PARTIAL_STREAM
            | codes::APPEND_UNCONFIRMED
            | codes::MAX_MODE_REQUIRED
            | codes::CLIENT_VERSION
            | codes::PLUGIN_RESOURCE_LIMIT
    ) || matches!(
        kind,
        "token_expired"
            | "content_blocked"
            | "quota_limited"
            | "request_invalid"
            | "client_version"
            | "partial_stream"
            | "append_unconfirmed"
            | "plugin_resource_limit"
    ) {
        return json!({ "action": "stop", "reason": "当前请求不可直接重试" });
    }
    if !matches!(kind, "rate_limited" | "capacity")
        && !matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
    {
        return json!({ "action": "default" });
    }
    let now = sdk::now();
    let reset = params["resetAt"]
        .as_i64()
        .or_else(|| params["reset_at"].as_i64())
        .or_else(|| params.pointer("/error/reset_at").and_then(Value::as_i64))
        .or_else(|| params.pointer("/body/reset_at").and_then(Value::as_i64))
        .or_else(|| {
            params
                .pointer("/body/error/reset_at")
                .and_then(Value::as_i64)
        });
    let delay = reset
        .map(|at| at.saturating_sub(now))
        .filter(|delay| *delay > 0);
    if delay.is_some_and(|delay| delay > 30_000) {
        return json!({"action":"stop","reason":"上游要求等待超过当前请求的重试预算"});
    }
    let jitter = super::client::random_bytes(2)
        .ok()
        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]) as u64 % 500)
        .unwrap_or(0);
    let base = if kind == "rate_limited" { 5_000 } else { 1_000 };
    let delay = delay
        .map(|delay| delay as u64)
        .unwrap_or(base * (1 << attempt))
        + jitter;
    json!({ "action": "retry", "delay_ms": delay, "reason": "Cursor 上游暂时失败，退避后重试" })
}

pub fn advice(params: &Value) -> Value {
    let decision = retry(params);
    if decision["action"] == "retry" {
        json!({
            "delay_ms": decision["delay_ms"],
            "reason": decision["reason"],
        })
    } else {
        Value::Null
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_seconds_and_gmt_http_dates() {
        assert_eq!(retry_after("2"), Some(sdk::now() + 2_000));
        assert_eq!(
            retry_after("Thu, 26 Nov 2026 00:00:00 GMT"),
            Some(1_795_651_200_000)
        );
        assert_eq!(retry_after("invalid"), None);
    }

    #[test]
    fn every_plugin_kind_maps_into_the_host_enum() {
        // The host enum has exactly four variants. A fifth name silently
        // destroyed the message on a real request (2026-12-02), so the mapping is
        // asserted rather than assumed.
        let host = ["quota_limited", "token_expired", "content_blocked", "fatal"];
        for kind in [
            "quota_limited",
            "rate_limited",
            "capacity",
            "token_expired",
            "content_blocked",
            "partial_stream",
            "append_unconfirmed",
            "plugin_resource_limit",
            "client_version",
            "request_invalid",
            "fatal",
            "something_new",
        ] {
            let mapped = host_kind(kind);
            assert!(
                host.contains(&mapped),
                "{kind} -> {mapped} is not a host kind"
            );
        }
        assert_eq!(host_kind("rate_limited"), "quota_limited");
        assert_eq!(host_kind("token_expired"), "token_expired");
        assert_eq!(host_kind("partial_stream"), "fatal");
    }

    #[test]
    fn the_host_view_keeps_exactly_the_five_deserialised_fields() {
        // RawClassification reads kind/status/message/upstream_code/reset_at.
        // Extra fields would be an unverified assumption, so the envelope stays
        // exactly that shape and the precise kind travels in `message`.
        let class = classify(
            502,
            &json!({"message":"Cursor 流已输出后中断：已续写 0 次","code":"cursor_partial_stream"}),
        );
        assert_eq!(class["kind"], "partial_stream");
        let view = host_view(&class);
        let mut keys: Vec<&String> = view.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            ["kind", "message", "reset_at", "status", "upstream_code"]
        );
        assert_eq!(view["kind"], "fatal");
        assert_eq!(view["message"], class["message"]);
        assert_eq!(view["upstream_code"], class["upstream_code"]);
    }

    #[test]
    fn the_policy_reports_a_host_kind_and_the_precise_kind() {
        let rate = policy(
            429,
            &json!({"error":{"message":"Rate limit exceeded","code":"rate_limit_exceeded"}}),
        );
        assert_eq!(rate["kind"], "quota_limited");
        assert_eq!(rate["detailKind"], "rate_limited");
        assert_eq!(rate["code"], codes::RATE_LIMITED);
        let cut = policy(
            502,
            &json!({"message":"Cursor 流已输出后中断：已续写 0 次"}),
        );
        assert_eq!(cut["kind"], "fatal");
        assert_eq!(cut["detailKind"], "partial_stream");
        assert_eq!(cut["stop"], true);
    }
    #[test]
    fn classifies_auth_quota_and_content() {
        let auth = classify(
            401,
            &json!({"error":{"message":"Unauthorized","code":"unauthenticated"}}),
        );
        assert_eq!(auth["kind"], "token_expired");

        let rate = classify(
            429,
            &json!({"error":{"message":"Rate limit exceeded","code":"rate_limit_exceeded"}}),
        );
        assert_eq!(rate["kind"], "rate_limited");

        let opaque = classify(
            200,
            &json!({"error":{"message":"Error","code":"resource_exhausted"}}),
        );
        assert_eq!(opaque["kind"], "capacity");
        assert_eq!(opaque["upstream_code"], 8);

        let stale = classify(
            200,
            &json!({
                "error": {
                    "code": "resource_exhausted",
                    "message": "Error",
                    "details": [{
                        "debug": {
                            "details": {
                                "title": "Update Required",
                                "detail": "Your version of Cursor is no longer supported."
                            }
                        }
                    }]
                }
            }),
        );
        assert_eq!(stale["kind"], "client_version");
        assert!(stale["message"].as_str().unwrap().contains("更新客户端"));

        let blocked = classify(
            400,
            &json!({"message":"Blocked by safety system","code":"invalid_argument"}),
        );
        assert_eq!(blocked["kind"], "content_blocked");
    }

    #[test]
    fn classification_envelope_matches_the_host_types() {
        // The host deserialises classify() into a struct whose upstream_code and
        // reset_at are Option<i64>. Emitting a string there used to discard the
        // whole classification and surface "插件返回的错误分类无法解析" instead of
        // the real error (host log 2026-12-02 18:16:01, cursor/auto).
        let cases = [
            json!({"error":{"message":"Error","code":"resource_exhausted"}}),
            json!({"error":{"message":"Error"}}),
            json!({"message":"boom","code":"some_future_code"}),
            json!({"error":{"message":"slow down","code":"rate_limit_exceeded"},"reset_at":1234}),
            json!("plain text failure"),
        ];
        for body in &cases {
            let class = classify(502, body);
            let code = &class["upstream_code"];
            assert!(code.is_i64() || code.is_null(), "upstream_code={code}");
            let reset = &class["reset_at"];
            assert!(reset.is_i64() || reset.is_null(), "reset_at={reset}");
            assert!(class["status"].is_u64());
            assert!(class["message"].is_string());
            assert!(class["kind"].is_string());
        }
        assert_eq!(classify(429, &cases[3])["reset_at"], 1234);
    }

    #[test]
    fn grpc_names_map_to_numbers_and_unknown_names_stay_null() {
        assert_eq!(grpc_code("resource_exhausted"), Some(8));
        assert_eq!(grpc_code("UNAUTHENTICATED"), Some(16));
        assert_eq!(grpc_code("unavailable"), Some(14));
        // Unknown or empty names are not guessed.
        assert_eq!(grpc_code("some_future_code"), None);
        assert_eq!(grpc_code(""), None);
        // The empty string is exactly what produced the host parse failure.
        assert_eq!(
            classify(502, &json!({"message":"x"}))["upstream_code"],
            Value::Null
        );
    }

    #[test]
    fn retry_distinguishes_quota_rate_limit_and_partial_stream() {
        let stop = retry(&json!({
            "attempt": 0,
            "budget": 3,
            "status": 401,
            "body": {"message":"sign in required"}
        }));
        assert_eq!(stop["action"], "stop");

        let quota = retry(&json!({"status":429,"body":{"message":"usage limit"}}));
        assert_eq!(quota["action"], "stop");
        let wait = retry(&json!({"status":429,"attempt":1,"resetAt":12_000}));
        assert_eq!(wait["action"], "retry");
        assert_eq!(wait["delay_ms"], 12_000);
        let limit = retry(&json!({"status":503,"attempt":2,"budget":10}));
        assert_eq!(limit["action"], "stop");
        for code in [codes::PARTIAL_STREAM, codes::APPEND_UNCONFIRMED] {
            let decision = retry(&json!({"status":502,"body":{"error":{"code":code}}}));
            assert_eq!(decision["action"], "stop");
        }
    }

    #[test]
    fn host_resource_limit_has_its_own_class_and_stops_retry() {
        for body in [
            json!({"error":{"code":"plugin_resource_limit","message":"Wasm resource limit"}}),
            json!("Wasm 插件计算额度耗尽（处理窗口）"),
        ] {
            let class = classify(502, &body);
            assert_eq!(class["kind"], "plugin_resource_limit");
            assert_eq!(class["status"], 502);
            assert_eq!(policy(502, &body)["stop"], true);
            assert_eq!(retry(&json!({"status":502,"body":body}))["action"], "stop");
        }
        assert_eq!(
            retry(&json!({"status":502,"code":"plugin_resource_limit"}))["action"],
            "stop"
        );
    }
}
