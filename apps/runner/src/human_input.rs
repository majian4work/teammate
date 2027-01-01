//! Human vs. Teammate-internal PTY input tracking for the idle wakeup guard.
//!
//! The runner outlives `tmated` restarts, so it is the durable place to remember when a human
//! last typed and whether an unsubmitted draft may be sitting in the agent's input box.

use std::time::{Duration, Instant};

use tmate_protocol::{HumanIdleGuard, HumanInputStatus};

/// Longest CSI parameter string worth remembering (`200` / `201` for bracketed paste).
const CSI_PARAMS_CAP: usize = 8;
/// Bracketed paste end marker.
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscState {
    Ground,
    Esc,
    /// Inside `ESC [`; ends on a final byte.
    Csi,
    /// Inside `ESC ]` / `ESC P` etc.; ends on BEL or ST.
    Str,
    StrEsc,
    /// `ESC O x` / `ESC N x`: one more byte.
    Single,
    /// Raw payload bytes of a legacy X10 mouse report (`ESC [ M b x y`) still to skip.
    MousePayload(u8),
}

/// Tracks human typing. A draft becomes dirty on any human byte that may edit the input line
/// and clean on submit (CR/LF) or discard (Ctrl-C / Ctrl-U / Ctrl-D). Escape sequences (arrow
/// keys, focus and mouse reports) count as activity but never as draft text. Everything inside
/// a bracketed paste (`ESC [200~` … `ESC [201~`) is draft text, including newlines, control
/// bytes and escape sequences: the application inserts a paste, it never submits or discards
/// because of it. Paste bodies are only scanned for the end marker, never parsed.
#[derive(Debug)]
pub struct HumanInputTracker {
    started: Instant,
    last_human: Option<Instant>,
    last_any: Option<Instant>,
    human_draft: bool,
    /// Teammate typed text that was never submitted (e.g. a nudge whose Enter was refused).
    internal_draft: bool,
    esc: EscState,
    csi_params: Vec<u8>,
    in_paste: bool,
    /// Bytes of [`PASTE_END`] matched so far inside a paste (the marker may span writes).
    paste_end_matched: usize,
    /// PTY writes of any origin so far (see `HumanInputStatus::write_seq`).
    write_seq: u64,
    /// Token of the latest token-carrying write if it landed in full (see
    /// `HumanInputStatus::last_write_token`).
    last_write_token: Option<u64>,
}

impl HumanInputTracker {
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            last_human: None,
            last_any: None,
            human_draft: false,
            internal_draft: false,
            esc: EscState::Ground,
            csi_params: Vec::with_capacity(CSI_PARAMS_CAP),
            in_paste: false,
            paste_end_matched: 0,
            write_seq: 0,
            last_write_token: None,
        }
    }

    #[cfg(test)]
    pub fn record(&mut self, data: &[u8], internal: bool, now: Instant) {
        self.record_write(data, internal, None, true, now);
    }

    /// Record a PTY write of `data` (the bytes that actually reached the PTY, possibly a prefix
    /// of the request when `full` is false). A write carrying `token` replaces the reported
    /// token: with it when the write landed in full, with none otherwise; a write without a
    /// token leaves it alone.
    pub fn record_write(
        &mut self,
        data: &[u8],
        internal: bool,
        token: Option<u64>,
        full: bool,
        now: Instant,
    ) {
        if data.is_empty() {
            return;
        }
        self.last_any = Some(now);
        self.write_seq += 1;
        if token.is_some() {
            self.last_write_token = token.filter(|_| full);
        }
        if internal {
            // Teammate writes whole units: a submit or discard control, or text to submit next.
            self.internal_draft = !matches!(data.last(), Some(b'\r' | b'\n' | 0x03 | 0x15 | 0x04));
            return;
        }
        self.last_human = Some(now);
        for &b in data {
            self.feed_human_byte(b);
        }
    }

    /// `Some(status)` when `guard` refuses a write right now (checked under the PTY writer lock,
    /// so no human keystroke can slip in between the check and the write).
    pub fn refuse(&self, guard: &HumanIdleGuard, now: Instant) -> Option<HumanInputStatus> {
        let st = self.status(now);
        let refused = st.human_idle_ms < guard.require_human_idle_ms
            || (guard.require_clean_draft && self.human_draft)
            || guard
                .expected_write_seq
                .is_some_and(|seq| seq != self.write_seq);
        refused.then_some(st)
    }

    fn clear_draft(&mut self) {
        self.human_draft = false;
        self.internal_draft = false;
    }

    fn feed_human_byte(&mut self, b: u8) {
        if self.in_paste {
            self.feed_paste_byte(b);
            return;
        }
        match self.esc {
            EscState::Ground => match b {
                0x1b => self.esc = EscState::Esc,
                b'\r' | b'\n' | 0x03 | 0x15 | 0x04 => self.clear_draft(),
                _ => self.human_draft = true,
            },
            EscState::Esc => {
                self.esc = match b {
                    b'[' => {
                        self.csi_params.clear();
                        EscState::Csi
                    }
                    b']' | b'P' | b'_' | b'^' | b'X' => EscState::Str,
                    b'O' | b'N' => EscState::Single,
                    _ => EscState::Ground,
                }
            }
            EscState::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    self.esc = EscState::Ground;
                    match (b, self.csi_params.as_slice()) {
                        (b'~', b"200") => {
                            self.in_paste = true;
                            self.paste_end_matched = 0;
                        }
                        // Legacy X10 mouse: three raw bytes follow that are not text.
                        (b'M', []) => self.esc = EscState::MousePayload(3),
                        _ => {}
                    }
                } else if self.csi_params.len() < CSI_PARAMS_CAP {
                    self.csi_params.push(b);
                }
            }
            EscState::Str => match b {
                0x07 => self.esc = EscState::Ground,
                0x1b => self.esc = EscState::StrEsc,
                _ => {}
            },
            EscState::StrEsc => {
                self.esc = if b == b'\\' {
                    EscState::Ground
                } else {
                    EscState::Str
                }
            }
            EscState::Single => self.esc = EscState::Ground,
            EscState::MousePayload(left) => {
                self.esc = if left > 1 {
                    EscState::MousePayload(left - 1)
                } else {
                    EscState::Ground
                };
            }
        }
    }

    /// Inside a paste every byte is content until the exact end marker: a byte that breaks a
    /// partial marker makes the paste non-empty, and an `ESC` re-anchors the match so
    /// `ESC ESC [201~` still ends the paste.
    fn feed_paste_byte(&mut self, b: u8) {
        if b == PASTE_END[self.paste_end_matched] {
            self.paste_end_matched += 1;
            if self.paste_end_matched == PASTE_END.len() {
                self.in_paste = false;
                self.paste_end_matched = 0;
            }
            return;
        }
        self.human_draft = true;
        self.paste_end_matched = usize::from(b == PASTE_END[0]);
    }

    pub fn status(&self, now: Instant) -> HumanInputStatus {
        let since = |t: Option<Instant>| {
            let ms = now
                .saturating_duration_since(t.unwrap_or(self.started))
                .min(Duration::from_millis(u64::MAX))
                .as_millis();
            u64::try_from(ms).unwrap_or(u64::MAX)
        };
        HumanInputStatus {
            human_idle_ms: since(self.last_human),
            input_idle_ms: since(self.last_any),
            draft_dirty: self.human_draft || self.internal_draft,
            write_seq: self.write_seq,
            last_write_token: self.last_write_token,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn human_typing_marks_draft_until_submit_or_discard() {
        let t0 = Instant::now();
        let mut tr = HumanInputTracker::new(t0);
        tr.record(b"half a thought", false, at(t0, 1));
        let st = tr.status(at(t0, 61));
        assert!(st.draft_dirty);
        assert_eq!(st.human_idle_ms, 60_000);

        tr.record(b"\r", false, at(t0, 62));
        assert!(
            !tr.status(at(t0, 62)).draft_dirty,
            "Enter submits the draft"
        );

        for discard in [&b"x\x03"[..], b"x\x15", b"x\x04", b"paste\nnext\r"] {
            tr.record(discard, false, at(t0, 63));
            assert!(!tr.status(at(t0, 63)).draft_dirty, "{discard:?}");
        }
        tr.record(b"a\rb", false, at(t0, 64));
        assert!(
            tr.status(at(t0, 64)).draft_dirty,
            "text after Enter is a new draft"
        );
    }

    #[test]
    fn internal_writes_never_count_as_human_activity() {
        let t0 = Instant::now();
        let mut tr = HumanInputTracker::new(t0);
        tr.record(b"dispatch payload", true, at(t0, 29));
        tr.record(b"\r", true, at(t0, 30));
        let st = tr.status(at(t0, 90));
        assert!(!st.draft_dirty);
        assert_eq!(st.human_idle_ms, 90_000, "idle since runner start");
        assert_eq!(st.input_idle_ms, 60_000);
    }

    #[test]
    fn escape_sequences_are_activity_but_not_draft_text() {
        let t0 = Instant::now();
        let mut tr = HumanInputTracker::new(t0);
        // Arrow up, focus-in, SS3 F1, mouse SGR report, OSC reply with ST, split across writes.
        for chunk in [
            &b"\x1b[A"[..],
            b"\x1b[I",
            b"\x1bOP",
            b"\x1b[<0;10;5M",
            b"\x1b]11;rgb:0/0/0\x1b\\",
            b"\x1b[",
            b"B",
        ] {
            tr.record(chunk, false, at(t0, 5));
        }
        let st = tr.status(at(t0, 5));
        assert!(!st.draft_dirty);
        assert_eq!(st.human_idle_ms, 0);
        // Bracketed paste content is a draft.
        tr.record(b"\x1b[200~pasted\x1b[201~", false, at(t0, 6));
        assert!(tr.status(at(t0, 6)).draft_dirty);
    }

    #[test]
    fn bracketed_paste_content_is_a_draft_even_with_newlines_and_controls() {
        let t0 = Instant::now();
        // Trailing LF, CRLF, Ctrl-U/C/D inside the paste never submit or discard it; split
        // across writes at awkward points.
        for chunks in [
            &[&b"\x1b[200~line\n\x1b[201~"[..]][..],
            &[b"\x1b[200~a\r\n", b"\x1b[201~"],
            &[b"\x1b[20", b"0~x\x15\x03\x04\x1b[2", b"01~"],
            &[b"\x1b[200~\x1b[Ax\x1b[201~"],
        ] {
            let mut tr = HumanInputTracker::new(t0);
            for c in chunks {
                tr.record(c, false, at(t0, 1));
            }
            assert!(tr.status(at(t0, 90)).draft_dirty, "{chunks:?}");
            // Outside the paste, Enter submits as usual.
            tr.record(b"\r", false, at(t0, 2));
            assert!(!tr.status(at(t0, 2)).draft_dirty, "{chunks:?}");
        }
        // An ESC sequence inside the paste is pasted text.
        let mut tr = HumanInputTracker::new(t0);
        tr.record(b"\x1b[200~\x1b[A\x1b[201~", false, at(t0, 1));
        assert!(tr.status(at(t0, 1)).draft_dirty);
    }

    #[test]
    fn paste_bodies_are_never_parsed_as_sequences() {
        let t0 = Instant::now();
        // Pastes holding only OSC / X10 / CSI bytes are still non-empty drafts; an empty paste
        // is not. Split across writes, including inside the end marker.
        for (chunks, dirty) in [
            (&[&b"\x1b[200~\x1b]11;x\x07\x1b[201~"[..]][..], true),
            (&[b"\x1b[200~\x1b[M", b"abc\x1b[201~"], true),
            (&[b"\x1b[200~\x1b[<0;1;1M\x1b[20", b"1~"], true),
            (&[b"\x1b[200~\x1b[201~"], false),
            (&[b"\x1b[200~\x1b[2", b"01~"], false),
        ] {
            let mut tr = HumanInputTracker::new(t0);
            for c in chunks {
                tr.record(c, false, at(t0, 1));
            }
            assert_eq!(tr.status(at(t0, 90)).draft_dirty, dirty, "{chunks:?}");
            assert!(!tr.in_paste, "{chunks:?}");
        }
    }

    #[test]
    fn a_stray_esc_never_swallows_the_paste_end_marker() {
        let t0 = Instant::now();
        for chunks in [
            &[&b"\x1b[200~x\x1b"[..], b"\x1b[201~"][..],
            &[b"\x1b[200~x\x1b\x1b[201~"],
            &[b"\x1b[200~x\x1b[20\x1b[201~"],
            &[b"\x1b[200~x\x1b[", b"\x1b", b"[201~"],
        ] {
            let mut tr = HumanInputTracker::new(t0);
            for c in chunks {
                tr.record(c, false, at(t0, 1));
            }
            assert!(!tr.in_paste, "{chunks:?}: the paste ended");
            assert!(tr.status(at(t0, 1)).draft_dirty, "{chunks:?}");
            tr.record(b"\r", false, at(t0, 2));
            assert!(
                !tr.status(at(t0, 2)).draft_dirty,
                "{chunks:?}: a later Enter submits"
            );
        }
    }

    #[test]
    fn expected_write_seq_refuses_after_any_interleaved_write() {
        let t0 = Instant::now();
        let mut tr = HumanInputTracker::new(t0);
        assert_eq!(tr.status(t0).write_seq, 0);
        tr.record(b"nudge", true, at(t0, 61));
        let seq = tr.status(at(t0, 61)).write_seq;
        assert_eq!(seq, 1);
        let enter = HumanIdleGuard {
            require_human_idle_ms: 60_000,
            require_clean_draft: true,
            expected_write_seq: Some(seq),
        };
        assert!(tr.refuse(&enter, at(t0, 61)).is_none());
        // Another Teammate write (e.g. a dispatch payload) lands between text and Enter.
        tr.record(b"dispatch payload", true, at(t0, 61));
        let refused = tr
            .refuse(&enter, at(t0, 61))
            .expect("interleaved internal write");
        assert_eq!(refused.write_seq, 2);
        // Empty writes never reach the PTY and do not count.
        tr.record(b"", false, at(t0, 62));
        assert_eq!(tr.status(at(t0, 62)).write_seq, 2);
    }

    #[test]
    fn legacy_x10_mouse_reports_are_not_draft_text() {
        let t0 = Instant::now();
        let mut tr = HumanInputTracker::new(t0);
        // `ESC [ M cb cx cy` as `tmate-term` encodes it (press, release, wheel), split mid-report.
        for chunk in [
            &[0x1b, b'[', b'M', 32, 33 + 9, 33 + 4][..],
            &[0x1b, b'['],
            &[b'M', 35, 200],
            &[255],
            &[0x1b, b'[', b'M', 96, b'a', b'\r'],
        ] {
            tr.record(chunk, false, at(t0, 1));
            assert!(!tr.status(at(t0, 1)).draft_dirty, "{chunk:?}");
        }
        tr.record(b"k", false, at(t0, 2));
        assert!(
            tr.status(at(t0, 2)).draft_dirty,
            "typing after the report counts"
        );
    }

    #[test]
    fn unsubmitted_internal_text_is_a_draft_until_submitted_or_discarded() {
        let t0 = Instant::now();
        let guard = HumanIdleGuard {
            require_human_idle_ms: 60_000,
            require_clean_draft: true,
            expected_write_seq: None,
        };
        let mut tr = HumanInputTracker::new(t0);
        tr.record(b"nudge", true, at(t0, 61));
        assert!(
            tr.status(at(t0, 62)).draft_dirty,
            "the nudge text sits unsent"
        );
        assert!(
            tr.refuse(&guard, at(t0, 62)).is_none(),
            "its own Enter is allowed"
        );
        tr.record(b"\r", true, at(t0, 62));
        assert!(!tr.status(at(t0, 62)).draft_dirty);

        // Human Ctrl-U discards a stranded nudge.
        tr.record(b"nudge", true, at(t0, 63));
        tr.record(&[0x15], false, at(t0, 64));
        assert!(!tr.status(at(t0, 64)).draft_dirty);
        assert!(
            tr.refuse(&guard, at(t0, 100)).is_some(),
            "human key 36 s ago"
        );
        assert!(tr.refuse(&guard, at(t0, 124)).is_none());
    }
}
