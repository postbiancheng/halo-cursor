//! Recovery policy: what one finished attempt means for the whole generation.
//!
//! Split out of chat.rs under requirement 8.1. The stream module decides how an
//! attempt ended; this module decides what the forward loop does next and how the
//! caller is told about it. It holds no stream state of its own.

use super::{
    codes, config, diagnostics,
    stream::{
        decide_end, AttemptState, ConversationState, EndDecision, RecoveryState, StreamEnd,
        Timeouts, ToolCallState, UsageState,
    },
};
use agent2api_wasm_sdk::Error;

/// One attempt's outcome, expressed in the typed vocabulary of `super::stream`.
pub(crate) enum AttemptEnd {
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

/// Host reqwest/rustls cuts that Magpie (Node fetch) does not see on the same API.
pub(crate) fn is_resumable_transport_cut(error: &Error) -> bool {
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

/// Requirement 9.1: an unverified JWT `exp` cannot decide whether a credential
/// is valid, so the upstream 401 is what triggers a refresh. The retry is still
/// bounded: only before the first byte reached the caller (otherwise the reply
/// would restart mid-stream), only once per generation, and never after a
/// continuation (the transcript has already been folded back).
pub(crate) fn may_refresh_on_401(
    error: &Error,
    head_sent: bool,
    refreshed: bool,
    recovery: &RecoveryState,
) -> bool {
    error.status == Some(401) && !head_sent && !refreshed && recovery.continues == 0
}

/// Appends a one-off diagnostic note (for example the Max Mode switch) to an
/// error so the caller can see what the plugin did on its behalf.
pub(crate) fn with_note(mut error: Error, note: Option<&str>) -> Error {
    if let Some(note) = note {
        error.message = format!("{}；{note}", error.message);
    }
    error
}

pub(crate) fn partial_stream_error(recovery: &RecoveryState, timeouts: &Timeouts) -> Error {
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
    // A long reply can need more continuations than the default, because the
    // upstream may end a connection before the generation is done. That is not
    // a fixed upstream lifetime: the historical "roughly 30 s" wording came
    // from a local egress fault (C-11, resolved 2026-12-07), not from Cursor.
    // So the advice names the setting without claiming any particular duration.
    // When the budget is what stopped the reply, say which setting raises it: a
    // caller that only sees "已续写 2 次" cannot tell whether the plugin gave up
    // too early. The no-progress gate and the caller cap are different stops and
    // need different advice: "raise maxStreamContinues" is useless when the loop
    // stopped because the last two continuations added nothing.
    let stalled = if recovery.stalled_out() {
        format!(
            "；连续 {} 次续写都没有向调用方交付任何新内容，已按“连续零新增内容”检测提前结束（与 maxStreamContinues 上限无关）。可能的原因包括：上游反复输出已交付过的内容、上游返回空回复、上游连接在写出任何内容前中断",
            recovery.stalled
        )
    } else {
        String::new()
    };
    let advice = if !recovery.budget_exhausted
        && recovery.continues >= timeouts.max_continues
        && timeouts.max_continues < config::MAX_STREAM_CONTINUES_LIMIT
    {
        format!(
            "；长回复可能需要的续接次数超过当前上限，可在插件设置中把 maxStreamContinues 调到上限 {} 后重试",
            config::MAX_STREAM_CONTINUES_LIMIT
        )
    } else {
        String::new()
    };
    Error::http(
        502,
        format!(
            "Cursor 流已输出后中断：已续写 {} 次（配置上限 {} 次）{detail}{budget}{stalled}{advice}",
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
pub(crate) fn decide_tracked(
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
pub(crate) fn outcome(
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

pub(crate) fn decision_error(
    decision: EndDecision,
    recovery: &RecoveryState,
    timeouts: &Timeouts,
) -> Error {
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
