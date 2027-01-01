//! Byte-budgeted reads of the causal log for Mesh sync, and the one-frame size limit of a
//! causal event.
//!
//! A sync chunk used to be cut from the whole missing log, so every pull of a large log read,
//! decoded and held all of it, once per chunk. This finds the origins the remote is behind on
//! with a loose index scan, holds only their head `(seq, hlc)`, reads the one chosen event by
//! primary key and stops as soon as the chunk is full.

use std::sync::OnceLock;

use rusqlite::{Connection, OptionalExtension, params};
use tmate_domain::{CausalEvent, HlcTimestamp, VersionVector};

use crate::causal_log::{FIRST_ORIGIN_SQL, NEXT_ORIGIN_SQL, stored_seq_ranges};
use crate::{StorageError, Store};

/// Bytes of the Mesh frame around the events of a `SyncBatch`:
/// `{"type":"sync_batch","events":[` … `]}` (pinned against the real `MeshFrame` in
/// `tmate-mesh-sync`).
pub const SYNC_BATCH_ENVELOPE_BYTES: usize = 33;

/// Largest serialized `CausalEvent` that travels alone in one `SyncBatch` frame of at most
/// `MAX_FRAME_BYTES` (16 MiB, pinned against `tmate_protocol` in `tmate-mesh-sync`).
pub const MAX_CAUSAL_EVENT_WIRE_BYTES: usize = 16 * 1024 * 1024 - SYNC_BATCH_ENVELOPE_BYTES;

struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Exact `serde_json` size of `ev` as it appears inside a `SyncBatch` frame, counted without
/// allocating the encoding.
pub fn causal_event_wire_bytes(ev: &CausalEvent) -> usize {
    let mut count = ByteCount(0);
    match serde_json::to_writer(&mut count, ev) {
        Ok(()) => count.0,
        Err(_) => usize::MAX,
    }
}

fn worst_case_event(
    origin_node_id: &str,
    entity_type: &str,
    entity_id: &str,
    payload_json: &str,
) -> CausalEvent {
    CausalEvent {
        origin_node_id: origin_node_id.into(),
        origin_seq: i64::MAX as u64,
        hlc: HlcTimestamp {
            wall_ms: i64::MIN,
            logical: u32::MAX,
            node_id: origin_node_id.into(),
        },
        entity_type: entity_type.into(),
        entity_id: entity_id.into(),
        payload_json: payload_json.into(),
        extra: Default::default(),
    }
}

/// Reject a local event whose `SyncBatch` frame would exceed `MAX_FRAME_BYTES`, whatever
/// sequence number and clock it gets. The size is the real serialized one; it is only
/// computed when the quick bound (JSON escaping emits at most 6 bytes per input byte) does not
/// already prove the event fits.
pub fn check_causal_event_size(
    origin_node_id: &str,
    entity_type: &str,
    entity_id: &str,
    payload_json: &str,
) -> Result<(), StorageError> {
    static FIXED: OnceLock<usize> = OnceLock::new();
    let fixed = *FIXED.get_or_init(|| causal_event_wire_bytes(&worst_case_event("", "", "", "")));
    let raw = 2 * origin_node_id.len() + entity_type.len() + entity_id.len() + payload_json.len();
    if raw.saturating_mul(6).saturating_add(fixed) <= MAX_CAUSAL_EVENT_WIRE_BYTES {
        return Ok(());
    }
    let bytes = causal_event_wire_bytes(&worst_case_event(
        origin_node_id,
        entity_type,
        entity_id,
        payload_json,
    ));
    if bytes > MAX_CAUSAL_EVENT_WIRE_BYTES {
        return Err(StorageError::CausalEventTooLarge {
            entity_type: entity_type.to_string(),
            entity_id: entity_id.to_string(),
            bytes,
        });
    }
    Ok(())
}

/// One budgeted chunk of [`Store::events_missing_for_budget`].
#[derive(Debug, Default)]
pub struct MissingChunk {
    pub events: Vec<CausalEvent>,
    /// Nothing else can be sent now: every lagging origin was either sent up to date or
    /// blocked.
    pub complete: bool,
    /// `(origin, seq)` of events `to_wire` refused. Nothing of that origin from that seq on is
    /// sent, so the remote's version vector never passes an event it did not receive.
    pub blocked: Vec<(String, u64)>,
    /// Where the next chunk for the same remote should start its round-robin, once this one
    /// was delivered: the first origin that got no turn here, else the one after this chunk's
    /// first.
    pub next_start: Option<String>,
}

pub(crate) const HEAD_OF_ORIGIN_SQL: &str = "SELECT origin_seq FROM causal_events
     WHERE origin_node_id = ?1 AND origin_seq >= ?2 AND origin_seq <= ?3
     ORDER BY origin_seq ASC LIMIT 1";
pub(crate) const EVENT_AT_SQL: &str =
    "SELECT hlc_wall_ms, hlc_logical, entity_type, entity_id, payload_json, extra_json
     FROM causal_events WHERE origin_node_id = ?1 AND origin_seq = ?2";

/// Calls `f` for every origin in the log, one index seek each (a loose index scan) instead of
/// walking every row.
pub(crate) fn for_each_origin(
    conn: &Connection,
    mut f: impl FnMut(&str) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let mut next = conn.prepare_cached(NEXT_ORIGIN_SQL)?;
    let mut origin: Option<String> = conn
        .prepare_cached(FIRST_ORIGIN_SQL)?
        .query_row([], |r| r.get(0))?;
    while let Some(cur) = origin {
        f(&cur)?;
        origin = next.query_row(params![cur], |r| r.get(0))?;
    }
    Ok(())
}

struct Head {
    origin: String,
    seq: u64,
}

/// The stored event of `origin` with the smallest unsigned seq above `after`.
fn head_after(
    stmt: &mut rusqlite::CachedStatement<'_>,
    origin: &str,
    after: u64,
) -> Result<Option<Head>, StorageError> {
    let Some(first) = after.checked_add(1) else {
        return Ok(None);
    };
    for (lo, hi) in stored_seq_ranges(first) {
        let seq = stmt
            .query_row(params![origin, lo, hi], |r| r.get::<_, i64>(0))
            .optional()?;
        if let Some(seq) = seq {
            return Ok(Some(Head {
                origin: origin.to_string(),
                seq: seq as u64,
            }));
        }
    }
    Ok(None)
}

fn read_event(
    stmt: &mut rusqlite::CachedStatement<'_>,
    head: &Head,
) -> Result<CausalEvent, StorageError> {
    Ok(stmt.query_row(params![head.origin, head.seq as i64], |r| {
        let extra_json: Option<String> = r.get(5)?;
        Ok(CausalEvent {
            origin_node_id: head.origin.clone(),
            origin_seq: head.seq,
            hlc: HlcTimestamp {
                wall_ms: r.get(0)?,
                logical: r.get::<_, i64>(1)? as u32,
                node_id: head.origin.clone(),
            },
            entity_type: r.get(2)?,
            entity_id: r.get(3)?,
            payload_json: r.get(4)?,
            extra: extra_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default(),
        })
    })?)
}

/// One lagging origin while a chunk is assembled.
struct Lane {
    origin: String,
    head: Option<Head>,
    /// Sent at least one event in this chunk.
    sent: bool,
}

impl Store {
    /// The next chunk of events the holder of `remote_vv` has not seen, each mapped by
    /// `to_wire` (which returns it with its wire size, or `None` to refuse it) until their
    /// sizes would exceed `budget`. The first event is always taken, even past `budget`: a
    /// single event may be as large as one whole frame allows.
    ///
    /// The receiver's version vector is its per-origin MAX(seq), so every origin contributes a
    /// gap-free `origin_seq` prefix: a skipped lower seq would be covered by the vector and
    /// never resent. A refused event therefore blocks its origin (reported in
    /// [`MissingChunk::blocked`]) while the other origins keep flowing. A slot `is_refused`
    /// (one the caller already saw refused) blocks its origin the same way without its payload
    /// being read or sized again.
    ///
    /// Lagging origins take turns, one event each, in origin order rotated to begin at `start`
    /// (the previous chunk's [`MissingChunk::next_start`] for this remote). The chunk ends at
    /// the first event that does not fit or is refused, so at most one payload read under the
    /// lock is not sent; the origins that got no turn go first next time, and none can be
    /// starved by the others. A chunk may thus be empty without being complete.
    ///
    /// Only each lagging origin's head seq is held; payloads are read one event at a time by
    /// primary key. Seqs are unsigned, including those stored below zero (`>= 2^63`).
    pub fn events_missing_for_budget(
        &self,
        remote_vv: &VersionVector,
        budget: usize,
        start: Option<&str>,
        is_refused: impl Fn(&str, u64) -> bool,
        to_wire: impl FnMut(CausalEvent) -> Option<(CausalEvent, usize)>,
    ) -> Result<MissingChunk, StorageError> {
        self.missing_budgeted(remote_vv, budget, start, false, is_refused, to_wire)
    }

    /// [`Self::events_missing_for_budget`] restricted to one origin: the first lagging one from
    /// `start`. [`MissingChunk::next_start`] is then the origin after it, so a caller can walk
    /// the lanes one by one (e.g. to tell which lane a receiver keeps refusing).
    pub fn events_missing_for_budget_of_one_lane(
        &self,
        remote_vv: &VersionVector,
        budget: usize,
        start: Option<&str>,
        is_refused: impl Fn(&str, u64) -> bool,
        to_wire: impl FnMut(CausalEvent) -> Option<(CausalEvent, usize)>,
    ) -> Result<MissingChunk, StorageError> {
        self.missing_budgeted(remote_vv, budget, start, true, is_refused, to_wire)
    }

    fn missing_budgeted(
        &self,
        remote_vv: &VersionVector,
        budget: usize,
        start: Option<&str>,
        one_lane: bool,
        is_refused: impl Fn(&str, u64) -> bool,
        mut to_wire: impl FnMut(CausalEvent) -> Option<(CausalEvent, usize)>,
    ) -> Result<MissingChunk, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut head_stmt = conn.prepare_cached(HEAD_OF_ORIGIN_SQL)?;
        let mut chunk = MissingChunk::default();
        let mut lanes: Vec<Lane> = Vec::new();
        let admit = |head: Option<Head>, chunk: &mut MissingChunk| match head {
            Some(h) if is_refused(&h.origin, h.seq) => {
                chunk.blocked.push((h.origin, h.seq));
                None
            }
            other => other,
        };
        for_each_origin(&conn, |origin| {
            let seen = remote_vv.get(origin).copied().unwrap_or(0);
            if let Some(head) = admit(head_after(&mut head_stmt, origin, seen)?, &mut chunk) {
                lanes.push(Lane {
                    origin: origin.to_string(),
                    head: Some(head),
                    sent: false,
                });
            }
            Ok(())
        })?;
        if let Some(start) = start {
            let at = lanes.partition_point(|lane| lane.origin.as_str() < start);
            lanes.rotate_left(at);
        }
        let mut event_stmt = conn.prepare_cached(EVENT_AT_SQL)?;
        let mut used = 0usize;
        'turns: loop {
            let mut moved = false;
            let turns = if one_lane { 1 } else { lanes.len() };
            for lane in lanes.iter_mut().take(turns) {
                let Some(head) = lane.head.take() else {
                    continue;
                };
                let Some((wire, size)) = to_wire(read_event(&mut event_stmt, &head)?) else {
                    // Refused once, then known to the caller (`is_refused`); ending here bounds
                    // the reads per lock even when every lagging origin is refused.
                    chunk.blocked.push((head.origin, head.seq));
                    break 'turns;
                };
                if !chunk.events.is_empty() && used.saturating_add(size) > budget {
                    lane.head = Some(head);
                    break 'turns;
                }
                used = used.saturating_add(size);
                lane.sent = true;
                chunk.events.push(wire);
                lane.head = admit(
                    head_after(&mut head_stmt, &lane.origin, head.seq)?,
                    &mut chunk,
                );
                moved = true;
            }
            if !moved {
                break;
            }
        }
        chunk.complete = lanes.iter().all(|lane| lane.head.is_none());
        chunk.next_start = lanes
            .iter()
            .find(|lane| !lane.sent && lane.head.is_some())
            .or_else(|| lanes.get(1))
            .map(|lane| lane.origin.clone());
        Ok(chunk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(events: &[(&str, u64, i64, usize)]) -> Store {
        let store = Store::open_in_memory().unwrap();
        for &(origin, seq, wall_ms, len) in events {
            store
                .apply_remote_causal_event(&CausalEvent {
                    origin_node_id: origin.into(),
                    origin_seq: seq,
                    hlc: HlcTimestamp {
                        wall_ms,
                        logical: 0,
                        node_id: origin.into(),
                    },
                    entity_type: "pane".into(),
                    entity_id: format!("pane-{origin}-{seq}"),
                    payload_json: format!("\"{}\"", "x".repeat(len)),
                    extra: Default::default(),
                })
                .unwrap();
        }
        store
    }

    fn sized(ev: CausalEvent) -> Option<(CausalEvent, usize)> {
        let n = ev.payload_json.len();
        Some((ev, n))
    }

    fn keys(events: &[CausalEvent]) -> Vec<(String, u64)> {
        events
            .iter()
            .map(|e| (e.origin_node_id.clone(), e.origin_seq))
            .collect()
    }

    #[test]
    fn stops_reading_once_the_budget_is_full() {
        let store = store_with(&[
            ("a", 1, 10, 98),
            ("a", 2, 20, 98),
            ("a", 3, 30, 98),
            ("b", 1, 15, 98),
        ]);
        let mut decoded = 0;
        let chunk = store
            .events_missing_for_budget(
                &VersionVector::new(),
                250,
                None,
                |_, _| false,
                |ev| {
                    decoded += 1;
                    sized(ev)
                },
            )
            .unwrap();
        assert_eq!(keys(&chunk.events), [("a".into(), 1), ("b".into(), 1)]);
        assert!(!chunk.complete);
        // Only the event that overflowed was decoded beyond the chunk.
        assert_eq!(decoded, 3);

        let mut vv = VersionVector::new();
        vv.insert("a".into(), 1);
        vv.insert("b".into(), 1);
        let rest = store
            .events_missing_for_budget(&vv, 250, None, |_, _| false, sized)
            .unwrap();
        assert_eq!(keys(&rest.events), [("a".into(), 2), ("a".into(), 3)]);
        assert!(rest.complete);
    }

    #[test]
    fn caught_up_remote_reads_nothing_and_a_lone_oversized_event_still_moves() {
        let store = store_with(&[("a", 1, 10, 1000), ("a", 2, 20, 10)]);
        let mut vv = VersionVector::new();
        vv.insert("a".into(), 2);
        let none = store
            .events_missing_for_budget(
                &vv,
                10,
                None,
                |_, _| false,
                |_| unreachable!("nothing to read"),
            )
            .unwrap();
        assert!(none.events.is_empty() && none.complete);

        let first = store
            .events_missing_for_budget(&VersionVector::new(), 10, None, |_, _| false, sized)
            .unwrap();
        assert_eq!(keys(&first.events), [("a".into(), 1)]);
        assert!(!first.complete);
    }

    #[test]
    fn every_origin_stays_a_gap_free_prefix_when_its_clock_stepped_back() {
        // node-a's wall clock stepped back: seq 3 has an earlier HLC than seq 1 and 2.
        let store = store_with(&[
            ("node-a", 1, 50, 8),
            ("node-a", 2, 60, 8),
            ("node-a", 3, 1, 8),
            ("node-b", 1, 2, 8),
            ("node-b", 2, 70, 8),
        ]);
        let mut vv = VersionVector::new();
        let mut rounds = 0;
        loop {
            let chunk = store
                .events_missing_for_budget(&vv, 20, None, |_, _| false, sized)
                .unwrap();
            for e in &chunk.events {
                let cur = vv.entry(e.origin_node_id.clone()).or_insert(0);
                assert_eq!(e.origin_seq, *cur + 1, "{} gap", e.origin_node_id);
                *cur = e.origin_seq;
            }
            rounds += 1;
            if chunk.complete {
                break;
            }
        }
        assert_eq!(vv.get("node-a"), Some(&3));
        assert_eq!(vv.get("node-b"), Some(&2));
        assert!(rounds > 1);
    }

    #[test]
    fn local_appends_that_cannot_fit_one_frame_are_rejected_by_their_encoded_size() {
        let store = Store::open_in_memory().unwrap();
        let fits = serde_json::to_string(&"x".repeat(MAX_CAUSAL_EVENT_WIRE_BYTES - 512)).unwrap();
        // Only ~11 MiB raw, but every quote is escaped twice on the wire: ~22 MiB.
        let over = serde_json::to_string(&"\"".repeat(MAX_CAUSAL_EVENT_WIRE_BYTES / 3)).unwrap();
        store
            .append_local_causal_event("node-a", "bot_rule", "rule-1", &fits)
            .unwrap();
        let err = store
            .append_local_causal_event("node-a", "bot_rule", "rule-2", &over)
            .unwrap_err();
        assert!(
            matches!(err, StorageError::CausalEventTooLarge { ref entity_id, bytes, .. }
                if entity_id == "rule-2" && bytes > MAX_CAUSAL_EVENT_WIRE_BYTES),
            "{err:?}"
        );
        // Nothing was stored and the origin's sequence did not move.
        assert_eq!(store.version_vector().unwrap().get("node-a"), Some(&1));
    }

    #[test]
    fn wire_bytes_are_the_exact_serde_json_length() {
        let store = store_with(&[("a", 1, 10, 5)]);
        let mut ev = store
            .events_missing_for_budget(&VersionVector::new(), 100, None, |_, _| false, sized)
            .unwrap()
            .events
            .remove(0);
        ev.entity_id = "\u{1}\"\\é".into();
        assert_eq!(
            causal_event_wire_bytes(&ev),
            serde_json::to_vec(&ev).unwrap().len()
        );
    }

    #[test]
    fn a_refused_event_blocks_only_its_own_origin_from_that_seq() {
        let store = store_with(&[
            ("a", 1, 10, 8),
            ("a", 2, 20, 9),
            ("a", 3, 30, 8),
            ("b", 1, 15, 8),
            ("b", 2, 25, 8),
        ]);
        let refuse_nine =
            |ev: CausalEvent| (ev.payload_json.len() != 11).then(|| sized(ev)).flatten();
        let mut vv = VersionVector::new();
        let chunk = store
            .events_missing_for_budget(&vv, 1000, None, |_, _| false, refuse_nine)
            .unwrap();
        // The refused read ends the chunk; `b` still has a head, so it is not complete.
        assert_eq!(keys(&chunk.events), [("a".into(), 1), ("b".into(), 1)]);
        assert_eq!(chunk.blocked, [("a".to_string(), 2)]);
        assert!(!chunk.complete);
        vv.insert("a".into(), 1);
        vv.insert("b".into(), 1);
        let known = |o: &str, s: u64| (o, s) == ("a", 2);
        let next = store
            .events_missing_for_budget(&vv, 1000, chunk.next_start.as_deref(), known, refuse_nine)
            .unwrap();
        assert_eq!(keys(&next.events), [("b".into(), 2)]);
        assert!(next.complete);
        assert_eq!(next.blocked, [("a".to_string(), 2)]);
    }

    #[test]
    fn a_chunk_reads_at_most_one_refused_payload_and_the_next_moves_past_it() {
        // Many origins whose next event is refused, then healthy ones.
        let mut rows: Vec<(String, u64, i64, usize)> = (0..50)
            .map(|i| (format!("big-{i:02}"), 1, i, 500))
            .collect();
        rows.extend((0..3).map(|i| (format!("ok-{i}"), 1, 100 + i, 8)));
        let rows: Vec<(&str, u64, i64, usize)> = rows
            .iter()
            .map(|(o, s, w, l)| (o.as_str(), *s, *w, *l))
            .collect();
        let store = store_with(&rows);
        let refused = std::cell::RefCell::new(std::collections::HashSet::new());
        let vv = VersionVector::new();
        let mut start: Option<String> = None;
        let mut got = Vec::new();
        for _ in 0..200 {
            let mut refused_reads = 0;
            let chunk = store
                .events_missing_for_budget(
                    &vv,
                    10_000,
                    start.as_deref(),
                    |o, s| refused.borrow().contains(&(o.to_string(), s)),
                    |ev| {
                        if ev.payload_json.len() > 100 {
                            refused_reads += 1;
                            refused
                                .borrow_mut()
                                .insert((ev.origin_node_id.clone(), ev.origin_seq));
                            return None;
                        }
                        sized(ev)
                    },
                )
                .unwrap();
            assert!(refused_reads <= 1, "{refused_reads} refused payloads read");
            got.extend(keys(&chunk.events));
            if chunk.complete {
                break;
            }
            start = chunk.next_start;
        }
        assert_eq!(refused.borrow().len(), 50, "each refused once");
        assert_eq!(
            got,
            [("ok-0".into(), 1), ("ok-1".into(), 1), ("ok-2".into(), 1)]
        );
    }

    /// Pulls `rounds` chunks for one remote, carrying `next_start` like the Mesh engine does
    /// once a chunk is delivered (or starting over each time when `carry` is false).
    fn pull(store: &Store, vv: &mut VersionVector, budget: usize, rounds: usize, carry: bool) {
        let mut start: Option<String> = None;
        for _ in 0..rounds {
            let chunk = store
                .events_missing_for_budget(vv, budget, start.as_deref(), |_, _| false, sized)
                .unwrap();
            for e in &chunk.events {
                let cur = vv.entry(e.origin_node_id.clone()).or_insert(0);
                assert_eq!(e.origin_seq, *cur + 1, "gap-free prefix");
                *cur = e.origin_seq;
            }
            if carry {
                start = chunk.next_start;
            }
        }
    }

    #[test]
    fn three_lanes_take_turns_across_chunks_whatever_their_clocks() {
        // a and b sort first and have early clocks; each chunk holds two events.
        let mut rows = Vec::new();
        for seq in 1..=6u64 {
            rows.push(("a", seq, seq as i64, 8));
            rows.push(("b", seq, seq as i64, 8));
            rows.push(("c", seq, 10_000 + seq as i64, 8));
        }
        let store = store_with(&rows);
        let mut vv = VersionVector::new();
        pull(&store, &mut vv, 20, 3, true);
        for origin in ["a", "b", "c"] {
            assert_eq!(vv.get(origin), Some(&2), "{origin}");
        }
        let mut vv = VersionVector::new();
        pull(&store, &mut vv, 20, 3, false);
        assert_eq!(vv.get("c"), None, "without the cursor c never gets a turn");
    }

    #[test]
    fn leftover_turns_rotate_between_equal_lanes() {
        let rows: Vec<(&str, u64, i64, usize)> = (1..=6u64)
            .flat_map(|seq| [("a", seq, seq as i64, 8), ("b", seq, seq as i64, 8)])
            .collect();
        let store = store_with(&rows);
        let mut vv = VersionVector::new();
        // Three events a chunk: a gets the extra turn first, then b.
        pull(&store, &mut vv, 30, 2, true);
        assert_eq!((vv.get("a"), vv.get("b")), (Some(&3), Some(&3)));
    }

    #[test]
    fn an_origin_that_got_no_turn_goes_first_in_the_next_chunk() {
        let mut rows: Vec<(&str, u64, i64, usize)> = Vec::new();
        for seq in 1..=10u64 {
            rows.extend([("a", seq, 1, 8), ("b", seq, 1, 8), ("d", seq, 1, 8)]);
        }
        rows.push(("c", 1, 1, 243));
        let store = store_with(&rows);
        let mut vv = VersionVector::new();
        // a + b leave 230 of 250; b + c would not fit either: only c itself first does.
        pull(&store, &mut vv, 250, 2, true);
        assert_eq!(vv.get("c"), Some(&1));
    }

    #[test]
    fn a_slot_known_as_refused_is_never_read_or_sized_again() {
        let store = store_with(&[
            ("a", 1, 10, 8),
            ("a", 2, 20, 500),
            ("a", 3, 30, 8),
            ("b", 1, 15, 8),
        ]);
        let mut vv = VersionVector::new();
        vv.insert("a".into(), 1);
        let mut wired = Vec::new();
        let refused = |o: &str, s: u64| (o, s) == ("a", 2);
        let chunk = store
            .events_missing_for_budget(&vv, 1000, None, refused, |ev| {
                wired.push((ev.origin_node_id.clone(), ev.origin_seq));
                sized(ev)
            })
            .unwrap();
        assert_eq!(wired, [("b".to_string(), 1)]);
        assert_eq!(keys(&chunk.events), [("b".into(), 1)]);
        assert_eq!(chunk.blocked, [("a".to_string(), 2)]);
        assert!(chunk.complete);
        // A remote already past the refused slot is not held back by it.
        vv.insert("a".into(), 2);
        let past = store
            .events_missing_for_budget(&vv, 1000, None, refused, sized)
            .unwrap();
        assert_eq!(keys(&past.events), [("a".into(), 3), ("b".into(), 1)]);
        assert!(past.blocked.is_empty());
    }

    #[test]
    fn a_head_too_large_for_the_leftover_goes_first_next_time() {
        let mut rows: Vec<(&str, u64, i64, usize)> =
            (1..=100).map(|seq| ("a", seq, seq as i64, 8)).collect();
        rows.push(("b", 1, 1_000, 240));
        let store = store_with(&rows);
        let mut vv = VersionVector::new();
        pull(&store, &mut vv, 250, 2, true);
        assert_eq!(vv.get("b"), Some(&1));
        let mut vv = VersionVector::new();
        pull(&store, &mut vv, 250, 3, false);
        assert_eq!(
            vv.get("b"),
            None,
            "without the cursor the big head keeps losing"
        );
    }

    #[test]
    fn the_chunk_ends_at_the_first_head_that_does_not_fit() {
        let mut rows: Vec<(&str, u64, i64, usize)> =
            (1..=20).map(|seq| ("a", seq, seq as i64, 8)).collect();
        rows.push(("b", 1, 1_000, 240));
        rows.extend((1..=20).map(|seq| ("c", seq, seq as i64, 8)));
        let store = store_with(&rows);
        let reads = std::cell::Cell::new(0usize);
        let chunk = store
            .events_missing_for_budget(
                &VersionVector::new(),
                250,
                None,
                |_, _| false,
                |ev| {
                    reads.set(reads.get() + 1);
                    sized(ev)
                },
            )
            .unwrap();
        assert_eq!(keys(&chunk.events), [("a".into(), 1)]);
        assert_eq!(reads.get(), 2, "b's head read once, c's not at all");
        assert_eq!(chunk.next_start.as_deref(), Some("b"));
        assert!(!chunk.complete);
    }

    #[test]
    fn seqs_at_or_past_two_to_the_63_are_chunked_without_gaps_or_misses() {
        const HIGH: u64 = 1 << 63;
        let seqs = [1, 49, 50, i64::MAX as u64, HIGH, HIGH + 7, u64::MAX];
        let rows: Vec<(&str, u64, i64, usize)> = seqs
            .iter()
            .enumerate()
            .map(|(i, seq)| ("a", *seq, i as i64, 8))
            .collect();
        let store = store_with(&rows);
        assert_eq!(
            store.version_vector().unwrap(),
            VersionVector::from([("a".to_string(), u64::MAX)])
        );
        for seen in [0, 49, i64::MAX as u64, HIGH, HIGH + 7, u64::MAX] {
            let mut vv = VersionVector::from([("a".to_string(), seen)]);
            let mut got = Vec::new();
            for _ in 0..seqs.len() + 1 {
                let chunk = store
                    .events_missing_for_budget(&vv, 20, None, |_, _| false, sized)
                    .unwrap();
                for e in &chunk.events {
                    got.push(e.origin_seq);
                    vv.insert("a".into(), e.origin_seq);
                }
                if chunk.complete {
                    break;
                }
            }
            let want: Vec<u64> = seqs.iter().copied().filter(|s| *s > seen).collect();
            assert_eq!(got, want, "remote at {seen}");
        }
    }

    #[test]
    fn sync_reads_seek_the_primary_key_and_never_scan_the_log() {
        let store = store_with(&[("a", 1, 10, 8), ("b", 1, 10, 8)]);
        let conn = store.conn.lock().unwrap();
        for sql in [HEAD_OF_ORIGIN_SQL, EVENT_AT_SQL] {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let n = stmt.parameter_count();
            let args: Vec<rusqlite::types::Value> = (0..n)
                .map(|i| {
                    if i == 0 {
                        rusqlite::types::Value::Text("a".into())
                    } else {
                        rusqlite::types::Value::Integer(0)
                    }
                })
                .collect();
            let plan: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(args), |r| r.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert!(
                plan.iter()
                    .all(|step| step.starts_with("SEARCH causal_events")),
                "{sql}: {plan:?}"
            );
            assert!(
                !plan.iter().any(|s| s.contains("TEMP B-TREE")),
                "{sql}: {plan:?}"
            );
        }
    }
}
