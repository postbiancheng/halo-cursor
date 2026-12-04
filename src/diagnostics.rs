//! Request-level diagnostics.
//!
//! Requirement 13 asks for per-request diagnostics, but the host exposes no log
//! channel (capability limit C-02 in `docs/01-baseline-audit.md`). Rather than
//! invent one, the plugin keeps a small bounded ring of recent request records
//! in host session storage, which is the only durable channel the SDK actually
//! provides. Records never contain credentials, prompts or tool arguments: only
//! identifiers, counters, timings and outcome codes.
//!
//! Requirement 9 of the 0.2.x plan asks for a script to read these records back.
//! Two channels exist, and only one of them works against the real host:
//!
//! * `usage.query` publishes the whole ring, and the host forwards that JSON
//!   unchanged to `/api/accounts/usage/snapshot`.
//! * Every request also ends with a single SSE comment carrying its own record
//!   (`WIRE_PREFIX`), which the host relays verbatim.
//!
//! Measured against the real host, host session storage does not survive one
//! dispatch: six completed conversations followed by eight `usage.query` calls
//! read back an empty ring every time, so the snapshot only ever shows records
//! written by the `usage.query` call itself. The wire comment is therefore the
//! channel real-request tests assert on; the ring stays as the in-process view
//! (and because it is what an in-host caller would see), and it is never claimed
//! to be cross-request visible in production. See C-09 in
//! `docs/13-open-issues.md`.

use super::sdk;
use super::Value;
use agent2api_wasm_sdk::json;

/// One record per request. Kept deliberately small so the ring cannot become a
/// memory problem under the 128 MiB / 8 instance budget.
const RING_ID: &str = "diagnostics.recent";
const RING_CAPACITY: usize = 20;
const RING_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// Every parameter name the plugin can report as unsupported.
///
/// Kept as a closed list because the field is `&'static str`: a name is interned
/// from this table when a record is read back, so a hand-crafted record cannot
/// inject an arbitrary string into a later report.
const SUPPORTED_NAMES: &[&str] = &[
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "response_format",
    "temperature",
    "parallel_tool_calls",
    "tool_choice",
];

/// What a request looked like from the plugin side.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record {
    pub request_id: String,
    pub model: String,
    /// Upstream RunSSE requests opened for this one client request. A value of
    /// one means the reply came from a single upstream connection.
    pub attempts: u32,
    /// Generation-level continuations opened on top of the first attempt.
    pub continues: u32,
    pub received_bytes: u64,
    pub heartbeats: u32,
    pub heartbeat_failures: u32,
    /// Tool calls actually delivered to the caller, so a refused batch is not
    /// counted as a tool turn.
    pub tool_calls: u32,
    pub token_refreshes: u32,
    pub max_mode_switches: u32,
    /// Total time spent deliberately waiting between continuations.
    pub recovery_waits_ms: i64,
    /// Whether the resumed attempt ran with the duplicate filter armed.
    pub resume_filter: bool,
    /// Bytes the resume filter discarded as a confirmed repeat. Reported so a
    /// real-request test can compare it against the delivered length: the filter
    /// claims it never eats real output, and this is the number that would give
    /// it away if it did.
    pub resume_dropped_bytes: u64,
    /// Time until the SSE head went out; `None` when the request never streamed.
    pub head_ms: Option<i64>,
    /// Time until the first visible text or reasoning delta.
    pub first_text_ms: Option<i64>,
    /// Time of the last visible text or reasoning delta.
    pub last_text_ms: Option<i64>,
    pub elapsed_ms: i64,
    pub outcome: String,
    pub code: String,
    /// The typed stream end that decided this request, or empty when the request
    /// never opened an attempt. Kept as the `StreamEnd` label so a test can
    /// assert "ended on an end frame" instead of "no error".
    pub end_reason: String,
    /// Whether any byte reached the caller. This is what separates a rejected
    /// request from one that broke mid-reply, so it is recorded rather than
    /// inferred from the attempt count.
    pub head_sent: bool,
    /// One entry per upstream attempt, in order.
    pub attempt_details: Vec<AttemptDetail>,
    /// Attempts that ended on a transport cut. This is the honest denominator
    /// for "how often did upstream drop us": the 0.2.2 stability report counted
    /// final failures, which mixed a cut that was repaired with a cut that ended
    /// the request.
    pub upstream_cuts: u32,
    /// Attempts that replayed the original request because nothing had reached
    /// the caller yet. Distinct from continuations: no transcript is folded back.
    pub replays: u32,
    /// Attempts that ended without upstream reporting token counts. Kept apart
    /// from a zero cost, because "not reported" and "cost nothing" are different
    /// facts and a cost report that conflates them understates the bill.
    pub usage_missing: u32,
    /// Request parameters the caller set that the plugin cannot honour. Names
    /// only: a record travels on the caller's own stream, so it must never carry
    /// the parameter values (a stop sequence or a prompt fragment would leak).
    pub unsupported_params: Vec<&'static str>,
    /// Trailing continuations that delivered no new visible byte, as counted by
    /// the no-progress gate. Non-zero explains an early stop; the generation
    /// also reports how many continuations it opened, so a reader can tell
    /// "gave up after two empty tries" from "used up the caller's cap".
    pub stalled_continues: u32,
}

/// What one upstream attempt did.
///
/// Requirement §3 of the 0.2.3 plan asks for attempt-level accounting, because a
/// request-level record cannot tell "one attempt that succeeded" from "five
/// attempts of which four were cut": both end with a complete reply. Each entry
/// carries its own end reason, byte-level cut flag and token cost, so the
/// difference between a cheap success and an expensive one is visible.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttemptDetail {
    /// 1-based attempt number within this generation.
    pub index: u32,
    /// The typed end that closed this attempt, or "finished".
    pub end_reason: String,
    /// Whether this attempt contributed output the caller saw, text or
    /// reasoning. An attempt that was cut before its first delta produced
    /// nothing, which is exactly the case a replay repairs, so the flag is what
    /// makes replays auditable.
    pub produced_output: bool,
    /// Wall time of this attempt.
    pub ms: i64,
    /// Input tokens this attempt was billed for, when upstream reported them.
    pub input_tokens: u64,
    /// Output tokens this attempt produced, when upstream reported them.
    pub output_tokens: u64,
    /// Whether this attempt ended on a transport cut rather than a decision.
    pub cut: bool,
    /// Whether upstream reported token counts for this attempt. A missing count
    /// is recorded instead of being folded in as zero, so a total can be read as
    /// "these attempts were billed, those were not reported".
    pub usage_reported: bool,
}

impl AttemptDetail {
    pub fn as_json(&self) -> Value {
        json!({
            "index": self.index,
            "endReason": self.end_reason,
            "producedOutput": self.produced_output,
            "ms": self.ms,
            "inputTokens": self.input_tokens,
            "outputTokens": self.output_tokens,
            "cut": self.cut,
            "usageReported": self.usage_reported,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            index: value["index"].as_u64().unwrap_or(0) as u32,
            end_reason: value["endReason"].as_str().unwrap_or("").to_string(),
            produced_output: value["producedOutput"].as_bool().unwrap_or(false),
            ms: value["ms"].as_i64().unwrap_or(0),
            input_tokens: value["inputTokens"].as_u64().unwrap_or(0),
            output_tokens: value["outputTokens"].as_u64().unwrap_or(0),
            cut: value["cut"].as_bool().unwrap_or(false),
            usage_reported: value["usageReported"].as_bool().unwrap_or(false),
        })
    }
}

/// Prefix of the SSE comment that carries one record to the caller. A comment
/// line is inert for every OpenAI client (the SSE parser skips it) while staying
/// readable by the test scripts.
pub const WIRE_PREFIX: &str = ": halo-cursor-diagnostics ";

/// Publishes one record to the caller's stream as an SSE comment.
///
/// A failed write is deliberately ignored: the record describes a request that
/// has already been decided, and turning a diagnostic write into a request
/// failure would be worse than losing one line. This is the only place where a
/// result is dropped on purpose.
pub fn emit_wire(record: &Record) {
    let line = format!("{WIRE_PREFIX}{}\n\n", record.as_json());
    let _ = sdk::stream_bytes(line.as_bytes());
}

impl Record {
    /// Whether the caller was left with an incomplete reply.
    pub fn partial(&self) -> bool {
        self.outcome == OUTCOME_PARTIAL
    }

    /// Tokens billed by attempts after the first one, i.e. the cost the caller
    /// paid for recovery rather than for the answer.
    ///
    /// Requirement 3 asks for "extra input and output tokens" explicitly: a
    /// request that needed four continuations looks identical to a cheap one in a
    /// plain token total, and that is exactly the number a budget decision needs.
    pub fn extra_tokens(&self) -> (u64, u64) {
        let mut input = 0u64;
        let mut output = 0u64;
        for detail in self
            .attempt_details
            .iter()
            .filter(|detail| detail.index > 1)
        {
            input = input.saturating_add(detail.input_tokens);
            output = output.saturating_add(detail.output_tokens);
        }
        (input, output)
    }

    /// How long visible output kept arriving after the first delta.
    pub fn output_ms(&self) -> i64 {
        match (self.first_text_ms, self.last_text_ms) {
            (Some(first), Some(last)) => last.saturating_sub(first),
            _ => 0,
        }
    }

    pub fn as_json(&self) -> Value {
        json!({
            "requestId": self.request_id,
            "model": self.model,
            "attempts": self.attempts,
            "continues": self.continues,
            "receivedBytes": self.received_bytes,
            "heartbeats": self.heartbeats,
            "heartbeatFailures": self.heartbeat_failures,
            "toolCalls": self.tool_calls,
            "tokenRefreshes": self.token_refreshes,
            "maxModeSwitches": self.max_mode_switches,
            "recoveryWaitsMs": self.recovery_waits_ms,
            "resumeFilter": self.resume_filter,
            "resumeDroppedBytes": self.resume_dropped_bytes,
            "headMs": self.head_ms,
            "firstTextMs": self.first_text_ms,
            "lastTextMs": self.last_text_ms,
            "outputMs": self.output_ms(),
            "elapsedMs": self.elapsed_ms,
            "outcome": self.outcome,
            "code": self.code,
            "endReason": self.end_reason,
            "headSent": self.head_sent,
            "upstreamCuts": self.upstream_cuts,
            "replays": self.replays,
            "usageMissing": self.usage_missing,
            "unsupportedParams": self.unsupported_params,
            "stalledContinues": self.stalled_continues,
            "extraInputTokens": self.extra_tokens().0,
            "extraOutputTokens": self.extra_tokens().1,
            "attemptDetails": self
                .attempt_details
                .iter()
                .map(AttemptDetail::as_json)
                .collect::<Vec<_>>(),
            "partial": self.partial(),
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            request_id: value["requestId"].as_str()?.to_string(),
            model: value["model"].as_str()?.to_string(),
            attempts: value["attempts"].as_u64().unwrap_or(0) as u32,
            continues: value["continues"].as_u64().unwrap_or(0) as u32,
            received_bytes: value["receivedBytes"].as_u64().unwrap_or(0),
            heartbeats: value["heartbeats"].as_u64().unwrap_or(0) as u32,
            heartbeat_failures: value["heartbeatFailures"].as_u64().unwrap_or(0) as u32,
            tool_calls: value["toolCalls"].as_u64().unwrap_or(0) as u32,
            token_refreshes: value["tokenRefreshes"].as_u64().unwrap_or(0) as u32,
            max_mode_switches: value["maxModeSwitches"].as_u64().unwrap_or(0) as u32,
            recovery_waits_ms: value["recoveryWaitsMs"].as_i64().unwrap_or(0),
            resume_filter: value["resumeFilter"].as_bool().unwrap_or(false),
            resume_dropped_bytes: value["resumeDroppedBytes"].as_u64().unwrap_or(0),
            head_ms: value["headMs"].as_i64(),
            first_text_ms: value["firstTextMs"].as_i64(),
            last_text_ms: value["lastTextMs"].as_i64(),
            elapsed_ms: value["elapsedMs"].as_i64().unwrap_or(0),
            outcome: value["outcome"].as_str()?.to_string(),
            code: value["code"].as_str().unwrap_or("").to_string(),
            end_reason: value["endReason"].as_str().unwrap_or("").to_string(),
            head_sent: value["headSent"].as_bool().unwrap_or(false),
            attempt_details: value["attemptDetails"]
                .as_array()
                .map(|rows| rows.iter().filter_map(AttemptDetail::from_json).collect())
                .unwrap_or_default(),
            upstream_cuts: value["upstreamCuts"].as_u64().unwrap_or(0) as u32,
            replays: value["replays"].as_u64().unwrap_or(0) as u32,
            usage_missing: value["usageMissing"].as_u64().unwrap_or(0) as u32,
            stalled_continues: value["stalledContinues"].as_u64().unwrap_or(0) as u32,
            unsupported_params: value["unsupportedParams"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .filter_map(|name| {
                            SUPPORTED_NAMES.iter().copied().find(|known| *known == name)
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

/// Appends a record to the ring.
///
/// Requirement 13: a diagnostic write must never fail the request it describes,
/// so storage errors are swallowed here on purpose. That is the one place where
/// ignoring an error is correct, and it is documented rather than silent.
pub fn record(record: Record) {
    let mut ring = load();
    ring.push(record);
    if ring.len() > RING_CAPACITY {
        let overflow = ring.len() - RING_CAPACITY;
        ring.drain(..overflow);
    }
    let payload = json!({
        "records": ring.iter().map(Record::as_json).collect::<Vec<_>>(),
    });
    let _ = sdk::session_put(RING_ID, payload, RING_TTL_MS);
}

/// Reads the ring back, newest last.
pub fn recent() -> Vec<Record> {
    load()
}

/// The ring published for an HTTP-visible reader.
///
/// The aggregate counts are derived from the records themselves rather than
/// from a separate counter: the host session store offers no atomic
/// read-modify-write (capability limit C-06), so a shared counter would silently
/// lose increments under concurrency while a derivation from the ring cannot
/// disagree with the records a reader is looking at.
pub fn snapshot() -> Value {
    let records = recent();
    let upstream_requests: u64 = records.iter().map(|row| row.attempts as u64).sum();
    let continuations: u64 = records.iter().map(|row| row.continues as u64).sum();
    json!({
        "generatedAt": sdk::now(),
        "clientRequests": records.len(),
        "upstreamRequests": upstream_requests,
        "continues": continuations,
        "capacity": RING_CAPACITY,
        "records": records.iter().map(Record::as_json).collect::<Vec<_>>(),
    })
}

/// The outcome label for a request that produced a normal completion.
pub const OUTCOME_FINISHED: &str = "finished";
/// The outcome label for a request that failed before any byte was streamed.
pub const OUTCOME_REJECTED: &str = "rejected";
/// The outcome label for a request that failed after streaming began.
pub const OUTCOME_PARTIAL: &str = "partial";

/// Maps an error onto the outcome label used in the ring.
pub fn outcome_for(head_sent: bool) -> &'static str {
    if head_sent {
        OUTCOME_PARTIAL
    } else {
        OUTCOME_REJECTED
    }
}

/// The code recorded for a successful request.
pub const CODE_OK: &str = "";

fn load() -> Vec<Record> {
    let Ok(value) = sdk::session_get(RING_ID) else {
        return Vec::new();
    };
    value["records"]
        .as_array()
        .map(|rows| rows.iter().filter_map(Record::from_json).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codes;

    #[test]
    fn a_record_round_trips_through_its_json_form() {
        let record = Record {
            request_id: "chatcmpl-1".into(),
            model: "auto".into(),
            attempts: 2,
            continues: 1,
            received_bytes: 4096,
            heartbeats: 3,
            heartbeat_failures: 1,
            tool_calls: 2,
            token_refreshes: 1,
            max_mode_switches: 1,
            recovery_waits_ms: 750,
            resume_filter: true,
            resume_dropped_bytes: 240,
            stalled_continues: 1,
            head_ms: Some(120),
            first_text_ms: Some(900),
            last_text_ms: Some(4100),
            elapsed_ms: 4200,
            outcome: OUTCOME_FINISHED.into(),
            code: CODE_OK.into(),
            end_reason: "end_frame".into(),
            head_sent: true,
            attempt_details: vec![
                AttemptDetail {
                    index: 1,
                    end_reason: "transport_cut".into(),
                    produced_output: false,
                    ms: 900,
                    input_tokens: 1200,
                    output_tokens: 0,
                    cut: true,
                    usage_reported: false,
                },
                AttemptDetail {
                    index: 2,
                    end_reason: "end_frame".into(),
                    produced_output: true,
                    ms: 3300,
                    input_tokens: 1400,
                    output_tokens: 220,
                    cut: false,
                    usage_reported: true,
                },
            ],
            upstream_cuts: 1,
            replays: 1,
            usage_missing: 1,
            unsupported_params: vec!["max_tokens", "stop"],
        };
        assert_eq!(Record::from_json(&record.as_json()), Some(record));
    }

    #[test]
    fn recovery_cost_is_reported_apart_from_the_answer_cost() {
        // Requirement 3: the extra tokens are the ones billed by attempts after
        // the first. A plain total cannot distinguish "one cheap attempt" from
        // "five attempts where four were cut".
        let record = Record {
            attempt_details: vec![
                AttemptDetail {
                    index: 1,
                    input_tokens: 1000,
                    output_tokens: 10,
                    ..AttemptDetail::default()
                },
                AttemptDetail {
                    index: 2,
                    input_tokens: 1100,
                    output_tokens: 300,
                    ..AttemptDetail::default()
                },
                AttemptDetail {
                    index: 3,
                    input_tokens: 1200,
                    output_tokens: 400,
                    ..AttemptDetail::default()
                },
            ],
            ..Record::default()
        };
        assert_eq!(record.extra_tokens(), (2300, 700));
        let value = record.as_json();
        assert_eq!(value["extraInputTokens"], 2300);
        assert_eq!(value["extraOutputTokens"], 700);
    }

    #[test]
    fn a_record_without_an_outcome_is_dropped_rather_than_half_read() {
        let value = json!({"requestId": "x", "model": "auto"});
        assert_eq!(Record::from_json(&value), None);
    }

    #[test]
    fn the_outcome_label_follows_whether_bytes_reached_the_caller() {
        assert_eq!(outcome_for(true), OUTCOME_PARTIAL);
        assert_eq!(outcome_for(false), OUTCOME_REJECTED);
        assert_ne!(OUTCOME_FINISHED, OUTCOME_PARTIAL);
        assert!(!codes::ALL.is_empty());
    }

    #[test]
    fn a_record_written_before_the_extra_counters_still_loads() {
        // The ring outlives a version upgrade, so a record from an older build
        // must read back with defaults instead of being dropped.
        let value = json!({
            "requestId": "chatcmpl-old",
            "model": "auto",
            "attempts": 1,
            "outcome": OUTCOME_FINISHED,
            "code": "",
            "headSent": true,
        });
        let record = Record::from_json(&value).expect("old record");
        assert_eq!(record.attempts, 1);
        assert_eq!(record.end_reason, "");
        assert!(!record.partial());
        assert_eq!(record.output_ms(), 0);
    }

    #[test]
    fn output_span_is_measured_from_the_first_to_the_last_visible_delta() {
        let mut record = Record::default();
        assert_eq!(record.output_ms(), 0);
        record.first_text_ms = Some(2_000);
        record.last_text_ms = Some(46_500);
        assert_eq!(record.output_ms(), 44_500);
    }

    #[test]
    fn the_snapshot_counts_client_and_upstream_requests_separately() {
        let snapshot = snapshot();
        // No session store in unit tests, so the ring is empty here; what is
        // asserted is the shape a reader depends on.
        assert_eq!(snapshot["clientRequests"], 0);
        assert_eq!(snapshot["upstreamRequests"], 0);
        assert_eq!(snapshot["continues"], 0);
        assert_eq!(snapshot["capacity"], RING_CAPACITY);
        assert!(snapshot["records"].as_array().is_some());
    }
}
