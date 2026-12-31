//! Pure decisions for keeping a pane's terminal buffer converged with its runner.
//!
//! Live pushes are applied only while they continue the local byte stream; anything that does
//! not (a gap, an end offset behind ours from a replaced runner, an end-offset announcement)
//! asks for one authoritative `ReadTerminal` from our offset, which the runner answers with
//! either the missing bytes or a fresh snapshot.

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
}
