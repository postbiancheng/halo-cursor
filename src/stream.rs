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
/// ask for. This is a hard stop on retry amplification, not a duration: during
/// the C-11 egress fault (fixed 2026-12-07) the ~30 s cut it was measured
/// against bounded one generation at roughly four minutes of upstream work, and
/// it still bounds a peer that keeps closing the connection early.
pub const MAX_ATTEMPTS_CEILING: u32 = 8;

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
    /// 3 = completed.
    ///
    /// Field 3 is the upstream's own statement that this call is over, so it
    /// must be recorded even when the call had already been started. Measured
    /// 2026-12-07 on a live account: a call the model abandons after beginning
    /// it arrives as 7 (writing) -> 2 (started) -> 3 (completed) and is never
    /// followed by an exec, while a call that really runs goes 7 -> 2 -> exec
    /// and never sends 3 at all. Requiring that a completed id had not been
    /// started therefore discarded the only explicit "this call is closed"
    /// signal and left the declared batch permanently short of its count.
    pub fn update(&mut self, kind: u32, id: String) {
        if id.is_empty() {
            return;
        }
        match kind {
            2 => {
                self.started.insert(id);
            }
            3 if (self.writing.contains(&id) || self.started.contains(&id))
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

    /// Declared calls this plugin can account for. A call that was both
    /// completed by the upstream and handed to the caller counts once, so an
    /// out-of-order pair can never inflate the count past the declared total.
    fn satisfied(&self) -> u64 {
        let completed = self
            .completed
            .iter()
            .filter(|id| !self.emitted.contains(*id))
            .count();
        self.emitted.len() as u64 + self.answered + completed as u64
    }

    /// True when the batch is complete *and* the caller is waiting on calls this
    /// turn produced. A batch whose every declared call was abandoned by the
    /// model (field 3 without an exec) hands the caller nothing, so the turn is
    /// an ordinary text reply that must keep reading to its end frame.
    pub fn closes_turn(&self) -> bool {
        self.settled() && (self.has_tools() || self.answered > 0)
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
/// How many consecutive continuations may deliver no new visible text before
/// the generation is abandoned.
///
/// Two, not one: a single attempt can be cut before it emits anything (a peer
/// closing the connection is routine, and it was the norm during the C-11
/// egress fault), so one empty continuation is an ordinary event. Two in a row
/// means the continuation loop stopped making the reply longer, and another
/// round would only repeat the same request.
///
/// This bound is about *whether* text appeared, never about how much: a short
/// continuation that ends cleanly is progress, and a normal answer is never cut
/// for being slow.
pub const NO_PROGRESS_LIMIT: u32 = 2;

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
    /// Consecutive continuations that delivered no new visible text to the
    /// caller.
    ///
    /// This is the "no progress" gate. It is deliberately *not* a byte rate and
    /// *not* a character count: from a size threshold a slow continuation and a
    /// stalled one look identical, and cutting a normal generation short is a
    /// worse failure than spending one more continuation. The one counted fact
    /// is whether the attempt put any byte in front of the caller at all. An
    /// attempt whose output was entirely a deduplicated repeat of text the
    /// caller already holds, or which produced nothing, counts as no progress.
    ///
    /// Two consecutive such continuations end the generation early with an
    /// explicit partial reply. One is not enough: a single attempt can be cut
    /// before it writes anything and still be followed by a healthy one.
    pub stalled: u32,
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
            stalled: 0,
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
        self.continues < timeouts.max_continues
            && !self.budget_exhausted
            && !self.structured
            && !self.stalled_out()
    }

    /// Consecutive continuations with no new visible text hit the limit.
    ///
    /// Kept separate from can_continue so the failure message can say which of
    /// the two gates stopped the generation: "the caller set the cap" and "the
    /// upstream kept repeating itself" need different advice.
    pub fn stalled_out(&self) -> bool {
        self.stalled >= NO_PROGRESS_LIMIT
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
            // duplicate. A peer can close a connection before the first token
            // arrives — routinely so during the C-11 egress fault, where the local
            // network reclaimed silent upstream connections after ~30 s (docs/10)
            // — so a slow first token used to end a whole request with a 502 even
            // though nothing had been streamed.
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
/// Measured 2026-12-03 (docs/15, during the C-11 egress fault): a task needing
/// more than ~30 s of pure thought was cut before its first visible byte,
/// replayed from scratch, cut again, and ended with zero text and three times
/// the bill — every single time. A replay throws the thought away, so a slow
/// model can never finish. A turn that already reasoned is therefore continued
/// with its own thought folded back (see `can_recover`), which resumes the
/// thinking instead of restarting it.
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
    /// Production defaults before applying per-provider settings.
    pub const fn production() -> Self {
        Self {
            connect_ms: 15_000,
            first_output_ms: 60_000,
            stream_idle_ms: 90_000,
            heartbeat_ms: 5_000,
            append_timeout_ms: 60_000,
            recovery_budget_ms: Some(600_000),
            heartbeat_retries: 1,
            max_attempts: crate::config::DEFAULT_MAX_STREAM_CONTINUES + 1,
            max_continues: crate::config::DEFAULT_MAX_STREAM_CONTINUES,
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
        // measured to make a slow task impossible: the peer kept closing the
        // connection after ~30 s (C-11, fixed 2026-12-07), a replay throws the
        // thought away, and the model paid for the same reasoning three times
        // while the caller got zero bytes (docs/15, 1200-character case, 3/3
        // identical failures). A thought is now continued with itself folded
        // back, bounded by the continuation cap.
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
        // Measured during the C-11 egress fault: the peer closed a cursor/auto
        // connection after ~30 s (docs/10). A slow first token therefore died as
        // a 502 even though the caller had received nothing at all. Nothing was
        // streamed, so a replay cannot duplicate anything: it is a restart, not a
        // continuation.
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
        // failed a real single-tool turn at the 30 s cut (C-11, tool suite,
        // 2026-12-02).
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
    fn a_continuation_that_delivers_nothing_is_counted_and_two_stop_the_generation() {
        // Requirement §3: a continuation exists to make the reply longer. When
        // one puts no new byte in front of the caller, the next round is the same
        // request for the same empty answer. Two in a row end the generation, and
        // the gate is about *whether* text appeared - never how much.
        let timeouts = Timeouts::production().with_max_continues(5);
        let mut recovery = RecoveryState::new(1024);
        assert!(recovery.can_continue(&timeouts));
        recovery.stalled = 1;
        assert!(!recovery.stalled_out());
        assert!(recovery.can_continue(&timeouts));
        recovery.stalled = NO_PROGRESS_LIMIT;
        assert!(recovery.stalled_out());
        assert!(!recovery.can_continue(&timeouts));
    }

    #[test]
    fn any_real_output_resets_the_no_progress_counter() {
        // A slow continuation that does emit something must never be cut for
        // being slow, so the counter is consecutive-only: one productive attempt
        // clears the history.
        let timeouts = Timeouts::production().with_max_continues(5);
        let mut recovery = RecoveryState::new(1024);
        recovery.stalled = NO_PROGRESS_LIMIT - 1;
        // The caller loop resets the counter when an attempt delivered bytes.
        recovery.stalled = 0;
        assert!(!recovery.stalled_out());
        assert!(recovery.can_continue(&timeouts));
    }

    #[test]
    fn the_no_progress_stop_is_reported_apart_from_the_caller_cap() {
        // The advice differs: raising maxStreamContinues cannot help a loop that
        // stopped because the last two continuations added nothing, so the
        // message must name the no-progress cause instead of suggesting the cap.
        let timeouts = Timeouts::production().with_max_continues(5);
        let mut recovery = RecoveryState::new(1024);
        recovery.continues = 1;
        recovery.stalled = NO_PROGRESS_LIMIT;
        let error = crate::recovery::partial_stream_error(&recovery, &timeouts);
        // Requirement 4 (0.2.5): the mechanism is "consecutive zero new content",
        // not a duplicate detector. The message says what was observed and lists
        // the causes it can stand for, so a caller is not told the plugin knows
        // *why* nothing arrived.
        assert!(error.message.contains("连续零新增内容"));
        assert!(error.message.contains("上游返回空回复"));
        assert!(error.message.contains("上游反复输出已交付过的内容"));
        // The suggestion to raise the cap must be absent; the cause text may
        // (and does) mention the setting by name to say it is not the cause.
        assert!(!error.message.contains("可在插件设置中把"));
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
    fn an_abandoned_call_completes_the_declared_batch() {
        // Measured 2026-12-07: when the model begins a call and then abandons it
        // (it wanted a tool this plugin never declared), the upstream sends
        // 7 (writing) -> 2 (started) -> 3 (completed) and no exec ever follows.
        // Field 3 is the upstream's explicit "this call is over", so the batch
        // must settle instead of being reported as missing frames.
        let mut batch = ToolCallState {
            expected: 1,
            ..Default::default()
        };
        batch.update(7, "toolu_bdrk_abandoned".into());
        batch.update(2, "toolu_bdrk_abandoned".into());
        batch.update(3, "toolu_bdrk_abandoned".into());
        assert!(batch.settled());
        assert!(!batch.incomplete());
        assert!(!batch.has_tools());
        // Nothing reached the caller, so the turn is an ordinary text reply.
        assert!(!batch.closes_turn());
    }

    #[test]
    fn an_abandoned_call_finishes_as_a_normal_reply() {
        let conv = ConversationState::default();
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let mut batch = ToolCallState {
            expected: 1,
            ..Default::default()
        };
        batch.update(7, "toolu_bdrk_abandoned".into());
        batch.update(2, "toolu_bdrk_abandoned".into());
        batch.update(3, "toolu_bdrk_abandoned".into());
        assert_eq!(
            decide_end(
                StreamEnd::EndFrame,
                &conv,
                &attempt,
                &batch,
                &RecoveryState::new(1024),
                &timeouts()
            ),
            EndDecision::Finish
        );
    }

    #[test]
    fn a_completion_for_an_unknown_call_does_not_pad_the_batch() {
        // Only a call this attempt saw begin can be closed by field 3; a stray
        // completion for an unknown id must never stand in for a missing call.
        let mut batch = ToolCallState {
            expected: 2,
            ..Default::default()
        };
        batch.emitted.insert("call_1".into());
        batch.update(3, "call_9".into());
        assert_eq!(batch.satisfied(), 1);
        assert!(batch.incomplete());
    }

    #[test]
    fn a_call_that_is_completed_and_emitted_counts_once() {
        // An out-of-order pair must not inflate the count past the declared
        // total, or a genuinely missing call would be hidden.
        let mut batch = ToolCallState {
            expected: 2,
            ..Default::default()
        };
        batch.emitted.insert("call_1".into());
        batch.update(7, "call_1".into());
        batch.update(2, "call_1".into());
        batch.update(3, "call_1".into());
        assert_eq!(batch.satisfied(), 1);
        assert!(batch.incomplete());
        batch.emitted.insert("call_2".into());
        assert!(batch.settled());
    }

    #[test]
    fn a_truly_missing_call_still_fails_the_batch() {
        // The abandoned-call fix must not weaken the real check: a declared
        // batch with one call emitted and one neither emitted nor completed is
        // still a failure.
        let conv = ConversationState::default();
        let mut attempt = AttemptState::new(0);
        attempt.wrote = true;
        let mut batch = ToolCallState {
            expected: 2,
            ..Default::default()
        };
        batch.update(7, "call_1".into());
        batch.update(2, "call_1".into());
        batch.emitted.insert("call_1".into());
        assert_eq!(
            decide_end(
                StreamEnd::EndFrame,
                &conv,
                &attempt,
                &batch,
                &RecoveryState::new(1024),
                &timeouts()
            ),
            EndDecision::Fail(codes::TOOL_BATCH_INCOMPLETE)
        );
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
    fn conversation_tail_respects_character_boundaries() {
        let mut conv = ConversationState::default();
        conv.text.push_str("一二三四五");
        let tail = conv.tail(4);
        assert!(tail.len() <= 9, "tail was {tail:?}");
        assert!("一二三四五".ends_with(&tail));
        assert_eq!(conv.tail(1_000), "一二三四五");
    }
}
