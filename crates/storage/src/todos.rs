//! SQLite persistence for synced Todo items (`docs/design/todo/TODO_PANEL.md`).
//!
//! Every row stores the full JSON payload (preserving unknown `extra` fields from newer peers)
//! plus the HLC of the write that produced it. Local writes and remote L3 applies are decided
//! inside a single IMMEDIATE transaction:
//! - last-writer-wins by `(hlc_wall_ms, hlc_logical, hlc_node)`;
//! - a `deleted` tombstone is sticky: no later or concurrent write can revive the item.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use tmate_domain::{CausalEvent, HlcTimestamp, TodoItem};

use crate::{StorageError, Store};

/// L3 causal `entity_type` used to replicate [`TodoItem`] snapshots.
pub const TODO_ENTITY_TYPE: &str = "todo";

struct StoredTodo {
    item: TodoItem,
    hlc: HlcTimestamp,
}

fn load_todo(conn: &Connection, id: &str) -> Result<Option<StoredTodo>, StorageError> {
    let row: Option<(String, i64, i64, String)> = conn
        .query_row(
            "SELECT payload_json, hlc_wall_ms, hlc_logical, hlc_node FROM todos WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    row.map(|(json, wall_ms, logical, node_id)| {
        Ok(StoredTodo {
            item: serde_json::from_str(&json)?,
            hlc: HlcTimestamp {
                wall_ms,
                logical: logical.max(0) as u32,
                node_id,
            },
        })
    })
    .transpose()
}

fn save_todo(conn: &Connection, item: &TodoItem, hlc: &HlcTimestamp) -> Result<(), StorageError> {
    let json = serde_json::to_string(item)?;
    conn.execute(
        "INSERT OR REPLACE INTO todos (id, payload_json, updated_at, deleted, hlc_wall_ms, hlc_logical, hlc_node)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            item.id,
            json,
            item.updated_at_ms,
            item.deleted as i64,
            hlc.wall_ms,
            hlc.logical as i64,
            hlc.node_id
        ],
    )?;
    Ok(())
}

/// A local write's HLC must order after the stored winner even when a remote clock ran ahead,
/// otherwise peers would discard the newer local edit.
fn next_local_hlc(node_id: &str, stored: Option<&HlcTimestamp>) -> HlcTimestamp {
    let now = HlcTimestamp::now(node_id);
    match stored {
        Some(prev) if *prev >= now => prev.tick(node_id),
        _ => now,
    }
}

/// HLC LWW with a sticky tombstone. Payloads this build cannot read are skipped (the event
/// itself stays in the log for relays and later replay).
fn project_todo_event(conn: &Connection, ev: &CausalEvent) -> Result<bool, StorageError> {
    let Ok(incoming) = serde_json::from_str::<TodoItem>(&ev.payload_json) else {
        return Ok(false);
    };
    if incoming.id != ev.entity_id || incoming.id.trim().is_empty() {
        return Ok(false);
    }
    let apply = match load_todo(conn, &incoming.id)? {
        None => true,
        Some(cur) => match (cur.item.deleted, incoming.deleted) {
            (true, false) => false,
            (false, true) => true,
            _ => ev.hlc > cur.hlc,
        },
    };
    if apply {
        save_todo(conn, &incoming, &ev.hlc)?;
    }
    Ok(apply)
}

/// Idempotently (re)project every `todo` event already in the causal log, e.g. events an
/// older build stored (and relayed) without materializing. Returns how many rows changed.
pub(crate) fn replay_todo_events(conn: &Connection) -> Result<usize, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT origin_node_id, origin_seq, hlc_wall_ms, hlc_logical, entity_id, payload_json
         FROM causal_events WHERE entity_type = ?1
         ORDER BY hlc_wall_ms, hlc_logical, origin_node_id, origin_seq",
    )?;
    let events = stmt
        .query_map(params![TODO_ENTITY_TYPE], |r| {
            let node: String = r.get(0)?;
            Ok(CausalEvent {
                origin_seq: r.get::<_, i64>(1)?.max(0) as u64,
                hlc: HlcTimestamp {
                    wall_ms: r.get(2)?,
                    logical: r.get::<_, i64>(3)?.max(0) as u32,
                    node_id: node.clone(),
                },
                origin_node_id: node,
                entity_type: TODO_ENTITY_TYPE.into(),
                entity_id: r.get(4)?,
                payload_json: r.get(5)?,
                extra: Default::default(),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    let mut changed = 0;
    for ev in &events {
        if project_todo_event(conn, ev)? {
            changed += 1;
        }
    }
    Ok(changed)
}

impl Store {
    /// Insert a brand-new local Todo and append its replication event atomically.
    pub fn insert_local_todo(
        &self,
        origin_node_id: &str,
        item: &TodoItem,
    ) -> Result<CausalEvent, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if load_todo(&tx, &item.id)?.is_some() {
            return Err(StorageError::AlreadyExists(item.id.clone()));
        }
        let hlc = next_local_hlc(origin_node_id, None);
        let ev = Self::append_local_causal_event_with_hlc_locked(
            &tx,
            origin_node_id,
            TODO_ENTITY_TYPE,
            &item.id,
            &serde_json::to_string(item)?,
            hlc.clone(),
        )?;
        save_todo(&tx, item, &hlc)?;
        tx.commit()?;
        Ok(ev)
    }

    /// Read-modify-write a live local Todo in one transaction (so concurrent edits and remote
    /// applies never interleave) and append its replication event. Returns `None` when the item
    /// is unknown or already deleted. Unknown `extra` fields are preserved because the stored
    /// record is mutated in place.
    pub fn mutate_local_todo(
        &self,
        origin_node_id: &str,
        id: &str,
        mutate: impl FnOnce(&mut TodoItem),
    ) -> Result<Option<TodoItem>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(StoredTodo {
            item: mut todo,
            hlc: stored_hlc,
        }) = load_todo(&tx, id)?
        else {
            return Ok(None);
        };
        if todo.deleted {
            return Ok(None);
        }
        mutate(&mut todo);
        todo.id = id.to_string();
        let hlc = next_local_hlc(origin_node_id, Some(&stored_hlc));
        Self::append_local_causal_event_with_hlc_locked(
            &tx,
            origin_node_id,
            TODO_ENTITY_TYPE,
            id,
            &serde_json::to_string(&todo)?,
            hlc.clone(),
        )?;
        save_todo(&tx, &todo, &hlc)?;
        tx.commit()?;
        Ok(Some(todo))
    }

    /// Record a replicated `todo` causal event and materialize it in ONE IMMEDIATE transaction,
    /// so the version vector (derived from `causal_events`) never advances past a projection
    /// that failed. Returns `None` when the event was already stored, else whether the
    /// projected row changed. Storage errors roll back both writes and are returned.
    pub fn apply_remote_todo_event(&self, ev: &CausalEvent) -> Result<Option<bool>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::insert_causal_event_locked(&tx, ev)? {
            return Ok(None);
        }
        let changed = project_todo_event(&tx, ev)?;
        tx.commit()?;
        Ok(Some(changed))
    }

    /// Materialize a replicated `todo` causal event. Returns whether the stored row changed.
    pub fn apply_remote_todo(&self, ev: &CausalEvent) -> Result<bool, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = project_todo_event(&tx, ev)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Fetch a Todo by id, including tombstones.
    pub fn get_todo(&self, id: &str) -> Result<Option<TodoItem>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Ok(load_todo(&conn, id)?.map(|s| s.item))
    }

    /// List live (non-deleted) Todos, most recently updated first.
    pub fn list_todos(&self) -> Result<Vec<TodoItem>, StorageError> {
        self.list_todos_where("WHERE deleted = 0")
    }

    /// List every Todo including tombstones, so a subscriber that missed change notices can
    /// also learn about deletions.
    pub fn list_todos_with_tombstones(&self) -> Result<Vec<TodoItem>, StorageError> {
        self.list_todos_where("")
    }

    fn list_todos_where(&self, filter: &str) -> Result<Vec<TodoItem>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(&format!(
            "SELECT payload_json FROM todos {filter} ORDER BY updated_at DESC, id ASC"
        ))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn todo(id: &str, title: &str) -> TodoItem {
        TodoItem {
            id: id.into(),
            title: title.into(),
            created_at_ms: 1,
            updated_at_ms: 1,
            ..Default::default()
        }
    }

    fn remote_ev(seq: u64, wall_ms: i64, node: &str, item: &TodoItem) -> CausalEvent {
        CausalEvent {
            origin_node_id: node.into(),
            origin_seq: seq,
            hlc: HlcTimestamp {
                wall_ms,
                logical: 0,
                node_id: node.into(),
            },
            entity_type: TODO_ENTITY_TYPE.into(),
            entity_id: item.id.clone(),
            payload_json: serde_json::to_string(item).unwrap(),
            extra: Default::default(),
        }
    }

    #[test]
    fn local_todo_crud_appends_causal_events_and_hides_tombstones() {
        let store = Store::open_in_memory().unwrap();
        let ev = store
            .insert_local_todo("node-a", &todo("todo-1", "write tests"))
            .unwrap();
        assert_eq!(ev.entity_type, "todo");
        assert_eq!(store.list_todos().unwrap().len(), 1);

        let upd = store
            .mutate_local_todo("node-a", "todo-1", |t| t.title = "write more tests".into())
            .unwrap()
            .unwrap();
        assert_eq!(upd.title, "write more tests");
        store
            .mutate_local_todo("node-a", "todo-1", |t| t.deleted = true)
            .unwrap()
            .unwrap();
        assert!(store.list_todos().unwrap().is_empty());
        assert!(store.get_todo("todo-1").unwrap().unwrap().deleted);
        assert!(
            store
                .mutate_local_todo("node-a", "todo-1", |t| t.deleted = false)
                .unwrap()
                .is_none(),
            "a tombstone can never be edited back to life"
        );
        let events = store
            .list_causal_events_of_type_after("todo", 0)
            .unwrap()
            .len();
        assert_eq!(events, 3);
        assert!(
            store
                .insert_local_todo("node-a", &todo("todo-1", "dup"))
                .is_err()
        );
    }

    #[test]
    fn remote_todo_apply_is_hlc_lww_and_order_independent() {
        let older = remote_ev(1, 1_000, "node-b", &todo("todo-x", "old"));
        let newer = remote_ev(2, 2_000, "node-b", &todo("todo-x", "new"));
        for order in [[&older, &newer], [&newer, &older]] {
            let store = Store::open_in_memory().unwrap();
            for ev in order {
                store.apply_remote_todo(ev).unwrap();
            }
            assert_eq!(store.get_todo("todo-x").unwrap().unwrap().title, "new");
        }
    }

    #[test]
    fn remote_todo_tombstone_wins_regardless_of_arrival_order() {
        let mut dead = todo("todo-x", "gone");
        dead.deleted = true;
        let delete = remote_ev(1, 1_000, "node-b", &dead);
        let later_edit = remote_ev(1, 5_000, "node-c", &todo("todo-x", "edited"));
        for order in [[&delete, &later_edit], [&later_edit, &delete]] {
            let store = Store::open_in_memory().unwrap();
            for ev in order {
                store.apply_remote_todo(ev).unwrap();
            }
            assert!(store.get_todo("todo-x").unwrap().unwrap().deleted);
            assert!(store.list_todos().unwrap().is_empty());
        }
    }

    #[test]
    fn local_edit_orders_after_a_remote_write_from_a_clock_ahead() {
        let store = Store::open_in_memory().unwrap();
        let far_future = chrono::Utc::now().timestamp_millis() + 3_600_000;
        store
            .apply_remote_todo(&remote_ev(
                1,
                far_future,
                "node-b",
                &todo("todo-x", "remote"),
            ))
            .unwrap();
        store
            .mutate_local_todo("node-a", "todo-x", |t| t.title = "local".into())
            .unwrap()
            .unwrap();
        let (_, local_ev) = store
            .list_causal_events_of_type_after("todo", 0)
            .unwrap()
            .into_iter()
            .last()
            .unwrap();
        assert!(local_ev.hlc.wall_ms >= far_future && local_ev.origin_node_id == "node-a");

        // A peer holding the remote write must accept the local edit.
        let peer = Store::open_in_memory().unwrap();
        peer.apply_remote_todo(&remote_ev(
            1,
            far_future,
            "node-b",
            &todo("todo-x", "remote"),
        ))
        .unwrap();
        assert!(peer.apply_remote_todo(&local_ev).unwrap());
        assert_eq!(peer.get_todo("todo-x").unwrap().unwrap().title, "local");
    }

    #[test]
    fn todo_unknown_fields_survive_remote_apply_and_local_edit() {
        let store = Store::open_in_memory().unwrap();
        let mut item = todo("todo-x", "future");
        item.extra
            .insert("future_field".into(), serde_json::json!({"k": 1}));
        store
            .apply_remote_todo(&remote_ev(1, 1_000, "node-b", &item))
            .unwrap();
        let edited = store
            .mutate_local_todo("node-a", "todo-x", |t| t.title = "edited".into())
            .unwrap()
            .unwrap();
        assert_eq!(edited.extra["future_field"]["k"], 1);
        let (_, ev) = store
            .list_causal_events_of_type_after("todo", 0)
            .unwrap()
            .into_iter()
            .last()
            .unwrap();
        assert!(ev.payload_json.contains("future_field"));
    }

    fn insert_raw_event(conn: &Connection, ev: &CausalEvent) {
        conn.execute(
            "INSERT INTO causal_events (origin_node_id, origin_seq, hlc_wall_ms, hlc_logical, entity_type, entity_id, payload_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                ev.origin_node_id,
                ev.origin_seq as i64,
                ev.hlc.wall_ms,
                ev.hlc.logical as i64,
                ev.entity_type,
                ev.entity_id,
                ev.payload_json
            ],
        )
        .unwrap();
    }

    #[test]
    fn failed_projection_rolls_back_the_event_and_the_version_vector() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_todo BEFORE INSERT ON todos
                 BEGIN SELECT RAISE(ABORT, 'injected projection failure'); END;",
            )
            .unwrap();
        let ev = remote_ev(1, 1_000, "node-b", &todo("todo-x", "x"));
        assert!(store.apply_remote_todo_event(&ev).is_err());
        assert!(
            !store.version_vector().unwrap().contains_key("node-b"),
            "the version vector must not advance past a failed projection"
        );
        assert!(
            store
                .list_causal_events_of_type_after("todo", 0)
                .unwrap()
                .is_empty()
        );

        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_todo")
            .unwrap();
        assert_eq!(store.apply_remote_todo_event(&ev).unwrap(), Some(true));
        assert_eq!(store.apply_remote_todo_event(&ev).unwrap(), None);
        assert_eq!(store.version_vector().unwrap()["node-b"], 1);
        assert_eq!(store.get_todo("todo-x").unwrap().unwrap().title, "x");
    }

    #[test]
    fn opening_a_v1_db_creates_todos_and_replays_logged_todo_events() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tmated.db");
        let backups = dir.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let mut dead = todo("todo-dead", "gone");
        dead.deleted = true;
        let events = [
            remote_ev(1, 1_000, "node-b", &todo("todo-live", "old")),
            remote_ev(2, 2_000, "node-b", &todo("todo-live", "new")),
            remote_ev(3, 1_500, "node-b", &todo("todo-dead", "alive")),
            remote_ev(4, 1_600, "node-b", &dead),
            remote_ev(5, 9_000, "node-c", &todo("todo-dead", "late edit")),
        ];
        {
            // A v1 DB as a pre-todo build leaves it: no `todos` table, yet relayed todo events.
            let store = Store::open(&db_path).unwrap();
            let conn = store.conn.lock().unwrap();
            conn.execute_batch(
                "DROP TABLE todos;
                 UPDATE meta SET value = '1' WHERE key = 'schema_version';",
            )
            .unwrap();
            for ev in &events {
                insert_raw_event(&conn, ev);
            }
        }
        let v1_backup = backups.join("tmated-pre-upgrade.db");
        std::fs::copy(&db_path, &v1_backup).unwrap();
        assert_eq!(Store::read_schema_version(&db_path).unwrap(), Some(1));

        for _ in 0..2 {
            let store = Store::open(&db_path).expect("v1 DB opens and migrates to v2");
            assert_eq!(
                store.get_meta("schema_version").unwrap().as_deref(),
                Some("2")
            );
            assert_eq!(store.get_todo("todo-live").unwrap().unwrap().title, "new");
            assert!(store.get_todo("todo-dead").unwrap().unwrap().deleted);
            let live: Vec<_> = store
                .list_todos()
                .unwrap()
                .into_iter()
                .map(|t| t.id)
                .collect();
            assert_eq!(live, ["todo-live"]);
        }

        // Rolling back to a v1 build needs the pre-upgrade v1 backup.
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(Store::validate_downgrade_backup(&db_path, 1, &empty, None).is_err());
        assert_eq!(
            Store::validate_downgrade_backup(&db_path, 1, &backups, None).unwrap(),
            Some(v1_backup)
        );
    }

    #[test]
    fn a_failed_v1_to_v2_replay_leaves_a_plain_v1_db_without_todos() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tmated.db");
        {
            let store = Store::open(&db_path).unwrap();
            let conn = store.conn.lock().unwrap();
            conn.execute_batch(
                "DROP TABLE todos;
                 UPDATE meta SET value = '1' WHERE key = 'schema_version';",
            )
            .unwrap();
            insert_raw_event(&conn, &remote_ev(1, 1_000, "node-b", &todo("todo-x", "x")));
            // A corrupt HLC the replay cannot read.
            conn.execute(
                "UPDATE causal_events SET hlc_wall_ms = 'not-a-clock' WHERE entity_type = 'todo'",
                [],
            )
            .unwrap();
        }
        assert!(Store::open(&db_path).is_err(), "replay fails");

        let conn = Connection::open(&db_path).unwrap();
        let has_todos: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'todos'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0;
        assert!(
            !has_todos,
            "the todos DDL rolled back with the failed replay"
        );
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, "1");
        // Exactly the tables a v1 build accepts.
        let v1: std::collections::BTreeSet<&str> =
            crate::BASELINE_V1_TABLES.iter().map(|(t, _)| *t).collect();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap();
        let tables: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for t in &tables {
            assert!(v1.contains(t.as_str()), "{t} is not a v1 table");
        }
    }

    #[test]
    fn remote_todo_with_mismatched_entity_id_is_ignored() {
        let store = Store::open_in_memory().unwrap();
        let mut ev = remote_ev(1, 1_000, "node-b", &todo("todo-x", "x"));
        ev.entity_id = "todo-other".into();
        assert!(!store.apply_remote_todo(&ev).unwrap());
        assert!(store.get_todo("todo-x").unwrap().is_none());
    }
}
