//! Error codes produced by this plugin, in one table.
//!
//! Requirement 11: every failure the plugin can report has a stable, documented
//! code, and the codes fall into a small number of categories so a caller can
//! decide what to do without parsing Chinese prose.
//!
//! The strings themselves are frozen: they are part of the observable contract
//! (callers branch on them, and retry/policy already do), so this table only
//! names them. Renaming one is a breaking change.

// ---- Category 1: protocol violation ----
/// The stream ended mid-frame or without a valid end frame.
pub const STREAM_EOF: &str = "cursor_stream_eof";
/// The Connect end frame was not valid JSON / not an object.
pub const CONNECT_PROTOCOL: &str = "cursor_connect_protocol";
/// The turn ended without producing any text or tool call.
pub const EMPTY_REPLY: &str = "cursor_empty_reply";
/// The declared tool count never arrived in full.
pub const TOOL_BATCH_INCOMPLETE: &str = "cursor_tool_batch_incomplete";
/// The declared batch was fully accounted for, but every call was refused, so
/// no tool call reached the caller. Reporting this as a finished tool turn would
/// hand the caller `finish_reason: "tool_calls"` and an empty tool list.
pub const TOOL_CALLS_UNAVAILABLE: &str = "cursor_tool_calls_unavailable";

// ---- Category 2: transport ----
/// The upstream connection failed for a reason that is not a clean cut.
pub const STREAM_ERROR: &str = "cursor_stream_error";
/// A BidiAppend uplink was not acknowledged.
pub const APPEND_UNCONFIRMED: &str = "cursor_append_unconfirmed";
/// Output was produced, then the transport cut, and recovery could not continue.
pub const PARTIAL_STREAM: &str = "cursor_partial_stream";

// ---- Category 3: timeout ----
/// No first byte within the per-attempt first-output deadline.
pub const FIRST_OUTPUT_TIMEOUT: &str = "cursor_first_output_timeout";
/// No meaningful downstream event within the stream-idle deadline.
pub const STREAM_IDLE: &str = "cursor_stream_idle";

// ---- Category 4: cancellation ----
/// The caller cancelled (host status 499).
pub const CANCELLED: &str = "cursor_cancelled";

// ---- Category 5: authentication ----
/// The access token is expired or rejected.
pub const TOKEN_EXPIRED: &str = "cursor_token_expired";
/// The credential needs user action before the gateway can retry.
pub const REAUTHORIZATION_REQUIRED: &str = "account_origin_authorization_required";

// ---- Category 6: quota ----
/// The account is out of quota. Distinct from a failed usage query.
pub const QUOTA_LIMITED: &str = "cursor_quota_limited";

// ---- Category 7: rate limit ----
pub const RATE_LIMITED: &str = "cursor_rate_limited";

// ---- Category 8: capacity ----
/// Upstream is overloaded; retrying later is reasonable.
pub const CAPACITY: &str = "cursor_capacity";

// ---- Category 9: content policy ----
pub const CONTENT_BLOCKED: &str = "cursor_content_blocked";

// ---- Category 10: bad request ----
/// The request itself is malformed; retrying unchanged cannot help.
pub const REQUEST_INVALID: &str = "cursor_request_invalid";
/// A tool call argument blob was not valid JSON (requirement 5.3).
pub const INVALID_TOOL_ARGS: &str = "cursor_invalid_tool_args";

// ---- Category 11: client version ----
/// The upstream rejected this client version.
pub const CLIENT_VERSION: &str = "cursor_client_version";

// ---- Category 12: host resource ----
/// The WASM host refused the call for resource reasons.
pub const PLUGIN_RESOURCE_LIMIT: &str = "cursor_plugin_resource_limit";

// ---- Category 13: model selection ----
/// The request needs Max Mode, which is a higher billing tier.
pub const MAX_MODE_REQUIRED: &str = "cursor_max_mode_required";

// ---- Unclassified ----
pub const FATAL: &str = "cursor_fatal";

/// The thirteen categories of requirement 11.
pub const CATEGORIES: [&str; 13] = [
    "protocol",
    "transport",
    "timeout",
    "cancel",
    "auth",
    "quota",
    "rate_limit",
    "capacity",
    "content",
    "request",
    "client_version",
    "resource",
    "model",
];

/// Every code this plugin can emit, for validation and documentation.
pub const ALL: [&str; 23] = [
    STREAM_EOF,
    CONNECT_PROTOCOL,
    EMPTY_REPLY,
    TOOL_BATCH_INCOMPLETE,
    TOOL_CALLS_UNAVAILABLE,
    STREAM_ERROR,
    APPEND_UNCONFIRMED,
    PARTIAL_STREAM,
    FIRST_OUTPUT_TIMEOUT,
    STREAM_IDLE,
    CANCELLED,
    TOKEN_EXPIRED,
    REAUTHORIZATION_REQUIRED,
    QUOTA_LIMITED,
    RATE_LIMITED,
    CAPACITY,
    CONTENT_BLOCKED,
    REQUEST_INVALID,
    INVALID_TOOL_ARGS,
    CLIENT_VERSION,
    PLUGIN_RESOURCE_LIMIT,
    MAX_MODE_REQUIRED,
    FATAL,
];

/// Which of the thirteen categories a code belongs to.
pub fn category(code: &str) -> &'static str {
    let name = match code {
        STREAM_EOF
        | CONNECT_PROTOCOL
        | EMPTY_REPLY
        | TOOL_BATCH_INCOMPLETE
        | TOOL_CALLS_UNAVAILABLE => "protocol",
        STREAM_ERROR | APPEND_UNCONFIRMED | PARTIAL_STREAM => "transport",
        FIRST_OUTPUT_TIMEOUT | STREAM_IDLE => "timeout",
        CANCELLED => "cancel",
        TOKEN_EXPIRED | REAUTHORIZATION_REQUIRED => "auth",
        QUOTA_LIMITED => "quota",
        RATE_LIMITED => "rate_limit",
        CAPACITY => "capacity",
        CONTENT_BLOCKED => "content",
        REQUEST_INVALID | INVALID_TOOL_ARGS => "request",
        CLIENT_VERSION => "client_version",
        PLUGIN_RESOURCE_LIMIT => "resource",
        MAX_MODE_REQUIRED => "model",
        _ => "unknown",
    };
    // Debug-only invariant: a category that is not in CATEGORIES cannot be
    // documented, so it must never escape a debug build.
    debug_assert!(name == "unknown" || CATEGORIES.contains(&name), "{name}");
    name
}

/// Accepts either form a caller might hand us — `cursor_stream_idle` or the
/// bare kind `stream_idle` — and returns the canonical code, or `""` when the
/// name is not one of ours. Callers must not guess at prefixes themselves;
/// doing so is how the retry path once accepted `plugin_resource_limit` but
/// rejected `cursor_plugin_resource_limit`.
pub fn canonical(raw: &str) -> &'static str {
    let kind = raw.strip_prefix("cursor_").unwrap_or(raw);
    match kind {
        "stream_eof" => STREAM_EOF,
        "connect_protocol" => CONNECT_PROTOCOL,
        "empty_reply" => EMPTY_REPLY,
        "tool_batch_incomplete" => TOOL_BATCH_INCOMPLETE,
        "tool_calls_unavailable" => TOOL_CALLS_UNAVAILABLE,
        "stream_error" => STREAM_ERROR,
        "append_unconfirmed" => APPEND_UNCONFIRMED,
        "partial_stream" => PARTIAL_STREAM,
        "first_output_timeout" => FIRST_OUTPUT_TIMEOUT,
        "stream_idle" => STREAM_IDLE,
        "cancelled" => CANCELLED,
        "token_expired" => TOKEN_EXPIRED,
        "account_origin_authorization_required" => REAUTHORIZATION_REQUIRED,
        "quota_limited" => QUOTA_LIMITED,
        "rate_limited" => RATE_LIMITED,
        "capacity" => CAPACITY,
        "content_blocked" => CONTENT_BLOCKED,
        "request_invalid" => REQUEST_INVALID,
        "invalid_tool_args" => INVALID_TOOL_ARGS,
        "client_version" => CLIENT_VERSION,
        "plugin_resource_limit" => PLUGIN_RESOURCE_LIMIT,
        "max_mode_required" => MAX_MODE_REQUIRED,
        "fatal" => FATAL,
        _ => "",
    }
}

/// Maps an `errors::classify` kind onto the code it produces. Keeping this
/// explicit means a new kind cannot silently invent a new code string.
pub fn for_kind(kind: &str) -> &'static str {
    let code = match canonical(kind) {
        "" => FATAL,
        code => code,
    };
    debug_assert!(ALL.contains(&code), "{kind} maps to an undeclared code");
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_belongs_to_a_known_category() {
        // Requirement 11: a code with no category cannot be documented or
        // acted on, so the table must stay closed. FATAL is the single
        // deliberate exception: it means "we could not classify this", so
        // giving it a category would be a lie.
        for code in ALL {
            let category = category(code);
            if code == FATAL {
                assert_eq!(category, "unknown");
                continue;
            }
            assert_ne!(category, "unknown", "{code} has no category");
            assert!(CATEGORIES.contains(&category), "{code} -> {category}");
        }
    }

    #[test]
    fn codes_are_unique_and_use_cursor_or_host_namespace() {
        let mut seen = std::collections::BTreeSet::new();
        for code in ALL {
            // Agent2API recognizes this exact shared code as requiring user action.
            assert!(
                code.starts_with("cursor_") || code == REAUTHORIZATION_REQUIRED,
                "{code} is not namespaced"
            );
            assert!(seen.insert(code), "{code} is declared twice");
        }
    }

    #[test]
    fn every_category_has_at_least_one_code() {
        for category_name in CATEGORIES {
            assert!(
                ALL.iter().any(|code| category(code) == category_name),
                "{category_name} has no code"
            );
        }
    }

    #[test]
    fn every_code_round_trips_through_canonical() {
        // Both the prefixed code and the bare kind must resolve to the same
        // constant; otherwise retry/policy disagree with what we emit.
        for code in ALL {
            assert_eq!(canonical(code), code, "{code} did not round-trip");
            let bare = code.trim_start_matches("cursor_");
            assert_eq!(canonical(bare), code, "{bare} did not normalise");
        }
        assert_eq!(canonical("not_a_code"), "");
    }

    #[test]
    fn kinds_map_onto_documented_codes() {
        for kind in [
            "partial_stream",
            "append_unconfirmed",
            "plugin_resource_limit",
            "token_expired",
            "client_version",
            "quota_limited",
            "rate_limited",
            "capacity",
            "content_blocked",
            "request_invalid",
            "fatal",
        ] {
            let code = for_kind(kind);
            assert!(code.starts_with("cursor_"), "{kind} -> {code}");
        }
    }
}
