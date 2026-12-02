//! Request-level diagnostics.
//!
//! Requirement 13 asks for per-request diagnostics, but the host exposes no log
//! channel (capability limit C-02 in `docs/01-baseline-audit.md`). Rather than
//! invent one, the plugin keeps a small bounded ring of recent request records
//! in host session storage, which is the only durable channel the SDK actually
//! provides. Records never contain credentials, prompts or tool arguments: only
//! identifiers, counters, timings and outcome codes.

use agent2api_wasm_sdk::{self as sdk, json, Value};

/// One record per request. Kept deliberately small so the ring cannot become a
/// memory problem under the 128 MiB / 8 instance budget.
const RING_ID: &str = "diagnostics.recent";
const RING_CAPACITY: usize = 20;
const RING_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// What a request looked like from the plugin side.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record {
    pub request_id: String,
    pub model: String,
    pub attempts: u32,
    pub continues: u32,
    pub received_bytes: u64,
    pub heartbeats: u32,
    pub elapsed_ms: i64,
    pub outcome: String,
    pub code: String,
    /// Whether any byte reached the caller. This is what separates a rejected
    /// request from one that broke mid-reply, so it is recorded rather than
    /// inferred from the attempt count.
    pub head_sent: bool,
}

impl Record {
    pub fn as_json(&self) -> Value {
        json!({
            "requestId": self.request_id,
            "model": self.model,
            "attempts": self.attempts,
            "continues": self.continues,
            "receivedBytes": self.received_bytes,
            "heartbeats": self.heartbeats,
            "elapsedMs": self.elapsed_ms,
            "outcome": self.outcome,
            "code": self.code,
            "headSent": self.head_sent,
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
            elapsed_ms: value["elapsedMs"].as_i64().unwrap_or(0),
            outcome: value["outcome"].as_str()?.to_string(),
            code: value["code"].as_str().unwrap_or("").to_string(),
            head_sent: value["headSent"].as_bool().unwrap_or(false),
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
            elapsed_ms: 1200,
            outcome: OUTCOME_FINISHED.into(),
            code: CODE_OK.into(),
            head_sent: true,
        };
        assert_eq!(Record::from_json(&record.as_json()), Some(record));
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
}
