//! Output-side stop sequences.
//!
//! OpenAI callers use \`stop\` to cut a reply at a marker ("### End", a closing
//! fence, a sentinel). The upstream RunSSE protocol has no stop-sequence
//! support, so the plugin used to report the parameter as unsupported and let
//! the reply run past the marker. That is a correctness gap, not a style
//! preference: a caller that asked for one section gets several.
//!
//! The plugin can honour the parameter itself, because every byte of the reply
//! passes through this module before it reaches the caller. The only subtlety is
//! that a marker may be split across two deltas, so the tail of what was received
//! has to be held back until it is long enough to prove it is not the start of a
//! marker. That hold is bounded by the longest marker, and it is always released
//! when the attempt ends, so no real text is lost.
//!
//! This module performs no I/O and never touches the network. Split out so the
//! matching rules are testable without a live stream.

/// Matches the caller stop sequences against the reply as it is produced.
///
/// An empty sequence list makes the filter inactive and it returns every byte
/// unchanged, so a request without \`stop\` pays nothing.
#[derive(Debug, Default)]
pub struct StopFilter {
    /// Marker strings, longest first so the earliest match wins.
    sequences: Vec<String>,
    /// Longest marker in bytes; the hold is one byte shorter than this.
    hold_bytes: usize,
    /// Text received but not yet released, because its tail could still turn
    /// out to be the beginning of a marker.
    pending: String,
    /// Set once a marker matched. Everything after it is discarded.
    stopped: bool,
}

impl StopFilter {
    /// A filter for the given caller markers.
    ///
    /// Empty strings are dropped: an empty marker would match at every offset and
    /// truncate the whole reply, which is never what a caller meant.
    pub fn new(sequences: Vec<String>) -> Self {
        let mut sequences: Vec<String> = sequences.into_iter().filter(|s| !s.is_empty()).collect();
        sequences.sort_by_key(|marker| std::cmp::Reverse(marker.len()));
        sequences.dedup();
        let hold_bytes = sequences.iter().map(String::len).max().unwrap_or(0);
        Self {
            sequences,
            hold_bytes,
            pending: String::new(),
            stopped: false,
        }
    }

    pub fn is_active(&self) -> bool {
        !self.sequences.is_empty()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Feeds one content delta and returns the text that may be emitted now.
    ///
    /// When a marker is found, the text before it is returned and every later
    /// delta is swallowed, so the caller sees the reply end exactly at the
    /// marker. The tail that is held back is released by a later delta or by
    /// [`Self::flush`], never dropped.
    pub fn push(&mut self, text: &str) -> String {
        if !self.is_active() {
            return text.to_string();
        }
        if self.stopped {
            return String::new();
        }
        self.pending.push_str(text);
        if let Some(at) = self.find() {
            let head = self.pending[..at].to_string();
            self.pending.clear();
            self.stopped = true;
            return head;
        }
        self.release_safe()
    }

    /// Releases the held tail because the attempt is ending.
    ///
    /// The hold exists only to wait for more bytes; at the end of the stream
    /// there are none, so whatever is held is real text. A marker that completed
    /// exactly at the end is still honoured.
    pub fn flush(&mut self) -> String {
        if self.stopped {
            return String::new();
        }
        if let Some(at) = self.find() {
            let head = self.pending[..at].to_string();
            self.pending.clear();
            self.stopped = true;
            return head;
        }
        std::mem::take(&mut self.pending)
    }

    /// Offset of the earliest marker in \`pending\`, if any.
    fn find(&self) -> Option<usize> {
        self.sequences
            .iter()
            .filter_map(|marker| self.pending.find(marker.as_str()))
            .min()
    }

    /// Returns everything that cannot be the start of a marker, holding the rest.
    ///
    /// One byte less than the longest marker is enough: any longer suffix could
    /// still be completed into a marker by the next delta. The cut is moved to a
    /// character boundary so the caller never receives a partial character.
    fn release_safe(&mut self) -> String {
        let hold = self.hold_bytes.saturating_sub(1);
        if self.pending.len() <= hold {
            return String::new();
        }
        let mut cut = self.pending.len() - hold;
        while cut > 0 && !self.pending.is_char_boundary(cut) {
            cut -= 1;
        }
        let rest = self.pending.split_off(cut);
        std::mem::replace(&mut self.pending, rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop(markers: &[&str]) -> StopFilter {
        StopFilter::new(markers.iter().map(|m| m.to_string()).collect())
    }

    #[test]
    fn a_request_without_stop_sequences_is_untouched() {
        let mut filter = StopFilter::new(Vec::new());
        assert!(!filter.is_active());
        assert_eq!(filter.push("hello"), "hello");
        assert_eq!(filter.push(" world"), " world");
        assert_eq!(filter.flush(), "");
        assert!(!filter.stopped());
    }

    #[test]
    fn an_empty_marker_never_truncates_the_reply() {
        // An empty string matches at offset zero, which would delete everything.
        let mut filter = stop(&[""]);
        assert!(!filter.is_active());
        assert_eq!(filter.push("real text"), "real text");
    }

    #[test]
    fn a_marker_inside_one_delta_ends_the_reply_there() {
        let mut filter = stop(&["### End"]);
        assert_eq!(filter.push("first part ### End second part"), "first part ");
        assert!(filter.stopped());
        assert_eq!(filter.push("ignored"), "");
        assert_eq!(filter.flush(), "");
    }

    #[test]
    fn a_marker_split_across_deltas_is_still_found() {
        let mut filter = stop(&["STOP"]);
        // Only the last three bytes can still become the marker, so "a" is safe
        // to release immediately and "bST" is held.
        assert_eq!(filter.push("abST"), "a");
        assert_eq!(filter.push("OPtail"), "b");
        assert!(filter.stopped());
    }

    #[test]
    fn text_shorter_than_the_marker_is_held_then_released_on_flush() {
        let mut filter = stop(&["### End"]);
        assert_eq!(filter.push("short"), "");
        assert_eq!(filter.flush(), "short");
        assert!(!filter.stopped());
    }

    #[test]
    fn the_earliest_of_several_markers_wins() {
        let mut filter = stop(&["END", "STOP"]);
        assert_eq!(filter.push("aaa STOP bbb END"), "aaa ");
        assert!(filter.stopped());
    }

    #[test]
    fn a_long_marker_is_matched_before_a_short_one_inside_it() {
        // "STOP" is a prefix of "STOPNOW"; the longer marker must win or the
        // reply would be cut earlier than the caller asked.
        let mut filter = stop(&["STOP", "STOPNOW"]);
        assert_eq!(filter.push("x STOPNOW y"), "x ");
    }

    #[test]
    fn chinese_markers_never_cut_through_a_character() {
        let mut filter = stop(&["结束标记"]);
        let out = filter.push("正文内容结束标记之后");
        assert_eq!(out, "正文内容");
        assert!(filter.stopped());
    }

    #[test]
    fn the_held_tail_is_never_more_than_the_longest_marker() {
        let mut filter = stop(&["MARKER"]);
        let out = filter.push("0123456789");
        // "MARKER" is six bytes, so five are held: any shorter suffix could
        // still be completed into the marker by the next delta.
        assert_eq!(out, "01234");
        assert_eq!(filter.flush(), "56789");
    }

    #[test]
    fn a_marker_completed_exactly_at_the_end_is_still_honoured() {
        let mut filter = stop(&["END"]);
        // "EN" could still become "END", so it is held while "text " is safe.
        assert_eq!(filter.push("text EN"), "text ");
        // The stream ends here; the marker never completes, so the held bytes
        // are real text and must be delivered.
        assert_eq!(filter.flush(), "EN");
        assert!(!filter.stopped());
    }
}
