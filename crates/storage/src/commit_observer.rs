//! Row-level, in-order notification of committed writes (Epoch 2 publisher, §9.5).
//!
//! Lets the owner publish each committed change from the point of commit instead of relying
//! on every write path to announce itself, or on re-reading rows later (which would merge
//! two commits to one row, and lose a create followed by a delete).
//!
//! Once [`Store::load_observed`] opens the gate, connection-local `TEMP` triggers append
//! every write to an [observed table](OBSERVED_TABLES) to a `TEMP` changelog. The changelog
//! is written inside the same statement and transaction, so a failed statement, a
//! rolled-back savepoint or a rolled-back transaction leaves nothing behind. When the
//! [`ConnGuard`] that made the writes is released outside a transaction, the changelog is
//! drained and delivered in write order, while the connection is still locked, so no later
//! write can be delivered before it.
//!
//! Until the gate opens there are no triggers, and releasing a guard costs one relaxed
//! atomic load: the default Epoch 1 write path takes no extra lock and makes no allocation.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LockResult, Mutex, MutexGuard, OnceLock, PoisonError};

use rusqlite::{Connection, params};

use crate::{StorageError, Store, TEAM_REPORT_META_PREFIX};

/// Tables whose writes are captured, as `(table, key column, value column)`. All `meta`
/// writes are captured; [`Store::load_observed`] returns only the Team report rows.
pub const OBSERVED_TABLES: &[(&str, &str, &str)] = &[
    ("servers", "id", "payload_json"),
    ("workspaces", "id", "payload_json"),
    ("panes", "id", "payload_json"),
    ("teams", "id", "payload_json"),
    ("approvals", "id", "payload_json"),
    ("team_messages", "id", "payload_json"),
    ("dispatches", "id", "payload_json"),
    ("todos", "id", "payload_json"),
    ("meta", "key", "value"),
];

const CHANGELOG: &str = "tm_epoch2_changes";

/// One row write of an observed table, in statement order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedRow {
    pub table: &'static str,
    pub key: String,
    /// The value column after the write; `None` when the row was deleted.
    pub value: Option<String>,
    /// The write was an `INSERT` (including `INSERT OR REPLACE` over a stored row) rather
    /// than an `UPDATE`.
    pub inserted: bool,
}

/// The committed writes made while one connection guard was held, in write order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObservedCommit {
    /// Increases by one per delivered batch; see [`ObservedLoad::last_seq`].
    pub seq: u64,
    pub rows: Vec<ObservedRow>,
    /// False when the changelog could not be read: the reader must reload from storage.
    pub complete: bool,
}

/// The observed tables as stored at one instant (see [`Store::load_observed`]).
#[derive(Debug, Default)]
pub struct ObservedLoad {
    /// Every batch delivered with `seq <= last_seq` is already reflected in `rows`.
    pub last_seq: u64,
    /// One row per stored key (`inserted` is false).
    pub rows: Vec<ObservedRow>,
}

/// Receives committed writes in commit order, while the store is still locked: it must not
/// call back into the [`Store`] and must not block.
pub type CommitObserver = Arc<dyn Fn(ObservedCommit) + Send + Sync>;

/// The store's connection, with the commit capture attached once an observer is set.
pub(crate) struct ObservedConn {
    conn: Mutex<Connection>,
    capture: OnceLock<Arc<Capture>>,
}

/// A locked connection. Releasing it outside a transaction delivers the writes committed
/// through it.
pub(crate) struct ConnGuard<'a> {
    guard: MutexGuard<'a, Connection>,
    capture: Option<&'a Capture>,
}

struct Capture {
    gate: Arc<AtomicBool>,
    observer: CommitObserver,
    /// Only touched with the connection locked.
    next_seq: AtomicU64,
    /// `total_changes()` after the last drain: an unchanged count means nothing to drain.
    drained_at: AtomicU64,
}

impl ObservedConn {
    pub(crate) fn new(conn: Connection) -> Self {
        Self {
            conn: Mutex::new(conn),
            capture: OnceLock::new(),
        }
    }

    pub(crate) fn lock(&self) -> LockResult<ConnGuard<'_>> {
        let capture = self.capture.get().map(|c| &**c);
        match self.conn.lock() {
            Ok(guard) => Ok(ConnGuard { guard, capture }),
            Err(poisoned) => Err(PoisonError::new(ConnGuard {
                guard: poisoned.into_inner(),
                capture,
            })),
        }
    }
}

impl Deref for ConnGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.guard
    }
}

impl DerefMut for ConnGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.guard
    }
}

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        let Some(capture) = self.capture else { return };
        if !capture.gate.load(Ordering::Relaxed) {
            return;
        }
        // A transaction left open is drained by the guard that finishes it.
        if !self.guard.is_autocommit()
            || self.guard.total_changes() == capture.drained_at.load(Ordering::Relaxed)
        {
            return;
        }
        let commit = match drain(&self.guard) {
            Ok(rows) if rows.is_empty() => None,
            Ok(rows) => Some(ObservedCommit {
                seq: 0,
                rows,
                complete: true,
            }),
            Err(_) => Some(ObservedCommit::default()),
        };
        capture
            .drained_at
            .store(self.guard.total_changes(), Ordering::Relaxed);
        if let Some(commit) = commit {
            let seq = capture.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
            (capture.observer)(ObservedCommit { seq, ..commit });
        }
    }
}

fn observed_table(name: &str) -> Option<&'static str> {
    OBSERVED_TABLES.iter().find(|t| t.0 == name).map(|t| t.0)
}

/// Takes every logged write, oldest first, and clears the changelog.
fn drain(conn: &Connection) -> rusqlite::Result<Vec<ObservedRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT tbl, k, v, ins FROM temp.{CHANGELOG} ORDER BY seq"
    ))?;
    let rows = stmt
        .query_map([], |r| {
            let table: String = r.get(0)?;
            Ok((table, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .filter_map(|row| match row {
            Ok((table, key, value, inserted)) => observed_table(&table).map(|table| {
                Ok(ObservedRow {
                    table,
                    key,
                    value,
                    inserted,
                })
            }),
            Err(e) => Some(Err(e)),
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    conn.prepare_cached(&format!("DELETE FROM temp.{CHANGELOG}"))?
        .execute([])?;
    Ok(rows)
}

/// The `TEMP` changelog and the triggers that fill it. `TEMP` objects belong to this
/// connection only; unqualified names inside a trigger body resolve to `temp` first.
fn install_triggers(conn: &Connection) -> rusqlite::Result<()> {
    let mut sql = format!(
        "CREATE TEMP TABLE IF NOT EXISTS {CHANGELOG} (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            tbl TEXT NOT NULL, k TEXT NOT NULL, v TEXT, ins INTEGER NOT NULL);"
    );
    for &(table, key, value) in OBSERVED_TABLES {
        sql.push_str(&format!(
            "CREATE TEMP TRIGGER IF NOT EXISTS tm_epoch2_{table}_i AFTER INSERT ON main.{table}
             BEGIN INSERT INTO {CHANGELOG}(tbl, k, v, ins)
                   VALUES ('{table}', NEW.{key}, NEW.{value}, 1); END;
             CREATE TEMP TRIGGER IF NOT EXISTS tm_epoch2_{table}_u AFTER UPDATE ON main.{table}
             BEGIN INSERT INTO {CHANGELOG}(tbl, k, v, ins)
                   SELECT '{table}', OLD.{key}, NULL, 0 WHERE OLD.{key} IS NOT NEW.{key};
                   INSERT INTO {CHANGELOG}(tbl, k, v, ins)
                   VALUES ('{table}', NEW.{key}, NEW.{value}, 0); END;
             CREATE TEMP TRIGGER IF NOT EXISTS tm_epoch2_{table}_d AFTER DELETE ON main.{table}
             BEGIN INSERT INTO {CHANGELOG}(tbl, k, v, ins)
                   VALUES ('{table}', OLD.{key}, NULL, 0); END;"
        ));
    }
    conn.execute_batch(&sql)
}

impl Store {
    /// Attaches `observer` to the shared connection. It receives nothing until
    /// [`Self::load_observed`] opens `gate`. Only the first call takes effect.
    pub fn set_commit_observer(
        &self,
        gate: Arc<AtomicBool>,
        observer: CommitObserver,
    ) -> Result<(), StorageError> {
        let _conn = self.conn.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.conn.capture.set(Arc::new(Capture {
            gate,
            observer,
            next_seq: AtomicU64::new(0),
            drained_at: AtomicU64::new(0),
        }));
        Ok(())
    }

    /// Opens the observer's gate and returns every observed row as stored now (`meta`: the
    /// Team report rows). Taken under the connection lock, so each later write is delivered
    /// with a `seq` above [`ObservedLoad::last_seq`] and every earlier one is in the rows.
    /// The gate opens only when the whole load succeeds; a failed load can be retried.
    pub fn load_observed(&self) -> Result<ObservedLoad, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let Some(capture) = conn.capture else {
            return Ok(ObservedLoad::default());
        };
        let opening = !capture.gate.load(Ordering::Relaxed);
        if opening {
            install_triggers(&conn)?;
            conn.execute(&format!("DELETE FROM temp.{CHANGELOG}"), [])?;
            capture
                .drained_at
                .store(conn.total_changes(), Ordering::Relaxed);
        }
        let mut rows = Vec::new();
        for &(table, key_col, value_col) in OBSERVED_TABLES {
            let filter = if table == "meta" {
                format!(
                    " WHERE substr({key_col}, 1, {}) = ?1",
                    TEAM_REPORT_META_PREFIX.len()
                )
            } else {
                String::new()
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT {key_col}, {value_col} FROM main.{table}{filter} ORDER BY {key_col}"
            ))?;
            let map = |r: &rusqlite::Row<'_>| {
                Ok(ObservedRow {
                    table,
                    key: r.get(0)?,
                    value: Some(r.get(1)?),
                    inserted: false,
                })
            };
            let found: Vec<ObservedRow> = if filter.is_empty() {
                stmt.query_map([], map)?.collect::<Result<_, _>>()?
            } else {
                stmt.query_map(params![TEAM_REPORT_META_PREFIX], map)?
                    .collect::<Result<_, _>>()?
            };
            rows.extend(found);
        }
        if opening {
            capture.gate.store(true, Ordering::Relaxed);
        }
        let last_seq = capture.next_seq.load(Ordering::Relaxed);
        Ok(ObservedLoad { last_seq, rows })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Seen = Arc<Mutex<Vec<ObservedCommit>>>;

    fn recording_store() -> (Store, Seen) {
        let store = Store::open_in_memory().unwrap();
        let seen: Seen = Arc::default();
        let sink = seen.clone();
        store
            .set_commit_observer(
                Arc::default(),
                Arc::new(move |c| sink.lock().unwrap().push(c)),
            )
            .unwrap();
        store.load_observed().unwrap();
        (store, seen)
    }

    fn rows(seen: &Seen) -> Vec<Vec<(String, Option<String>)>> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|c| {
                c.rows
                    .iter()
                    .map(|r| (format!("{}/{}", r.table, r.key), r.value.clone()))
                    .collect()
            })
            .collect()
    }

    fn report(key: &str, v: &str) -> (String, Option<String>) {
        (
            format!("meta/{TEAM_REPORT_META_PREFIX}{key}"),
            Some(v.into()),
        )
    }

    fn set_report(store: &Store, key: &str, v: &str) {
        store
            .set_meta(&format!("{TEAM_REPORT_META_PREFIX}{key}"), v)
            .unwrap();
    }

    #[test]
    fn delivers_every_commit_in_order_with_its_rows() {
        let (store, seen) = recording_store();
        set_report(&store, "a", "1");
        set_report(&store, "a", "2");
        store.set_meta("counter", "7").unwrap();
        {
            let mut conn = store.conn.lock().unwrap();
            let tx = conn.transaction().unwrap();
            tx.execute(
                "INSERT INTO meta(key, value) VALUES (?1, '1')",
                params![format!("{TEAM_REPORT_META_PREFIX}b")],
            )
            .unwrap();
            tx.execute(
                "DELETE FROM meta WHERE key = ?1",
                params![format!("{TEAM_REPORT_META_PREFIX}a")],
            )
            .unwrap();
            tx.execute("DELETE FROM teams WHERE id = 'none'", [])
                .unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(
            rows(&seen),
            vec![
                vec![report("a", "1")],
                // `INSERT OR REPLACE` over a stored row.
                vec![report("a", "2")],
                vec![("meta/counter".to_string(), Some("7".into()))],
                vec![
                    report("b", "1"),
                    (format!("meta/{TEAM_REPORT_META_PREFIX}a"), None)
                ],
            ]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.iter().map(|c| c.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert!(seen.iter().all(|c| c.complete));
        assert!(seen[0].rows[0].inserted);
    }

    #[test]
    fn updates_rekeys_and_truncates_are_row_exact() {
        let (store, seen) = recording_store();
        let conn = store.conn.lock().unwrap();
        conn.execute_batch(
            "INSERT INTO teams(id, payload_json, updated_at) VALUES ('t1', 'a', 'x');
             INSERT INTO teams(id, payload_json, updated_at) VALUES ('t1', 'b', 'x')
               ON CONFLICT(id) DO UPDATE SET payload_json = excluded.payload_json;
             UPDATE teams SET id = 't2';
             INSERT INTO teams(id, payload_json, updated_at) VALUES ('t3', 'c', 'x');
             DELETE FROM teams;",
        )
        .unwrap();
        drop(conn);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let got: Vec<_> = seen[0]
            .rows
            .iter()
            .map(|r| (r.key.as_str(), r.value.as_deref(), r.inserted))
            .collect();
        assert_eq!(
            got,
            vec![
                ("t1", Some("a"), true),
                ("t1", Some("b"), false),
                ("t1", None, false),
                ("t2", Some("b"), false),
                ("t3", Some("c"), true),
                ("t2", None, false),
                ("t3", None, false),
            ]
        );
    }

    #[test]
    fn rolled_back_writes_are_never_reported() {
        let (store, seen) = recording_store();
        {
            let mut conn = store.conn.lock().unwrap();
            let tx = conn.transaction().unwrap();
            tx.execute("INSERT INTO meta(key, value) VALUES ('a', '1')", [])
                .unwrap();
            tx.rollback().unwrap();
        }
        // A failing autocommit statement rolls back on its own.
        let dup = store.conn.lock().unwrap().execute(
            "INSERT INTO meta(key, value) VALUES ('x', '1'), ('x', '2')",
            [],
        );
        assert!(dup.is_err());
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO audit_log(id, timestamp, payload_json) VALUES ('x', 't', '{}')",
                [],
            )
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch(
                "BEGIN; INSERT INTO meta(key, value) VALUES ('s1', '1');
                 SAVEPOINT sp; INSERT INTO meta(key, value) VALUES ('s2', '1');
                 ROLLBACK TO sp; COMMIT;",
            )
            .unwrap();
        }
        // Unobserved tables deliver nothing; of the savepoint, only what was kept.
        assert_eq!(
            rows(&seen),
            vec![vec![("meta/s1".to_string(), Some("1".into()))]]
        );
        assert_eq!(store.get_meta("a").unwrap(), None);
    }

    #[test]
    fn a_commit_followed_by_an_empty_rollback_under_one_lock_is_delivered() {
        let (store, seen) = recording_store();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES (?1, '1')",
                params![format!("{TEAM_REPORT_META_PREFIX}a")],
            )
            .unwrap();
            conn.execute_batch("BEGIN; ROLLBACK;").unwrap();
        }
        assert_eq!(rows(&seen), vec![vec![report("a", "1")]]);
    }

    #[test]
    fn a_transaction_spanning_guards_is_delivered_once_it_ends() {
        let (store, seen) = recording_store();
        let key = format!("{TEAM_REPORT_META_PREFIX}a");
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("BEGIN").unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES (?1, '1')",
                params![key],
            )
            .unwrap();
        }
        assert!(seen.lock().unwrap().is_empty());
        store.conn.lock().unwrap().execute_batch("COMMIT").unwrap();
        assert_eq!(rows(&seen), vec![vec![report("a", "1")]]);
    }

    #[test]
    fn nothing_is_captured_until_the_gate_opens() {
        let store = Store::open_in_memory().unwrap();
        let calls: Arc<Mutex<usize>> = Arc::default();
        let sink = calls.clone();
        let gate = Arc::new(AtomicBool::new(false));
        store
            .set_commit_observer(gate.clone(), Arc::new(move |_| *sink.lock().unwrap() += 1))
            .unwrap();
        set_report(&store, "a", "1");
        assert_eq!(*calls.lock().unwrap(), 0);
        let triggers: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM temp.sqlite_master WHERE type = 'trigger'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(triggers, 0);

        let load = store.load_observed().unwrap();
        assert!(gate.load(Ordering::Relaxed));
        assert_eq!(load.last_seq, 0);
        assert_eq!(
            load.rows,
            vec![ObservedRow {
                table: "meta",
                key: format!("{TEAM_REPORT_META_PREFIX}a"),
                value: Some("1".into()),
                inserted: false,
            }]
        );
        set_report(&store, "a", "2");
        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(store.load_observed().unwrap().last_seq, 1);
    }
}
