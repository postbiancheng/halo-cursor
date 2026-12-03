//! Typed streaming state for the RunSSE forwarder.
//!
//! The 0.1.13 forwarder kept every piece of stream bookkeeping in one mutable
//! StreamOut plus a pile of locals inside run_attempt. That made two classes
//! of defect possible: state that outlived the attempt it belonged to (the
//! first-output deadline was gated on a flag that survived continuation), and
//! end-of-stream causes that were decided by three unrelated if-chains.
//!
//! This module splits the bookkeeping by lifetime:
//!
//! * ConversationState - what was already emitted to the caller.
//! * AttemptState - one upstream RunSSE request; reset on every retry.
//! * RecoveryState - the generation-level continuation budget.
//! * ToolCallState - the declared/answered tool batch.
//! * UsageState - token accounting accumulated across attempts.
//!
//! Timeouts keeps the independent deadlines apart, and decide_end maps a
//! single StreamEnd onto one of three outcomes. Nothing here performs I/O, so
//! every rule below is unit tested.

use super::proto::{self, Field};
use agent2api_wasm_sdk::{json, Value};

/// Independent deadlines. Requirement 3.4 forbids collapsing these into one
/// wall-clock budget: a stalled first byte is not the same failure as a stream
/// that went quiet after producing output, and neither is a host download
/// timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Time allowed for the upstream RunSSE connection and headers.
    pub connect_ms: i64,
    /// Time allowed until the first visible byte of *this* attempt.
    pub first_output_ms: i64,
    /// Time allowed between two meaningful downstream events.
    pub stream_idle_ms: i64,
    /// Uplink heartbeat cadence.
    pub heartbeat_ms: i64,
    /// BidiAppend acknowledgement budget.
    pub append_timeout_ms: u64,
    /// Soft ceiling on one generation: once a generation has been running this
    /// long, no further continuation is opened. It only gates continuation; it
    /// is never handed to the host as a download timeout, so a long healthy
    /// stream still runs to completion.
    pub recovery_budget_ms: Option<i64>,
    /// How many consecutive unconfirmed heartbeats may be retried before the
    /// stream is declared unusable.
    pub heartbeat_retries: u32,
    /// How many attempt-local cuts may be recovered on top of the configured
    /// continuation budget.
    pub max_attempts: u32,
    /// Maximum upstream continuations allowed, whatever the settings say.
    pub max_continues: u32,
    /// Upper bound on the request body built for a continuation.
    pub max_request_bytes: usize,
    /// Extra bytes allowed above the first request before a continuation is refused.
    pub recovery_body_slack_bytes: usize,
    /// Hard ceiling on the text one generation may accumulate. A runaway loop
    /// upstream must not be able to grow the reply buffer until the instance
    /// runs out of memory (requirement 6: bounded output buffer).
    pub max_output_bytes: usize,
}
/// Absolute ceiling on upstream attempts per generation, whatever the settings
/// ask for. At the observed ~30 s upstream connection lifetime this bounds one
/// generation at roughly four minutes of upstream work.
pub const MAX_ATTEMPTS_CEILING: u32 = 8;

/// How many bytes of an already-emitted tail a resumed reply may repeat before
/// the plugin starts writing again. It is also the hard bound on how much
/// duplicate text the filter is willing to hold while it decides.
pub const RESUME_OVERLAP_LIMIT: usize = 400;

/// Shortest repeat, in bytes, that counts as a resumed generation restarting
/// inside the text it was handed. A shorter match is an ordinary word boundary
/// and dropping it would corrupt real output.
pub const RESUME_MIN_OVERLAP_BYTES: usize = 8;

/// Shortest repeat, in characters. Bytes and characters are not the same unit:
/// three Chinese characters are nine bytes but only three characters, while
/// eight ASCII bytes are eight characters. Requiring both keeps a two-character
/// Chinese repeat from being treated as a restart.
pub const RESUME_MIN_OVERLAP_CHARS: usize = 3;

/// How long the filter may hold undecided duplicate text before it commits to
/// a verdict. The hold only ever contains text that is already a duplicate, so
/// expiring early can leak a repeat but can never drop unique output.
pub const RESUME_HOLD_MS: i64 = 1_500;

/// Length in bytes of the repeated prefix at the start of incoming.
///
/// A continuation is a new upstream generation that was handed the text so far,
/// so it often restarts mid-sentence. Emitting that prefix twice is the most
/// visible defect of any resume mechanism, so the caller drops it before
/// anything reaches the client. Only a repeat of at least
/// RESUME_MIN_OVERLAP_BYTES bytes and RESUME_MIN_OVERLAP_CHARS characters
/// counts; shorter matches are ordinary words and trimming them would corrupt
/// real text.
#[cfg(test)]
pub fn trim_overlap(tail: &str, incoming: &str) -> usize {
    let cut = longest_overlap(tail.as_bytes(), incoming.as_bytes(), incoming.len());
    // Never cut inside a UTF-8 sequence: the caller slices by bytes, so the
    // slice *start* has to be a character boundary.
    let mut best = cut;
    while best > 0 && !incoming.is_char_boundary(best) {
        best -= 1;
    }
    best
}

/// Longest suffix of hay that is a prefix of needle, capped by `cap`.
///
/// Byte equality is enough: both sides come from valid UTF-8 strings, so a
/// byte-equal prefix ends on a character boundary in both of them.
#[cfg(test)]
fn longest_overlap(hay: &[u8], needle: &[u8], cap: usize) -> usize {
    let cap = cap
        .min(hay.len())
        .min(needle.len())
        .min(RESUME_OVERLAP_LIMIT);
    if cap < RESUME_MIN_OVERLAP_BYTES {
        return 0;
    }
    for len in (RESUME_MIN_OVERLAP_BYTES..=cap).rev() {
        if hay[hay.len() - len..] == needle[..len] {
            return len;
        }
    }
    0
}

/// Drops the text a resumed generation repeats, across as many deltas as it
/// arrives in.
///
/// The 0.2.2 filter compared the first non-empty delta against the emitted tail
/// exactly once. That misses the common case where upstream repeats the tail
/// over several deltas: the first delta is only a *prefix* of the repeated
/// region, matches nothing, and the whole repeat is then streamed twice. This
/// type instead buffers the start of the resumed attempt until it can decide:
///
/// * while every buffered byte is still a candidate duplicate, it holds;
/// * as soon as the buffer diverges after a qualifying match, it drops the
///   repeated prefix and releases the rest;
/// * if the buffer diverges without a qualifying match, it releases everything
///   unchanged - a false negative duplicates text, a false positive deletes it,
///   and deleting is the worse failure;
/// * if the buffer fills the window without diverging, everything held is a
///   duplicate of the last window bytes and nothing is emitted.
///
/// Buffering is bounded by RESUME_OVERLAP_LIMIT and holding by RESUME_HOLD_MS.
/// The filter is inactive for every normal request, so it adds no latency
/// there.
#[derive(Debug, Default)]
pub struct ResumeFilter {
    /// Text already delivered to the caller (the last window bytes of it).
    haystack: String,
    /// Received but not yet released: all of it is still a candidate repeat.
    pending: String,
    /// Start offsets in `haystack` where the repeated region may begin. A
    /// resumed generation restarts somewhere inside the text it was handed, so
    /// the repeat is always a *suffix* of the tail - but it may start anywhere
    /// in it, which is why a single tail comparison is not enough.
    candidates: Vec<usize>,
    /// When the hold started, in the caller clock.
    started_at: Option<i64>,
    active: bool,
}

impl ResumeFilter {
    /// A filter that never touches the stream. Used by every generation that
    /// has not been resumed, so normal requests pay nothing.
    pub fn inactive() -> Self {
        Self::default()
    }

    /// A filter watching for a repeat of `tail` at the start of a resumed
    /// reply.
    pub fn after_continuation(tail: String) -> Self {
        let active = tail.len() >= RESUME_MIN_OVERLAP_BYTES;
        Self {
            haystack: tail,
            active,
            ..Self::default()
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Feeds one content delta and returns the text that may be emitted now.
    ///
    /// An empty return means "still deciding": the caller must not emit a
    /// content delta, but the bytes are not lost. They are released by a later
    /// delta, by [`Self::flush`], or when the hold deadline expires.
    pub fn push(&mut self, text: &str, now: i64) -> String {
        if !self.active || text.is_empty() {
            return text.to_string();
        }
        if self.started_at.is_none() {
            self.started_at = Some(now);
        }
        self.pending.push_str(text);

        if self.candidates.is_empty() {
            self.candidates = self.seed();
            if self.candidates.is_empty() {
                // Nothing in the tail starts the way this reply does, so this
                // is not a repeat at all.
                return self.release_all();
            }
        } else {
            let hay = self.haystack.as_bytes();
            let pending = self.pending.as_bytes();
            self.candidates.retain(|&p| compatible(hay, p, pending));
            if self.candidates.is_empty() {
                // The reply diverged while still inside the repeated region, so
                // what was held is not a repeat after all.
                return self.release_all();
            }
        }

        // The earliest surviving start gives the longest repeat, which is the one
        // a resumed generation most likely produced.
        let start = *self.candidates.iter().min().unwrap_or(&self.haystack.len());
        let repeat = self.haystack.len().saturating_sub(start);
        let expired = self
            .started_at
            .is_some_and(|started| now.saturating_sub(started) >= RESUME_HOLD_MS);
        if self.pending.len() > repeat {
            // The repeat is fully consumed and the rest is new output.
            return self.release_from(repeat);
        }
        if expired {
            // Out of time: commit to the longest repeat found so far. Everything
            // still held is inside it, so nothing is emitted.
            self.release();
            return String::new();
        }
        String::new()
    }

    /// Forces a verdict because the attempt is ending.
    ///
    /// Without this, text held while the filter was still deciding would be
    /// silently dropped when the stream closes.
    pub fn flush(&mut self) -> String {
        if !self.active || self.pending.is_empty() {
            self.release();
            return String::new();
        }
        if self.candidates.is_empty() {
            self.candidates = self.seed();
        }
        let Some(start) = self.candidates.iter().min().copied() else {
            return self.release_all();
        };
        let repeat = self.haystack.len().saturating_sub(start);
        if self.pending.len() > repeat {
            self.release_from(repeat)
        } else {
            self.release();
            String::new()
        }
    }

    /// Offsets in the tail where a qualifying repeat may start.
    fn seed(&self) -> Vec<usize> {
        let hay = self.haystack.as_bytes();
        let pending = self.pending.as_bytes();
        let low = hay.len().saturating_sub(RESUME_OVERLAP_LIMIT);
        let Some(high) = hay.len().checked_sub(RESUME_MIN_OVERLAP_BYTES) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for start in low..=high {
            if !self.haystack.is_char_boundary(start) {
                continue;
            }
            if !compatible(hay, start, pending) {
                continue;
            }
            // The thresholds apply to the matched length, not to the whole tail
            // suffix: a two-character Chinese repeat at the start of a long tail
            // matches only six bytes and must not count as a restart, however
            // long the rest of the tail happens to be. Bytes and characters are
            // different units - three Chinese characters are nine bytes, eight
            // ASCII bytes are eight characters - so both floors are required.
            let matched = pending.len().min(hay.len() - start);
            if matched < RESUME_MIN_OVERLAP_BYTES {
                continue;
            }
            if self.haystack[start..start + matched].chars().count() < RESUME_MIN_OVERLAP_CHARS {
                continue;
            }
            out.push(start);
        }
        out
    }

    fn release_all(&mut self) -> String {
        let all = std::mem::take(&mut self.pending);
        self.release();
        all
    }

    fn release_from(&mut self, at: usize) -> String {
        let rest = self.pending[at..].to_string();
        self.release();
        rest
    }

    /// Ends the filter and drops its buffers.
    pub fn release(&mut self) {
        self.active = false;
        self.pending.clear();
        self.candidates.clear();
        self.started_at = None;
    }
}

/// Is `pending` still consistent with a repeat starting at `start`?
///
/// A pending buffer shorter than the region only has to match its beginning; a
/// longer one has already consumed the region and its excess is new output.
fn compatible(hay: &[u8], start: usize, pending: &[u8]) -> bool {
    let available = hay.len() - start;
    let compared = pending.len().min(available);
    hay[start..start + compared] == pending[..compared]
}

/// Every way a RunSSE attempt can end. Requirement 3.5 calls for these to be
/// distinguished rather than collapsed into one error: an incomplete frame EOF
/// and a clean end-frame are not the same event, and a host idle timeout is not
/// a transport cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEnd {
    /// A Connect end frame arrived and carried no error payload.
    EndFrame,
    /// The turn-finished event (field 14) arrived but no end frame followed.
    TurnEndedNoFrame,
    /// EOF after a complete frame boundary, while the turn was still open.
    EofCompleteFrames,
    /// EOF in the middle of a Connect frame.
    EofPartialFrame,
    /// The transport read failed with a resumable cut (peer closed, TLS close).
    TransportCut,
    /// The transport read failed with a non-resumable error.
    TransportError,
    /// The host reported its own idle timeout for the script upstream.
    HostIdleTimeout,
    /// No visible byte arrived within the first-output deadline.
    FirstOutputTimeout,
    /// The stream went quiet for longer than the idle deadline.
    StreamIdle,
    /// The declared tool batch finished; the caller supplies results next turn.
    ToolBatchReady,
    /// The user (or host) cancelled the request.
    Cancelled,
}

impl StreamEnd {
    /// A stable label for diagnostics.
    ///
    /// Requirement 9 asks a test to assert *which* end happened, not merely that
    /// no error was raised, so every variant needs a name that can be written
    /// into a record and compared by a script.
    pub fn label(self) -> &'static str {
        match self {
            StreamEnd::EndFrame => "end_frame",
            StreamEnd::TurnEndedNoFrame => "turn_ended_no_frame",
            StreamEnd::EofCompleteFrames => "eof_complete_frames",
            StreamEnd::EofPartialFrame => "eof_partial_frame",
            StreamEnd::TransportCut => "transport_cut",
            StreamEnd::TransportError => "transport_error",
            StreamEnd::HostIdleTimeout => "host_idle_timeout",
            StreamEnd::FirstOutputTimeout => "first_output_timeout",
            StreamEnd::StreamIdle => "stream_idle",
            StreamEnd::ToolBatchReady => "tool_batch_ready",
            StreamEnd::Cancelled => "cancelled",
        }
    }
}

/// What the forwarder should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndDecision {
    /// The generation finished normally; close the stream.
    Finish,
    /// Finish with finish_reason=tool_calls.
    FinishTools,
    /// Open a new generation-level continuation of text already streamed.
    Continue,
    /// Re-run the same request because the failed attempt reached the caller
    /// with nothing at all: no text, no tool call, no tool result. This is not a
    /// continuation (there is nothing to resume and nothing to duplicate), so it
    /// is bounded by the attempt budget instead of the continuation budget.
    Restart,
    /// Fail the request with the given code.
    Fail(&'static str),
}
/// What has already been streamed to the caller. Owned by the generation, so it
/// survives continuations, but nothing here decides deadlines.
#[derive(Debug, Default)]
pub struct ConversationState {
    /// Visible text emitted so far, across all attempts.
    pub text: String,
    /// Reasoning text emitted so far, across all attempts.
    pub reasoning: String,
    /// Length of `text` already folded into the continuation transcript.
    pub continued_from: usize,
    /// Length of `reasoning` already folded into the continuation transcript.
    pub reasoning_from: usize,
    /// Any tool call reached the caller, so continuation is not allowed.
    pub tools_started: bool,
}

impl ConversationState {
    /// Text produced since the last continuation checkpoint.
    pub fn pending(&self) -> &str {
        &self.text[self.continued_from.min(self.text.len())..]
    }

    /// Reasoning produced since the last continuation checkpoint.
    ///
    /// Requirement 4.5: the folded-back assistant turn must carry the reasoning
    /// that produced the visible text, otherwise the continuation model sees a
    /// truncated thought process and drifts.
    pub fn pending_reasoning(&self) -> &str {
        &self.reasoning[self.reasoning_from.min(self.reasoning.len())..]
    }

    /// Whether anything at all reached the caller during this generation.
    ///
    /// Requirement 3.5: an empty reply is a generation-level fact. An attempt
    /// that produced nothing after a successful continuation is not an empty
    /// reply, because the caller already holds the earlier partial text.
    pub fn has_output(&self) -> bool {
        !self.text.is_empty() || !self.reasoning.is_empty()
    }

    /// After a continuation, everything emitted so far is already in the
    /// transcript; start tracking from the new end.
    pub fn checkpoint(&mut self) {
        self.continued_from = self.text.len();
        self.reasoning_from = self.reasoning.len();
    }

    /// The last at most limit bytes of emitted text, cut on a character
    /// boundary. It is the haystack for repeated-prefix detection: a resumed
    /// generation usually restarts inside the sentence it was handed.
    pub fn tail(&self, limit: usize) -> String {
        let mut start = self.text.len().saturating_sub(limit);
        while start < self.text.len() && !self.text.is_char_boundary(start) {
            start += 1;
        }
        self.text[start..].to_string()
    }
}

/// State for exactly one upstream RunSSE request. Every field here is reset
/// when an attempt starts, which is what makes the first-output deadline
/// correct after a continuation.
#[derive(Debug)]
pub struct AttemptState {
    /// Visible text emitted during this attempt only.
    pub wrote: bool,
    /// Reasoning text emitted during this attempt only.
    pub reasoned: bool,
    /// The turn-finished event arrived.
    pub turn_ended: bool,
    /// Any non-heartbeat downstream message arrived. The stream is alive even
    /// when it has not produced user-visible text yet (tool events, turn
    /// markers), so the first-output deadline must not fire on it.
    pub responded: bool,
    /// Bytes received from upstream in this attempt.
    pub received_bytes: u64,
    /// When the attempt opened.
    pub started_at: i64,
    /// Last meaningful downstream event; heartbeats do not count.
    pub last_activity: i64,
    /// Last confirmed uplink heartbeat.
    pub last_beat: i64,
    /// Confirmed heartbeats sent in this attempt.
    pub heartbeats: u32,
    /// Consecutive unconfirmed heartbeats since the last success.
    pub heartbeat_failures: u32,
    /// Highest message sequence number acknowledged by BidiAppend.
    pub seq: u64,
}

impl AttemptState {
    pub fn new(now: i64) -> Self {
        Self {
            wrote: false,
            reasoned: false,
            turn_ended: false,
            responded: false,
            received_bytes: 0,
            started_at: now,
            last_activity: now,
            last_beat: now,
            heartbeats: 0,
            heartbeat_failures: 0,
            seq: 1,
        }
    }

    /// True once this attempt produced an observable byte. This is the *attempt*
    /// view: it must not consult generation-wide state, which is the P0-01 bug.
    pub fn produced_output(&self) -> bool {
        self.wrote || self.reasoned
    }

    /// First-output deadline check, scoped to this attempt.
    ///
    /// Requirement 3.2: the deadline exists to catch a stream that only ever
    /// sends heartbeats. Once the upstream sends any real event (a tool event,
    /// a turn marker), the stream is demonstrably alive and this deadline must
    /// stand down; the idle deadline takes over from there.
    pub fn first_output_expired(&self, now: i64, timeouts: &Timeouts) -> bool {
        !self.produced_output()
            && !self.responded
            && now.saturating_sub(self.started_at) >= timeouts.first_output_ms
    }

    /// Stream-idle deadline check, in *milliseconds since the last event*.
    /// Note the unit: the previous code compared an idle duration against a
    /// value that was already expressed in milliseconds, which is correct, but
    /// the two deadlines were mixed together with the host timeout.
    pub fn stream_idle(&self, now: i64) -> i64 {
        now.saturating_sub(self.last_activity)
    }
}

/// The tool batch declared by the upstream (field 27) and answered locally.
#[derive(Debug, Default)]
pub struct ToolCallState {
    /// True as soon as the upstream sent any exec message, even one this plugin
    /// refused to run. Requirement 4.4: once the upstream has entered tool
    /// semantics, continuing the generation would splice a fresh run onto a
    /// half-finished tool turn.
    pub observed: bool,
    pub expected: u64,
    pub emitted: std::collections::BTreeSet<String>,
    pub answered: u64,
    pub writing: std::collections::BTreeSet<String>,
    pub started: std::collections::BTreeSet<String>,
    pub completed: std::collections::BTreeSet<String>,
}

impl ToolCallState {
    /// Records one tool lifecycle event. Field 2 = started, 7 = writing,
    /// 3 = completed (only when it was neither started nor emitted).
    pub fn update(&mut self, kind: u32, id: String) {
        if id.is_empty() {
            return;
        }
        match kind {
            2 => {
                self.started.insert(id);
            }
            3 if self.writing.contains(&id)
                && !self.started.contains(&id)
                && !self.emitted.contains(&id) =>
            {
                self.completed.insert(id);
            }
            7 => {
                self.writing.insert(id);
            }
            _ => {}
        }
    }
    pub fn has_tools(&self) -> bool {
        !self.emitted.is_empty()
    }

    /// True when the upstream entered tool semantics at all, whether or not the
    /// call was answerable.
    pub fn touched(&self) -> bool {
        self.observed || !self.emitted.is_empty()
    }

    fn satisfied(&self) -> u64 {
        self.emitted.len() as u64 + self.answered + self.completed.len() as u64
    }

    /// The declared count was met, whether by emitted calls, refused calls or
    /// completed calls. This is the protocol signal that closes a batch; the
    /// state is left untouched so a later decision still sees what happened.
    pub fn settled(&self) -> bool {
        self.expected > 0 && self.satisfied() >= self.expected
    }

    /// A declared batch that never arrived in full.
    pub fn incomplete(&self) -> bool {
        self.expected > 0 && self.satisfied() < self.expected
    }
}
/// Token accounting accumulated across attempts.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UsageState {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

impl UsageState {
    /// Updates 14 and 31 are snapshots of the same run. Fields omitted by a
    /// later update are retained; present counters are replaced.
    pub fn update(&mut self, fields: &[Field], shift: u32) {
        for (number, count) in [
            (super::proto_fields::USAGE_INPUT, &mut self.input),
            (super::proto_fields::USAGE_OUTPUT, &mut self.output),
            (super::proto_fields::USAGE_CACHE_READ, &mut self.cache_read),
            (
                super::proto_fields::USAGE_CACHE_WRITE,
                &mut self.cache_write,
            ),
            (super::proto_fields::USAGE_REASONING, &mut self.reasoning),
        ] {
            if let Some(field) = proto::field(fields, number + shift) {
                *count = field.n;
            }
        }
    }

    /// Folds one attempt's snapshot into the generation total. The prompt count
    /// is floored at cache_read + cache_write because the upstream sometimes
    /// reports only the cache split.
    pub fn add(&mut self, other: &Self) {
        let prompt = other
            .input
            .max(other.cache_read.saturating_add(other.cache_write));
        self.input = self.input.saturating_add(prompt);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }

    pub fn prompt(&self) -> u64 {
        self.input
            .max(self.cache_read.saturating_add(self.cache_write))
    }
    /// OpenAI-shaped usage payload for the final chunk.
    pub fn openai(&self) -> Value {
        let prompt = self.prompt();
        let mut usage = json!({
            "prompt_tokens": prompt,
            "completion_tokens": self.output,
            "total_tokens": prompt.saturating_add(self.output),
            "prompt_tokens_details": {
                "cached_tokens": self.cache_read,
                "cache_write_tokens": self.cache_write
            }
        });
        if self.reasoning > 0 {
            usage["completion_tokens_details"] = json!({ "reasoning_tokens": self.reasoning });
        }
        usage
    }
}
/// The generation-level recovery budget. Continuation stays a generation
/// concept with an explicit cap, is refused after a tool call, and re-checks
/// request body size so recovery cannot inflate the transcript without bound.
#[derive(Debug)]
pub struct RecoveryState {
    /// How many upstream continuations were already opened.
    pub continues: u32,
    /// How many attempt-local retries were already opened.
    pub attempts: u32,
    /// Diagnostic from the most recent cut, surfaced to the caller.
    pub last_cut: Option<String>,
    /// Size of the first request body, the baseline for growth checks.
    pub first_body_bytes: usize,
    /// Generation start, in host milliseconds, for the soft budget.
    pub started_at_ms: i64,
    /// Set by note_now once the generation outlived the soft budget, so
    /// continuation stops without any single download being cut short.
    pub budget_exhausted: bool,
    /// True when the caller asked for a machine-parsed reply (structured
    /// output). Splicing a second generation onto half a JSON document cannot
    /// produce a valid document, so continuation is refused and the caller gets
    /// an explicit partial reply instead.
    pub structured: bool,
}

impl RecoveryState {
    pub fn new(first_body_bytes: usize) -> Self {
        Self {
            continues: 0,
            attempts: 0,
            last_cut: None,
            first_body_bytes,
            started_at_ms: 0,
            budget_exhausted: false,
            structured: false,
        }
    }

    /// Marks a request whose reply the caller will parse as data.
    pub fn restricting(mut self, structured: bool) -> Self {
        self.structured = structured;
        self
    }

    /// Delay before the next continuation: 250 ms, 500 ms, 1 s, then 2 s.
    ///
    /// The upstream cut that ends a long generation is usually a connection
    /// lifetime limit, not a transient error, so a tight retry loop only burns
    /// fuel and the caller's patience. The delay is bounded so a provider that
    /// recovers instantly is not slowed down either.
    pub fn backoff_ms(&self) -> i64 {
        let step = self.continues.saturating_sub(1).min(3);
        250_i64.saturating_mul(1_i64 << step).min(2_000)
    }

    /// Anchors the generation start so the soft budget can be measured. Tests
    /// that model no wall clock simply keep the default.
    pub fn starting_now(mut self, now_ms: i64) -> Self {
        self.started_at_ms = now_ms;
        self
    }

    /// Records that the generation outlived its budget. Called once per loop
    /// turn; it never aborts the in-flight stream, only later continuations.
    pub fn note_now(&mut self, timeouts: &Timeouts, now_ms: i64) {
        let Some(budget) = timeouts.recovery_budget_ms else {
            return;
        };
        if self.started_at_ms > 0 && now_ms.saturating_sub(self.started_at_ms) >= budget {
            self.budget_exhausted = true;
        }
    }

    /// Continuation is allowed only below the effective cap, while the
    /// generation is still inside its soft budget, and only for a reply the
    /// caller reads as text.
    pub fn can_continue(&self, timeouts: &Timeouts) -> bool {
        self.continues < timeouts.max_continues && !self.budget_exhausted && !self.structured
    }

    /// Refuses a continuation whose transcript outgrew the permitted bound.
    pub fn body_allows(&self, next_body_bytes: usize, timeouts: &Timeouts) -> bool {
        if next_body_bytes > timeouts.max_request_bytes {
            return false;
        }
        let allowed = self
            .first_body_bytes
            .saturating_add(timeouts.recovery_body_slack_bytes);
        next_body_bytes <= allowed.max(self.first_body_bytes)
    }
}
/// Maps one end cause onto the single action the forwarder should take.
///
/// This is deliberately data-in/data-out: the caller supplies the facts and
/// gets a decision, so every rule below is testable without a live stream.
pub fn decide_end(
    end: StreamEnd,
    conv: &ConversationState,
    attempt: &AttemptState,
    batch: &ToolCallState,
    recovery: &RecoveryState,
    timeouts: &Timeouts,
) -> EndDecision {
    match end {
        StreamEnd::EndFrame => {
            if batch.incomplete() {
                EndDecision::Fail(super::codes::TOOL_BATCH_INCOMPLETE)
            } else if batch.has_tools() {
                EndDecision::FinishTools
            } else if !attempt.produced_output() {
                if conv.has_output() {
                    // A clean end frame after a continuation that added nothing:
                    // the caller holds half an answer, so this is a partial
                    // reply, never a silent success.
                    EndDecision::Fail(super::codes::PARTIAL_STREAM)
                } else {
                    EndDecision::Fail(super::codes::EMPTY_REPLY)
                }
            } else {
                EndDecision::Finish
            }
        }
        StreamEnd::ToolBatchReady => {
            if batch.has_tools() {
                EndDecision::FinishTools
            } else {
                // Every call in the declared batch was refused, so the caller
                // never saw a tool call. A "tool_calls" finish here would be a
                // lie and an empty tool turn for the client.
                EndDecision::Fail(super::codes::TOOL_CALLS_UNAVAILABLE)
            }
        }
        StreamEnd::Cancelled => EndDecision::Fail(super::codes::CANCELLED),
        StreamEnd::TurnEndedNoFrame => {
            // The upstream said the turn is over but the frames did not form a
            // clean finish. Never synthesize a [DONE] to hide this.
            // A turn the upstream already closed is never continued: replaying it
            // would ask a finished turn for output a second time.
            if conv.tools_started
                || attempt.produced_output()
                || conv.has_output()
                || batch.has_tools()
            {
                EndDecision::Fail(super::codes::PARTIAL_STREAM)
            } else {
                EndDecision::Fail(super::codes::STREAM_EOF)
            }
        }
        StreamEnd::EofCompleteFrames | StreamEnd::TransportCut | StreamEnd::HostIdleTimeout => {
            // A cut that carried no payload at all is a cold restart, not a
            // continuation: the caller holds nothing that a replay could
            // duplicate. Measured upstream: a cursor/auto connection is closed by
            // the peer after ~30 s (docs/10), so a slow first token used to end a
            // whole request with a 502 even though nothing had been streamed.
            if silent_restart(conv, attempt, batch) && can_restart(recovery, timeouts) {
                EndDecision::Restart
            } else if let Some(failure) = tool_turn_failure(conv, batch) {
                failure
            } else if !attempt.produced_output() && !conv.has_output() {
                EndDecision::Fail(super::codes::STREAM_EOF)
            } else if can_recover(conv, attempt, batch, recovery, timeouts) {
                EndDecision::Continue
            } else {
                EndDecision::Fail(super::codes::PARTIAL_STREAM)
            }
        }
        StreamEnd::EofPartialFrame => {
            // A half frame is a protocol violation, not a clean cut: recover only
            // when nothing was produced, so we do not append a truncated payload.
            if silent_restart(conv, attempt, batch) && can_restart(recovery, timeouts) {
                EndDecision::Restart
            } else if let Some(failure) = tool_turn_failure(conv, batch) {
                failure
            } else if attempt.produced_output() {
                EndDecision::Fail(super::codes::PARTIAL_STREAM)
            } else {
                EndDecision::Fail(super::codes::STREAM_EOF)
            }
        }
        StreamEnd::TransportError => EndDecision::Fail(super::codes::STREAM_ERROR),
        StreamEnd::FirstOutputTimeout => EndDecision::Fail(super::codes::FIRST_OUTPUT_TIMEOUT),
        StreamEnd::StreamIdle => {
            // An idle stream is the same cut as any other transport stop: it may
            // only be continued through the shared recovery gate, which refuses
            // once tool semantics were entered or the budget is spent.
            if !attempt.produced_output() && !conv.has_output() {
                EndDecision::Fail(super::codes::STREAM_IDLE)
            } else if can_recover(conv, attempt, batch, recovery, timeouts) {
                EndDecision::Continue
            } else {
                // Output already reached the caller, so the failure they see is a
                // truncated reply, not a silent idle. The transport fact is kept
                // separately as the diagnostic end reason.
                EndDecision::Fail(super::codes::PARTIAL_STREAM)
            }
        }
    }
}
/// True when the attempt ended before any answer reached the caller: no text and
/// no tool call.
///
/// The tool-batch fields are checked against what was *emitted* rather than
/// what was observed: an upstream that was cut while still composing a tool call
/// leaves `observed`/`started` set but never handed the caller a call, so a
/// replay cannot duplicate a tool interaction.
///
/// Reasoning alone does not block *recovery*, but it does block a *restart*.
/// Measured 2026-12-03 (docs/15): a task needing more than ~30 s of pure thought
/// was cut before its first visible byte, replayed from scratch, cut again, and
/// ended with zero text and three times the bill — every single time. A replay
/// throws the thought away, so a slow model can never finish. A turn that already
/// reasoned is therefore continued with its own thought folded back (see
/// `can_recover`), which resumes the thinking instead of restarting it.
fn silent_restart(conv: &ConversationState, attempt: &AttemptState, batch: &ToolCallState) -> bool {
    !attempt.wrote
        && !attempt.reasoned
        && conv.text.is_empty()
        && !conv.tools_started
        && batch.emitted.is_empty()
        && batch.answered == 0
}
/// A turn that entered tool semantics can never be treated as an ordinary cut:
/// the caller either already holds tool calls (`partial_stream`) or asked for a
/// tool this plugin refused, in which case the batch never became a usable turn.
fn tool_turn_failure(conv: &ConversationState, batch: &ToolCallState) -> Option<EndDecision> {
    if conv.tools_started || batch.has_tools() {
        Some(EndDecision::Fail(super::codes::PARTIAL_STREAM))
    } else if batch.touched() {
        Some(EndDecision::Fail(super::codes::TOOL_CALLS_UNAVAILABLE))
    } else {
        None
    }
}
/// Shared recovery gate. A continuation is refused once a tool call reached the
/// caller (the transcript can no longer be replayed safely), when the turn
/// produced nothing at all (there is nothing to resume), and once the generation
/// budget is spent.
///
/// A turn that reasoned but never wrote text *is* recoverable. Its thought is
/// folded back into the transcript and the continuation prompt asks the model to
/// carry on, so a slow model resumes its reasoning instead of paying for it
/// again. Requirement 4 of the 0.2.0 plan forbade continuing a reasoning-only cut
/// by default; measurement showed that rule made every task needing more than one
/// upstream connection lifetime impossible, so it is replaced by a *bounded*
/// continuation: `max_continues`, the generation budget and the request-body
/// bound all still apply, and a tool interaction still ends recovery outright.
fn can_recover(
    conv: &ConversationState,
    attempt: &AttemptState,
    batch: &ToolCallState,
    recovery: &RecoveryState,
    timeouts: &Timeouts,
) -> bool {
    // Requirement 4.4: any tool interaction, including one this plugin refused,
    // means the upstream turn is mid-tool. Never continue past it.
    if conv.tools_started || batch.touched() {
        return false;
    }
    if !attempt.produced_output() {
        return false;
    }
    recovery.can_continue(timeouts)
}

/// Whether a cold replay is still affordable.
///
/// A replay is not a continuation: nothing was streamed, so it costs an attempt
/// rather than a continuation. It is still an upstream request against the same
/// caller request, so it is bounded by both the attempt budget and the generation
/// budget — without the second check a peer that closes instantly would let the
/// attempt cap issue requests after the budget was already spent.
fn can_restart(recovery: &RecoveryState, timeouts: &Timeouts) -> bool {
    recovery.attempts < timeouts.max_attempts && !recovery.budget_exhausted
}
impl Timeouts {
    /// Production defaults, matching the 0.1.13 constants but with the
    /// continuation cap lowered to the requirement-4 default of 2.
    pub const fn production() -> Self {
        Self {
            connect_ms: 15_000,
            first_output_ms: 60_000,
            stream_idle_ms: 90_000,
            heartbeat_ms: 5_000,
            append_timeout_ms: 60_000,
            recovery_budget_ms: Some(600_000),
            heartbeat_retries: 1,
            max_attempts: 3,
            max_continues: 2,
            max_request_bytes: 4 * 1024 * 1024,
            recovery_body_slack_bytes: 256 * 1024,
            max_output_bytes: 8 * 1024 * 1024,
        }
    }

    /// The same deadlines with the continuation cap supplied by settings.
    ///
    /// The attempt budget is derived from the continuation budget instead of
    /// being a separate constant: every continuation *is* one upstream attempt,
    /// so a fixed max_attempts of 3 silently capped a configured 5 at 3 and made
    /// the setting unreachable. The absolute ceiling still bounds a runaway
    /// configuration.
    pub const fn with_max_continues(mut self, max_continues: u32) -> Self {
        self.max_continues = max_continues;
        let attempts = max_continues.saturating_add(1);
        self.max_attempts = if attempts > MAX_ATTEMPTS_CEILING {
            MAX_ATTEMPTS_CEILING
        } else {
            attempts
        };
        self
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::codes;

    fn timeouts() -> Timeouts {
        Timeouts::production()
    }

    fn recovered() -> (
        ConversationState,
        AttemptState,
        ToolCallState,
        RecoveryState,
    ) {
        let mut conv = ConversationState::default();
        conv.text.push_str("hi");
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        attempt.last_activity = 0;
        (
            conv,
            attempt,
            ToolCallState::default(),
            RecoveryState::new(1024),
        )
    }

    #[test]
    fn first_output_deadline_is_attempt_scoped() {
        // P0-01: a continuation must not inherit the previous attempt's output.
        let mut conv = ConversationState::default();
        conv.text.push_str("earlier text");
        let attempt = AttemptState::new(1_000);
        assert!(!attempt.produced_output());
        assert!(!attempt.first_output_expired(1_000 + 59_999, &timeouts()));
        assert!(attempt.first_output_expired(1_000 + 60_000, &timeouts()));

        // The second attempt gets its own full window.
        let attempt = AttemptState::new(500_000);
        assert!(!attempt.first_output_expired(500_000 + 60_000 - 1, &timeouts()));
    }

    #[test]
    fn eof_after_output_with_budget_continues() {
        let (conv, attempt, batch, recovery) = recovered();
        assert_eq!(
            decide_end(
                StreamEnd::EofCompleteFrames,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Continue
        );

        // Budget exhausted: refuse to continue and report a partial stream.
        let mut recovery = RecoveryState::new(1024);
        recovery.continues = timeouts().max_continues;
        assert_eq!(
            decide_end(
                StreamEnd::EofCompleteFrames,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
    }

    #[test]
    fn a_refused_tool_call_also_blocks_continuation() {
        // Requirement 4.4: the upstream entered tool semantics even though this
        // plugin answered "unsupported". Continuing would splice a new run onto
        // a half-finished tool turn.
        let conv = ConversationState {
            text: "partial".into(),
            ..Default::default()
        };
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let batch = ToolCallState {
            observed: true,
            ..Default::default()
        };
        let recovery = RecoveryState::new(0);
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &Timeouts::production()
            ),
            // Audit A-01/A-02: still a hard failure, now with the code that says
            // why — the upstream wanted a tool this plugin refused, so no tool
            // call ever reached the caller.
            EndDecision::Fail(codes::TOOL_CALLS_UNAVAILABLE)
        );
    }

    #[test]
    fn transport_cut_after_tool_call_is_never_continued() {
        let (mut conv, attempt, batch, recovery) = recovered();
        conv.tools_started = true;
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
    }

    #[test]
    fn a_reasoning_only_cut_is_continued_and_stops_at_the_continuation_cap() {
        // 0.2.3 replaces the earlier "never continue a thought" rule, which was
        // measured to make a slow task impossible: the peer closes the connection
        // after ~30 s, a replay throws the thought away, and the model paid for
        // the same reasoning three times while the caller got zero bytes
        // (docs/15, 1200-character case, 3/3 identical failures). A thought is
        // now continued with itself folded back, bounded by the continuation cap.
        let conv = ConversationState {
            reasoning: "先想清楚再写".into(),
            ..Default::default()
        };
        let mut attempt = AttemptState::new(0);
        attempt.reasoned = true;
        let batch = ToolCallState::default();
        let timeouts = timeouts();
        let mut recovery = RecoveryState::new(1024);
        recovery.attempts = 1;
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts
            ),
            EndDecision::Continue
        );
        // The continuation cap, not the attempt cap, is what bounds a thought.
        recovery.continues = timeouts.max_continues;
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
    }

    #[test]
    fn partial_frame_eof_is_a_protocol_error_once_output_exists() {
        let (conv, attempt, batch, recovery) = recovered();
        // Output already reached the caller, so the reply is partial whatever
        // the framing problem was; the code must say so.
        assert_eq!(
            decide_end(
                StreamEnd::EofPartialFrame,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
    }

    #[test]
    fn clean_end_frame_finishes_with_tools_when_calls_were_emitted() {
        let conv = ConversationState::default();
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let mut batch = ToolCallState::default();
        batch.emitted.insert("call_1".into());
        let recovery = RecoveryState::new(1024);
        assert_eq!(
            decide_end(
                StreamEnd::EndFrame,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::FinishTools
        );
    }

    #[test]
    fn empty_end_frame_is_an_error_not_a_synthesised_done() {
        let conv = ConversationState::default();
        let attempt = AttemptState::new(0);
        let batch = ToolCallState::default();
        let recovery = RecoveryState::new(1024);
        assert_eq!(
            decide_end(
                StreamEnd::EndFrame,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::EMPTY_REPLY)
        );
    }
    #[test]
    fn an_empty_continuation_is_a_partial_reply_not_an_empty_one() {
        // Requirement 3.5: the caller already holds the earlier text, so a
        // continuation that yields nothing must not be reported as an empty reply.
        let conv = ConversationState {
            text: "前半段".into(),
            ..Default::default()
        };
        let attempt = AttemptState::new(0);
        let batch = ToolCallState::default();
        let mut recovery = RecoveryState::new(1024);
        recovery.continues = 1;
        assert_eq!(
            decide_end(
                StreamEnd::EndFrame,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
    }

    #[test]
    fn incomplete_tool_batch_is_reported_on_the_end_frame() {
        let conv = ConversationState::default();
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let mut batch = ToolCallState {
            expected: 2,
            ..Default::default()
        };
        batch.emitted.insert("call_1".into());
        let recovery = RecoveryState::new(1024);
        assert_eq!(
            decide_end(
                StreamEnd::EndFrame,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::TOOL_BATCH_INCOMPLETE)
        );
    }

    #[test]
    fn stream_idle_after_output_may_continue_within_budget() {
        let (conv, attempt, batch, recovery) = recovered();
        assert_eq!(
            decide_end(
                StreamEnd::StreamIdle,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Continue
        );
    }

    #[test]
    fn a_cut_before_any_output_restarts_within_the_attempt_budget() {
        // Measured upstream: the peer closes a cursor/auto connection after ~30 s
        // (docs/10). A slow first token therefore died as a 502 even though the
        // caller had received nothing at all. Nothing was streamed, so a replay
        // cannot duplicate anything: it is a restart, not a continuation.
        let conv = ConversationState::default();
        let attempt = AttemptState::new(0);
        let batch = ToolCallState::default();
        let mut recovery = RecoveryState::new(1024);
        recovery.attempts = 1;
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Restart
        );
    }

    #[test]
    fn a_composed_but_unsent_tool_call_may_still_restart() {
        // The upstream was cut while composing a tool call: it observed a batch and
        // started writing it, but no call reached the caller. Refusing outright here
        // failed a real single-tool turn at 30 s (tool suite, 2026-12-02).
        let conv = ConversationState::default();
        let attempt = AttemptState::new(0);
        let mut batch = ToolCallState {
            observed: true,
            expected: 1,
            ..Default::default()
        };
        batch.started.insert("call_1".to_string());
        let mut recovery = RecoveryState::new(1024);
        recovery.attempts = 1;
        assert!(batch.touched());
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Restart
        );
    }

    #[test]
    fn a_thought_is_resumed_rather_than_replayed() {
        // The caller saw thinking but no answer and no tool call. Replaying the
        // request discards that thinking and buys it a second time, which is the
        // defect 0.2.3 fixes; a continuation keeps it. What must never happen is a
        // *restart* here, because a restart is precisely "throw the thought away".
        let conv = ConversationState {
            reasoning: "想一想".into(),
            ..Default::default()
        };
        let mut attempt = AttemptState::new(0);
        attempt.reasoned = true;
        let batch = ToolCallState::default();
        let mut recovery = RecoveryState::new(1024);
        recovery.attempts = 1;
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Continue
        );
    }

    #[test]
    fn a_tool_turn_that_only_thought_is_still_never_continued() {
        // The rule that a thought is resumable must not reopen the tool hole: once
        // a tool call reached the caller the transcript cannot be replayed safely,
        // and a refused batch is a failure, not a resumable cut.
        let conv = ConversationState {
            reasoning: "想一想".into(),
            tools_started: true,
            ..Default::default()
        };
        let mut attempt = AttemptState::new(0);
        attempt.reasoned = true;
        let batch = ToolCallState::default();
        let mut recovery = RecoveryState::new(1024);
        recovery.attempts = 1;
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
    }

    #[test]
    fn an_exhausted_budget_never_opens_another_request() {
        // Requirement 4.3: the budget must gate *opening* a request, not merely
        // relabel one. A cut before any output with the budget spent is a failure
        // even though the attempt cap still has room.
        let conv = ConversationState::default();
        let attempt = AttemptState::new(0);
        let batch = ToolCallState::default();
        let timeouts = timeouts();
        let mut recovery = RecoveryState::new(1024);
        recovery.attempts = 1;
        recovery.budget_exhausted = true;
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts
            ),
            EndDecision::Fail(codes::STREAM_EOF)
        );
    }
    #[test]
    fn a_cut_that_reached_the_caller_never_restarts() {
        let conv = ConversationState::default();
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let batch = ToolCallState::default();
        let mut recovery = RecoveryState::new(1024);
        recovery.attempts = 1;
        // Text already reached the caller, so the attempt materialised something:
        // that is a continuation decision, not a silent replay.
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Continue
        );
        // And once an emitted tool call exists, the same cut is terminal.
        let mut batch = ToolCallState {
            observed: true,
            expected: 1,
            ..Default::default()
        };
        batch.emitted.insert("call_1".into());
        let attempt = AttemptState::new(0);
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
    }

    #[test]
    fn restarts_stop_at_the_attempt_budget() {
        let conv = ConversationState::default();
        let attempt = AttemptState::new(0);
        let batch = ToolCallState::default();
        let timeouts = timeouts();
        let mut recovery = RecoveryState::new(1024);
        recovery.attempts = timeouts.max_attempts;
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts
            ),
            EndDecision::Fail(codes::STREAM_EOF)
        );
    }
    #[test]
    fn cancellation_is_never_turned_into_a_success() {
        let (conv, attempt, batch, recovery) = recovered();
        assert_eq!(
            decide_end(
                StreamEnd::Cancelled,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::CANCELLED)
        );
    }

    #[test]
    fn recovery_rejects_oversized_transcript() {
        let recovery = RecoveryState::new(1000);
        assert!(recovery.body_allows(1000 + 256 * 1024, &timeouts()));
        assert!(!recovery.body_allows(5 * 1024 * 1024, &timeouts()));
    }

    #[test]
    fn the_generation_budget_gates_continuation_only() {
        // Requirement 3.4: a single wall-clock budget must not act as the
        // download timeout. It stops *continuation*; the stream itself is never
        // cut by it, which is why the deadline table keeps them separate.
        let timeouts = Timeouts::production();
        assert_eq!(timeouts.recovery_budget_ms, Some(600_000));
        let mut recovery = RecoveryState::new(1024).starting_now(1_000);
        recovery.note_now(&timeouts, 1_000 + 599_999);
        assert!(!recovery.budget_exhausted);
        assert!(recovery.can_continue(&timeouts));
        recovery.note_now(&timeouts, 1_000 + 600_000);
        assert!(recovery.budget_exhausted);
        assert!(!recovery.can_continue(&timeouts));

        // With no budget the continuation cap alone decides.
        let unbounded = Timeouts {
            recovery_budget_ms: None,
            ..timeouts
        };
        let mut free = RecoveryState::new(1024).starting_now(1_000);
        free.note_now(&unbounded, 1_000 + 86_400_000);
        assert!(!free.budget_exhausted);
        assert!(free.can_continue(&unbounded));

        // A state with no start (pure unit tests) never trips the budget.
        let mut unstamped = RecoveryState::new(1024);
        unstamped.note_now(&timeouts, i64::MAX / 4);
        assert!(!unstamped.budget_exhausted);
    }

    #[test]
    fn usage_prompt_is_floored_at_cache_split() {
        let mut total = UsageState::default();
        let part = UsageState {
            cache_read: 30,
            cache_write: 20,
            output: 7,
            ..Default::default()
        };
        total.add(&part);
        assert_eq!(total.prompt(), 50);
        assert_eq!(total.output, 7);
    }

    #[test]
    fn conversation_pending_tracks_continuation_checkpoints() {
        let mut conv = ConversationState::default();
        conv.text.push_str("abc");
        assert_eq!(conv.pending(), "abc");
        conv.checkpoint();
        assert_eq!(conv.pending(), "");
        conv.text.push_str("def");
        assert_eq!(conv.pending(), "def");
    }

    #[test]
    fn conversation_checkpoint_advances_reasoning_too() {
        let mut conv = ConversationState::default();
        conv.reasoning.push_str("think");
        conv.text.push_str("answer");
        assert_eq!(conv.pending_reasoning(), "think");
        conv.checkpoint();
        assert_eq!(conv.pending_reasoning(), "");
        conv.reasoning.push_str("more");
        assert_eq!(conv.pending_reasoning(), "more");
        assert_eq!(conv.pending(), "");
    }

    #[test]
    fn an_undeclared_tool_batch_is_never_closed_by_silence() {
        // Requirement 5.2: without a declared count the batch stays open, so a
        // slow upstream can never be mistaken for a finished tool turn.
        let mut batch = ToolCallState::default();
        batch.emitted.insert("call_1".into());
        batch.started.insert("call_1".into());
        assert!(!batch.settled());
        assert!(!batch.incomplete());
        // With a declared count the same state is not settled until it is met.
        batch.expected = 2;
        assert!(!batch.settled());
        assert!(batch.incomplete());
        batch.answered = 1;
        assert!(batch.settled());
    }

    #[test]
    fn a_live_stream_without_text_does_not_hit_the_first_output_deadline() {
        // Requirement 3.2/3.5: tool events prove the stream is alive, so the
        // first-output deadline must not kill it; the idle deadline owns it.
        let mut attempt = AttemptState::new(0);
        attempt.responded = true;
        assert!(!attempt.first_output_expired(60_000, &timeouts()));
        let silent = AttemptState::new(0);
        assert!(silent.first_output_expired(60_000, &timeouts()));
    }

    #[test]
    fn a_touched_but_unanswered_batch_blocks_continuation() {
        let conv = ConversationState::default();
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let batch = ToolCallState {
            observed: true,
            ..Default::default()
        };
        let recovery = RecoveryState::new(1024);
        assert_eq!(
            decide_end(
                StreamEnd::TransportCut,
                &conv,
                &attempt,
                &batch,
                &recovery,
                &timeouts()
            ),
            EndDecision::Fail(codes::TOOL_CALLS_UNAVAILABLE)
        );
    }

    #[test]
    fn a_settled_batch_without_emitted_calls_keeps_its_state() {
        // Audit A-01: ready() used to reset the whole state when a declared
        // batch was fully accounted for by refused calls. That wiped `observed`,
        // so touched() went false and an already-refused tool turn became
        // continuable again. A query must not mutate.
        // No `mut` needed any more: the check no longer rewrites state.
        let batch = ToolCallState {
            observed: true,
            expected: 2,
            answered: 2,
            ..Default::default()
        };
        assert!(batch.settled());
        assert!(batch.touched());
        assert!(!batch.has_tools());
        assert_eq!(batch.expected, 2);
        assert_eq!(batch.answered, 2);
        assert!(batch.settled());
        assert!(batch.touched());
    }

    #[test]
    fn a_settled_batch_without_emitted_calls_never_claims_tool_calls() {
        // Audit A-02: finish_reason must not lie. A batch whose every call was
        // refused produced no tool_calls for the client, so reporting
        // "tool_calls" hands the caller an empty tool turn.
        let conv = ConversationState::default();
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let batch = ToolCallState {
            observed: true,
            expected: 1,
            answered: 1,
            ..Default::default()
        };
        let decision = decide_end(
            StreamEnd::ToolBatchReady,
            &conv,
            &attempt,
            &batch,
            &RecoveryState::new(0),
            &timeouts(),
        );
        assert_ne!(decision, EndDecision::FinishTools);
        assert_eq!(decision, EndDecision::Fail(codes::TOOL_CALLS_UNAVAILABLE));
    }

    #[test]
    fn stream_idle_after_tool_semantics_never_continues() {
        // Audit A-03: the idle branch checked only conv.tools_started, so a
        // mid-tool turn that went quiet could be spliced with a new run.
        let conv = ConversationState {
            text: "partial".into(),
            ..Default::default()
        };
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let batch = ToolCallState {
            observed: true,
            expected: 3,
            ..Default::default()
        };
        // The caller already holds text, so the honest code is a truncated
        // reply; the idle transport is recorded as the diagnostic end reason.
        assert_eq!(
            decide_end(
                StreamEnd::StreamIdle,
                &conv,
                &attempt,
                &batch,
                &RecoveryState::new(1024),
                &timeouts()
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
    }

    #[test]
    fn partial_frame_after_tool_semantics_never_retries() {
        // Audit A-04: a half frame after tool semantics is a protocol
        // violation; retrying would replay a turn that already touched tools.
        let conv = ConversationState::default();
        let attempt = AttemptState::new(0);
        let batch = ToolCallState {
            observed: true,
            ..Default::default()
        };
        assert_ne!(
            decide_end(
                StreamEnd::EofPartialFrame,
                &conv,
                &attempt,
                &batch,
                &RecoveryState::new(1024),
                &timeouts()
            ),
            EndDecision::Continue
        );
    }

    #[test]
    fn the_attempt_budget_follows_the_continuation_cap() {
        // Requirement 6.3: every continuation is one more upstream attempt, so a
        // fixed attempt budget of 3 silently capped a configured 5 at 3.
        assert_eq!(Timeouts::production().with_max_continues(0).max_attempts, 1);
        assert_eq!(Timeouts::production().with_max_continues(2).max_attempts, 3);
        assert_eq!(Timeouts::production().with_max_continues(5).max_attempts, 6);
        // The ceiling still bounds a runaway configuration.
        assert_eq!(
            Timeouts::production().with_max_continues(256).max_attempts,
            MAX_ATTEMPTS_CEILING
        );
    }

    #[test]
    fn a_structured_request_never_continues() {
        // Requirement 6.9: a resumed generation is a new sample, so it cannot be
        // trusted to keep a JSON-schema reply valid.
        let (conv, attempt, batch, _) = recovered();
        let structured = RecoveryState::new(1024).restricting(true);
        assert!(!structured.can_continue(&timeouts()));
        assert_eq!(
            decide_end(
                StreamEnd::StreamIdle,
                &conv,
                &attempt,
                &batch,
                &structured,
                &timeouts()
            ),
            EndDecision::Fail(codes::PARTIAL_STREAM)
        );
        assert!(RecoveryState::new(1024)
            .restricting(false)
            .can_continue(&timeouts()));
    }

    #[test]
    fn continuation_backoff_is_bounded_and_starts_small() {
        // Requirement 6.2: a bounded pause between continuations, never a hot
        // retry loop, and never a long enough pause to look like a hang.
        let mut recovery = RecoveryState::new(1024);
        assert_eq!(recovery.backoff_ms(), 250);
        recovery.continues = 1;
        assert_eq!(recovery.backoff_ms(), 250);
        recovery.continues = 2;
        assert_eq!(recovery.backoff_ms(), 500);
        recovery.continues = 3;
        assert_eq!(recovery.backoff_ms(), 1_000);
        recovery.continues = 4;
        assert_eq!(recovery.backoff_ms(), 2_000);
        recovery.continues = 9;
        assert_eq!(recovery.backoff_ms(), 2_000);
    }

    #[test]
    fn a_repeated_prefix_is_trimmed_only_when_it_is_long() {
        // Short matches are ordinary words ("the " / "and") and trimming them
        // would corrupt real text, so only a genuine restart is deduplicated.
        assert_eq!(trim_overlap("hello world", "hello world again"), 11);
        assert_eq!(trim_overlap("abcdefgh", "abc"), 0);
        assert_eq!(trim_overlap("", "anything"), 0);
        assert_eq!(trim_overlap("tail", "tailgrowth"), 0);
        // A continuation that restarts mid-word.
        assert_eq!(
            trim_overlap("...the quick brown fox", " brown fox jumps"),
            10
        );
    }

    #[test]
    fn overlap_trimming_never_splits_a_character() {
        // Chinese text has no word boundaries, so a byte-length trim would cut
        // through a 3-byte character and panic on the caller's slice.
        let tail = "结果如下：这是一段中文输出内容展示";
        let incoming = "中文输出内容展示继续写下去";
        let cut = trim_overlap(tail, incoming);
        assert_eq!(cut, "中文输出内容展示".len());
        assert!(incoming.is_char_boundary(cut));
        assert_eq!(&incoming[cut..], "继续写下去");
    }

    #[test]
    fn conversation_tail_respects_character_boundaries() {
        let mut conv = ConversationState::default();
        conv.text.push_str("一二三四五");
        let tail = conv.tail(4);
        assert!(tail.len() <= 9, "tail was {tail:?}");
        assert!("一二三四五".ends_with(&tail));
        assert_eq!(conv.tail(1_000), "一二三四五");
    }

    // ---- cross-delta resume deduplication (v0.2.3 §1) -------------------

    fn resumed(tail: &str) -> ResumeFilter {
        ResumeFilter::after_continuation(tail.to_string())
    }

    #[test]
    fn an_inactive_filter_never_touches_a_normal_request() {
        let mut filter = ResumeFilter::inactive();
        assert!(!filter.is_active());
        assert_eq!(filter.push("hello", 0), "hello");
        assert_eq!(filter.push(" world", 10), " world");
        assert_eq!(filter.flush(), "");
    }

    #[test]
    fn a_repeat_split_across_deltas_is_dropped_whole() {
        // The 0.2.2 filter compared only the first delta, so a repeat that
        // arrived in pieces matched nothing and was streamed twice.
        let mut filter = resumed("the quick brown fox jumps over the lazy dog");
        // First piece is a prefix of the repeat, not a match on its own.
        assert_eq!(filter.push("the quick ", 0), "");
        assert_eq!(filter.push("brown fox ", 100), "");
        // Now it diverges: everything up to the divergence was a repeat.
        let out = filter.push("jumps over the lazy dog and keeps running", 200);
        assert_eq!(out, " and keeps running");
    }

    #[test]
    fn a_repeat_that_ends_exactly_at_the_tail_is_dropped() {
        let mut filter = resumed("alpha beta gamma delta");
        assert_eq!(filter.push("alpha beta ", 0), "");
        assert_eq!(filter.push("gamma delta", 50), "");
        // The next delta is the real continuation.
        assert_eq!(filter.push(" plus new text", 100), " plus new text");
    }

    #[test]
    fn a_partial_repeat_keeps_the_non_repeated_remainder() {
        let mut filter = resumed("function add(a, b) { return a + b }");
        let out = filter.push("function add(a, b) { return a + b } and then", 0);
        assert_eq!(out, " and then");
    }

    #[test]
    fn legitimate_short_repeats_are_never_trimmed() {
        // "the " appears all over English prose. Trimming it would delete real
        // text, which is worse than duplicating a resume boundary.
        let mut filter = resumed("and then the end of the sentence");
        assert_eq!(filter.push("the next part", 0), "the next part");
    }

    #[test]
    fn a_diverging_first_delta_is_released_untouched() {
        let mut filter = resumed("previously emitted text goes here");
        assert_eq!(
            filter.push("completely new words", 0),
            "completely new words"
        );
    }

    #[test]
    fn chinese_repeats_are_matched_on_character_boundaries() {
        // Nine bytes, three characters: a byte-only threshold would accept a
        // two-character repeat as a restart.
        let mut filter = resumed("这是已经输出过的中文内容");
        assert_eq!(filter.push("这是已经", 0), "");
        let out = filter.push("输出过的中文内容后面继续写", 100);
        assert_eq!(out, "后面继续写");
    }

    #[test]
    fn a_two_character_chinese_repeat_is_not_a_restart() {
        // Six bytes is under the byte floor and two characters is under the
        // character floor, so this must survive untouched.
        let mut filter = resumed("哈哈这里是一段结尾");
        assert_eq!(filter.push("哈哈", 0), "哈哈");
    }

    #[test]
    fn markdown_fences_and_code_are_deduplicated() {
        let tail = "```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n";
        let mut filter = resumed(tail);
        let out = filter.push(&(tail.to_string() + "然后是说明文字"), 0);
        assert_eq!(out, "然后是说明文字");
    }

    #[test]
    fn a_repeat_longer_than_the_window_is_capped() {
        // The haystack is capped at RESUME_OVERLAP_LIMIT, so a longer repeat can
        // only be matched up to the window; the rest is emitted, never lost.
        let long_tail = "x".repeat(RESUME_OVERLAP_LIMIT + 50);
        let mut filter = resumed(&long_tail);
        let out = filter.push(&long_tail, 0);
        // Only the last RESUME_OVERLAP_LIMIT bytes are inside the window, so the
        // excess is emitted rather than guessed away. Over-emitting is the safe
        // direction; deleting real text is not.
        assert_eq!(out, "x".repeat(50));
        assert_eq!(filter.flush(), "");
    }

    #[test]
    fn a_held_repeat_is_released_when_the_hold_expires() {
        let mut filter = resumed("the quick brown fox jumps over the lazy dog");
        assert_eq!(filter.push("the quick ", 0), "");
        // Still a prefix, so it keeps holding until the deadline.
        assert_eq!(filter.push("brown ", RESUME_HOLD_MS - 1), "");
        let out = filter.push("fox", RESUME_HOLD_MS);
        // Held text was a duplicate of the tail, so the deadline drops it.
        assert_eq!(out, "");
    }

    #[test]
    fn flushing_an_undecided_filter_never_drops_unique_text() {
        let mut filter = resumed("previous output ends here");
        assert_eq!(
            filter.push("completely different", 0),
            "completely different"
        );
        assert_eq!(filter.flush(), "");
    }

    #[test]
    fn flushing_a_held_repeat_removes_it() {
        let mut filter = resumed("the quick brown fox");
        assert_eq!(filter.push("the quick ", 0), "");
        // The stream ends while the filter is still deciding.
        assert_eq!(filter.flush(), "");
    }
}
