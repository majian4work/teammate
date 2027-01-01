//! Pure decisions for keeping a pane's terminal buffer converged with its runner.
//!
//! Live pushes are applied only while they continue the local byte stream; anything that does
//! not (a gap, an end-offset announcement) asks for one authoritative `ReadTerminal` from our
//! offset, which the runner answers with either the missing bytes or a fresh snapshot. A stream
//! whose end went behind ours restarted on another runner: it is read again from byte 0.

use std::collections::HashMap;
use std::time::Duration;
use tmate_protocol::TerminalChunk;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveChunkAction {
    /// Continues (or overlaps) the local stream, or restarts it from byte 0.
    Apply,
    /// Carries nothing new.
    Ignore,
    /// Cannot be applied in place: read authoritatively from the local offset.
    CatchUp,
    /// An empty frame whose end is behind ours: the stream restarted (runner replaced, pump
    /// reconnected to a new runner) but carries nothing to rebuild the screen from. Read from
    /// byte 0 and replace the cached screen only with that authoritative reply.
    RestartFromZero,
}

pub(crate) fn classify_live_chunk(local_offset: u64, chunk: &TerminalChunk) -> LiveChunkAction {
    let start = chunk.next_offset.saturating_sub(chunk.data.len() as u64);
    let announcement = chunk.data.is_empty()
        && !chunk.exited
        && chunk.total_history_lines.is_none()
        && chunk.history_oldest_seq.is_none()
        && chunk.history_generation.is_none();
    if chunk.next_offset < local_offset {
        if announcement {
            // Reading from our old end would append the new stream's tail to the old screen
            // (or come back empty); the frame itself never wipes the screen.
            return LiveChunkAction::RestartFromZero;
        }
        // A replacement runner's stream from byte 0 resets in place; any other chunk behind us
        // is either stale or from a replaced runner, which only an authoritative read can tell.
        return if start == 0 {
            LiveChunkAction::Apply
        } else {
            LiveChunkAction::CatchUp
        };
    }
    if start > local_offset {
        return LiveChunkAction::CatchUp;
    }
    if announcement && chunk.next_offset == local_offset {
        return LiveChunkAction::Ignore;
    }
    LiveChunkAction::Apply
}

/// Bounded backoff for a visible pane's failed catch-up read: retry a few times, then leave the
/// pane dirty so the next visibility change or output announcement retries it.
pub(crate) fn catchup_retry_delay(failed_attempts: u32) -> Option<Duration> {
    const MAX_RETRIES: u32 = 5;
    (1..=MAX_RETRIES)
        .contains(&failed_attempts)
        .then(|| Duration::from_millis(250 << (failed_attempts - 1)))
}

/// A pane's runner was replaced under the same pane ID (crash restore while hidden, ...): the
/// cached screen belongs to another byte stream and must be rebuilt from the new runner.
pub(crate) fn runner_replaced(prev: Option<&str>, next: Option<&str>) -> bool {
    matches!((prev, next), (Some(a), Some(b)) if a != b)
}

/// One authoritative catch-up read, valid only for the pane generation it was issued under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CatchupTicket {
    pub(crate) pane_id: String,
    generation: u64,
    from_zero: bool,
}

impl CatchupTicket {
    /// Offset to read from: the buffer's end, or 0 when the stream must be confirmed afresh.
    pub(crate) fn read_offset(&self, buffer_offset: u64) -> u64 {
        if self.from_zero { 0 } else { buffer_offset }
    }

    /// The reply is an authoritative read from byte 0 that replaces the cached screen.
    pub(crate) fn replaces_buffer(&self) -> bool {
        self.from_zero
    }
}

/// What a live frame deferred behind an in-flight read asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferredLive {
    Ignore,
    /// Read again from the buffer's end once the in-flight read finishes.
    Rerun,
    /// The stream may have restarted: the in-flight read was voided; read from 0 now.
    RestartFromZero,
    /// A read from 0 is still owed but nothing will issue it (retries ran out, or the rerun was
    /// skipped while hidden): this frame shows the pane is reachable again, so read from 0 now.
    ResumeFromZero,
}

/// One scheduled retry of a failed catch-up read; superseded by any newer request or reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetryTicket {
    pub(crate) pane_id: String,
    generation: u64,
    seq: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CatchupReply {
    /// Issued for a reset, replaced or closed buffer: drop it untouched.
    Stale,
    /// Current: apply the chunk, then read again if `rerun` (live data arrived meanwhile).
    Apply { rerun: bool },
    /// Current but failed: retry after `delay` (bounded), the pane stays dirty either way.
    Failed {
        retry: Option<(Duration, RetryTicket)>,
    },
}

#[derive(Debug, Default)]
struct PaneCatchup {
    generation: u64,
    in_flight: bool,
    needs_rerun: bool,
    /// A live frame restarted the stream from byte 0 behind our end. Only an authoritative read
    /// from 0 can tell a replacement runner from a late frame, so until one succeeds every read
    /// starts at 0 and live frames stay deferred.
    from_zero: bool,
    /// Another restart frame arrived while a read from 0 was in flight: its reply may be the
    /// old runner's screen (a replacement can report the same end), so the next round reads
    /// from 0 again instead of from the reply's end.
    rerun_from_zero: bool,
    failures: u32,
    /// Set only while a backoff timer for this generation is scheduled.
    retry_seq: Option<u64>,
    /// Bytes the runner reported are not on the screen yet: a reply landed while newer frames
    /// were deferred behind it, or a read failed (even once its retries ran out). Only a
    /// successful read with nothing deferred, or a live frame continuing the stream through
    /// `reported_end`, settles it.
    bytes_owed: bool,
    /// Highest end of this generation's stream the runner reported (a gap frame, frames deferred
    /// behind a read): a live frame settles owed bytes only once it advances to this end.
    reported_end: u64,
}

impl PaneCatchup {
    /// A read from 0 is owed, yet no read is in flight and no retry timer will issue one.
    fn owed_read_stalled(&self) -> bool {
        self.from_zero && !self.in_flight && self.retry_seq.is_none()
    }
}

/// Per-pane catch-up lifecycle. Every buffer reset (runner replaced) or removal (pane closed)
/// starts a new generation, which voids in-flight replies and pending retry timers of the old
/// one and lets the new generation read from its own offset immediately. Generations come from
/// one monotonic counter, so a pane re-created after removal never matches an older ticket.
#[derive(Debug, Default)]
pub(crate) struct CatchupTracker {
    panes: HashMap<String, PaneCatchup>,
    next_id: u64,
}

impl CatchupTracker {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn pane(&mut self, pane_id: &str) -> &mut PaneCatchup {
        if !self.panes.contains_key(pane_id) {
            let generation = self.next_id();
            self.panes.insert(
                pane_id.to_string(),
                PaneCatchup {
                    generation,
                    ..PaneCatchup::default()
                },
            );
        }
        self.panes.get_mut(pane_id).expect("inserted above")
    }

    /// Whether a read of the current generation is in flight.
    #[cfg(test)]
    pub(crate) fn in_flight(&self, pane_id: &str) -> bool {
        self.panes.get(pane_id).is_some_and(|p| p.in_flight)
    }

    /// Whether live frames must be deferred: a read is in flight, or a restart awaits its
    /// authoritative read from 0 (so no frame lands on the old screen meanwhile).
    pub(crate) fn defers_live(&self, pane_id: &str) -> bool {
        self.panes
            .get(pane_id)
            .is_some_and(|p| p.in_flight || p.from_zero)
    }

    /// Whether the pane's screen may still lack bytes the runner already reported: a read is in
    /// flight, a read from 0 is owed, or bytes are owed (see `bytes_owed`). A search over the
    /// screen must wait until this clears.
    pub(crate) fn catching_up(&self, pane_id: &str) -> bool {
        self.panes
            .get(pane_id)
            .is_some_and(|p| p.in_flight || p.from_zero || p.bytes_owed)
    }

    /// The runner reported the stream reaches `end` (a frame that could not be applied in place).
    pub(crate) fn note_reported_end(&mut self, pane_id: &str, end: u64) {
        let p = self.pane(pane_id);
        p.reported_end = p.reported_end.max(end);
    }

    /// The daemon announced output through `end`. An in-flight read may have taken its snapshot
    /// before that, so an end past every one reported so far runs it once more afterwards.
    pub(crate) fn note_announced_end(&mut self, pane_id: &str, end: u64) {
        let p = self.pane(pane_id);
        if p.in_flight && end > p.reported_end {
            p.needs_rerun = true;
        }
        p.reported_end = p.reported_end.max(end);
    }

    /// Whether an authoritative reply ending at `end` reaches every end the runner reported.
    pub(crate) fn reply_reaches_reported_end(&self, pane_id: &str, end: u64) -> bool {
        self.panes
            .get(pane_id)
            .is_none_or(|p| end >= p.reported_end)
    }

    /// An authoritative read rebuilt the screen for a stream ending at `end` (it went back behind
    /// the cached end, or replaced it from 0): ends reported for the old stream no longer apply.
    /// The generation stays, so what `finish` decided for this very reply (an owed rerun or
    /// read from 0) still holds.
    pub(crate) fn stream_rebuilt(&mut self, pane_id: &str, end: u64) {
        if let Some(p) = self.panes.get_mut(pane_id) {
            p.reported_end = end;
        }
    }

    /// A live frame continuing the stream was applied (never while reads are deferred), moving
    /// the local end from `from` to `to`. Only bytes that actually advance the screen to every
    /// end the runner reported settle owed bytes, the failure budget and any pending retry timer
    /// of a failed read; a metadata/exit frame or a prefix short of that end settles nothing.
    /// Returns whether the screen is caught up (so the pane is no longer dirty).
    pub(crate) fn caught_up_live(&mut self, pane_id: &str, from: u64, to: u64) -> bool {
        let Some(p) = self.panes.get_mut(pane_id) else {
            return to > from;
        };
        if p.in_flight || p.from_zero || to <= from || to < p.reported_end {
            return false;
        }
        p.bytes_owed = false;
        p.failures = 0;
        p.retry_seq = None;
        true
    }

    /// Classify a live frame deferred by `defers_live`. A frame restarting the stream behind our
    /// end (bytes from 0, or an empty end announcement) voids the in-flight read (issued at the
    /// old stream's offset, so its reply could be appended to the wrong screen or come back empty
    /// at an equal offset) and asks for a read from 0; the frame itself never proves the restart.
    /// While a read from 0 is already owed, a repeated restart frame never voids it: an in-flight
    /// read from 0 runs once more from 0 afterwards and a pending retry timer keeps its backoff;
    /// with neither (retries ran out, or a rerun skipped while hidden) any frame resumes it.
    pub(crate) fn defer_live(
        &mut self,
        pane_id: &str,
        local_offset: u64,
        chunk: &TerminalChunk,
    ) -> DeferredLive {
        let action = classify_live_chunk(local_offset, chunk);
        if action == LiveChunkAction::RestartFromZero
            || (action == LiveChunkAction::Apply && chunk.next_offset < local_offset)
        {
            if let Some(p) = self.panes.get_mut(pane_id)
                && p.from_zero
            {
                if p.in_flight {
                    p.rerun_from_zero = true;
                    return DeferredLive::Ignore;
                }
                return if p.owed_read_stalled() {
                    DeferredLive::ResumeFromZero
                } else {
                    DeferredLive::Ignore
                };
            }
            self.restart_from_zero(pane_id);
            return DeferredLive::RestartFromZero;
        }
        let Some(p) = self.panes.get_mut(pane_id) else {
            return DeferredLive::Ignore;
        };
        p.reported_end = p.reported_end.max(chunk.next_offset);
        if p.in_flight {
            if action == LiveChunkAction::Ignore && !chunk.exited {
                return DeferredLive::Ignore;
            }
            p.needs_rerun = true;
            return DeferredLive::Rerun;
        }
        if p.owed_read_stalled() {
            // Nothing will issue the owed read from 0. Any frame, even one with nothing new,
            // shows the pane is reachable again and resumes it.
            return DeferredLive::ResumeFromZero;
        }
        // The read from 0 has a retry timer pending; it covers this frame.
        DeferredLive::Ignore
    }

    /// The stream restarted behind our end: void the old generation's reads and timers and
    /// read from 0 until a read succeeds.
    pub(crate) fn restart_from_zero(&mut self, pane_id: &str) {
        let generation = self.next_id();
        self.panes.insert(
            pane_id.to_string(),
            PaneCatchup {
                generation,
                from_zero: true,
                ..PaneCatchup::default()
            },
        );
    }

    /// Starts a read, or marks the in-flight one of this generation to run again afterwards.
    /// Any pending retry timer is superseded so it cannot fire into the new round early.
    pub(crate) fn begin(&mut self, pane_id: &str) -> Option<CatchupTicket> {
        let p = self.pane(pane_id);
        if p.in_flight {
            p.needs_rerun = true;
            return None;
        }
        p.in_flight = true;
        p.retry_seq = None;
        Some(CatchupTicket {
            pane_id: pane_id.to_string(),
            generation: p.generation,
            from_zero: p.from_zero,
        })
    }

    pub(crate) fn finish(&mut self, ticket: &CatchupTicket, ok: bool) -> CatchupReply {
        let Some(p) = self.panes.get_mut(&ticket.pane_id) else {
            return CatchupReply::Stale;
        };
        if p.generation != ticket.generation {
            return CatchupReply::Stale;
        }
        p.in_flight = false;
        let rerun = std::mem::take(&mut p.needs_rerun);
        let rerun_from_zero = std::mem::take(&mut p.rerun_from_zero);
        if ok {
            p.failures = 0;
            p.from_zero = rerun_from_zero;
            p.bytes_owed = rerun;
            return CatchupReply::Apply {
                rerun: rerun || rerun_from_zero,
            };
        }
        // New output that arrived while this read was in flight is newer than the failed round:
        // it gets a fresh bounded budget instead of being swallowed by an exhausted one. A
        // repeated restart frame does not (the failed read was already from 0), so a runner
        // that keeps announcing while unreadable still runs out of retries.
        p.bytes_owed = true;
        p.failures = if rerun { 1 } else { p.failures + 1 };
        let Some(delay) = catchup_retry_delay(p.failures) else {
            p.failures = 0;
            return CatchupReply::Failed { retry: None };
        };
        let generation = p.generation;
        let seq = self.next_id();
        let p = self.panes.get_mut(&ticket.pane_id).expect("checked above");
        p.retry_seq = Some(seq);
        CatchupReply::Failed {
            retry: Some((
                delay,
                RetryTicket {
                    pane_id: ticket.pane_id.clone(),
                    generation,
                    seq,
                },
            )),
        }
    }

    /// Whether a retry timer still belongs to the pane's latest failed read.
    pub(crate) fn retry_due(&mut self, ticket: &RetryTicket) -> bool {
        match self.panes.get_mut(&ticket.pane_id) {
            Some(p) if p.generation == ticket.generation && p.retry_seq == Some(ticket.seq) => {
                p.retry_seq = None;
                true
            }
            _ => false,
        }
    }

    /// The buffer was reset for another byte stream: void the old generation's reads and timers.
    pub(crate) fn reset(&mut self, pane_id: &str) {
        let generation = self.next_id();
        self.panes.insert(
            pane_id.to_string(),
            PaneCatchup {
                generation,
                ..PaneCatchup::default()
            },
        );
    }

    /// The pane's buffer was dropped (pane closed): late replies must not rebuild it.
    pub(crate) fn remove(&mut self, pane_id: &str) {
        self.panes.remove(pane_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(next_offset: u64, data: &[u8]) -> TerminalChunk {
        TerminalChunk {
            pane_id: "pane-1".into(),
            next_offset,
            data: data.to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        }
    }

    #[test]
    fn end_offset_announcements_catch_up_without_clearing_the_cached_screen() {
        use LiveChunkAction::*;
        // Output written while hidden: our end is behind the announced end.
        assert_eq!(classify_live_chunk(100, &chunk(180, b"")), CatchUp);
        // Nothing new.
        assert_eq!(classify_live_chunk(180, &chunk(180, b"")), Ignore);
        // Runner replaced (or pump reconnected to a new runner), new end behind ours: never
        // dropped as a late frame nor read from our stale end, but re-read from 0. The frame
        // itself does not wipe the cached screen.
        assert_eq!(classify_live_chunk(180, &chunk(40, b"")), RestartFromZero);
        assert_eq!(classify_live_chunk(180, &chunk(0, b"")), RestartFromZero);
        // Nothing cached yet: an empty stream says nothing new.
        assert_eq!(classify_live_chunk(0, &chunk(0, b"")), Ignore);
    }

    #[test]
    fn live_bytes_apply_in_order_and_anything_else_reads_authoritatively() {
        use LiveChunkAction::*;
        assert_eq!(classify_live_chunk(100, &chunk(110, b"0123456789")), Apply);
        assert_eq!(classify_live_chunk(105, &chunk(110, b"0123456789")), Apply);
        assert_eq!(classify_live_chunk(90, &chunk(110, b"0123456789")), CatchUp);
        // A replacement runner streaming from byte 0 restarts in place.
        assert_eq!(classify_live_chunk(500, &chunk(10, b"0123456789")), Apply);
        // Bytes behind us that do not start at 0: stale or a replaced runner.
        assert_eq!(classify_live_chunk(500, &chunk(30, b"0123456789")), CatchUp);
        let mut exited = chunk(100, b"");
        exited.exited = true;
        assert_eq!(classify_live_chunk(100, &exited), Apply);
    }

    #[test]
    fn an_owed_rerun_keeps_the_pane_catching_up_until_it_settles() {
        let mut t = CatchupTracker::default();
        let first = t.begin("p").expect("read");
        assert_eq!(
            t.defer_live("p", 0, &chunk(10, b"0123456789")),
            DeferredLive::Rerun
        );
        assert_eq!(t.finish(&first, true), CatchupReply::Apply { rerun: true });
        assert!(!t.defers_live("p"));
        assert!(t.catching_up("p"), "the deferred frame's bytes are owed");
        // The owed rerun starts, and its retries run out: nothing is pending any more.
        let mut ticket = t.begin("p").expect("rerun");
        loop {
            match t.finish(&ticket, false) {
                CatchupReply::Failed {
                    retry: Some((_, timer)),
                } => {
                    assert!(t.catching_up("p"));
                    assert!(t.retry_due(&timer));
                    ticket = t.begin("p").expect("retry");
                }
                CatchupReply::Failed { retry: None } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        // Retries ran out without the clear's bytes: no more automatic reads, but the screen
        // still lacks them, so an owed re-search keeps waiting.
        assert!(
            t.catching_up("p"),
            "an exhausted rerun has not delivered the bytes"
        );
        // A metadata/exit frame moves nothing, and a continuous prefix stops short of the
        // deferred frame's end: the bytes are still owed.
        assert!(!t.caught_up_live("p", 0, 0));
        assert!(!t.caught_up_live("p", 0, 6));
        assert!(t.catching_up("p"));
        // The frame reaching the reported end delivers them.
        assert!(t.caught_up_live("p", 6, 10));
        assert!(!t.catching_up("p"));
    }

    #[test]
    fn a_live_frame_after_a_failed_read_settles_its_retry() {
        let mut t = CatchupTracker::default();
        let read = t.begin("p").expect("read");
        let CatchupReply::Failed {
            retry: Some((_, timer)),
        } = t.finish(&read, false)
        else {
            panic!("retry scheduled");
        };
        assert!(t.catching_up("p"));
        // While a read is in flight nothing settles it, so its failure still counts on.
        let q = t.begin("q").expect("read");
        assert!(matches!(
            t.finish(&q, false),
            CatchupReply::Failed { retry: Some(_) }
        ));
        let q = t.begin("q").expect("retry");
        assert!(!t.caught_up_live("q", 0, 5));
        assert!(t.catching_up("q"));
        assert!(matches!(
            t.finish(&q, false),
            CatchupReply::Failed { retry: Some(_) }
        ));
        assert_eq!(t.panes["q"].failures, 2);
        // The read was for a gap up to 20. A metadata frame and a prefix short of it settle
        // nothing: the timer stays armed and the pane keeps catching up.
        assert!(
            !t.caught_up_live("p", 10, 10),
            "a metadata/exit frame proves no bytes"
        );
        t.note_reported_end("p", 20);
        assert!(!t.caught_up_live("p", 0, 0));
        assert!(!t.caught_up_live("p", 0, 12));
        assert!(t.catching_up("p"));
        assert_eq!(t.panes["p"].retry_seq, Some(timer.seq));
        // A continuous live frame through that end lands before the timer: it settles the
        // failed read, and the timer finds nothing left to retry.
        assert!(t.caught_up_live("p", 12, 20));
        assert!(!t.catching_up("p"), "the search debt can settle");
        assert!(!t.retry_due(&timer));
        // The failure budget starts afresh.
        let read = t.begin("p").expect("read");
        assert!(matches!(
            t.finish(&read, false),
            CatchupReply::Failed { retry: Some(_) }
        ));
        assert_eq!(t.panes["p"].failures, 1);
    }

    #[test]
    fn failed_catch_up_retries_are_bounded() {
        let delays: Vec<_> = (1..10).map_while(catchup_retry_delay).collect();
        assert_eq!(delays.len(), 5);
        assert!(delays.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(catchup_retry_delay(0), None);
        assert!(delays.iter().sum::<Duration>() < Duration::from_secs(10));
    }

    #[test]
    fn only_a_different_known_runner_counts_as_replaced() {
        assert!(runner_replaced(Some("run-a"), Some("run-b")));
        assert!(!runner_replaced(Some("run-a"), Some("run-a")));
        assert!(!runner_replaced(None, Some("run-a")));
        assert!(!runner_replaced(Some("run-a"), None));
    }

    #[test]
    fn a_pane_without_catch_up_state_settles_only_on_advancing_bytes() {
        let mut t = CatchupTracker::default();
        assert!(!t.caught_up_live("p", 10, 10), "metadata/exit frame");
        assert!(t.caught_up_live("p", 10, 12));
        // A reported end is per stream generation: a reset starts from nothing owed.
        t.note_reported_end("p", 50);
        assert!(!t.caught_up_live("p", 12, 40));
        t.reset("p");
        assert!(t.caught_up_live("p", 0, 40));
    }

    #[test]
    fn an_authoritative_rebuild_drops_the_old_streams_reported_end() {
        let mut t = CatchupTracker::default();
        t.note_reported_end("p", 1_000);
        let read = t.begin("p").expect("read");
        assert!(matches!(
            t.finish(&read, true),
            CatchupReply::Apply { rerun: false }
        ));
        // The reply went back to 40: the runner's stream is another one now.
        t.stream_rebuilt("p", 40);
        // Its next read fails, then live bytes of the new stream catch up past the reply.
        let read = t.begin("p").expect("read");
        let CatchupReply::Failed {
            retry: Some((_, timer)),
        } = t.finish(&read, false)
        else {
            panic!("retry scheduled");
        };
        t.note_reported_end("p", 60);
        assert!(!t.caught_up_live("p", 40, 50));
        assert!(
            t.caught_up_live("p", 50, 60),
            "not held to the old stream's end"
        );
        assert!(!t.catching_up("p"));
        assert!(!t.retry_due(&timer));
        // A rerun owed by the same reply survives the rebuild.
        let read = t.begin("p").expect("read");
        assert!(t.begin("p").is_none());
        assert!(matches!(
            t.finish(&read, true),
            CatchupReply::Apply { rerun: true }
        ));
        t.stream_rebuilt("p", 10);
        assert!(t.catching_up("p"));
    }

    #[test]
    fn an_announcement_newer_than_an_in_flight_read_keeps_the_pane_owed() {
        let mut t = CatchupTracker::default();
        t.note_announced_end("p", 20);
        // The read takes its snapshot at 20; the pane is hidden and more output is announced.
        let read = t.begin("p").expect("read");
        t.note_announced_end("p", 20);
        assert!(matches!(
            t.finish(&read, true),
            CatchupReply::Apply { rerun: false }
        ));
        assert!(t.reply_reaches_reported_end("p", 20));
        let read = t.begin("p").expect("read");
        t.note_announced_end("p", 35);
        assert!(matches!(
            t.finish(&read, true),
            CatchupReply::Apply { rerun: true }
        ));
        // The older reply never settles the pane: it stays dirty and owes bytes until a read
        // reaches the announced end.
        assert!(!t.reply_reaches_reported_end("p", 20));
        assert!(t.catching_up("p"));
        let read = t.begin("p").expect("read on show");
        assert!(matches!(
            t.finish(&read, true),
            CatchupReply::Apply { rerun: false }
        ));
        assert!(t.reply_reaches_reported_end("p", 35));
        assert!(!t.catching_up("p"));
        assert!(
            t.reply_reaches_reported_end("q", 0),
            "no state, nothing owed"
        );
    }

    #[test]
    fn an_empty_reply_at_the_announced_end_settles_the_pane() {
        let mut t = CatchupTracker::default();
        // The announcement arrives while a read is in flight; the read's snapshot already covers
        // it, yet the pane (hidden meanwhile) owes one more read.
        let read = t.begin("p").expect("read");
        t.note_announced_end("p", 20);
        assert!(matches!(
            t.finish(&read, true),
            CatchupReply::Apply { rerun: true }
        ));
        // Shown again: the reply repeats offset 20 with no bytes and no new metadata. It paints
        // nothing, but it reaches the announced end, so the pane settles and the next show
        // issues no read.
        let read = t.begin("p").expect("read on show");
        assert!(matches!(
            t.finish(&read, true),
            CatchupReply::Apply { rerun: false }
        ));
        assert!(t.reply_reaches_reported_end("p", 20));
        assert!(!t.catching_up("p"));
        assert!(!t.in_flight("p"));
    }

    #[test]
    fn an_announced_end_keeps_an_earlier_live_prefix_from_settling() {
        let mut t = CatchupTracker::default();
        // A hidden pane announced output through 30; a live prefix of the same batch ends at 20.
        t.note_reported_end("p", 30);
        assert!(!t.caught_up_live("p", 10, 20));
        assert!(t.caught_up_live("p", 20, 30));
    }

    fn ok(t: &mut CatchupTracker, ticket: &CatchupTicket) -> CatchupReply {
        t.finish(ticket, true)
    }

    #[test]
    fn late_reply_after_runner_change_is_dropped_and_new_generation_reads_at_once() {
        let mut t = CatchupTracker::default();
        let old = t.begin("p").expect("first read");
        assert!(t.in_flight("p"));
        // Live data during the old read only asks for a rerun.
        assert_eq!(t.begin("p"), None);
        // runner_id changes: the buffer is reset and the new generation must not be blocked.
        t.reset("p");
        assert!(!t.in_flight("p"));
        let new = t.begin("p").expect("new generation reads immediately");
        // The old reply arrives first and must not touch the reset buffer (nor clear the rerun
        // or in-flight state of the new generation).
        assert_eq!(ok(&mut t, &old), CatchupReply::Stale);
        assert!(t.in_flight("p"));
        assert_eq!(ok(&mut t, &new), CatchupReply::Apply { rerun: false });
        assert!(!t.in_flight("p"));
    }

    #[test]
    fn old_retry_timers_cannot_fire_into_a_newer_round() {
        let mut t = CatchupTracker::default();
        let a = t.begin("p").unwrap();
        let CatchupReply::Failed {
            retry: Some((d1, timer1)),
        } = t.finish(&a, false)
        else {
            panic!("first failure retries")
        };
        // An announcement starts another read before the timer fires; it fails again.
        let b = t.begin("p").unwrap();
        assert!(
            !t.retry_due(&timer1),
            "a new read supersedes the pending timer"
        );
        let CatchupReply::Failed {
            retry: Some((d2, timer2)),
        } = t.finish(&b, false)
        else {
            panic!("second failure retries")
        };
        assert!(d2 > d1, "backoff keeps growing across rounds");
        assert!(!t.retry_due(&timer1));
        assert!(t.retry_due(&timer2));
        assert!(!t.retry_due(&timer2), "a timer fires once");
        // A reset voids timers of the old generation.
        let c = t.begin("p").unwrap();
        let CatchupReply::Failed {
            retry: Some((_, timer3)),
        } = t.finish(&c, false)
        else {
            panic!()
        };
        t.reset("p");
        assert!(!t.retry_due(&timer3));
    }

    #[test]
    fn replies_after_close_do_not_resurrect_the_pane() {
        let mut t = CatchupTracker::default();
        let a = t.begin("p").unwrap();
        t.remove("p");
        assert_eq!(ok(&mut t, &a), CatchupReply::Stale);
        // Re-opening the same pane ID starts fresh; the old ticket still never matches.
        let b = t.begin("p").unwrap();
        assert_eq!(ok(&mut t, &a), CatchupReply::Stale);
        assert!(t.in_flight("p"));
        assert_eq!(ok(&mut t, &b), CatchupReply::Apply { rerun: false });
    }

    #[test]
    fn retries_stop_after_the_bound_and_success_resets_the_count() {
        let mut t = CatchupTracker::default();
        let mut retries = 0;
        loop {
            let r = t.begin("p").unwrap();
            match t.finish(&r, false) {
                CatchupReply::Failed { retry: Some(_) } => retries += 1,
                CatchupReply::Failed { retry: None } => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(retries, 5);
        let r = t.begin("p").unwrap();
        assert_eq!(
            t.defer_live("p", 0, &chunk(10, b"0123456789")),
            DeferredLive::Rerun
        );
        assert_eq!(ok(&mut t, &r), CatchupReply::Apply { rerun: true });
        let r = t.begin("p").unwrap();
        let CatchupReply::Failed {
            retry: Some((d, _)),
        } = t.finish(&r, false)
        else {
            panic!()
        };
        assert_eq!(Some(d), catchup_retry_delay(1));
    }

    #[test]
    fn a_trigger_during_the_last_failed_retry_is_not_swallowed() {
        let mut t = CatchupTracker::default();
        // Use up all but the last retry.
        for _ in 0..5 {
            let r = t.begin("p").unwrap();
            assert!(matches!(
                t.finish(&r, false),
                CatchupReply::Failed { retry: Some(_) }
            ));
        }
        // The last allowed attempt is in flight when a gap / reconnect trigger arrives.
        let last = t.begin("p").unwrap();
        assert_eq!(t.begin("p"), None, "a trigger during the read is recorded");
        // It fails: the round is exhausted, but the newer trigger still gets a retry.
        let CatchupReply::Failed {
            retry: Some((delay, timer)),
        } = t.finish(&last, false)
        else {
            panic!("a trigger recorded during the failed read must keep a retry")
        };
        assert_eq!(Some(delay), catchup_retry_delay(1), "fresh bounded budget");
        assert!(t.retry_due(&timer));
        // Without a new trigger the budget still runs out.
        let mut retries = 0;
        loop {
            let r = t.begin("p").unwrap();
            match t.finish(&r, false) {
                CatchupReply::Failed { retry: Some(_) } => retries += 1,
                CatchupReply::Failed { retry: None } => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(retries, 4);
    }

    /// Wiring used by `apply_terminal_chunks` / `request_pane_catchup`: a live frame restarting
    /// from 0 with an end behind ours while a read is in flight voids that read and the next one
    /// re-reads from 0 and replaces the screen; nothing lands on the old screen meanwhile.
    #[test]
    fn restart_frame_during_a_read_voids_it_and_rereads_from_zero() {
        let mut t = CatchupTracker::default();
        let buffer_end = 500;
        let old = t.begin("p").unwrap();
        assert_eq!(old.read_offset(buffer_end), buffer_end);
        assert!(!old.replaces_buffer());
        // Runner B restarts at 0; its end (10) is behind ours.
        assert_eq!(
            t.defer_live("p", buffer_end, &chunk(10, b"0123456789")),
            DeferredLive::RestartFromZero
        );
        // The old read (issued at A's offset) must not be consumed.
        assert_eq!(ok(&mut t, &old), CatchupReply::Stale);
        // Until the read from 0 succeeds, further live frames stay deferred, even one whose end
        // passes ours and would otherwise be appended to A's screen.
        assert!(t.defers_live("p"));
        let mut ahead = chunk(600, &[b'x'; 590]);
        ahead.pane_id = "p".into();
        // Before the batch's one read from 0 is issued, the frame only asks for that read.
        assert_eq!(
            t.defer_live("p", buffer_end, &ahead),
            DeferredLive::ResumeFromZero
        );
        let fresh = t.begin("p").expect("the new generation reads at once");
        assert_eq!(fresh.read_offset(buffer_end), 0);
        assert!(fresh.replaces_buffer());
        // A failed read from 0 retries from 0.
        let CatchupReply::Failed {
            retry: Some((_, timer)),
        } = t.finish(&fresh, false)
        else {
            panic!()
        };
        assert!(t.retry_due(&timer));
        let again = t.begin("p").unwrap();
        assert!(again.replaces_buffer());
        assert_eq!(
            t.defer_live("p", 0, &chunk(700, b"0123456789")),
            DeferredLive::Rerun
        );
        assert_eq!(ok(&mut t, &again), CatchupReply::Apply { rerun: true });
        // Confirmed: back to reading from the buffer's end with live frames applied directly.
        assert!(!t.defers_live("p"));
        let next = t.begin("p").unwrap();
        assert_eq!(next.read_offset(690), 690);
        assert!(!next.replaces_buffer());
    }

    #[test]
    fn ordinary_frames_during_a_read_only_rerun() {
        let mut t = CatchupTracker::default();
        let r = t.begin("p").unwrap();
        assert_eq!(
            t.defer_live("p", 100, &chunk(100, b"")),
            DeferredLive::Ignore
        );
        assert_eq!(
            t.defer_live("p", 100, &chunk(180, b"")),
            DeferredLive::Rerun
        );
        // A frame at 0 whose end is not behind ours is not a suspicious restart.
        assert_eq!(
            t.defer_live("p", 5, &chunk(10, b"0123456789")),
            DeferredLive::Rerun
        );
        assert_eq!(ok(&mut t, &r), CatchupReply::Apply { rerun: true });
    }

    /// Review probe: the owed read from 0 exhausted its retries (nothing in flight, no timer)
    /// while the screen still shows the old stream. Output from the recovered runner, or its
    /// end announcement, must start a new bounded read from 0 instead of being ignored forever.
    #[test]
    fn output_after_an_exhausted_read_from_zero_reads_from_zero_again() {
        let mut t = CatchupTracker::default();
        let buffer_end = 500;
        assert_eq!(
            t.defer_live("p", buffer_end, &chunk(10, b"0123456789")),
            DeferredLive::RestartFromZero
        );
        let mut retries = 0;
        loop {
            let r = t.begin("p").unwrap();
            assert!(r.replaces_buffer());
            match t.finish(&r, false) {
                CatchupReply::Failed {
                    retry: Some((_, timer)),
                } => {
                    retries += 1;
                    // While a retry timer is pending, frames wait for it.
                    assert_eq!(
                        t.defer_live("p", buffer_end, &chunk(buffer_end, b"")),
                        DeferredLive::Ignore
                    );
                    assert!(t.retry_due(&timer));
                }
                CatchupReply::Failed { retry: None } => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(retries, 5);
        assert!(t.defers_live("p"), "nothing may land on the old screen");
        for frame in [
            chunk(600, &[b'x'; 590]),
            chunk(600, b""),
            chunk(buffer_end, b""),
        ] {
            assert_eq!(
                t.defer_live("p", buffer_end, &frame),
                DeferredLive::ResumeFromZero,
                "{frame:?}"
            );
        }
        let again = t.begin("p").expect("a fresh round starts at once");
        assert!(again.replaces_buffer());
        assert_eq!(again.read_offset(buffer_end), 0);
        assert_eq!(
            t.finish(&again, false),
            CatchupReply::Failed {
                retry: Some((
                    catchup_retry_delay(1).unwrap(),
                    RetryTicket {
                        pane_id: "p".into(),
                        generation: again.generation,
                        seq: t.panes["p"].retry_seq.unwrap(),
                    }
                ))
            },
            "the new round has a fresh bounded budget"
        );
    }

    /// Review probe: a reconnected pump announces the new runner's end (10) behind ours (500)
    /// while a read issued at 500 is in flight. That read must be voided and the next one must
    /// read from 0 and replace the screen; an end of 0 counts the same.
    #[test]
    fn empty_announcement_behind_our_end_voids_the_read_and_rereads_from_zero() {
        for end in [10, 0] {
            let mut t = CatchupTracker::default();
            let buffer_end = 500;
            let old = t.begin("p").unwrap();
            assert_eq!(old.read_offset(buffer_end), buffer_end);
            assert_eq!(
                t.defer_live("p", buffer_end, &chunk(end, b"")),
                DeferredLive::RestartFromZero
            );
            assert_eq!(ok(&mut t, &old), CatchupReply::Stale);
            let fresh = t.begin("p").unwrap();
            assert_eq!(fresh.read_offset(buffer_end), 0);
            assert!(fresh.replaces_buffer());
            assert_eq!(ok(&mut t, &fresh), CatchupReply::Apply { rerun: false });
            assert!(!t.defers_live("p"));
        }
        // Without a read in flight the same announcement also restarts from 0 (wired from
        // `classify_live_chunk` in `apply_terminal_chunks`).
        let mut t = CatchupTracker::default();
        assert_eq!(
            classify_live_chunk(500, &chunk(10, b"")),
            LiveChunkAction::RestartFromZero
        );
        t.restart_from_zero("p");
        let fresh = t.begin("p").unwrap();
        assert_eq!(fresh.read_offset(500), 0);
        assert!(fresh.replaces_buffer());
    }

    /// Review probes: while a read from 0 is owed, repeated restart frames (bytes from 0 or an
    /// empty end behind ours) never void the correct in-flight read from 0 nor cancel the
    /// pending retry backoff; only a stalled round (no read, no timer) is resumed.
    #[test]
    fn repeated_restart_frames_keep_the_owed_read_from_zero() {
        let buffer_end = 500;
        for restart in [chunk(10, b"0123456789"), chunk(10, b"")] {
            let mut t = CatchupTracker::default();
            assert_eq!(
                t.defer_live("p", buffer_end, &restart),
                DeferredLive::RestartFromZero
            );
            let read = t.begin("p").unwrap();
            assert!(read.replaces_buffer());
            assert_eq!(
                t.defer_live("p", buffer_end, &restart),
                DeferredLive::Ignore,
                "{restart:?}"
            );
            // The original ticket still lands and reads once more afterwards, from 0 again.
            assert_eq!(ok(&mut t, &read), CatchupReply::Apply { rerun: true });
            assert!(t.defers_live("p"));
            let again = t.begin("p").unwrap();
            assert!(again.replaces_buffer());
            assert_eq!(again.read_offset(buffer_end), 0);
            assert_eq!(ok(&mut t, &again), CatchupReply::Apply { rerun: false });
            assert!(!t.defers_live("p"));

            let mut t = CatchupTracker::default();
            t.restart_from_zero("p");
            let read = t.begin("p").unwrap();
            let CatchupReply::Failed {
                retry: Some((_, timer)),
            } = t.finish(&read, false)
            else {
                panic!()
            };
            assert_eq!(
                t.defer_live("p", buffer_end, &restart),
                DeferredLive::Ignore
            );
            assert!(t.retry_due(&timer), "the backoff timer is not cancelled");
            let retry = t.begin("p").unwrap();
            assert!(retry.replaces_buffer());

            let mut t = CatchupTracker::default();
            t.restart_from_zero("p");
            loop {
                let r = t.begin("p").unwrap();
                match t.finish(&r, false) {
                    CatchupReply::Failed {
                        retry: Some((_, timer)),
                    } => assert!(t.retry_due(&timer)),
                    CatchupReply::Failed { retry: None } => break,
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(
                t.defer_live("p", buffer_end, &restart),
                DeferredLive::ResumeFromZero
            );
        }
    }

    /// Review probe: runner A is read from 0 (reply end 100) while replacement B announces the
    /// same end 100 behind our old screen (500), before its `runner_id` reaches us. The next
    /// round must read from 0 again; reading from the reply's end (100) would return nothing
    /// and keep A's screen.
    #[test]
    fn restart_during_a_read_from_zero_reads_from_zero_again_even_at_an_equal_end() {
        let mut t = CatchupTracker::default();
        let old_end = 500;
        assert_eq!(
            t.defer_live("p", old_end, &chunk(100, b"")),
            DeferredLive::RestartFromZero
        );
        let a = t.begin("p").unwrap();
        assert_eq!(a.read_offset(old_end), 0);
        assert_eq!(
            t.defer_live("p", old_end, &chunk(100, b"")),
            DeferredLive::Ignore
        );
        assert_eq!(ok(&mut t, &a), CatchupReply::Apply { rerun: true });
        let b = t.begin("p").unwrap();
        assert_eq!(b.read_offset(100), 0, "not from A's end");
        assert!(b.replaces_buffer());
    }

    /// Repeated restart frames during failing reads from 0 never refill the retry budget.
    #[test]
    fn repeated_restart_frames_do_not_reset_the_failure_count() {
        let mut t = CatchupTracker::default();
        t.restart_from_zero("p");
        let mut retries = 0;
        loop {
            let r = t.begin("p").unwrap();
            assert_eq!(
                t.defer_live("p", 500, &chunk(10, b"")),
                DeferredLive::Ignore
            );
            match t.finish(&r, false) {
                CatchupReply::Failed {
                    retry: Some((_, timer)),
                } => {
                    retries += 1;
                    assert!(t.retry_due(&timer));
                }
                CatchupReply::Failed { retry: None } => break,
                other => panic!("{other:?}"),
            }
            assert!(retries <= 5, "the budget kept refilling");
        }
        assert_eq!(retries, 5);
        assert_eq!(
            t.defer_live("p", 500, &chunk(10, b"")),
            DeferredLive::ResumeFromZero
        );
    }

    /// Review probe: B announces end 100 while A's read from 0 (also end 100) is in flight;
    /// the pane is hidden before A's reply lands, so the owed second read from 0 is skipped
    /// and no retry timer exists. Showing the pane (it stays dirty) or any later frame must read
    /// from 0 at once instead of ignoring frames forever on A's screen.
    #[test]
    fn rerun_from_zero_skipped_while_hidden_resumes_on_the_next_frame() {
        let old_end = 500;
        for frame in [chunk(100, b""), chunk(130, b"later output"), chunk(10, b"")] {
            let mut t = CatchupTracker::default();
            assert_eq!(
                t.defer_live("p", old_end, &chunk(100, b"")),
                DeferredLive::RestartFromZero
            );
            let a = t.begin("p").unwrap();
            assert_eq!(
                t.defer_live("p", old_end, &chunk(100, b"")),
                DeferredLive::Ignore
            );
            assert_eq!(ok(&mut t, &a), CatchupReply::Apply { rerun: true });
            // Hidden: the second read is not issued. Nothing may land on A's screen meanwhile.
            assert!(t.defers_live("p"));
            assert_eq!(
                t.defer_live("p", 100, &frame),
                DeferredLive::ResumeFromZero,
                "{frame:?}"
            );
            let b = t.begin("p").expect("reads at once");
            assert_eq!(b.read_offset(100), 0);
            assert!(b.replaces_buffer());
        }
        // Shown again with no further frame: the dirty pane's read still starts from 0.
        let mut t = CatchupTracker::default();
        t.restart_from_zero("p");
        let a = t.begin("p").unwrap();
        t.defer_live("p", old_end, &chunk(100, b""));
        assert_eq!(ok(&mut t, &a), CatchupReply::Apply { rerun: true });
        let b = t.begin("p").unwrap();
        assert_eq!(b.read_offset(100), 0);
    }

    /// A retry timer that fired while the pane was hidden (so no read was issued) no longer
    /// holds frames back.
    #[test]
    fn a_retry_timer_that_fired_while_hidden_lets_the_next_frame_resume() {
        let mut t = CatchupTracker::default();
        t.restart_from_zero("p");
        let r = t.begin("p").unwrap();
        let CatchupReply::Failed {
            retry: Some((_, timer)),
        } = t.finish(&r, false)
        else {
            panic!()
        };
        assert_eq!(
            t.defer_live("p", 500, &chunk(500, b"")),
            DeferredLive::Ignore
        );
        assert!(t.retry_due(&timer));
        assert_eq!(
            t.defer_live("p", 500, &chunk(500, b"")),
            DeferredLive::ResumeFromZero
        );
    }
}
