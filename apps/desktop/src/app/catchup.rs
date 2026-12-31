//! Pure decisions for keeping a pane's terminal buffer converged with its runner.
//!
//! Live pushes are applied only while they continue the local byte stream; anything that does
//! not (a gap, an end offset behind ours from a replaced runner, an end-offset announcement)
//! asks for one authoritative `ReadTerminal` from our offset, which the runner answers with
//! either the missing bytes or a fresh snapshot.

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
            // An empty end-of-stream marker at 0 says nothing about our cached screen, so it is
            // never treated as a restart; a non-zero one behind us means the runner was replaced.
            return if chunk.next_offset == 0 {
                LiveChunkAction::Ignore
            } else {
                LiveChunkAction::CatchUp
            };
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
    failures: u32,
    retry_seq: Option<u64>,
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

    /// Whether a read of the current generation is in flight (live frames are deferred).
    pub(crate) fn in_flight(&self, pane_id: &str) -> bool {
        self.panes.get(pane_id).is_some_and(|p| p.in_flight)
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
        })
    }

    /// Live data arrived while a read of this generation was in flight.
    pub(crate) fn mark_rerun(&mut self, pane_id: &str) {
        if let Some(p) = self.panes.get_mut(pane_id)
            && p.in_flight
        {
            p.needs_rerun = true;
        }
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
        if ok {
            p.failures = 0;
            return CatchupReply::Apply { rerun };
        }
        p.failures += 1;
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
        // Runner replaced while hidden, new end behind ours: never dropped as a late frame.
        assert_eq!(classify_live_chunk(180, &chunk(40, b"")), CatchUp);
        // An empty announcement at 0 must not wipe the cached screen.
        assert_eq!(classify_live_chunk(180, &chunk(0, b"")), Ignore);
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
        t.mark_rerun("p");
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
}
