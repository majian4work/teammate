//! Bounded `SyncBatch` chunks.
//!
//! A whole missing log can serialize far past `tmate_protocol::MAX_FRAME_BYTES` (a 40k-event
//! log is ~55 MB). Such a frame is rejected by `write_frame` after being built, so the batch
//! is never acknowledged and every anti-entropy round rebuilt it again: a steady read storm
//! and hundreds of MB of transient heap per peer per round. Each frame now carries at most
//! [`MAX_SYNC_BATCH_BYTES`] and the rest follows in later frames / rounds; each chunk is read
//! from storage up to the budget only (`Store::events_missing_for_budget`), never by
//! materializing the whole missing log first.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use tmate_domain::{CausalEvent, VersionVector};
use tmate_storage::{
    MAX_CAUSAL_EVENT_WIRE_BYTES, MissingChunk, SYNC_BATCH_ENVELOPE_BYTES, StorageError, Store,
    causal_event_wire_bytes,
};

/// Serialized size cap of one whole `SyncBatch` frame, well under `MAX_FRAME_BYTES`. The one
/// exception is a chunk's first event, always sent even when larger on its own: it may be up
/// to one whole frame (`MAX_CAUSAL_EVENT_WIRE_BYTES`, 16 MiB with the envelope).
pub(crate) const MAX_SYNC_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// Budget for the events of one `SyncBatch`, each sized with one separating comma: the frame
/// is `SYNC_BATCH_ENVELOPE_BYTES` (33) + their sizes - 1, so it stays under
/// [`MAX_SYNC_BATCH_BYTES`].
const SYNC_BATCH_EVENTS_BUDGET: usize = MAX_SYNC_BATCH_BYTES - SYNC_BATCH_ENVELOPE_BYTES;

/// A map holding at most `cap` entries, evicting the oldest inserted key first.
struct Fifo<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V> Default for Fifo<K, V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K: Hash + Eq + Clone, V> Fifo<K, V> {
    fn insert(&mut self, key: K, value: V, cap: usize) {
        if !self.map.contains_key(&key) {
            if self.order.len() >= cap
                && let Some(oldest) = self.order.pop_front()
            {
                self.map.remove(&oldest);
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(key, value);
    }

    fn remove(&mut self, key: &K) {
        if self.map.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }
}

/// Sync state shared by every round and every peer.
///
/// - `refused`: stored slots `(origin, seq)` too large for one frame. Stored events never
///   change, so later chunks stop the origin there without reading or sizing the multi-MiB
///   payload again under the store lock, and it is logged once. Past the cap the oldest is
///   forgotten (and would be re-sized once if still needed).
/// - `cursors`: per peer (stable NodeId) and [`Direction`], where its next chunk starts the
///   origin round-robin, advanced only once a chunk was delivered, so no lagging origin is
///   starved across chunks. Our pushes and its pulls interleave independently, so each keeps
///   its own cursor: a late push ack never rewinds the pull cursor, or the reverse.
#[derive(Clone, Default)]
pub(crate) struct SyncSlots(Arc<Mutex<SlotSets>>);

/// Which stream a chunk belongs to: our push round to the peer, or its `SyncRequest` pull.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Direction {
    Push,
    Pull,
}

#[derive(Default)]
struct SlotSets {
    refused: Fifo<(String, u64), ()>,
    cursors: Fifo<(Direction, String), String>,
    #[cfg(test)]
    refusals: usize,
}

impl SyncSlots {
    const MAX_REFUSED: usize = 1024;
    const MAX_PEERS: usize = 256;

    /// The next bounded chunk of events `remote_vv` is missing for `peer`, ready for a
    /// `SyncBatch`. Call [`Self::delivered`] with it once the peer got it.
    pub(crate) fn missing_chunk(
        &self,
        store: &Store,
        direction: Direction,
        peer: &str,
        remote_vv: &VersionVector,
    ) -> Result<MissingChunk, StorageError> {
        self.chunk(store, direction, peer, remote_vv, false)
    }

    /// [`Self::missing_chunk`] holding only the origin the round-robin is at; [`Self::delivered`]
    /// then moves on to the next origin.
    pub(crate) fn missing_lane_chunk(
        &self,
        store: &Store,
        direction: Direction,
        peer: &str,
        remote_vv: &VersionVector,
    ) -> Result<MissingChunk, StorageError> {
        self.chunk(store, direction, peer, remote_vv, true)
    }

    fn chunk(
        &self,
        store: &Store,
        direction: Direction,
        peer: &str,
        remote_vv: &VersionVector,
        one_lane: bool,
    ) -> Result<MissingChunk, StorageError> {
        let start = self
            .0
            .lock()
            .expect("sync slots lock")
            .cursors
            .map
            .get(&(direction, peer.to_string()))
            .cloned();
        let is_refused = |origin: &str, seq: u64| {
            self.0
                .lock()
                .expect("sync slots lock")
                .refused
                .map
                .contains_key(&(origin.to_string(), seq))
        };
        let to_wire = |ev| match try_wire(ev) {
            Ok(wire) => Some(wire),
            Err(refused) => {
                self.refuse(&refused.0, refused.1);
                None
            }
        };
        let (budget, start) = (SYNC_BATCH_EVENTS_BUDGET, start.as_deref());
        if one_lane {
            store.events_missing_for_budget_of_one_lane(
                remote_vv, budget, start, is_refused, to_wire,
            )
        } else {
            store.events_missing_for_budget(remote_vv, budget, start, is_refused, to_wire)
        }
    }

    /// `peer` is done with `chunk`: its next chunk starts the round-robin where this one left
    /// off. Only scheduling moves; what `peer` holds is tracked by its version vector alone.
    pub(crate) fn delivered(&self, direction: Direction, peer: &str, chunk: &MissingChunk) {
        let mut sets = self.0.lock().expect("sync slots lock");
        let key = (direction, peer.to_string());
        match &chunk.next_start {
            Some(origin) => sets
                .cursors
                .insert(key, origin.clone(), 2 * Self::MAX_PEERS),
            None => sets.cursors.remove(&key),
        }
    }

    #[cfg(test)]
    pub(crate) fn cursor(&self, direction: Direction, peer: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .cursors
            .map
            .get(&(direction, peer.to_string()))
            .cloned()
    }

    fn refuse(&self, ev: &CausalEvent, bytes: usize) {
        let mut sets = self.0.lock().expect("sync slots lock");
        sets.refused.insert(
            (ev.origin_node_id.clone(), ev.origin_seq),
            (),
            Self::MAX_REFUSED,
        );
        #[cfg(test)]
        {
            sets.refusals += 1;
        }
        drop(sets);
        tracing::error!(
            origin = %ev.origin_node_id,
            seq = ev.origin_seq,
            entity_type = %ev.entity_type,
            entity_id = %ev.entity_id,
            bytes,
            max = MAX_CAUSAL_EVENT_WIRE_BYTES,
            "causal event exceeds one Mesh frame; replication of this origin is blocked from this seq"
        );
    }
}

/// Prepare a stored event for a `SyncBatch` frame, returning it with its exact wire size
/// (its `serde_json` bytes plus the separating comma).
///
/// An event too large for one frame (only possible for events stored before local writes were
/// capped, or relayed from a node without the cap) is refused: it is never replaced by a
/// placeholder, since the receiver would then count the slot as received and lose its
/// update or deletion for good. Its origin stops there (see `MissingChunk::blocked`) while
/// every other origin keeps flowing.
fn try_wire(ev: CausalEvent) -> Result<(CausalEvent, usize), Box<(CausalEvent, usize)>> {
    let ev = if ev.entity_type == "server" {
        crate::sanitize_causal_event_for_wire(&ev)
    } else {
        ev
    };
    let bytes = causal_event_wire_bytes(&ev);
    if bytes > MAX_CAUSAL_EVENT_WIRE_BYTES {
        return Err(Box::new((ev, bytes)));
    }
    Ok((ev, bytes + 1))
}

#[cfg(test)]
pub(crate) fn wire_event(ev: CausalEvent) -> Option<(CausalEvent, usize)> {
    try_wire(ev).ok()
}

/// Whether a received chunk may have been cut at the budget, so another pull is worthwhile.
pub(crate) fn chunk_may_be_truncated(events: &[CausalEvent]) -> bool {
    events
        .iter()
        .map(causal_event_wire_bytes)
        .fold(0usize, usize::saturating_add)
        >= MAX_SYNC_BATCH_BYTES / 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmate_domain::HlcTimestamp;

    fn ev(origin: &str, seq: u64, wall_ms: i64, payload_len: usize) -> CausalEvent {
        CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: seq,
            hlc: HlcTimestamp {
                wall_ms,
                logical: 0,
                node_id: origin.into(),
            },
            entity_type: "pane".into(),
            entity_id: format!("pane-{origin}-{seq}"),
            payload_json: format!("\"{}\"", "x".repeat(payload_len)),
            extra: Default::default(),
        }
    }

    /// Simulates the receiver: per-origin MAX(seq) of stored events.
    fn receive(vv: &mut VersionVector, chunk: &[CausalEvent]) {
        let mut chunk = chunk.to_vec();
        chunk.sort_by(|a, b| {
            (&a.origin_node_id, a.origin_seq).cmp(&(&b.origin_node_id, b.origin_seq))
        });
        for e in &chunk {
            let cur = vv.entry(e.origin_node_id.clone()).or_insert(0);
            assert_eq!(
                e.origin_seq,
                *cur + 1,
                "chunk must continue {} without a gap",
                e.origin_node_id
            );
            *cur = e.origin_seq;
        }
    }

    fn store_of(events: &[CausalEvent]) -> tmate_storage::Store {
        let store = tmate_storage::Store::open_in_memory().unwrap();
        for e in events {
            store.apply_remote_causal_event(e).unwrap();
        }
        store
    }

    #[test]
    fn oversized_log_splits_into_frames_that_fit_and_cover_everything() {
        // ~55 MB of payload across two origins: the case that never fit one frame.
        let mut events = Vec::new();
        for seq in 1..=400u64 {
            events.push(ev("node-a", seq, seq as i64 * 2, 70_000));
            events.push(ev("node-b", seq, seq as i64 * 2 + 1, 70_000));
        }
        let total = events.len();
        let store = store_of(&events);
        let mut vv = VersionVector::new();
        let mut frames = 0;
        let mut seen = 0;
        loop {
            let chunk = SyncSlots::default()
                .missing_chunk(&store, Direction::Push, "peer", &vv)
                .unwrap();
            assert!(!chunk.events.is_empty());
            let wire = serde_json::to_vec(&tmate_protocol::MeshFrame::SyncBatch {
                events: chunk.events.clone(),
            })
            .unwrap();
            assert!(wire.len() <= MAX_SYNC_BATCH_BYTES, "{} bytes", wire.len());
            receive(&mut vv, &chunk.events);
            seen += chunk.events.len();
            frames += 1;
            if chunk.complete {
                break;
            }
        }
        assert_eq!(seen, total);
        assert_eq!(vv.get("node-a"), Some(&400));
        assert_eq!(vv.get("node-b"), Some(&400));
        assert!(frames > 1);
    }

    #[test]
    fn a_whole_batch_frame_envelope_included_stays_within_the_batch_cap() {
        // Three events whose sizes (with commas) add up to exactly the cap: the envelope
        // leaves room for two only.
        let mut events = vec![ev("node-a", 1, 1, 1_400_000), ev("node-a", 2, 2, 1_400_000)];
        let used: usize = events.iter().map(|e| causal_event_wire_bytes(e) + 1).sum();
        let mut last = ev("node-a", 3, 3, 0);
        let base = causal_event_wire_bytes(&last) + 1;
        last = ev("node-a", 3, 3, MAX_SYNC_BATCH_BYTES - used - base);
        assert_eq!(
            used + causal_event_wire_bytes(&last) + 1,
            MAX_SYNC_BATCH_BYTES
        );
        events.push(last);
        let store = store_of(&events);
        let chunk = SyncSlots::default()
            .missing_chunk(&store, Direction::Push, "peer", &VersionVector::new())
            .unwrap();
        assert_eq!(chunk.events.len(), 2);
        let wire = serde_json::to_vec(&tmate_protocol::MeshFrame::SyncBatch {
            events: chunk.events,
        })
        .unwrap();
        assert!(wire.len() <= MAX_SYNC_BATCH_BYTES, "{}", wire.len());
    }

    #[test]
    fn a_lone_first_event_may_exceed_the_batch_cap_but_never_one_frame() {
        let events = vec![ev("node-a", 1, 1, 6 * 1024 * 1024), ev("node-a", 2, 2, 10)];
        let store = store_of(&events);
        let chunk = SyncSlots::default()
            .missing_chunk(&store, Direction::Push, "peer", &VersionVector::new())
            .unwrap();
        assert_eq!(chunk.events.len(), 1);
        let wire = serde_json::to_vec(&tmate_protocol::MeshFrame::SyncBatch {
            events: chunk.events,
        })
        .unwrap();
        assert!(wire.len() > MAX_SYNC_BATCH_BYTES);
        assert!(wire.len() <= tmate_protocol::MAX_FRAME_BYTES);
    }

    #[test]
    fn sync_slots_remember_refusals_and_advance_a_peer_only_once_delivered() {
        let mut big = ev("node-b", 1, 1, 0);
        big.entity_id = "\u{1}".repeat(3 * 1024 * 1024);
        let mut events = vec![big];
        // Each chunk holds two of these.
        for seq in 1..=4 {
            events.push(ev("node-a", seq, seq as i64, 1_500_000));
            events.push(ev("node-c", seq, 10_000 + seq as i64, 1_500_000));
        }
        let store = store_of(&events);
        let slots = SyncSlots::default();
        let push = Direction::Push;
        let mut vv = VersionVector::new();
        let first = slots.missing_chunk(&store, push, "peer-1", &vv).unwrap();
        // The refused read ends the chunk.
        assert_eq!(first.blocked, [("node-b".to_string(), 1)]);
        assert_eq!(keys(&first.events), [("node-a".to_string(), 1)]);
        // Not delivered: the same peer starts over from the same place, now skipping the
        // refused slot without reading it.
        let again = slots.missing_chunk(&store, push, "peer-1", &vv).unwrap();
        assert_eq!(
            keys(&again.events),
            [("node-a".to_string(), 1), ("node-c".to_string(), 1)]
        );
        receive(&mut vv, &again.events);
        slots.delivered(push, "peer-1", &again);
        let second = slots.missing_chunk(&store, push, "peer-1", &vv).unwrap();
        assert_eq!(second.blocked, [("node-b".to_string(), 1)]);
        assert_eq!(
            keys(&second.events),
            [("node-c".to_string(), 2), ("node-a".to_string(), 2)],
            "the round-robin moved on"
        );
        // Another peer has its own cursor.
        let other = slots
            .missing_chunk(&store, push, "peer-2", &VersionVector::new())
            .unwrap();
        assert_eq!(other.events[0].origin_node_id, "node-a");
        assert_eq!(slots.0.lock().unwrap().refusals, 1, "read and sized once");
    }

    #[test]
    fn a_late_push_ack_never_moves_the_same_peers_pull_cursor() {
        let mut events = Vec::new();
        for seq in 1..=4 {
            for origin in ["node-a", "node-b", "node-c"] {
                events.push(ev(origin, seq, seq as i64, 1_500_000));
            }
        }
        let store = store_of(&events);
        let slots = SyncSlots::default();
        let vv = VersionVector::new();
        // A push round builds its chunk; meanwhile the same peer pulls and gets its reply.
        let pushed = slots
            .missing_chunk(&store, Direction::Push, "peer-1", &vv)
            .unwrap();
        let pulled = slots
            .missing_chunk(&store, Direction::Pull, "peer-1", &vv)
            .unwrap();
        slots.delivered(Direction::Pull, "peer-1", &pulled);
        let mut after_pull = vv.clone();
        receive(&mut after_pull, &pulled.events);
        let pull_next = slots
            .missing_chunk(&store, Direction::Pull, "peer-1", &after_pull)
            .unwrap();
        slots.delivered(Direction::Pull, "peer-1", &pull_next);
        let pull_cursor = slots.cursor(Direction::Pull, "peer-1");
        assert!(pull_cursor.is_some());
        // The push ack arrives late: it advances only the push cursor.
        slots.delivered(Direction::Push, "peer-1", &pushed);
        assert_eq!(slots.cursor(Direction::Pull, "peer-1"), pull_cursor);
        assert_eq!(
            slots.cursor(Direction::Push, "peer-1"),
            pushed.next_start.clone()
        );
        assert_ne!(
            pull_cursor, pushed.next_start,
            "the late ack would rewind the pull"
        );
    }

    #[test]
    fn refused_slots_and_peer_cursors_stay_bounded_oldest_first() {
        let mut fifo = Fifo::default();
        for i in 0..5u64 {
            fifo.insert(("o".to_string(), i), (), 3);
        }
        assert_eq!(fifo.map.len(), 3);
        assert!(!fifo.map.contains_key(&("o".to_string(), 1)));
        assert!(fifo.map.contains_key(&("o".to_string(), 4)));
        fifo.insert(("o".to_string(), 2), (), 3);
        fifo.remove(&("o".to_string(), 3));
        assert_eq!(fifo.order.len(), 2);
        fifo.insert(("o".to_string(), 9), (), 3);
        fifo.insert(("o".to_string(), 10), (), 3);
        assert!(!fifo.map.contains_key(&("o".to_string(), 2)));
        assert_eq!(fifo.map.len(), fifo.order.len());
    }

    fn keys(events: &[CausalEvent]) -> Vec<(String, u64)> {
        events
            .iter()
            .map(|e| (e.origin_node_id.clone(), e.origin_seq))
            .collect()
    }

    #[test]
    fn event_limits_are_pinned_to_the_real_mesh_frame() {
        assert_eq!(
            tmate_storage::MAX_CAUSAL_EVENT_WIRE_BYTES + tmate_storage::SYNC_BATCH_ENVELOPE_BYTES,
            tmate_protocol::MAX_FRAME_BYTES
        );
        let empty =
            serde_json::to_vec(&tmate_protocol::MeshFrame::SyncBatch { events: vec![] }).unwrap();
        assert_eq!(empty.len(), tmate_storage::SYNC_BATCH_ENVELOPE_BYTES);
        let e = ev("node-a", 1, 1, 10);
        let one = serde_json::to_vec(&tmate_protocol::MeshFrame::SyncBatch {
            events: vec![e.clone()],
        })
        .unwrap();
        assert_eq!(
            one.len(),
            tmate_storage::SYNC_BATCH_ENVELOPE_BYTES + causal_event_wire_bytes(&e)
        );
    }

    /// Writes as close to the limit as admission allows, with content whose every byte
    /// expands on the wire (quotes, backslashes, control characters, in metadata too).
    #[test]
    fn every_event_admitted_by_local_writes_fits_one_real_frame_even_when_escape_heavy() {
        let mut e = ev("node-a", 1, 1, 0);
        e.entity_type = "bot_rule".into();
        e.entity_id = "\u{1}\"\\".repeat(1000);
        let fill = |n: usize| {
            let inner: String = "\u{1}\"\\\u{1f}".chars().cycle().take(n).collect();
            serde_json::to_string(&inner).unwrap()
        };
        let admitted = |e: &CausalEvent| {
            tmate_storage::check_causal_event_size(
                &e.origin_node_id,
                &e.entity_type,
                &e.entity_id,
                &e.payload_json,
            )
            .is_ok()
        };
        // Largest admitted payload (binary search over the raw inner length).
        let (mut lo, mut hi) = (0usize, 16 * 1024 * 1024);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            e.payload_json = fill(mid);
            if admitted(&e) { lo = mid } else { hi = mid - 1 }
        }
        e.payload_json = fill(lo);
        assert!(admitted(&e));
        e.origin_seq = i64::MAX as u64;
        e.hlc.wall_ms = i64::MIN;
        e.hlc.logical = u32::MAX;
        let (wire, _) = wire_event(e.clone()).expect("an admitted event must travel");
        assert_eq!(wire, e);
        let frame =
            serde_json::to_vec(&tmate_protocol::MeshFrame::SyncBatch { events: vec![wire] })
                .unwrap();
        assert!(
            frame.len() <= tmate_protocol::MAX_FRAME_BYTES,
            "{}",
            frame.len()
        );
        // The admission limit is tight: one more escaped byte no longer fits.
        assert!(
            frame.len() > tmate_protocol::MAX_FRAME_BYTES - 64,
            "{}",
            frame.len()
        );
        e.payload_json = fill(lo + 1);
        assert!(!admitted(&e));
    }

    #[test]
    fn metadata_made_of_control_characters_is_refused_by_its_encoded_size() {
        // 3 MiB raw, 18 MiB once every byte becomes `\u0001`.
        let id = "\u{1}".repeat(3 * 1024 * 1024);
        let err =
            tmate_storage::check_causal_event_size("node-a", "bot_rule", &id, "null").unwrap_err();
        assert!(matches!(
            err,
            tmate_storage::StorageError::CausalEventTooLarge { bytes, .. }
                if bytes > tmate_protocol::MAX_FRAME_BYTES
        ));
    }

    #[test]
    fn a_stored_event_is_refused_by_its_encoded_size_not_its_raw_size() {
        // Relayed before the cap: 3 MiB raw, 18 MiB once encoded.
        let mut e = ev("node-a", 1, 1, 0);
        e.entity_id = "\u{1}".repeat(3 * 1024 * 1024);
        assert!(wire_event(e).is_none());
    }

    fn todo_ev(seq: u64, wall_ms: i64, item: &tmate_domain::TodoItem) -> CausalEvent {
        CausalEvent {
            origin_node_id: "node-a".into(),
            origin_seq: seq,
            hlc: HlcTimestamp {
                wall_ms,
                logical: 0,
                node_id: "node-a".into(),
            },
            entity_type: tmate_storage::TODO_ENTITY_TYPE.into(),
            entity_id: item.id.clone(),
            payload_json: serde_json::to_string(item).unwrap(),
            extra: Default::default(),
        }
    }

    /// A stored event too large for one frame (written before the cap) is never sent as a
    /// stand-in: the receiver's vector would count it and the deletion would be lost for good.
    /// Its origin stops there, reported as blocked, and every other origin still syncs.
    #[test]
    fn an_oversized_stored_todo_tombstone_blocks_its_origin_instead_of_being_lost() {
        let live = tmate_domain::TodoItem {
            id: "todo-1".into(),
            title: "ship it".into(),
            created_at_ms: 1,
            updated_at_ms: 1,
            ..Default::default()
        };
        let mut dead = live.clone();
        dead.deleted = true;
        dead.updated_at_ms = 2;
        dead.note = Some("\u{1}".repeat(3 * 1024 * 1024));
        let mut after = live.clone();
        after.id = "todo-2".into();
        let sender = tmate_storage::Store::open_in_memory().unwrap();
        for e in [
            todo_ev(1, 10, &live),
            todo_ev(2, 20, &dead),
            todo_ev(3, 30, &after),
        ] {
            sender.apply_remote_todo_event(&e).unwrap();
        }
        for seq in 1..=5 {
            sender
                .apply_remote_causal_event(&ev("node-b", seq, seq as i64, 100_000))
                .unwrap();
        }
        let receiver = tmate_storage::Store::open_in_memory().unwrap();
        receiver
            .apply_remote_todo_event(&todo_ev(1, 10, &live))
            .unwrap();

        let slots = SyncSlots::default();
        let mut blocked = Vec::new();
        for _ in 0..10 {
            let vv = receiver.version_vector().unwrap();
            let chunk = slots
                .missing_chunk(&sender, Direction::Push, "receiver", &vv)
                .unwrap();
            slots.delivered(Direction::Push, "receiver", &chunk);
            blocked.extend(chunk.blocked.iter().cloned());
            for e in &chunk.events {
                if e.entity_type == tmate_storage::TODO_ENTITY_TYPE {
                    receiver.apply_remote_todo_event(e).unwrap();
                } else {
                    receiver.apply_remote_causal_event(e).unwrap();
                }
            }
            if chunk.complete {
                break;
            }
        }
        let vv = receiver.version_vector().unwrap();
        assert_eq!(
            vv.get("node-a"),
            Some(&1),
            "the vector must not pass the tombstone"
        );
        assert_eq!(vv.get("node-b"), Some(&5), "other origins keep syncing");
        assert!(blocked.contains(&("node-a".to_string(), 2)));
        assert!(!receiver.get_todo("todo-1").unwrap().unwrap().deleted);
        assert!(receiver.get_todo("todo-2").unwrap().is_none());
    }
}
