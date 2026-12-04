//! Resume-output deduplication for a continued generation.
//!
//! A continuation is a new upstream generation that was handed the text emitted
//! so far, so it often restarts a few words or a whole sentence inside text the
//! caller already has. Dropping that repeat is the difference between a resume
//! that looks seamless and one that visibly stutters.
//!
//! The hard part is that the repeat does not arrive in one delta: the first
//! delta after a continuation may be a prefix of the repeat, and only later
//! deltas complete it. Comparing once, against the first delta only, misses
//! exactly those cases, which is why the filter tracks candidate start offsets
//! and narrows them as text arrives.
//!
//! Split out of stream.rs under requirement 8.1: this is output shaping, not
//! stream state. It performs no I/O and never touches the network.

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
    /// Bytes discarded as a confirmed repeat, for reporting only. Requirement 1
    /// asks for a bounded filter that never eats real output; a non-zero counter
    /// here is the evidence that the filter actually acted, and a report can
    /// compare it against the delivered length instead of trusting the filter.
    dropped: usize,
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
            self.dropped = self.dropped.saturating_add(self.pending.len());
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
            self.dropped = self.dropped.saturating_add(self.pending.len());
            self.release();
            String::new()
        }
    }

    /// Bytes the filter discarded as a confirmed repeat.
    ///
    /// Reporting only: it lets a test or a report compare "bytes dropped" with
    /// "bytes delivered" instead of taking the filter's word for it.
    pub fn dropped(&self) -> usize {
        self.dropped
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
        self.dropped = self.dropped.saturating_add(at);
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_dropped_counter_matches_what_was_removed() {
        // The counter exists so a report can compare bytes dropped against bytes
        // delivered instead of trusting the filter. It must equal the repeat
        // length, no more and no less.
        let mut filter = resumed("the quick brown fox jumps over the lazy dog");
        assert_eq!(filter.push("the quick brown fox ", 0), "");
        assert_eq!(filter.push("jumps over the lazy dog tail", 100), " tail");
        assert_eq!(
            filter.dropped(),
            "the quick brown fox jumps over the lazy dog".len()
        );
    }

    #[test]
    fn a_released_non_repeat_drops_nothing() {
        // The safe direction: when the filter cannot confirm a repeat it releases
        // everything and reports zero dropped bytes.
        let mut filter = resumed("previously emitted text goes here");
        assert_eq!(filter.push("brand new words", 0), "brand new words");
        assert_eq!(filter.dropped(), 0);
    }

    #[test]
    fn flushing_a_held_repeat_removes_it() {
        let mut filter = resumed("the quick brown fox");
        assert_eq!(filter.push("the quick ", 0), "");
        // The stream ends while the filter is still deciding.
        assert_eq!(filter.flush(), "");
    }

    #[test]
    fn an_attempt_that_ends_while_holding_counts_the_dropped_bytes() {
        // Everything the filter holds is, by construction, a prefix of an
        // already-delivered tail: push() releases whatever diverges. So an
        // attempt that dies mid-decision loses no unique text. What it did lose
        // was the accounting: the attempt-end path used to discard the held
        // buffer without settling it, so the report under-counted what the
        // filter removed. Settling first makes the counter agree with the bytes
        // that never reached the caller.
        let mut filter = resumed("the quick brown fox jumps over the lazy dog");
        assert_eq!(filter.push("the quick brown", 0), "");
        assert_eq!(filter.dropped(), 0);
        let released = filter.flush();
        assert_eq!(released, "");
        assert_eq!(filter.dropped(), "the quick brown".len());
        assert!(!filter.is_active());
    }
}
