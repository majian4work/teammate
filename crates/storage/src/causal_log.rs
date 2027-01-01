//! Read paths and indexes of the `causal_events` log.
//!
//! Every hot query must be answered from an index: the log grows with every pane/server
//! snapshot, so a full scan (or a temp B-tree sort of it) on the Mesh probe path turns into a
//! sustained disk read/write storm. `causal_log_hot_queries_never_scan_causal_events` pins the
//! plans of the SQL constants below.

use rusqlite::{Connection, params};
use tmate_domain::{CausalEvent, HlcTimestamp, VersionVector};

use crate::{StorageError, Store};

/// Additive indexes only: older Epoch 1 builds open (and keep maintaining) them as-is.
pub(crate) const CREATE_CAUSAL_EVENT_INDEXES_SQL: &str = r#"
    CREATE INDEX IF NOT EXISTS idx_causal_events_type_entity_origin
        ON causal_events (entity_type, entity_id, origin_node_id);
    CREATE INDEX IF NOT EXISTS idx_causal_events_type
        ON causal_events (entity_type);
"#;

pub(crate) const TOMBSTONE_BY_OWNER_SQL: &str = "SELECT 1 FROM causal_events
     WHERE entity_type = ?1 AND entity_id = ?2 AND origin_node_id = ?3 LIMIT 1";
pub(crate) const EVENT_OF_ENTITY_SQL: &str =
    "SELECT 1 FROM causal_events WHERE entity_type = ?1 AND entity_id = ?2 LIMIT 1";
pub(crate) const EVENTS_OF_TYPE_AFTER_SQL: &str =
    "SELECT rowid, origin_node_id, origin_seq, hlc_wall_ms, hlc_logical, entity_id, payload_json
     FROM causal_events WHERE entity_type = ?1 AND rowid > ?2 ORDER BY rowid ASC";
pub(crate) const ENTITY_IDS_OF_ORIGIN_SQL: &str = "SELECT DISTINCT entity_id FROM causal_events
     WHERE entity_type = ?2 AND origin_node_id = ?1";
pub(crate) const EVENTS_OF_TYPE_SQL: &str =
    "SELECT origin_node_id, hlc_wall_ms, hlc_logical, payload_json
     FROM causal_events
     WHERE entity_type = ?1";
pub(crate) const NEXT_SEQ_BASE_SQL: &str =
    "SELECT COALESCE(MAX(origin_seq), 0) FROM causal_events WHERE origin_node_id = ?1";
pub(crate) const TEAM_DELETED_IDS_SQL: &str =
    "SELECT entity_id FROM causal_events WHERE entity_type = 'team_deleted'";
pub(crate) const FIRST_ORIGIN_SQL: &str = "SELECT MIN(origin_node_id) FROM causal_events";
pub(crate) const NEXT_ORIGIN_SQL: &str =
    "SELECT MIN(origin_node_id) FROM causal_events WHERE origin_node_id > ?1";
const MAX_SEQ_OF_ORIGIN_SQL: &str =
    "SELECT MAX(origin_seq) FROM causal_events WHERE origin_node_id = ?1";
/// `u64` seqs are stored as `i64`, so seqs `>= 2^63` sit below zero; their unsigned max is the
/// largest negative value.
const MAX_HIGH_SEQ_OF_ORIGIN_SQL: &str =
    "SELECT MAX(origin_seq) FROM causal_events WHERE origin_node_id = ?1 AND origin_seq < 0";
const EVENTS_OF_ORIGIN_IN_SQL: &str =
    "SELECT origin_seq, hlc_wall_ms, hlc_logical, entity_type, entity_id, payload_json, extra_json
     FROM causal_events WHERE origin_node_id = ?1 AND origin_seq >= ?2 AND origin_seq <= ?3";

/// The unsigned seq range `[first, u64::MAX]` as stored `i64` ranges (inclusive): one per
/// sign half it touches, each order-preserving under the `as i64` cast.
pub(crate) fn stored_seq_ranges(first: u64) -> impl Iterator<Item = (i64, i64)> {
    const HIGH: u64 = 1 << 63;
    let low = (first < HIGH).then_some((first as i64, i64::MAX));
    let high = Some((first.max(HIGH) as i64, -1));
    low.into_iter().chain(high)
}

/// Pages handed back per `PRAGMA incremental_vacuum(N)` statement (one store-lock hold).
pub(crate) const VACUUM_PAGES_PER_SLICE: u32 = 256;
/// Pages handed back per maintenance pass; the rest follows on the next pass.
pub(crate) const MAX_VACUUM_PAGES_PER_PASS: u32 = 16_384;

/// Per-connection tuning: sorts and temp indexes stay in RAM instead of spilling to temp files,
/// and a 16 MiB page cache keeps the hot indexes resident.
pub(crate) fn configure_connection(conn: &Connection) -> Result<(), StorageError> {
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "cache_size", -16_000i64)?;
    Ok(())
}

/// Per-origin `MAX(origin_seq)`, two index seeks per origin (a loose index scan) instead of
/// walking the whole primary-key index.
pub(crate) fn version_vector_locked(conn: &Connection) -> Result<VersionVector, StorageError> {
    let mut next_origin = conn.prepare_cached(NEXT_ORIGIN_SQL)?;
    let mut max_seq = conn.prepare_cached(MAX_SEQ_OF_ORIGIN_SQL)?;
    let mut max_high_seq = conn.prepare_cached(MAX_HIGH_SEQ_OF_ORIGIN_SQL)?;
    let mut vv = VersionVector::new();
    let mut origin: Option<String> = conn
        .prepare_cached(FIRST_ORIGIN_SQL)?
        .query_row([], |r| r.get(0))?;
    while let Some(cur) = origin {
        let high: Option<i64> = max_high_seq.query_row(params![cur], |r| r.get(0))?;
        let seq = match high {
            Some(seq) => seq,
            None => max_seq.query_row(params![cur], |r| r.get(0))?,
        };
        origin = next_origin.query_row(params![cur], |r| r.get(0))?;
        vv.insert(cur, seq as u64);
    }
    Ok(vv)
}

/// Stored events the holder of `remote_vv` has not seen, ordered by HLC. Only origins the
/// remote is behind on are read, each as a primary-key range, so a caught-up peer costs a
/// handful of index seeks rather than a scan and sort of the whole log.
pub(crate) fn events_missing_for_locked(
    conn: &Connection,
    remote_vv: &VersionVector,
) -> Result<Vec<CausalEvent>, StorageError> {
    let local_vv = version_vector_locked(conn)?;
    let mut stmt = conn.prepare_cached(EVENTS_OF_ORIGIN_IN_SQL)?;
    let mut missing = Vec::new();
    for (origin, local_max) in &local_vv {
        let seen = remote_vv.get(origin).copied().unwrap_or(0);
        if *local_max <= seen {
            continue;
        }
        for (lo, hi) in stored_seq_ranges(seen + 1) {
            let rows = stmt.query_map(params![origin, lo, hi], |row| {
                let extra_json: Option<String> = row.get(6)?;
                Ok(CausalEvent {
                    origin_node_id: origin.clone(),
                    origin_seq: row.get::<_, i64>(0)? as u64,
                    hlc: HlcTimestamp {
                        wall_ms: row.get(1)?,
                        logical: row.get::<_, i64>(2)? as u32,
                        node_id: origin.clone(),
                    },
                    entity_type: row.get(3)?,
                    entity_id: row.get(4)?,
                    payload_json: row.get(5)?,
                    extra: extra_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str(raw).ok())
                        .unwrap_or_default(),
                })
            })?;
            for ev in rows {
                missing.push(ev?);
            }
        }
    }
    missing.sort_by(|a, b| {
        (
            a.hlc.wall_ms,
            a.hlc.logical,
            a.origin_seq,
            &a.origin_node_id,
        )
            .cmp(&(
                b.hlc.wall_ms,
                b.hlc.logical,
                b.origin_seq,
                &b.origin_node_id,
            ))
    });
    Ok(missing)
}

impl Store {
    /// Hands free pages back to the OS with `PRAGMA incremental_vacuum(N)`, `per_slice` pages a
    /// store-lock hold and at most `max_pages` in all; returns how many were freed. A no-op
    /// unless the DB uses `auto_vacuum = INCREMENTAL` (otherwise SQLite reuses free pages for
    /// new rows).
    pub(crate) fn vacuum_freelist(
        &self,
        per_slice: u32,
        max_pages: u32,
    ) -> Result<u32, StorageError> {
        let per_slice = per_slice.max(1);
        let mut freed = 0u32;
        while freed < max_pages {
            let conn = self.conn.lock().expect("store mutex poisoned");
            let auto_vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
            let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
            if auto_vacuum != 2 || free <= 0 {
                break;
            }
            let n = per_slice.min(max_pages - freed);
            // One page is freed per result-row step, so the statement must be stepped to the end.
            let mut stmt = conn.prepare(&format!("PRAGMA incremental_vacuum({n})"))?;
            let mut rows = stmt.query([])?;
            while rows.next()?.is_some() {}
            drop(rows);
            drop(stmt);
            let after: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
            let step = (free - after).max(0) as u32;
            if step == 0 {
                break;
            }
            freed += step;
        }
        Ok(freed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(origin: &str, seq: u64, wall: i64, ty: &str, id: &str, payload: &str) -> CausalEvent {
        CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: seq,
            hlc: HlcTimestamp {
                wall_ms: wall,
                logical: 0,
                node_id: origin.into(),
            },
            entity_type: ty.into(),
            entity_id: id.into(),
            payload_json: payload.into(),
            extra: Default::default(),
        }
    }

    fn plan(conn: &Connection, sql: &str) -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let n = stmt.parameter_count();
        let args: Vec<String> = (0..n).map(|_| "x".to_string()).collect();
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                r.get::<_, String>(3)
            })
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap().join(" | ")
    }

    #[test]
    fn causal_log_hot_queries_never_scan_causal_events() {
        let store = Store::open_in_memory().unwrap();
        for seq in 1..=50u64 {
            let ty = ["pane", "server", "team_message", "workspace"][seq as usize % 4];
            store
                .apply_remote_causal_event(&ev("node-a", seq, seq as i64, ty, "e", "{}"))
                .unwrap();
        }
        let conn = store.conn.lock().unwrap();
        conn.execute_batch("ANALYZE").unwrap();
        let pragma = |name: &str| -> i64 {
            conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(pragma("temp_store"), 2, "temp_store = MEMORY");
        assert_eq!(pragma("cache_size"), -16_000);
        const BY_ENTITY: &str =
            "idx_causal_events_type_entity_origin (entity_type=? AND entity_id=?";
        const BY_TYPE: &str = "idx_causal_events_type (entity_type=?";
        const BY_ORIGIN: &str = "sqlite_autoindex_causal_events_1 (origin_node_id=?";
        let hot = [
            (TOMBSTONE_BY_OWNER_SQL, BY_ENTITY),
            (EVENT_OF_ENTITY_SQL, BY_ENTITY),
            (EVENTS_OF_TYPE_AFTER_SQL, BY_TYPE),
            (
                ENTITY_IDS_OF_ORIGIN_SQL,
                "idx_causal_events_type_entity_origin (entity_type=?",
            ),
            (EVENTS_OF_TYPE_SQL, "(entity_type=?"),
            (TEAM_DELETED_IDS_SQL, "(entity_type=?"),
            (NEXT_SEQ_BASE_SQL, BY_ORIGIN),
            (MAX_SEQ_OF_ORIGIN_SQL, BY_ORIGIN),
            (
                MAX_HIGH_SEQ_OF_ORIGIN_SQL,
                "sqlite_autoindex_causal_events_1 (origin_node_id=? AND origin_seq<?)",
            ),
            (
                EVENTS_OF_ORIGIN_IN_SQL,
                "sqlite_autoindex_causal_events_1 (origin_node_id=? AND origin_seq>? AND origin_seq<?)",
            ),
            (
                FIRST_ORIGIN_SQL,
                "SEARCH causal_events USING COVERING INDEX",
            ),
            (
                NEXT_ORIGIN_SQL,
                "sqlite_autoindex_causal_events_1 (origin_node_id>?",
            ),
        ];
        for (sql, index) in hot {
            let p = plan(&conn, sql);
            assert!(
                !p.contains("SCAN causal_events")
                    && !p.contains("TEMP B-TREE FOR ORDER BY")
                    && p.contains(index),
                "{sql}\n=> {p}"
            );
        }
    }

    #[test]
    fn events_missing_for_matches_full_log_filter_per_origin() {
        let store = Store::open_in_memory().unwrap();
        let mut all = Vec::new();
        for (i, origin) in ["node-a", "node-b", "node-c"].iter().enumerate() {
            for seq in 1..=6u64 {
                let e = ev(origin, seq, (seq * 10 + i as u64) as i64, "pane", "p", "{}");
                store.apply_remote_causal_event(&e).unwrap();
                all.push(e);
            }
        }
        let remote = VersionVector::from([("node-a".to_string(), 6), ("node-b".to_string(), 2)]);
        let got: Vec<_> = store
            .events_missing_for(&remote)
            .unwrap()
            .into_iter()
            .map(|e| (e.origin_node_id, e.origin_seq))
            .collect();
        let mut want: Vec<_> = all
            .iter()
            .filter(|e| e.origin_seq > remote.get(&e.origin_node_id).copied().unwrap_or(0))
            .collect();
        want.sort_by_key(|e| (e.hlc.wall_ms, e.hlc.logical, e.origin_seq));
        let want: Vec<_> = want
            .into_iter()
            .map(|e| (e.origin_node_id.clone(), e.origin_seq))
            .collect();
        assert_eq!(got, want);
        assert!(
            store
                .events_missing_for(&store.version_vector().unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn version_vector_reads_every_origin_including_empty_id() {
        let store = Store::open_in_memory().unwrap();
        for (origin, seq) in [("", 3), ("node-a", 1), ("node-a", 7), ("node-z", 2)] {
            store
                .apply_remote_causal_event(&ev(origin, seq, 1, "team_message", "m", "{}"))
                .unwrap();
        }
        assert_eq!(
            store.version_vector().unwrap(),
            VersionVector::from([
                (String::new(), 3),
                ("node-a".to_string(), 7),
                ("node-z".to_string(), 2),
            ])
        );
    }

    #[test]
    fn seqs_at_or_past_two_to_the_63_are_neither_missed_nor_misordered() {
        const HIGH: u64 = 1 << 63;
        let store = Store::open_in_memory().unwrap();
        let seqs = [1, 49, 50, i64::MAX as u64, HIGH, HIGH + 7, u64::MAX];
        for (i, seq) in seqs.iter().enumerate() {
            store
                .apply_remote_causal_event(&ev("node-a", *seq, i as i64, "pane", "p", "{}"))
                .unwrap();
        }
        store
            .apply_remote_causal_event(&ev("node-b", 50, 0, "pane", "p", "{}"))
            .unwrap();
        assert_eq!(
            store.version_vector().unwrap(),
            VersionVector::from([("node-a".to_string(), u64::MAX), ("node-b".to_string(), 50)])
        );
        let missing = |seen: u64| -> Vec<u64> {
            let remote = VersionVector::from([("node-a".to_string(), seen)]);
            store
                .events_missing_for(&remote)
                .unwrap()
                .into_iter()
                .filter(|e| e.origin_node_id == "node-a")
                .map(|e| e.origin_seq)
                .collect()
        };
        for seen in [0, 49, i64::MAX as u64, HIGH, HIGH + 7, u64::MAX] {
            let want: Vec<u64> = seqs.iter().copied().filter(|s| *s > seen).collect();
            assert_eq!(missing(seen), want, "remote at {seen}");
        }
    }

    /// A store with `auto_vacuum = INCREMENTAL` holding free pages.
    fn store_with_free_pages() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tmated.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let big = format!("\"{}\"", "x".repeat(8 * 1024));
        for seq in 1..=30u64 {
            store
                .apply_remote_causal_event(&ev("node-a", seq, seq as i64, "blob", "b", &big))
                .unwrap();
        }
        store
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM causal_events", [])
            .unwrap();
        (dir, store)
    }

    fn free_pages(store: &Store) -> i64 {
        store
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn capped_vacuum_carries_over_to_passes_that_delete_nothing() {
        let (_dir, store) = store_with_free_pages();
        let mut left = free_pages(&store);
        assert!(left > 10, "{left}");
        while left > 0 {
            let pruned = store.prune_team_messages_capped(0, 30, 500, 4).unwrap();
            assert_eq!(pruned.total(), 0);
            let now = free_pages(&store);
            assert_eq!(now, (left - 4).max(0));
            left = now;
        }
    }

    #[test]
    fn vacuum_freelist_respects_its_page_caps() {
        let (_dir, store) = store_with_free_pages();
        let before = free_pages(&store);
        assert!(before > 10, "{before}");
        assert_eq!(store.vacuum_freelist(2, 5).unwrap(), 5);
        assert_eq!(free_pages(&store), before - 5);
        assert_eq!(
            store.vacuum_freelist(3, u32::MAX).unwrap() as i64,
            before - 5
        );
        assert_eq!(free_pages(&store), 0);
    }
}
