//! SQLite storage engine for `tmated` using WAL mode, Expand-Contract migrations,
//! causal event log replication, and online-upgrade WAL checkpoint + snapshot backup.

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tmate_domain::{
    ApprovalItem, ApprovalStatus, AuditEntry, BotRule, BotRun, CausalEvent, DynamicCredentialState,
    HlcTimestamp, PaneRecord, ServerRecord, VersionVector, WorkspaceRecord,
};

pub const STORAGE_EPOCH: i64 = 1;
/// Epoch 1 storage schema. History (Expand-only):
/// - `v1`: Epoch 1 baseline (`BASELINE_V1_TABLES`).
/// - `v2`: adds the synced `todos` projection (`V2_EXPAND_TABLES`); opening a `v1` DB creates it
///   and replays `todo` events already in the causal log. A `v1` build refuses a `v2` DB, and
///   downgrading requires restoring a pre-upgrade `v1` backup.
pub const SCHEMA_VERSION: i64 = 2;

/// `meta` key prefix of the durable Team report inbox (see [`Store::merge_team_report`]).
/// `meta` key prefix of persisted Team report deliveries.
pub const TEAM_REPORT_META_PREFIX: &str = "team_report:";
/// Causal event `entity_type` that replicates Team report deliveries between owners.
pub const TEAM_REPORT_ENTITY_TYPE: &str = "team_report";
/// Team Chat keeps this many most recent UTC days that have messages, per Team.
pub const TEAM_MESSAGE_RETENTION_ACTIVE_DAYS: usize = 30;
/// Hard cap of stored Team Chat messages per Team; the oldest are trimmed first.
pub const TEAM_MESSAGE_MAX_PER_TEAM: usize = 100_000;
/// Messages whose Team row is missing are kept this long before being treated as orphans.
pub const TEAM_MESSAGE_ORPHAN_GRACE_MS: i64 = 24 * 60 * 60 * 1000;

/// Delivered Team reports kept for history views beyond which the oldest are pruned.
pub const TEAM_REPORT_MAX_DELIVERED: usize = 2000;

/// What one [`Store::prune_team_reports`] pass removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TeamReportPrune {
    /// Delivered longer ago than the retention window.
    pub expired: usize,
    /// Delivered, but beyond [`TEAM_REPORT_MAX_DELIVERED`] newer delivered reports.
    pub over_cap: usize,
    /// Recipient pane or Team is gone: can never be delivered.
    pub undeliverable: usize,
}

impl TeamReportPrune {
    pub fn total(&self) -> usize {
        self.expired + self.over_cap + self.undeliverable
    }
}

/// Runs `PRAGMA incremental_vacuum` to completion: it frees one page per result row step, so
/// `execute_batch` (which stops after the first step) would release almost nothing.
fn step_incremental_vacuum(conn: &Connection) -> Result<(), StorageError> {
    let mut stmt = conn.prepare("PRAGMA incremental_vacuum")?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

/// Rows removed by one [`Store::prune_team_messages`] pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TeamMessagePrune {
    pub orphaned: usize,
    pub expired: usize,
    pub over_cap: usize,
}

impl TeamMessagePrune {
    pub fn total(&self) -> usize {
        self.orphaned + self.expired + self.over_cap
    }
}

/// Authoritative Epoch 1 baseline `v1` table/column contract.
/// Pre-v0.4.0 dev tables retired before the Epoch 1 baseline tag.
/// Existing dev databases may still contain these tables; ignore them silently without dropping.
mod causal_budget;
mod commit_observer;
use commit_observer::ObservedConn;
pub use commit_observer::{
    CommitObserver, OBSERVED_TABLES, ObservedCommit, ObservedLoad, ObservedRow,
};
mod causal_log;
mod remote_events;
pub use causal_budget::{
    MAX_CAUSAL_EVENT_WIRE_BYTES, MissingChunk, SYNC_BATCH_ENVELOPE_BYTES, causal_event_wire_bytes,
    check_causal_event_size,
};
mod todos;
pub use remote_events::RemoteProjection;
pub use todos::TODO_ENTITY_TYPE;

const IGNORED_RETIRED_V1_TABLES: &[&str] = &["prs"];

const BASELINE_V1_TABLES: &[(&str, &[&str])] = &[
    ("meta", &["key", "value"]),
    ("servers", &["id", "payload_json", "updated_at"]),
    ("workspaces", &["id", "payload_json", "updated_at"]),
    ("panes", &["id", "payload_json", "updated_at"]),
    ("bot_rules", &["id", "payload_json", "updated_at"]),
    (
        "bot_runs",
        &[
            "id",
            "rule_id",
            "idempotency_key",
            "payload_json",
            "started_at",
        ],
    ),
    ("dynamic_credentials", &["id", "payload_json", "updated_at"]),
    (
        "custom_credentials",
        &["name", "payload_json", "updated_at"],
    ),
    (
        "approvals",
        &["id", "status", "version", "payload_json", "created_at"],
    ),
    ("audit_log", &["id", "timestamp", "payload_json"]),
    (
        "causal_events",
        &[
            "origin_node_id",
            "origin_seq",
            "hlc_wall_ms",
            "hlc_logical",
            "entity_type",
            "entity_id",
            "payload_json",
            "extra_json",
        ],
    ),
    ("teams", &["id", "payload_json", "updated_at"]),
    (
        "team_messages",
        &["id", "team_id", "created_at", "payload_json"],
    ),
    (
        "dispatches",
        &[
            "id",
            "origin_kind",
            "origin_pane_id",
            "resolved_pane_id",
            "resolved_server_id",
            "status",
            "payload_full",
            "started_at_ms",
            "updated_at_ms",
            "payload_json",
        ],
    ),
];

/// Tables added after the `v1` baseline, keyed by the schema version that introduced them.
const V2_EXPAND_TABLES: &[(&str, &[&str])] = &[(
    "todos",
    &[
        "id",
        "payload_json",
        "updated_at",
        "deleted",
        "hlc_wall_ms",
        "hlc_logical",
        "hlc_node",
    ],
)];

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("version conflict on {entity}: expected={expected}, actual={actual}")]
    VersionConflict {
        entity: String,
        expected: u64,
        actual: u64,
    },
    #[error("record not found: {0}")]
    NotFound(String),
    #[error("record already exists: {0}")]
    AlreadyExists(String),
    #[error("incompatible database schema: {0}")]
    IncompatibleSchema(String),
    #[error("approval {id} was already {}", if *approved { "approved" } else { "rejected" })]
    ApprovalDecided { id: String, approved: bool },
    #[error("approval {id} is decided by {owner}, not this node")]
    ApprovalNotOwner { id: String, owner: String },
    #[error("approval {approval_id} has no local bot run {run_id}")]
    BotRunMissing { approval_id: String, run_id: String },
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("{entity_type} {entity_id} is too large to replicate ({bytes} bytes)")]
    CausalEventTooLarge {
        entity_type: String,
        entity_id: String,
        bytes: usize,
    },
}

/// Outcome of [`Store::resolve_approval_and_record`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalResolution {
    /// This call decided the card (a replication event was appended).
    Resolved(ApprovalItem),
    /// The same decision already won earlier (e.g. a retry after a lost reply); nothing changed.
    AlreadyApplied(ApprovalItem),
}

impl ApprovalResolution {
    pub fn item(&self) -> &ApprovalItem {
        match self {
            Self::Resolved(item) | Self::AlreadyApplied(item) => item,
        }
    }
}

type RecentAllocsMap = std::collections::HashMap<String, Vec<(u32, std::time::Instant)>>;

/// A causal event this node appends about its own state (see
/// [`Store::update_server_with_local_event`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCausalEvent {
    pub origin_node_id: String,
    pub entity_type: String,
    pub entity_id: String,
    pub payload_json: String,
}

/// Result of [`Store::retire_pane`]: the removed pane and, if it was the last pane of its
/// workspace and closing was requested, the removed workspace.
#[derive(Debug, Clone)]
pub struct RetiredPane {
    pub pane: PaneRecord,
    pub workspace: Option<WorkspaceRecord>,
}

/// A mirrored record materialized together with its causal event
/// ([`Store::apply_remote_mirror_event`]).
#[derive(Clone, Copy)]
pub enum MirrorRecord<'a> {
    Workspace(&'a WorkspaceRecord),
    Pane(&'a PaneRecord),
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<ObservedConn>,
    db_path: Option<PathBuf>,
    recent_allocs: Arc<Mutex<RecentAllocsMap>>,
    server_bindings: Arc<Mutex<()>>,
}

/// Held while a server record's `id -> NodeId` binding is read and mirrors keyed by that id are
/// written, or while a binding is moved (see [`Store::lock_server_bindings`]).
pub type ServerBindingGuard<'a> = std::sync::MutexGuard<'a, ()>;

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&path)?;
        let store = Self {
            conn: Arc::new(ObservedConn::new(conn)),
            db_path: Some(path),
            recent_allocs: Arc::new(Mutex::new(RecentAllocsMap::new())),
            server_bindings: Arc::new(Mutex::new(())),
        };
        store.configure_and_migrate()?;
        store.backfill_hierarchy_numbers()?;
        // Best-effort: a failed sweep must never block startup.
        let _ = store.purge_tombstoned_teams();
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Arc::new(ObservedConn::new(conn)),
            db_path: None,
            recent_allocs: Arc::new(Mutex::new(RecentAllocsMap::new())),
            server_bindings: Arc::new(Mutex::new(())),
        };
        store.configure_and_migrate()?;
        store.backfill_hierarchy_numbers()?;
        // Best-effort: a failed sweep must never block startup.
        let _ = store.purge_tombstoned_teams();
        Ok(store)
    }

    fn configure_and_migrate(&self) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.pragma_update(None, "busy_timeout", 5000i64)?;

        // Validate BEFORE enabling WAL mode so rejected/incompatible DBs are never mutated on disk.
        Self::validate_existing_schema_against_baseline_v1(&conn)?;
        let prior_schema = Self::stored_schema_version(&conn)?;

        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        causal_log::configure_connection(&conn)?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS servers (
                id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS workspaces (
                id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS panes (
                id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS bot_rules (
                id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS bot_runs (
                id TEXT PRIMARY KEY,
                rule_id TEXT NOT NULL,
                idempotency_key TEXT NOT NULL UNIQUE,
                payload_json TEXT NOT NULL,
                started_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS dynamic_credentials (
                id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS custom_credentials (
                name TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS approvals (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                version INTEGER NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS audit_log (
                id TEXT PRIMARY KEY,
                timestamp TEXT NOT NULL,
                payload_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS causal_events (
                origin_node_id TEXT NOT NULL,
                origin_seq INTEGER NOT NULL,
                hlc_wall_ms INTEGER NOT NULL,
                hlc_logical INTEGER NOT NULL,
                entity_type TEXT NOT NULL,
                entity_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                extra_json TEXT,
                PRIMARY KEY (origin_node_id, origin_seq)
            );

            CREATE TABLE IF NOT EXISTS teams (
                id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS team_messages (
                id TEXT PRIMARY KEY,
                team_id TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                payload_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_team_messages_team_created
                ON team_messages (team_id, created_at DESC);

            CREATE TABLE IF NOT EXISTS dispatches (
                id TEXT PRIMARY KEY,
                origin_kind TEXT NOT NULL,
                origin_pane_id TEXT NOT NULL DEFAULT '',
                resolved_pane_id TEXT NOT NULL,
                resolved_server_id TEXT NOT NULL,
                status TEXT NOT NULL,
                payload_full TEXT NOT NULL DEFAULT '',
                started_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                payload_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_dispatches_started
                ON dispatches (started_at_ms DESC);

            CREATE INDEX IF NOT EXISTS idx_dispatches_origin_pane
                ON dispatches (origin_pane_id, started_at_ms DESC);

            CREATE INDEX IF NOT EXISTS idx_dispatches_status_started
                ON dispatches (status, started_at_ms ASC);
            "#,
        )?;

        // Additive Expand migration: add nullable `extra_json` to existing `causal_events` tables
        // created before envelope-level extra preservation was added.
        let has_causal_extra_json: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(\"causal_events\")")?;
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            cols.iter().any(|c| c == "extra_json")
        };
        if !has_causal_extra_json {
            conn.execute("ALTER TABLE causal_events ADD COLUMN extra_json TEXT", [])?;
        }
        // Additive indexes only: older Epoch 1 builds open (and keep maintaining) them as-is.
        conn.execute_batch(causal_log::CREATE_CAUSAL_EVENT_INDEXES_SQL)?;

        // v1 -> v2 Expand: create `todos`, project any `todo` events an older build stored
        // (e.g. relayed from a newer peer) and tag the DB in ONE immediate transaction (SQLite
        // DDL is transactional). A failed replay or a crash rolls the table back too, so the DB
        // stays a plain v1 DB that a v1 build still opens, and the idempotent replay reruns.
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS todos (
                id TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                deleted INTEGER NOT NULL DEFAULT 0,
                hlc_wall_ms INTEGER NOT NULL,
                hlc_logical INTEGER NOT NULL,
                hlc_node TEXT NOT NULL
            );
            "#,
        )?;
        if prior_schema.is_none_or(|v| v < 2) {
            todos::replay_todo_events(&tx)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('epoch', ?1)",
            params![STORAGE_EPOCH.to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Epoch 1 baseline `v1` validator:
    /// - Empty database: allowed (will be initialized fresh as Epoch 1 `v1`).
    /// - Existing database whose tables/columns match baseline `v1` (including pre-reset dev DBs
    ///   without `meta.epoch`): allowed and tagged in-place as `epoch = 1, schema_version = 1`
    ///   so local data is preserved.
    /// - Existing database with legacy/unknown tables (e.g. `sessions`), mismatched columns,
    ///   unsupported `epoch`, or newer Epoch 1 `schema_version` (downgrade without backup):
    ///   refused with a clear [`StorageError::IncompatibleSchema`] message.
    fn known_tables() -> impl Iterator<Item = &'static (&'static str, &'static [&'static str])> {
        BASELINE_V1_TABLES.iter().chain(V2_EXPAND_TABLES.iter())
    }

    fn stored_schema_version(conn: &Connection) -> Result<Option<i64>, StorageError> {
        let has_meta: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !has_meta {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse::<i64>().ok()))
    }

    fn validate_existing_schema_against_baseline_v1(conn: &Connection) -> Result<(), StorageError> {
        let mut stmt = conn.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?;
        let existing_tables: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        if existing_tables.is_empty() {
            return Ok(());
        }

        let mut unexpected_tables = Vec::new();
        for table in &existing_tables {
            if IGNORED_RETIRED_V1_TABLES.contains(&table.as_str()) {
                continue;
            }
            if !Self::known_tables().any(|(expected, _)| *expected == table.as_str()) {
                unexpected_tables.push(table.clone());
            }
        }
        if !unexpected_tables.is_empty() {
            return Err(StorageError::IncompatibleSchema(format!(
                "database contains unexpected/legacy table(s) [{}] not in Epoch 1 baseline v{SCHEMA_VERSION}; back up and reset the database directory before starting tmated",
                unexpected_tables.join(", ")
            )));
        }

        for table in &existing_tables {
            if IGNORED_RETIRED_V1_TABLES.contains(&table.as_str()) {
                continue;
            }
            let expected_cols = Self::known_tables()
                .find(|(name, _)| *name == table.as_str())
                .map(|(_, cols)| *cols)
                .unwrap_or(&[]);
            let pragma_sql = format!("PRAGMA table_info(\"{table}\")");
            let mut col_stmt = conn.prepare(&pragma_sql)?;
            let mut actual_cols: Vec<String> = col_stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(col_stmt);

            let mut expected_sorted: Vec<&str> = expected_cols.to_vec();
            expected_sorted.sort_unstable();
            actual_cols.sort_unstable();
            let actual_refs: Vec<&str> = actual_cols.iter().map(String::as_str).collect();
            let matches_expected = if table == "causal_events" {
                let mut pre_expand: Vec<&str> = expected_sorted
                    .iter()
                    .copied()
                    .filter(|c| *c != "extra_json")
                    .collect();
                pre_expand.sort_unstable();
                actual_refs == expected_sorted || actual_refs == pre_expand
            } else {
                actual_refs == expected_sorted
            };
            if !matches_expected {
                return Err(StorageError::IncompatibleSchema(format!(
                    "table `{table}` columns {:?} do not match Epoch 1 baseline v{SCHEMA_VERSION} {:?}; back up and reset the database before starting tmated",
                    actual_refs, expected_sorted
                )));
            }
        }

        if existing_tables.iter().any(|t| t == "meta") {
            let stored_epoch: Option<String> = conn
                .query_row("SELECT value FROM meta WHERE key = 'epoch'", [], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(ref epoch_str) = stored_epoch {
                let parsed_epoch = epoch_str.parse::<i64>().ok();
                if parsed_epoch != Some(STORAGE_EPOCH) {
                    return Err(StorageError::IncompatibleSchema(format!(
                        "database epoch `{epoch_str}` is not supported by this build (expected epoch {STORAGE_EPOCH}); reinstall or restore a matching backup"
                    )));
                }
                let stored_ver: Option<i64> = conn
                    .query_row(
                        "SELECT value FROM meta WHERE key = 'schema_version'",
                        [],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .and_then(|s| s.parse::<i64>().ok());
                if let Some(ver) = stored_ver
                    && ver > SCHEMA_VERSION
                {
                    return Err(StorageError::IncompatibleSchema(format!(
                        "database schema_version v{ver} is newer than this build's supported v{SCHEMA_VERSION}; restore a pre-upgrade DB backup before downgrading"
                    )));
                }
            }
        }

        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let val = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    /// Checkpoint WAL and copy an atomic backup snapshot prior to online `tmated` upgrade.
    pub fn checkpoint_and_backup(
        &self,
        backup_dest: impl AsRef<Path>,
    ) -> Result<PathBuf, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let dest = backup_dest.as_ref().to_path_buf();
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut dst_conn = Connection::open(&dest)?;
        let backup = rusqlite::backup::Backup::new(&conn, &mut dst_conn)?;
        backup.run_to_completion(100, std::time::Duration::from_millis(5), None)?;
        Ok(dest)
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Read `(epoch, schema_version)` from an existing SQLite DB file in read-only mode
    /// without mutating or migrating it.
    pub fn read_schema_version(path: impl AsRef<Path>) -> Result<Option<i64>, StorageError> {
        let p = path.as_ref();
        if !p.is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            p,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let has_meta: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !has_meta {
            return Ok(None);
        }
        let epoch: Option<i64> = conn
            .query_row("SELECT value FROM meta WHERE key = 'epoch'", [], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
            .and_then(|s| s.parse::<i64>().ok());
        if let Some(ep) = epoch
            && ep != STORAGE_EPOCH
        {
            return Err(StorageError::IncompatibleSchema(format!(
                "backup/database epoch `{ep}` does not match expected epoch {STORAGE_EPOCH}"
            )));
        }
        let ver = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse::<i64>().ok());
        Ok(ver)
    }

    /// Search `backups_dir` (newest mtime first) for a valid Epoch 1 SQLite backup whose
    /// `schema_version <= target_schema`.
    pub fn find_matching_backup_for_schema(
        backups_dir: impl AsRef<Path>,
        target_schema: i64,
    ) -> Option<PathBuf> {
        let dir = backups_dir.as_ref();
        let entries = std::fs::read_dir(dir).ok()?;
        let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            if p.extension().and_then(|e| e.to_str()) != Some("db") {
                continue;
            }
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            candidates.push((mtime, p));
        }
        candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, path) in candidates {
            if let Ok(Some(ver)) = Self::read_schema_version(&path)
                && ver <= target_schema
            {
                return Some(path);
            }
        }
        None
    }

    /// Enforce Epoch 1 P0-6 storage schema downgrade guard:
    /// - If `target_schema >= current_db_schema`, no downgrade is occurring (`Ok(None)`).
    /// - If `target_schema < current_db_schema`, a matching pre-upgrade SQLite backup with
    ///   `schema_version <= target_schema` MUST exist (`recorded_backup` preferred, else newest
    ///   matching backup in `backups_dir`), otherwise downgrade is rejected with a clear error.
    pub fn validate_downgrade_backup(
        db_path: impl AsRef<Path>,
        target_schema: i64,
        backups_dir: impl AsRef<Path>,
        recorded_backup: Option<&Path>,
    ) -> Result<Option<PathBuf>, String> {
        let current_schema = Self::read_schema_version(&db_path)
            .map_err(|e| format!("failed to inspect current database schema: {e}"))?
            .unwrap_or(SCHEMA_VERSION);
        if target_schema >= current_schema {
            return Ok(None);
        }
        if let Some(rec) = recorded_backup
            && rec.is_file()
            && let Ok(Some(ver)) = Self::read_schema_version(rec)
            && ver <= target_schema
        {
            return Ok(Some(rec.to_path_buf()));
        }
        if let Some(found) = Self::find_matching_backup_for_schema(&backups_dir, target_schema) {
            return Ok(Some(found));
        }
        Err(format!(
            "refusing downgrade from storage_schema v{current_schema} to v{target_schema}: no matching pre-upgrade SQLite backup (schema <= v{target_schema}) found in {}",
            backups_dir.as_ref().display()
        ))
    }

    // --- Servers ---
    pub fn upsert_server(&self, server: &ServerRecord) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(server)?;
        conn.execute(
            "INSERT OR REPLACE INTO servers (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![server.id, json, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Read-modify-write the server record `id` in one `IMMEDIATE` transaction: `update` sees
    /// the record as currently stored and returns the record to write plus, optionally, a
    /// local causal event announcing the change (or `None` to write nothing). Concurrent
    /// callers are serialized, so a change is detected, and announced, by exactly one of
    /// them; the record and its event either both land or neither does. Returns the record
    /// written, if any.
    pub fn update_server_with_local_event<F>(
        &self,
        id: &str,
        update: F,
    ) -> Result<Option<ServerRecord>, StorageError>
    where
        F: FnOnce(
            Option<ServerRecord>,
        )
            -> Result<Option<(ServerRecord, Option<LocalCausalEvent>)>, StorageError>,
    {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM servers WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        let current = current
            .map(|raw| serde_json::from_str::<ServerRecord>(&raw))
            .transpose()?;
        let Some((server, local_event)) = update(current)? else {
            return Ok(None);
        };
        tx.execute(
            "INSERT OR REPLACE INTO servers (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![
                server.id,
                serde_json::to_string(&server)?,
                Utc::now().to_rfc3339()
            ],
        )?;
        if let Some(ev) = local_event {
            Self::append_local_causal_event_locked(
                &tx,
                &ev.origin_node_id,
                &ev.entity_type,
                &ev.entity_id,
                &ev.payload_json,
            )?;
        }
        tx.commit()?;
        Ok(Some(server))
    }

    /// Atomically backfill `$.node_id` in `servers.payload_json` for non-local rows whose
    /// `mesh_addr` matches `peer_addr` and whose `node_id` is currently missing/null, without
    /// rewriting any other field of the row (avoids stale whole-row write-back).
    pub fn backfill_server_node_id_by_mesh_addr(
        &self,
        peer_addr: &str,
        verified_node_id: &str,
    ) -> Result<usize, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let updated = conn.execute(
            "UPDATE servers \
             SET payload_json = json_set(payload_json, '$.node_id', ?1), updated_at = ?2 \
             WHERE id != 'local' \
               AND json_extract(payload_json, '$.mesh_addr') = ?3 \
               AND (json_extract(payload_json, '$.node_id') IS NULL \
                    OR json_extract(payload_json, '$.node_id') = '')",
            params![verified_node_id, Utc::now().to_rfc3339(), peer_addr],
        )?;
        Ok(updated)
    }

    pub fn get_server(&self, id: &str) -> Result<Option<ServerRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM servers WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn list_servers(&self) -> Result<Vec<ServerRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare("SELECT payload_json FROM servers ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    /// Serialize `server_id -> NodeId` binding changes with mirror writes keyed by a server id.
    /// Mesh/daemon code resolves a mirror's owning key and writes or deletes the mirror while
    /// holding this guard, and [`Self::rekey_server_with_mirrors`] runs under it, so a write
    /// resolved against a binding can never land after that binding moved. Never acquire it
    /// while holding the connection lock, and never re-acquire it on the same thread.
    pub fn lock_server_bindings(&self) -> ServerBindingGuard<'_> {
        self.server_bindings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Atomically move the server record `old_id` - only while it is still bound to
    /// `expected_node_id` - to an unused key derived from that NodeId, together with every
    /// workspace/pane mirror keyed by `old_id`, so mirrors stay attached to the same NodeId when
    /// the id is rebound to another node. `renamed` supplies the moved record's payload (its `id`
    /// is replaced by the chosen key). Only `$.primary_server_id` / `$.server_id` are rewritten;
    /// all other payload fields (including unknown `extra`) are preserved.
    ///
    /// In the same transaction `replacement` (whose `id` must be `old_id`) becomes the active
    /// record at `old_id`, and Team members whose pane or workspace is one of the moved mirrors
    /// follow them, so a crash can never leave `old_id` without a record (e.g. losing a Custom
    /// SSH alias) or split the old node's references across both keys.
    ///
    /// Never overwrites an existing record: a key is used only if no server record and no mirror
    /// references it. Returns the new key, or `None` if `old_id` no longer exists (then nothing is
    /// written). Fails (and writes nothing) if `old_id` is now bound to a different NodeId or no
    /// key is free. Callers hold [`Self::lock_server_bindings`].
    pub fn rekey_server_with_mirrors(
        &self,
        old_id: &str,
        expected_node_id: &str,
        renamed: &ServerRecord,
        replacement: &ServerRecord,
    ) -> Result<Option<String>, StorageError> {
        if replacement.id != old_id {
            return Err(StorageError::Conflict(format!(
                "replacement for {old_id} is keyed {}",
                replacement.id
            )));
        }
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(raw) = tx
            .query_row(
                "SELECT payload_json FROM servers WHERE id = ?1",
                params![old_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let current: ServerRecord = serde_json::from_str(&raw)?;
        if current.node_id.as_deref() != Some(expected_node_id) {
            return Err(StorageError::Conflict(format!(
                "server {old_id} is no longer bound to {expected_node_id}"
            )));
        }
        let key_in_use = |key: &str| -> Result<bool, StorageError> {
            Ok(tx
                .query_row(
                    "SELECT 1 FROM servers WHERE id = ?1
                     UNION ALL SELECT 1 FROM workspaces
                       WHERE json_extract(payload_json, '$.primary_server_id') = ?1
                     UNION ALL SELECT 1 FROM panes
                       WHERE json_extract(payload_json, '$.server_id') = ?1
                     LIMIT 1",
                    params![key],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        };
        let node_part: String = expected_node_id
            .trim_start_matches("node-")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let node_part = if node_part.is_empty() {
            "old".to_string()
        } else {
            node_part
        };
        let mut candidates: Vec<String> = [6usize, 10, 16]
            .iter()
            .filter(|&&len| len < node_part.len())
            .map(|&len| format!("{old_id}-{}", &node_part[..len]))
            .collect();
        candidates.push(format!("{old_id}-{node_part}"));
        candidates.extend((2..=32).map(|n| format!("{old_id}-{node_part}-{n}")));
        let mut new_id = None;
        for candidate in candidates {
            if candidate != old_id && !key_in_use(&candidate)? {
                new_id = Some(candidate);
                break;
            }
        }
        let Some(new_id) = new_id else {
            return Err(StorageError::Conflict(format!(
                "no free key to preserve server {old_id} ({expected_node_id})"
            )));
        };
        let mut moved = renamed.clone();
        moved.id = new_id.clone();
        let now = Utc::now().to_rfc3339();
        let collect_ids = |sql: &str| -> Result<std::collections::HashSet<String>, StorageError> {
            let mut stmt = tx.prepare(sql)?;
            let ids = stmt
                .query_map(params![old_id], |row| row.get::<_, String>(0))?
                .collect::<Result<_, _>>()?;
            Ok(ids)
        };
        let moved_workspaces = collect_ids(
            "SELECT id FROM workspaces WHERE json_extract(payload_json, '$.primary_server_id') = ?1",
        )?;
        let moved_panes = collect_ids(
            "SELECT id FROM panes WHERE json_extract(payload_json, '$.server_id') = ?1",
        )?;
        tx.execute("DELETE FROM servers WHERE id = ?1", params![old_id])?;
        tx.execute(
            "INSERT INTO servers (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![new_id, serde_json::to_string(&moved)?, now],
        )?;
        tx.execute(
            "UPDATE workspaces SET payload_json = json_set(payload_json, '$.primary_server_id', ?1)
             WHERE json_extract(payload_json, '$.primary_server_id') = ?2",
            params![new_id, old_id],
        )?;
        tx.execute(
            "UPDATE panes SET payload_json = json_set(payload_json, '$.server_id', ?1)
             WHERE json_extract(payload_json, '$.server_id') = ?2",
            params![new_id, old_id],
        )?;
        let teams: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT id, payload_json FROM teams")?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?
        };
        for (team_id, raw) in teams {
            // Edit the raw JSON so unknown team/member fields survive.
            let mut team: serde_json::Value = serde_json::from_str(&raw)?;
            let mut changed = false;
            if let Some(members) = team.get_mut("members").and_then(|m| m.as_array_mut()) {
                for member in members {
                    let field = |key: &str| member.get(key).and_then(|v| v.as_str());
                    let on_old_node = field("server_id") == Some(old_id)
                        && (field("pane_id").is_some_and(|p| moved_panes.contains(p))
                            || field("workspace_id").is_some_and(|w| moved_workspaces.contains(w)));
                    if on_old_node {
                        member["server_id"] = serde_json::Value::String(new_id.clone());
                        changed = true;
                    }
                }
            }
            if changed {
                tx.execute(
                    "UPDATE teams SET payload_json = ?1 WHERE id = ?2",
                    params![serde_json::to_string(&team)?, team_id],
                )?;
            }
        }
        tx.execute(
            "INSERT INTO servers (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![old_id, serde_json::to_string(replacement)?, now],
        )?;
        tx.commit()?;
        Ok(Some(new_id))
    }

    /// Whether any workspace or pane mirror is keyed by server id `id`.
    pub fn server_has_mirrors(&self, id: &str) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Ok(conn
            .query_row(
                "SELECT 1 FROM workspaces
                   WHERE json_extract(payload_json, '$.primary_server_id') = ?1
                 UNION ALL SELECT 1 FROM panes
                   WHERE json_extract(payload_json, '$.server_id') = ?1
                 LIMIT 1",
                params![id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn remove_server(&self, id: &str) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute("DELETE FROM servers WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Remove a server along with all of its local workspaces, sessions, and
    /// monotonic hierarchy counters (`next_num:w:*`, `next_num:t:*`, `next_num:p:*`).
    /// Returns `(workspaces_deleted, panes_deleted)`.
    pub fn purge_server_state(&self, server_id: &str) -> Result<(usize, usize), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");

        let mut ws_ids = Vec::new();
        {
            let mut stmt = conn.prepare("SELECT id, payload_json FROM workspaces")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, json) = row?;
                if let Ok(ws) = serde_json::from_str::<WorkspaceRecord>(&json)
                    && ws.primary_server_id == server_id
                {
                    ws_ids.push(id);
                }
            }
        }

        let mut sess_ids = Vec::new();
        {
            let mut stmt = conn.prepare("SELECT id, payload_json FROM panes")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, json) = row?;
                if let Ok(sess) = serde_json::from_str::<PaneRecord>(&json)
                    && sess.server_id == server_id
                {
                    sess_ids.push(id);
                }
            }
        }

        for sid in &sess_ids {
            conn.execute("DELETE FROM panes WHERE id = ?1", params![sid])?;
        }
        for wid in &ws_ids {
            conn.execute("DELETE FROM workspaces WHERE id = ?1", params![wid])?;
            conn.execute(
                "DELETE FROM meta WHERE key = ?1 OR key LIKE ?2",
                params![format!("next_num:t:{wid}"), format!("next_num:p:{wid}:%")],
            )?;
        }
        conn.execute(
            "DELETE FROM meta WHERE key = ?1",
            params![format!("next_num:w:{server_id}")],
        )?;
        conn.execute("DELETE FROM servers WHERE id = ?1", params![server_id])?;
        drop(conn);
        let mut recent = self
            .recent_allocs
            .lock()
            .expect("recent_allocs mutex poisoned");
        recent.remove(&format!("w:{server_id}"));
        for wid in &ws_ids {
            recent.remove(&format!("t:{wid}"));
            let p_prefix = format!("p:{wid}:");
            recent.retain(|k, _| !k.starts_with(&p_prefix));
        }

        Ok((ws_ids.len(), sess_ids.len()))
    }

    /// Delete a single workspace, all panes belonging to it, and its `next_num:t:*` / `next_num:p:*`
    /// hierarchy counters. Returns the number of panes removed.
    pub fn delete_workspace_and_panes(&self, workspace_id: &str) -> Result<usize, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let deleted = Self::delete_workspace_and_panes_locked(&conn, workspace_id)?;
        drop(conn);
        self.release_workspace_tab_allocs(workspace_id);
        Ok(deleted)
    }

    /// Clear all workspaces, sessions, and `next_num:*` hierarchy counters in this store
    /// (used when a remote node receives `ClientRequest::TeardownNode`).
    /// Returns `(workspaces_deleted, panes_deleted)`.
    pub fn purge_all_workspaces_and_panes(&self) -> Result<(usize, usize), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let sess_del = conn.execute("DELETE FROM panes", [])?;
        let ws_del = conn.execute("DELETE FROM workspaces", [])?;
        conn.execute("DELETE FROM meta WHERE key LIKE 'next_num:%'", [])?;
        drop(conn);
        self.recent_allocs
            .lock()
            .expect("recent_allocs mutex poisoned")
            .clear();
        Ok((ws_del, sess_del))
    }

    /// Atomically (one IMMEDIATE transaction) migrate a server record from `old_id` to canonical
    /// `new_id`, updating referencing `workspaces`, `panes`, `next_num:w:*` counters, and Team members.
    pub fn rename_server_id(
        &self,
        old_id: &str,
        new_id: &str,
        updated_server: &ServerRecord,
    ) -> Result<(), StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // A rekey never folds two nodes into one key: a target already bound to another
        // NodeId keeps its own record and references.
        if old_id != new_id {
            let target: Option<String> = tx
                .query_row(
                    "SELECT payload_json FROM servers WHERE id = ?1",
                    params![new_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(raw) = target {
                let existing: ServerRecord = serde_json::from_str(&raw)?;
                if let Some(bound) = existing.node_id.as_deref().filter(|n| !n.is_empty())
                    && updated_server.node_id.as_deref() != Some(bound)
                {
                    return Err(StorageError::Conflict(format!(
                        "server id '{new_id}' is already bound to node {bound}"
                    )));
                }
            }
        }
        let now = Utc::now().to_rfc3339();
        let json = serde_json::to_string(updated_server)?;
        tx.execute(
            "INSERT OR REPLACE INTO servers (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![new_id, json, now],
        )?;
        if old_id != new_id {
            tx.execute("DELETE FROM servers WHERE id = ?1", params![old_id])?;

            // Migrate workspaces referencing old_id.
            let mut ws_stmt = tx.prepare("SELECT payload_json FROM workspaces")?;
            let ws_rows = ws_stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut workspaces: Vec<WorkspaceRecord> = Vec::new();
            for row in ws_rows {
                workspaces.push(serde_json::from_str(&row?)?);
            }
            drop(ws_stmt);
            for mut ws in workspaces {
                if ws.primary_server_id == old_id {
                    ws.primary_server_id = new_id.to_string();
                    let wj = serde_json::to_string(&ws)?;
                    tx.execute(
                        "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![ws.id, wj, ws.updated_at.to_rfc3339()],
                    )?;
                }
            }

            // Migrate sessions referencing old_id.
            let mut sess_stmt = tx.prepare("SELECT payload_json FROM panes")?;
            let sess_rows = sess_stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut sessions: Vec<PaneRecord> = Vec::new();
            for row in sess_rows {
                sessions.push(serde_json::from_str(&row?)?);
            }
            drop(sess_stmt);
            for mut sess in sessions {
                if sess.server_id == old_id {
                    sess.server_id = new_id.to_string();
                    let sj = serde_json::to_string(&sess)?;
                    tx.execute(
                        "INSERT OR REPLACE INTO panes (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![sess.id, sj, sess.updated_at.to_rfc3339()],
                    )?;
                }
            }

            // Merge workspace monotonic counter key `next_num:w:<old_id>` -> `next_num:w:<new_id>`.
            let old_key = format!("next_num:w:{old_id}");
            let new_key = format!("next_num:w:{new_id}");
            let old_val: Option<u32> = tx
                .query_row(
                    "SELECT value FROM meta WHERE key = ?1",
                    params![old_key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .and_then(|s| s.parse::<u32>().ok());
            if let Some(ov) = old_val {
                let new_val: u32 = tx
                    .query_row(
                        "SELECT value FROM meta WHERE key = ?1",
                        params![new_key],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(1);
                let merged = ov.max(new_val);
                tx.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                    params![new_key, merged.to_string()],
                )?;
                tx.execute("DELETE FROM meta WHERE key = ?1", params![old_key])?;
            }

            // Team members follow the merged alias; edit raw JSON so unknown fields survive.
            let teams: Vec<(String, String)> = {
                let mut stmt = tx.prepare("SELECT id, payload_json FROM teams")?;
                stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<_, _>>()?
            };
            for (team_id, raw) in teams {
                let mut team: serde_json::Value = serde_json::from_str(&raw)?;
                let mut changed = false;
                if let Some(members) = team.get_mut("members").and_then(|m| m.as_array_mut()) {
                    for member in members {
                        if member.get("server_id").and_then(|v| v.as_str()) == Some(old_id) {
                            member["server_id"] = serde_json::Value::String(new_id.to_string());
                            changed = true;
                        }
                    }
                }
                if changed {
                    tx.execute(
                        "UPDATE teams SET payload_json = ?1 WHERE id = ?2",
                        params![serde_json::to_string(&team)?, team_id],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Migrate legacy `"local"` `server_id` values in `workspaces`, `sessions`, `teams`,
    /// and workspace number counters (`next_num:w:local`) to the daemon's canonical `node_id`.
    /// The `"local"` `ServerRecord` row itself is intentionally preserved as an IPC/CLI ingress alias.
    /// Returns `(workspaces_migrated, panes_migrated)`.
    pub fn migrate_local_server_id(
        &self,
        canonical_node_id: &str,
    ) -> Result<(usize, usize), StorageError> {
        let target = canonical_node_id.trim();
        if target.is_empty() || target == "local" {
            return Ok((0, 0));
        }
        let mut ws_migrated = 0usize;
        let mut sess_migrated = 0usize;
        {
            let conn = self.conn.lock().expect("storage mutex poisoned");

            let mut ws_stmt = conn.prepare("SELECT payload_json FROM workspaces")?;
            let ws_rows = ws_stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut workspaces: Vec<WorkspaceRecord> = Vec::new();
            for row in ws_rows {
                workspaces.push(serde_json::from_str(&row?)?);
            }
            drop(ws_stmt);
            for mut ws in workspaces {
                if ws.primary_server_id == "local" {
                    ws.primary_server_id = target.to_string();
                    let wj = serde_json::to_string(&ws)?;
                    conn.execute(
                        "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![ws.id, wj, ws.updated_at.to_rfc3339()],
                    )?;
                    ws_migrated += 1;
                }
            }

            let mut sess_stmt = conn.prepare("SELECT payload_json FROM panes")?;
            let sess_rows = sess_stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut sessions: Vec<PaneRecord> = Vec::new();
            for row in sess_rows {
                sessions.push(serde_json::from_str(&row?)?);
            }
            drop(sess_stmt);
            for mut sess in sessions {
                if sess.server_id == "local" {
                    sess.server_id = target.to_string();
                    let sj = serde_json::to_string(&sess)?;
                    conn.execute(
                        "INSERT OR REPLACE INTO panes (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![sess.id, sj, sess.updated_at.to_rfc3339()],
                    )?;
                    sess_migrated += 1;
                }
            }

            let mut team_stmt = conn.prepare("SELECT payload_json FROM teams")?;
            let team_rows = team_stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut teams: Vec<tmate_domain::Team> = Vec::new();
            for row in team_rows {
                teams.push(serde_json::from_str(&row?)?);
            }
            drop(team_stmt);
            for mut team in teams {
                let mut changed = false;
                for m in &mut team.members {
                    if m.server_id == "local" || m.server_id.is_empty() {
                        m.server_id = target.to_string();
                        changed = true;
                    }
                }
                if changed {
                    let tj = serde_json::to_string(&team)?;
                    conn.execute(
                        "INSERT OR REPLACE INTO teams (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![team.id, tj, team.updated_at_ms],
                    )?;
                }
            }

            // Merge `next_num:w:local` -> `next_num:w:<target>`.
            let old_key = "next_num:w:local";
            let new_key = format!("next_num:w:{target}");
            let old_val: Option<u32> = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = ?1",
                    params![old_key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .and_then(|s| s.parse::<u32>().ok());
            if let Some(ov) = old_val {
                let new_val: u32 = conn
                    .query_row(
                        "SELECT value FROM meta WHERE key = ?1",
                        params![new_key],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(1);
                let merged = ov.max(new_val);
                conn.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                    params![new_key, merged.to_string()],
                )?;
                conn.execute("DELETE FROM meta WHERE key = ?1", params![old_key])?;
            }
        }
        Ok((ws_migrated, sess_migrated))
    }

    // --- Workspaces & Smallest-Free Hierarchy Addressing (wX / tY / pZ) ---
    pub fn normalize_workspace_path(path: &str) -> String {
        let trimmed = path.trim();
        let stripped = trimmed.trim_end_matches(['/', '\\']);
        if stripped.is_empty() && !trimmed.is_empty() {
            "/".to_string()
        } else {
            stripped.to_string()
        }
    }

    fn alloc_next_num_locked(conn: &Connection, counter_key: &str) -> Result<u32, StorageError> {
        let cur: u32 = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![counter_key],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        let next = cur.saturating_add(1).max(1);
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![counter_key, next.to_string()],
        )?;
        Ok(next)
    }

    fn raise_counter_floor_locked(
        conn: &Connection,
        counter_key: &str,
        floor: u32,
    ) -> Result<(), StorageError> {
        let cur: u32 = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![counter_key],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        if floor > cur {
            conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                params![counter_key, floor.to_string()],
            )?;
        }
        Ok(())
    }

    fn reserve_smallest_free(
        &self,
        bucket: &str,
        used: &mut std::collections::HashSet<u32>,
    ) -> u32 {
        const RESERVATION_TTL: std::time::Duration = std::time::Duration::from_secs(5);
        let now = std::time::Instant::now();
        let mut guard = self
            .recent_allocs
            .lock()
            .expect("recent_allocs mutex poisoned");
        let entries = guard.entry(bucket.to_string()).or_default();
        entries.retain(|(_, ts)| now.duration_since(*ts) < RESERVATION_TTL);
        for (n, _) in entries.iter() {
            used.insert(*n);
        }
        let mut candidate = 1u32;
        while used.contains(&candidate) {
            candidate = candidate.saturating_add(1);
        }
        entries.push((candidate, now));
        candidate
    }

    fn release_recent_alloc(&self, bucket: &str, num: u32) {
        if num == 0 {
            return;
        }
        let mut guard = self
            .recent_allocs
            .lock()
            .expect("recent_allocs mutex poisoned");
        if let Some(entries) = guard.get_mut(bucket) {
            entries.retain(|(n, _)| *n != num);
        }
    }

    /// Allocate the smallest free 1-based workspace number (`wX`) on `server_id`.
    /// Every persisted (listed) workspace on `server_id` holds its `wX` slot until
    /// the workspace itself is removed, even if all of its panes have completed.
    pub fn alloc_workspace_num(&self, server_id: &str) -> Result<u32, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut used = std::collections::HashSet::new();

        {
            let mut stmt = conn.prepare("SELECT payload_json FROM panes")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                if let Ok(sess) = serde_json::from_str::<PaneRecord>(&row?)
                    && sess.server_id == server_id
                    && sess.status.is_live()
                    && sess.workspace_num > 0
                {
                    used.insert(sess.workspace_num);
                }
            }
        }
        {
            let mut stmt = conn.prepare("SELECT payload_json FROM workspaces")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                if let Ok(ws) = serde_json::from_str::<WorkspaceRecord>(&row?)
                    && ws.primary_server_id == server_id
                    && ws.workspace_num > 0
                {
                    used.insert(ws.workspace_num);
                }
            }
        }

        Ok(self.reserve_smallest_free(&format!("w:{server_id}"), &mut used))
    }

    /// Allocate the smallest free 1-based tab number (`tY`) among live (`PaneStatus::is_live`)
    /// sessions inside `workspace_id`.
    pub fn alloc_tab_num(&self, workspace_id: &str) -> Result<u32, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut used = std::collections::HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT payload_json FROM panes")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                if let Ok(sess) = serde_json::from_str::<PaneRecord>(&row?)
                    && sess.workspace_id == workspace_id
                    && sess.status.is_live()
                    && sess.tab_num > 0
                {
                    used.insert(sess.tab_num);
                }
            }
        }
        Ok(self.reserve_smallest_free(&format!("t:{workspace_id}"), &mut used))
    }

    /// Allocate the smallest free 1-based pane number (`pZ`) among live (`PaneStatus::is_live`)
    /// sessions inside `(workspace_id, tab_num)`.
    pub fn alloc_pane_num(&self, workspace_id: &str, tab_num: u32) -> Result<u32, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut used = std::collections::HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT payload_json FROM panes")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                if let Ok(sess) = serde_json::from_str::<PaneRecord>(&row?)
                    && sess.workspace_id == workspace_id
                    && sess.tab_num == tab_num
                    && sess.status.is_live()
                    && sess.pane_num > 0
                {
                    used.insert(sess.pane_num);
                }
            }
        }
        Ok(self.reserve_smallest_free(&format!("p:{workspace_id}:{tab_num}"), &mut used))
    }

    /// Always create a brand-new `WorkspaceRecord` with a fresh smallest-free `wX` number, even if
    /// another workspace already uses the same `(server_id, root_path)` (e.g. multiple workspaces
    /// starting in `$HOME`).
    pub fn create_workspace(
        &self,
        server_id: &str,
        root_path: &str,
        name_override: Option<String>,
    ) -> Result<WorkspaceRecord, StorageError> {
        self.create_workspace_with_id(None, server_id, root_path, name_override)
    }

    pub fn create_workspace_with_id(
        &self,
        id_override: Option<String>,
        server_id: &str,
        root_path: &str,
        name_override: Option<String>,
    ) -> Result<WorkspaceRecord, StorageError> {
        let norm_path = Self::normalize_workspace_path(root_path);
        let explicit_name = name_override
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(ToString::to_string);
        let name_pinned = explicit_name.is_some();
        let ws_name = explicit_name
            .unwrap_or_else(|| tmate_domain::compute_local_workspace_auto_name(&norm_path));
        let workspace_num = self.alloc_workspace_num(server_id)?;
        let ws = WorkspaceRecord {
            id: id_override
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| tmate_domain::new_id("ws")),
            workspace_num,
            name: ws_name,
            name_pinned,
            primary_server_id: server_id.to_string(),
            root_path: norm_path,
            ..Default::default()
        };
        self.upsert_workspace(&ws)?;
        Ok(ws)
    }

    /// Backfill `workspace_num` (`wX`), `workspace_id`, `tab_num` (`tY`), and `pane_num` (`pZ`)
    /// on any pre-existing records and raise monotonic counters above all assigned numbers.
    pub fn backfill_hierarchy_numbers(&self) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");

        // 1. Backfill workspace_num on workspaces (ordered oldest-first so w1 is the earliest).
        let mut stmt =
            conn.prepare("SELECT payload_json FROM workspaces ORDER BY updated_at ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut workspaces: Vec<WorkspaceRecord> = Vec::new();
        for row in rows {
            workspaces.push(serde_json::from_str(&row?)?);
        }
        drop(stmt);

        for ws in &mut workspaces {
            let counter_key = format!("next_num:w:{}", ws.primary_server_id);
            if ws.workspace_num == 0 {
                ws.workspace_num = Self::alloc_next_num_locked(&conn, &counter_key)?;
                let json = serde_json::to_string(ws)?;
                conn.execute(
                    "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![ws.id, json, ws.updated_at.to_rfc3339()],
                )?;
            } else {
                Self::raise_counter_floor_locked(&conn, &counter_key, ws.workspace_num)?;
            }
        }

        let mut ws_by_key: std::collections::HashMap<(String, String), WorkspaceRecord> =
            workspaces
                .iter()
                .map(|w| {
                    (
                        (
                            w.primary_server_id.clone(),
                            Self::normalize_workspace_path(&w.root_path),
                        ),
                        w.clone(),
                    )
                })
                .collect();
        let mut ws_by_id: std::collections::HashMap<String, WorkspaceRecord> =
            workspaces.into_iter().map(|w| (w.id.clone(), w)).collect();

        // 2. Backfill workspace_id / workspace_num / tab_num / pane_num on sessions.
        let mut sess_stmt =
            conn.prepare("SELECT payload_json FROM panes ORDER BY updated_at ASC")?;
        let sess_rows = sess_stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut sessions: Vec<PaneRecord> = Vec::new();
        for row in sess_rows {
            sessions.push(serde_json::from_str(&row?)?);
        }
        drop(sess_stmt);

        let mut seen_pane_addrs: std::collections::HashSet<(String, u32, u32)> =
            std::collections::HashSet::new();
        for sess in &mut sessions {
            let mut dirty = false;
            let ws = if !sess.workspace_id.is_empty()
                && let Some(found) = ws_by_id.get(&sess.workspace_id)
            {
                found.clone()
            } else {
                let norm_dir = Self::normalize_workspace_path(&sess.working_dir);
                let key = (sess.server_id.clone(), norm_dir.clone());
                if let Some(found) = ws_by_key.get(&key) {
                    found.clone()
                } else {
                    let wnum = Self::alloc_next_num_locked(
                        &conn,
                        &format!("next_num:w:{}", sess.server_id),
                    )?;
                    let created = WorkspaceRecord {
                        id: tmate_domain::new_id("ws"),
                        workspace_num: wnum,
                        name: if sess.workspace_name.trim().is_empty() {
                            tmate_domain::compute_local_workspace_auto_name(&norm_dir)
                        } else {
                            sess.workspace_name.clone()
                        },
                        primary_server_id: sess.server_id.clone(),
                        root_path: norm_dir,
                        ..Default::default()
                    };
                    let json = serde_json::to_string(&created)?;
                    conn.execute(
                        "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![created.id, json, created.updated_at.to_rfc3339()],
                    )?;
                    ws_by_key.insert(key, created.clone());
                    ws_by_id.insert(created.id.clone(), created.clone());
                    created
                }
            };

            if sess.workspace_id != ws.id {
                sess.workspace_id = ws.id.clone();
                dirty = true;
            }
            if sess.workspace_num != ws.workspace_num {
                sess.workspace_num = ws.workspace_num;
                dirty = true;
            }
            let t_key = format!("next_num:t:{}", sess.workspace_id);
            let addr_collision = sess.tab_num > 0
                && sess.pane_num > 0
                && seen_pane_addrs.contains(&(
                    sess.workspace_id.clone(),
                    sess.tab_num,
                    sess.pane_num,
                ));
            if sess.tab_num == 0 || addr_collision {
                sess.tab_num = Self::alloc_next_num_locked(&conn, &t_key)?;
                sess.pane_num = 0;
                dirty = true;
            } else {
                Self::raise_counter_floor_locked(&conn, &t_key, sess.tab_num)?;
            }
            let p_key = format!("next_num:p:{}:{}", sess.workspace_id, sess.tab_num);
            if sess.pane_num == 0 {
                sess.pane_num = Self::alloc_next_num_locked(&conn, &p_key)?;
                dirty = true;
            } else {
                Self::raise_counter_floor_locked(&conn, &p_key, sess.pane_num)?;
            }
            seen_pane_addrs.insert((sess.workspace_id.clone(), sess.tab_num, sess.pane_num));
            if dirty {
                let json = serde_json::to_string(sess)?;
                conn.execute(
                    "INSERT OR REPLACE INTO panes (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![sess.id, json, sess.updated_at.to_rfc3339()],
                )?;
            }
        }

        Ok(())
    }

    /// Find all workspaces on `server_id` whose normalized `root_path` matches `root_path`.
    /// Multiple workspaces may coexist in the same directory; callers that want a single match
    /// apply their own tie-breaking (e.g., most recently active Lead pane).
    pub fn find_workspaces_by_server_and_path(
        &self,
        server_id: &str,
        root_path: &str,
    ) -> Result<Vec<WorkspaceRecord>, StorageError> {
        let target = Self::normalize_workspace_path(root_path);
        let workspaces = self.list_workspaces()?;
        Ok(workspaces
            .into_iter()
            .filter(|w| {
                w.primary_server_id == server_id
                    && Self::normalize_workspace_path(&w.root_path) == target
            })
            .collect())
    }

    pub fn upsert_workspace(&self, ws: &WorkspaceRecord) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(ws)?;
        conn.execute(
            "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![ws.id, json, ws.updated_at.to_rfc3339()],
        )?;
        Ok(())
    }

    /// Owner-side read-modify-write of workspace `id` in ONE IMMEDIATE transaction: re-read the
    /// stored record, let `update` change it in place (returning whether to write), then write
    /// the row and, with `causal_origin`, append its `"workspace"` causal event. Concurrent
    /// updates are serialized, so none is computed from, or overwrites, a stale copy.
    /// `update` runs under the store lock and must not call back into the store.
    /// Returns `None` when the workspace does not exist, else the (possibly unchanged) record
    /// and whether it was written.
    pub fn update_workspace_atomic(
        &self,
        id: &str,
        causal_origin: Option<&str>,
        update: impl FnOnce(&mut WorkspaceRecord) -> bool,
    ) -> Result<Option<(WorkspaceRecord, bool)>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM workspaces WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut ws: WorkspaceRecord = serde_json::from_str(&raw)?;
        if !update(&mut ws) {
            return Ok(Some((ws, false)));
        }
        let json = serde_json::to_string(&ws)?;
        tx.execute(
            "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![ws.id, json, ws.updated_at.to_rfc3339()],
        )?;
        if let Some(origin) = causal_origin {
            Self::append_local_causal_event_locked(&tx, origin, "workspace", &ws.id, &json)?;
        }
        tx.commit()?;
        Ok(Some((ws, true)))
    }

    pub fn delete_workspace(&self, id: &str) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let existing_num = conn
            .query_row(
                "SELECT payload_json FROM workspaces WHERE id = ?1",
                params![id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|raw| serde_json::from_str::<WorkspaceRecord>(&raw).ok())
            .map(|ws| (ws.primary_server_id, ws.workspace_num));
        let deleted = conn.execute("DELETE FROM workspaces WHERE id = ?1", params![id])? > 0;
        drop(conn);
        if deleted && let Some((srv, num)) = existing_num {
            self.release_recent_alloc(&format!("w:{srv}"), num);
        }
        Ok(deleted)
    }

    pub fn get_workspace(&self, id: &str) -> Result<Option<WorkspaceRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM workspaces WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT payload_json FROM workspaces ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Panes ---
    pub fn upsert_pane(&self, pane: &PaneRecord) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(pane)?;
        conn.execute(
            "INSERT OR REPLACE INTO panes (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![pane.id, json, pane.updated_at.to_rfc3339()],
        )?;
        drop(conn);
        if !pane.status.is_live() {
            self.release_recent_alloc(&format!("t:{}", pane.workspace_id), pane.tab_num);
            self.release_recent_alloc(
                &format!("p:{}:{}", pane.workspace_id, pane.tab_num),
                pane.pane_num,
            );
            self.release_recent_alloc(&format!("w:{}", pane.server_id), pane.workspace_num);
        }
        Ok(())
    }

    pub fn delete_pane(&self, id: &str) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let (deleted, existing) = Self::delete_pane_locked(&conn, id)?;
        drop(conn);
        if deleted && let Some(pane) = &existing {
            self.release_pane_allocs(pane);
        }
        Ok(deleted)
    }

    fn release_pane_allocs(&self, pane: &PaneRecord) {
        self.release_recent_alloc(&format!("t:{}", pane.workspace_id), pane.tab_num);
        self.release_recent_alloc(
            &format!("p:{}:{}", pane.workspace_id, pane.tab_num),
            pane.pane_num,
        );
        self.release_recent_alloc(&format!("w:{}", pane.server_id), pane.workspace_num);
    }

    fn release_workspace_allocs(&self, ws: &WorkspaceRecord) {
        self.release_recent_alloc(&format!("w:{}", ws.primary_server_id), ws.workspace_num);
        let mut recent = self
            .recent_allocs
            .lock()
            .expect("recent_allocs mutex poisoned");
        recent.remove(&format!("t:{}", ws.id));
        let p_prefix = format!("p:{}:", ws.id);
        recent.retain(|k, _| !k.starts_with(&p_prefix));
    }

    /// Whether a `entity_type` tombstone for `entity_id` was recorded by `owner_node_id`
    /// (any origin when `None`, i.e. when the owner node is unknown).
    fn has_tombstone_locked(
        conn: &Connection,
        entity_type: &str,
        entity_id: &str,
        owner_node_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        let found = match owner_node_id {
            Some(owner) => conn
                .query_row(
                    causal_log::TOMBSTONE_BY_OWNER_SQL,
                    params![entity_type, entity_id, owner],
                    |_| Ok(()),
                )
                .optional()?,
            None => conn
                .query_row(
                    causal_log::EVENT_OF_ENTITY_SQL,
                    params![entity_type, entity_id],
                    |_| Ok(()),
                )
                .optional()?,
        };
        Ok(found.is_some())
    }

    /// Whether `owner_node_id` (any origin when `None`) recorded an `entity_type` tombstone
    /// for `entity_id`.
    pub fn has_tombstone_from(
        &self,
        entity_type: &str,
        entity_id: &str,
        owner_node_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::has_tombstone_locked(&conn, entity_type, entity_id, owner_node_id)
    }

    /// Materialize a pane mirrored from its owner unless that owner (`owner_node_id`; any
    /// origin when unknown) already recorded a `pane_deleted` tombstone for it or a
    /// `workspace_deleted` tombstone for its workspace. The tombstone check and the write
    /// happen under one connection lock, so a concurrently applied tombstone either blocks
    /// this write or deletes its result. Returns whether the record was written.
    pub fn upsert_mirror_pane_unless_deleted(
        &self,
        pane: &PaneRecord,
        owner_node_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let written = Self::upsert_mirror_pane_locked(&conn, pane, owner_node_id)?;
        drop(conn);
        if written && !pane.status.is_live() {
            self.release_pane_allocs(pane);
        }
        Ok(written)
    }

    fn upsert_mirror_pane_locked(
        conn: &Connection,
        pane: &PaneRecord,
        owner_node_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        if Self::has_tombstone_locked(conn, "pane_deleted", &pane.id, owner_node_id)?
            || (!pane.workspace_id.is_empty()
                && Self::has_tombstone_locked(
                    conn,
                    "workspace_deleted",
                    &pane.workspace_id,
                    owner_node_id,
                )?)
        {
            return Ok(false);
        }
        // Snapshots from an older owner drop fields it does not know; keep unknown L3 fields
        // the existing mirror already carries.
        let mut merged = pane.clone();
        if let Some(existing) = Self::load_payload_locked::<PaneRecord>(conn, "panes", &pane.id)? {
            merge_missing_extra(&mut merged.extra, existing.extra);
        }
        let json = serde_json::to_string(&merged)?;
        conn.execute(
            "INSERT OR REPLACE INTO panes (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![pane.id, json, pane.updated_at.to_rfc3339()],
        )?;
        Ok(true)
    }

    /// Workspace counterpart of [`Self::upsert_mirror_pane_unless_deleted`]; additionally a
    /// record strictly older (`updated_at`) than the stored mirror is not written.
    pub fn upsert_mirror_workspace_unless_deleted(
        &self,
        ws: &WorkspaceRecord,
        owner_node_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::upsert_mirror_workspace_locked(&conn, ws, owner_node_id)
    }

    fn upsert_mirror_workspace_locked(
        conn: &Connection,
        ws: &WorkspaceRecord,
        owner_node_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        if Self::has_tombstone_locked(conn, "workspace_deleted", &ws.id, owner_node_id)? {
            return Ok(false);
        }
        let mut merged = ws.clone();
        if let Some(existing) =
            Self::load_payload_locked::<WorkspaceRecord>(conn, "workspaces", &ws.id)?
        {
            // Only the owner stamps `updated_at`: a late event or snapshot strictly older than
            // the stored mirror (e.g. from before a confirmed rename) never rolls it back.
            if ws.updated_at < existing.updated_at {
                return Ok(false);
            }
            merge_missing_extra(&mut merged.extra, existing.extra);
        }
        let json = serde_json::to_string(&merged)?;
        conn.execute(
            "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![ws.id, json, ws.updated_at.to_rfc3339()],
        )?;
        Ok(true)
    }

    /// Record a replicated `workspace` / `pane` causal event and materialize its mirror in ONE
    /// IMMEDIATE transaction (tombstone rules as in the `upsert_mirror_*_unless_deleted`
    /// methods), so the version vector never advances past a projection that failed or was
    /// cut short. Returns `None` when the event was already stored, else whether the mirror
    /// was written.
    pub fn apply_remote_mirror_event(
        &self,
        ev: &CausalEvent,
        mirror: MirrorRecord<'_>,
        owner_node_id: Option<&str>,
    ) -> Result<Option<bool>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::insert_causal_event_locked(&tx, ev)? {
            return Ok(None);
        }
        let written = match mirror {
            MirrorRecord::Workspace(ws) => {
                Self::upsert_mirror_workspace_locked(&tx, ws, owner_node_id)?
            }
            MirrorRecord::Pane(pane) => Self::upsert_mirror_pane_locked(&tx, pane, owner_node_id)?,
        };
        tx.commit()?;
        drop(conn);
        if let MirrorRecord::Pane(pane) = mirror
            && written
            && !pane.status.is_live()
        {
            self.release_pane_allocs(pane);
        }
        Ok(Some(written))
    }

    /// Decode the `payload_json` of row `id` in `table` (`panes` / `workspaces`).
    fn load_payload_locked<T: serde::de::DeserializeOwned>(
        conn: &Connection,
        table: &str,
        id: &str,
    ) -> Result<Option<T>, StorageError> {
        let payload: Option<String> = conn
            .query_row(
                &format!("SELECT payload_json FROM {table} WHERE id = ?1"),
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(payload.and_then(|p| serde_json::from_str(&p).ok()))
    }

    /// Delete `workspace_id` and its hierarchy counters inside `tx` if no pane row references
    /// it, appending a `"workspace_deleted"` tombstone. Returns the deleted record.
    fn delete_empty_workspace_in_tx(
        tx: &Connection,
        origin_node_id: &str,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRecord>, StorageError> {
        let referenced = tx
            .query_row(
                "SELECT 1 FROM panes WHERE json_extract(payload_json, '$.workspace_id') = ?1 LIMIT 1",
                params![workspace_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if referenced {
            return Ok(None);
        }
        let Some(raw) = tx
            .query_row(
                "SELECT payload_json FROM workspaces WHERE id = ?1",
                params![workspace_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let ws: WorkspaceRecord = serde_json::from_str(&raw)?;
        tx.execute(
            "DELETE FROM workspaces WHERE id = ?1",
            params![workspace_id],
        )?;
        tx.execute(
            "DELETE FROM meta WHERE key = ?1 OR key LIKE ?2",
            params![
                format!("next_num:t:{workspace_id}"),
                format!("next_num:p:{workspace_id}:%"),
            ],
        )?;
        Self::append_local_causal_event_locked(
            tx,
            origin_node_id,
            "workspace_deleted",
            workspace_id,
            "{}",
        )?;
        Ok(Some(ws))
    }

    /// Atomically delete `workspace_id` when no pane references it, with its
    /// `"workspace_deleted"` tombstone, and remove the `clear_meta` keys in the same
    /// transaction whether or not the workspace was deleted. Returns the deleted record
    /// (`None` = kept).
    pub fn delete_workspace_if_empty(
        &self,
        origin_node_id: &str,
        workspace_id: &str,
        clear_meta: &[String],
    ) -> Result<Option<WorkspaceRecord>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let deleted = Self::delete_empty_workspace_in_tx(&tx, origin_node_id, workspace_id)?;
        for key in clear_meta {
            tx.execute("DELETE FROM meta WHERE key = ?1", params![key])?;
        }
        tx.commit()?;
        drop(conn);
        if let Some(ws) = &deleted {
            self.release_workspace_allocs(ws);
        }
        Ok(deleted)
    }

    /// Retire one owner pane in a single transaction: delete its row, append the
    /// `"pane_deleted"` tombstone, apply `meta_updates` (`Some` = set, `None` = delete), and —
    /// when `close_empty_workspace` and no other pane references its workspace — delete that
    /// workspace with a `"workspace_deleted"` tombstone. Nothing is written when the pane row
    /// is already gone (`Ok(None)`).
    pub fn retire_pane(
        &self,
        origin_node_id: &str,
        pane_id: &str,
        close_empty_workspace: bool,
        meta_updates: &[(String, Option<String>)],
    ) -> Result<Option<RetiredPane>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let Some(raw) = tx
            .query_row(
                "SELECT payload_json FROM panes WHERE id = ?1",
                params![pane_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let pane: PaneRecord = serde_json::from_str(&raw)?;
        tx.execute("DELETE FROM panes WHERE id = ?1", params![pane_id])?;
        Self::append_local_causal_event_locked(&tx, origin_node_id, "pane_deleted", pane_id, "{}")?;
        for (key, value) in meta_updates {
            match value {
                Some(v) => tx.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                    params![key, v],
                )?,
                None => tx.execute("DELETE FROM meta WHERE key = ?1", params![key])?,
            };
        }
        let workspace = if close_empty_workspace && !pane.workspace_id.is_empty() {
            Self::delete_empty_workspace_in_tx(&tx, origin_node_id, &pane.workspace_id)?
        } else {
            None
        };
        tx.commit()?;
        drop(conn);
        self.release_pane_allocs(&pane);
        if let Some(ws) = &workspace {
            self.release_workspace_allocs(ws);
        }
        Ok(Some(RetiredPane { pane, workspace }))
    }

    pub fn delete_meta(&self, key: &str) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute("DELETE FROM meta WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Apply meta writes (`Some`: insert or replace, `None`: delete) in one transaction.
    pub fn apply_meta_updates(
        &self,
        updates: &[(String, Option<String>)],
    ) -> Result<(), StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        for (key, value) in updates {
            match value {
                Some(v) => tx.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                    params![key, v],
                )?,
                None => tx.execute("DELETE FROM meta WHERE key = ?1", params![key])?,
            };
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete meta `key` only while it still holds `value`. Returns whether a row was deleted.
    pub fn delete_meta_if_value(&self, key: &str, value: &str) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let n = conn.execute(
            "DELETE FROM meta WHERE key = ?1 AND value = ?2",
            params![key, value],
        )?;
        Ok(n > 0)
    }

    /// All `(key, value)` meta rows whose key starts with `prefix`, ordered by key.
    pub fn list_meta_with_prefix(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, String)>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT key, value FROM meta WHERE substr(key, 1, ?1) = ?2 ORDER BY key")?;
        let rows = stmt.query_map(params![prefix.len() as i64, prefix], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_pane(&self, id: &str) -> Result<Option<PaneRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM panes WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn list_panes(&self) -> Result<Vec<PaneRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare("SELECT payload_json FROM panes ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Bots ---
    pub fn upsert_bot_rule(&self, rule: &BotRule) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::upsert_bot_rule_locked(&conn, rule)
    }

    pub fn delete_bot_rule(&self, id: &str) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let changed = conn.execute("DELETE FROM bot_rules WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn list_bot_rules(&self) -> Result<Vec<BotRule>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare("SELECT payload_json FROM bot_rules ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    /// Claim a deduplicated Bot run strictly once across the Mesh using `idempotency_key`.
    /// Returns `Ok(true)` if inserted, `Ok(false)` if a run with the same key already exists.
    pub fn insert_bot_run_once(&self, run: &BotRun) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(run)?;
        let changed = conn.execute(
            "INSERT OR IGNORE INTO bot_runs (id, rule_id, idempotency_key, payload_json, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                run.id,
                run.rule_id,
                run.idempotency_key,
                json,
                run.started_at.to_rfc3339()
            ],
        )?;
        Ok(changed == 1)
    }

    /// [`Self::insert_bot_run_once`] that also creates the run's approval card (and its
    /// replication event) in the **same** transaction, so a run never lands without the card
    /// that gates it. Returns `Ok(false)` (writing nothing) when the run was already claimed.
    pub fn insert_bot_run_once_with_approval(
        &self,
        origin_node_id: &str,
        run: &BotRun,
        approval: Option<&ApprovalItem>,
    ) -> Result<bool, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "INSERT OR IGNORE INTO bot_runs (id, rule_id, idempotency_key, payload_json, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                run.id,
                run.rule_id,
                run.idempotency_key,
                serde_json::to_string(run)?,
                run.started_at.to_rfc3339()
            ],
        )?;
        if changed != 1 {
            return Ok(false);
        }
        if let Some(item) = approval {
            if Self::get_approval_locked(&tx, &item.id)?.is_some() {
                return Err(StorageError::VersionConflict {
                    entity: format!("approval:{}", item.id),
                    expected: 0,
                    actual: item.version,
                });
            }
            let json = Self::write_approval_locked(&tx, item)?;
            Self::append_local_causal_event_locked(
                &tx,
                origin_node_id,
                "approval",
                &item.id,
                &json,
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn update_bot_run(&self, run: &BotRun) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(run)?;
        conn.execute(
            "UPDATE bot_runs SET payload_json = ?1 WHERE id = ?2",
            params![json, run.id],
        )?;
        Ok(())
    }

    pub fn get_bot_run(&self, id: &str) -> Result<Option<BotRun>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM bot_runs WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn list_bot_runs(&self, limit: usize) -> Result<Vec<BotRun>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT payload_json FROM bot_runs ORDER BY started_at DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit as i64], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Two-Zone Credentials ---
    pub fn upsert_dynamic_credential(
        &self,
        cred: &DynamicCredentialState,
    ) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(cred)?;
        conn.execute(
            "INSERT OR REPLACE INTO dynamic_credentials (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![cred.id, json, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn list_dynamic_credentials(&self) -> Result<Vec<DynamicCredentialState>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT payload_json FROM dynamic_credentials ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Approvals (Optimistic Concurrency Control) ---
    pub fn upsert_approval(&self, item: &ApprovalItem) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::write_approval_locked(&conn, item)?;
        Ok(())
    }

    pub fn get_approval(&self, id: &str) -> Result<Option<ApprovalItem>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::get_approval_locked(&conn, id)
    }

    fn get_approval_locked(
        conn: &Connection,
        id: &str,
    ) -> Result<Option<ApprovalItem>, StorageError> {
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM approvals WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match raw {
            Some(s) => Some(serde_json::from_str(&s)?),
            None => None,
        })
    }

    fn write_approval_locked(
        conn: &Connection,
        item: &ApprovalItem,
    ) -> Result<String, StorageError> {
        let json = serde_json::to_string(item)?;
        let status = serde_json::to_string(&item.status)?;
        conn.execute(
            "INSERT OR REPLACE INTO approvals (id, status, version, payload_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                item.id,
                status,
                item.version as i64,
                json,
                item.created_at.to_rfc3339()
            ],
        )?;
        Ok(json)
    }

    /// Create a new approval card and its replication event in one transaction.
    pub fn insert_approval_and_record(
        &self,
        origin_node_id: &str,
        item: &ApprovalItem,
    ) -> Result<(), StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        if Self::get_approval_locked(&tx, &item.id)?.is_some() {
            return Err(StorageError::VersionConflict {
                entity: format!("approval:{}", item.id),
                expected: 0,
                actual: item.version,
            });
        }
        let json = Self::write_approval_locked(&tx, item)?;
        Self::append_local_causal_event_locked(&tx, origin_node_id, "approval", &item.id, &json)?;
        tx.commit()?;
        Ok(())
    }

    /// Merge a replicated or owner-returned approval card into the local copy under
    /// [`tmate_domain::merge_replicated_approval`]; the comparison and the write are atomic.
    /// Returns the stored card when it changed.
    /// `from_owner` runs while the store lock is held, so it must not call back into the store.
    pub fn merge_replicated_approval(
        &self,
        item: &ApprovalItem,
        from_owner: impl Fn(&str) -> bool,
    ) -> Result<Option<ApprovalItem>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let merged = Self::merge_replicated_approval_locked(&tx, item, &from_owner)?;
        tx.commit()?;
        Ok(merged)
    }

    /// Optimistic CAS on a **Pending** card, committed together with its replication event.
    /// A retry of the exact decision that already won (same `expected_version`, same verdict)
    /// returns [`ApprovalResolution::AlreadyApplied`] instead of a conflict, so a lost reply
    /// never turns into a false failure; any other non-pending card reports its real decision.
    ///
    /// `is_local_owner(owner)` tells whether this node is the named routing owner; it is
    /// checked on the card read inside the transaction, so an owner-routed card whose owner
    /// changed after the caller's own check is refused with [`StorageError::ApprovalNotOwner`]
    /// instead of being decided here. It runs under the store lock and must not call back.
    pub fn resolve_approval_and_record(
        &self,
        origin_node_id: &str,
        id: &str,
        approved: bool,
        expected_version: u64,
        is_local_owner: impl Fn(&str) -> bool,
    ) -> Result<ApprovalResolution, StorageError> {
        self.resolve_approval_and_record_with_run(
            origin_node_id,
            id,
            approved,
            expected_version,
            is_local_owner,
            |_| {},
        )
    }

    /// [`Self::resolve_approval_and_record`] that also applies `update_run` to the card's local
    /// `BotRun` in the **same** transaction, so a decided Bot card never leaves its run stuck.
    /// An owned Bot gate (`executor_node_id` set) whose run row is missing is refused with
    /// [`StorageError::BotRunMissing`] and nothing is written; a legacy Bot card without an
    /// executor still decides when its run is absent. `update_run` runs under the store lock
    /// and must not call back into it.
    pub fn resolve_approval_and_record_with_run(
        &self,
        origin_node_id: &str,
        id: &str,
        approved: bool,
        expected_version: u64,
        is_local_owner: impl Fn(&str) -> bool,
        update_run: impl FnOnce(&mut BotRun),
    ) -> Result<ApprovalResolution, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let Some(mut item) = Self::get_approval_locked(&tx, id)? else {
            return Err(StorageError::NotFound(format!("approval {id}")));
        };
        if let Some(owner) = item.routing_owner()
            && !is_local_owner(owner)
        {
            return Err(StorageError::ApprovalNotOwner {
                id: id.to_string(),
                owner: owner.to_string(),
            });
        }
        let verdict = if approved {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Rejected
        };
        if item.status != ApprovalStatus::Pending {
            // A timeout is never mistaken for the user's own rejection being retried.
            if item.status == verdict && item.version == expected_version + 1 && !item.expired {
                return Ok(ApprovalResolution::AlreadyApplied(item));
            }
            return Err(StorageError::ApprovalDecided {
                id: id.to_string(),
                approved: item.status == ApprovalStatus::Approved,
            });
        }
        if item.version != expected_version {
            return Err(StorageError::VersionConflict {
                entity: format!("approval:{id}"),
                expected: expected_version,
                actual: item.version,
            });
        }
        item.status = verdict;
        item.version += 1;
        let json = Self::write_approval_locked(&tx, &item)?;
        Self::append_local_causal_event_locked(&tx, origin_node_id, "approval", id, &json)?;
        if let Some(run_id) = item.bot_run_id.as_deref() {
            let raw: Option<String> = tx
                .query_row(
                    "SELECT payload_json FROM bot_runs WHERE id = ?1",
                    params![run_id],
                    |row| row.get(0),
                )
                .optional()?;
            match raw {
                Some(raw) => {
                    let mut run: BotRun = serde_json::from_str(&raw)?;
                    update_run(&mut run);
                    tx.execute(
                        "UPDATE bot_runs SET payload_json = ?1 WHERE id = ?2",
                        params![serde_json::to_string(&run)?, run_id],
                    )?;
                }
                None if item.is_owned_bot_gate() => {
                    return Err(StorageError::BotRunMissing {
                        approval_id: id.to_string(),
                        run_id: run_id.to_string(),
                    });
                }
                None => {}
            }
        }
        tx.commit()?;
        Ok(ApprovalResolution::Resolved(item))
    }

    /// Expire a card that is still **Pending** (rejected, version bumped) together with its
    /// replication event. `Ok(Err(card))` means a decision already won the race; the caller
    /// must honor that real decision instead of reporting a timeout.
    pub fn expire_pending_approval_and_record(
        &self,
        origin_node_id: &str,
        id: &str,
    ) -> Result<Result<ApprovalItem, ApprovalItem>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let Some(mut item) = Self::get_approval_locked(&tx, id)? else {
            return Err(StorageError::NotFound(format!("approval {id}")));
        };
        if item.status != ApprovalStatus::Pending {
            return Ok(Err(item));
        }
        item.status = ApprovalStatus::Rejected;
        item.expired = true;
        item.version += 1;
        let json = Self::write_approval_locked(&tx, &item)?;
        Self::append_local_causal_event_locked(&tx, origin_node_id, "approval", id, &json)?;
        tx.commit()?;
        Ok(Ok(item))
    }

    pub fn list_approvals(&self) -> Result<Vec<ApprovalItem>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT payload_json FROM approvals ORDER BY created_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Audit Log ---
    pub fn append_audit(&self, entry: &AuditEntry) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(entry)?;
        conn.execute(
            "INSERT INTO audit_log (id, timestamp, payload_json) VALUES (?1, ?2, ?3)",
            params![entry.id, entry.timestamp.to_rfc3339(), json],
        )?;
        Ok(())
    }

    pub fn list_audit(&self, limit: usize) -> Result<Vec<AuditEntry>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT payload_json FROM audit_log ORDER BY timestamp DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit as i64], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Causal Event Log & Version Vector Anti-Entropy ---
    pub fn append_local_causal_event(
        &self,
        origin_node_id: &str,
        entity_type: &str,
        entity_id: &str,
        payload_json: &str,
    ) -> Result<CausalEvent, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::append_local_causal_event_locked(
            &conn,
            origin_node_id,
            entity_type,
            entity_id,
            payload_json,
        )
    }

    fn append_local_causal_event_locked(
        conn: &Connection,
        origin_node_id: &str,
        entity_type: &str,
        entity_id: &str,
        payload_json: &str,
    ) -> Result<CausalEvent, StorageError> {
        let hlc = HlcTimestamp::now(origin_node_id);
        Self::append_local_causal_event_with_hlc_locked(
            conn,
            origin_node_id,
            entity_type,
            entity_id,
            payload_json,
            hlc,
        )
    }

    pub(crate) fn append_local_causal_event_with_hlc_locked(
        conn: &Connection,
        origin_node_id: &str,
        entity_type: &str,
        entity_id: &str,
        payload_json: &str,
        hlc: HlcTimestamp,
    ) -> Result<CausalEvent, StorageError> {
        check_causal_event_size(origin_node_id, entity_type, entity_id, payload_json)?;
        let last_seq: i64 = conn.query_row(
            causal_log::NEXT_SEQ_BASE_SQL,
            params![origin_node_id],
            |row| row.get(0),
        )?;
        let next_seq = (last_seq as u64) + 1;
        conn.execute(
            "INSERT INTO causal_events (origin_node_id, origin_seq, hlc_wall_ms, hlc_logical, entity_type, entity_id, payload_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                origin_node_id,
                next_seq as i64,
                hlc.wall_ms,
                hlc.logical as i64,
                entity_type,
                entity_id,
                payload_json
            ],
        )?;
        Ok(CausalEvent {
            origin_node_id: origin_node_id.to_string(),
            origin_seq: next_seq,
            hlc,
            entity_type: entity_type.to_string(),
            entity_id: entity_id.to_string(),
            payload_json: payload_json.to_string(),
            extra: Default::default(),
        })
    }

    pub fn apply_remote_causal_event(&self, event: &CausalEvent) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::insert_causal_event_locked(&conn, event)
    }

    /// `INSERT OR IGNORE` one causal event; returns whether it was new.
    fn insert_causal_event_locked(
        conn: &Connection,
        event: &CausalEvent,
    ) -> Result<bool, StorageError> {
        let extra_json: Option<String> = if event.extra.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&event.extra)?)
        };
        let changed = conn.execute(
            "INSERT OR IGNORE INTO causal_events (origin_node_id, origin_seq, hlc_wall_ms, hlc_logical, entity_type, entity_id, payload_json, extra_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                event.origin_node_id,
                event.origin_seq as i64,
                event.hlc.wall_ms,
                event.hlc.logical as i64,
                event.entity_type,
                event.entity_id,
                event.payload_json,
                extra_json
            ],
        )?;
        Ok(changed == 1)
    }

    /// Return the latest `HlcTimestamp` of any persisted `server_tombstone` causal event matching
    /// `(server_id, node_id)`. Used to block stale gossip or relay causal events from resurrecting
    /// a deleted server record across restarts.
    pub fn latest_server_tombstone_hlc(
        &self,
        server_id: &str,
        node_id: Option<&str>,
    ) -> Result<Option<HlcTimestamp>, StorageError> {
        let Some(cand_nid) = node_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(causal_log::EVENTS_OF_TYPE_SQL)?;
        let rows = stmt.query_map(params!["server_tombstone"], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut latest: Option<HlcTimestamp> = None;
        for row in rows {
            let (origin_node_id, wall_ms, logical, payload_json) = row?;
            let Ok(tomb) = serde_json::from_str::<tmate_domain::ServerTombstone>(&payload_json)
            else {
                continue;
            };
            if tomb
                .node_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                continue;
            }
            if tomb.matches(server_id, Some(cand_nid)) {
                let hlc = HlcTimestamp {
                    wall_ms,
                    logical: logical.max(0) as u32,
                    node_id: origin_node_id,
                };
                if latest.as_ref().is_none_or(|cur| hlc > *cur) {
                    latest = Some(hlc);
                }
            }
        }
        Ok(latest)
    }

    /// Re-attribute any replicated workspaces/sessions originated by `origin_node_id` that were
    /// stored under `"local"` (or raw `origin_node_id`) to the peer's canonical `peer_server_id`.
    pub fn remap_remote_local_entities(
        &self,
        origin_node_id: &str,
        peer_server_id: &str,
    ) -> Result<usize, StorageError> {
        if peer_server_id.is_empty() || peer_server_id == "local" {
            return Ok(0);
        }
        let mut updated = 0usize;
        let (ws_ids, sess_ids): (Vec<String>, Vec<String>) = {
            let conn = self.conn.lock().expect("store mutex poisoned");
            let mut stmt = conn.prepare(causal_log::ENTITY_IDS_OF_ORIGIN_SQL)?;
            let ws_ids = stmt
                .query_map(params![origin_node_id, "workspace"], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let sess_ids = stmt
                .query_map(params![origin_node_id, "pane"], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            (ws_ids, sess_ids)
        };

        for wid in ws_ids {
            if let Some(mut ws) = self.get_workspace(&wid)?
                && (ws.primary_server_id == "local" || ws.primary_server_id == origin_node_id)
            {
                ws.primary_server_id = peer_server_id.to_string();
                self.upsert_workspace(&ws)?;
                updated += 1;
            }
        }
        for sid in sess_ids {
            if let Some(mut sess) = self.get_pane(&sid)?
                && (sess.server_id == "local" || sess.server_id == origin_node_id)
            {
                sess.server_id = peer_server_id.to_string();
                self.upsert_pane(&sess)?;
                updated += 1;
            }
        }
        Ok(updated)
    }

    pub fn version_vector(&self) -> Result<VersionVector, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        causal_log::version_vector_locked(&conn)
    }

    pub fn events_missing_for(
        &self,
        remote_vv: &VersionVector,
    ) -> Result<Vec<CausalEvent>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        causal_log::events_missing_for_locked(&conn, remote_vv)
    }

    pub fn upsert_team(&self, team: &tmate_domain::Team) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::upsert_team_locked(&conn, team)
    }

    pub fn get_team(&self, team_id: &str) -> Result<Option<tmate_domain::Team>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::get_team_locked(&conn, team_id)
    }

    pub fn list_teams(&self) -> Result<Vec<tmate_domain::Team>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare("SELECT payload_json FROM teams ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    pub fn delete_team(&self, team_id: &str) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::delete_team_locked(&conn, team_id)
    }

    /// Startup recovery: drop Team rows (and their messages) that already carry a
    /// `team_deleted` tombstone — left by a crash between recording the delete and removing the
    /// row, or revived by an older build without the tombstone barrier.
    fn purge_tombstoned_teams(&self) -> Result<usize, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            &format!(
                "DELETE FROM team_messages WHERE team_id IN ({})",
                causal_log::TEAM_DELETED_IDS_SQL
            ),
            [],
        )?;
        let removed = tx.execute(
            &format!(
                "DELETE FROM teams WHERE id IN ({})",
                causal_log::TEAM_DELETED_IDS_SQL
            ),
            [],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    pub fn find_team_by_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<Option<tmate_domain::Team>, StorageError> {
        let teams = self.list_teams()?;
        Ok(teams
            .into_iter()
            .find(|t| t.members.iter().any(|m| m.workspace_id == workspace_id)))
    }

    pub fn upsert_team_message(&self, msg: &tmate_domain::TeamMessage) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::upsert_team_message_locked(&conn, msg)
    }

    fn upsert_team_message_locked(
        conn: &Connection,
        msg: &tmate_domain::TeamMessage,
    ) -> Result<(), StorageError> {
        let json = serde_json::to_string(msg)?;
        conn.execute(
            "INSERT OR REPLACE INTO team_messages (id, team_id, created_at, payload_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![msg.id, msg.team_id, msg.created_at_ms, json],
        )?;
        Ok(())
    }

    fn get_team_message_locked(
        conn: &Connection,
        message_id: &str,
    ) -> Result<Option<tmate_domain::TeamMessage>, StorageError> {
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM team_messages WHERE id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|j| serde_json::from_str(&j).map_err(StorageError::from))
            .transpose()
    }

    /// Team Chat message that embeds `dispatch` (its `TeamMessage.dispatches` projection).
    fn dispatch_projection_message_id(dispatch: &tmate_domain::Dispatch) -> Option<&str> {
        match &dispatch.origin {
            tmate_domain::DispatchOrigin::TeamMessage { message_id, .. }
                if !message_id.is_empty() =>
            {
                Some(message_id.as_str())
            }
            _ if !dispatch.message_id.is_empty() => Some(dispatch.message_id.as_str()),
            _ => None,
        }
    }

    /// Merge a Team report delivery into the durable inbox (`meta` rows prefixed
    /// `team_report:` so the Epoch 1 baseline `v1` table set stays unchanged).
    ///
    /// Inserts unseen `(message_id, recipient_pane_id)` keys. An existing record only ever
    /// moves pending -> delivered, and only when `accept_delivered` is set (the recipient
    /// owner's own transition). Returns the stored record when anything changed.
    pub fn merge_team_report(
        &self,
        delivery: &tmate_domain::TeamReportDelivery,
        accept_delivered: bool,
    ) -> Result<Option<tmate_domain::TeamReportDelivery>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::merge_team_report_locked(&conn, delivery, accept_delivered)
    }

    fn merge_team_report_locked(
        conn: &Connection,
        delivery: &tmate_domain::TeamReportDelivery,
        accept_delivered: bool,
    ) -> Result<Option<tmate_domain::TeamReportDelivery>, StorageError> {
        let key = format!("{TEAM_REPORT_META_PREFIX}{}", delivery.key());
        let existing: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        let next = match existing
            .as_deref()
            .and_then(|raw| serde_json::from_str::<tmate_domain::TeamReportDelivery>(raw).ok())
        {
            None => {
                let mut fresh = delivery.clone();
                if !accept_delivered {
                    fresh.delivered_at_ms = None;
                    fresh.delivered_via = None;
                }
                fresh
            }
            Some(mut cur) => {
                if !(accept_delivered && cur.is_pending() && delivery.delivered_at_ms.is_some()) {
                    return Ok(None);
                }
                cur.delivered_at_ms = delivery.delivered_at_ms;
                cur.delivered_via = delivery.delivered_via.clone();
                cur
            }
        };
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, serde_json::to_string(&next)?],
        )?;
        Ok(Some(next))
    }

    /// Atomically commit a locally authored Team report change: the optional chat message
    /// (row + `"team_message"` causal event) and every delivery merge together with its
    /// `"team_report"` causal event. Either everything is durable and replicable, or nothing
    /// is written. Returns the deliveries that actually changed.
    pub fn commit_local_team_report(
        &self,
        origin_node_id: &str,
        message: Option<&tmate_domain::TeamMessage>,
        deliveries: &[tmate_domain::TeamReportDelivery],
        accept_delivered: bool,
    ) -> Result<Vec<tmate_domain::TeamReportDelivery>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        if let Some(msg) = message {
            let json = serde_json::to_string(msg)?;
            tx.execute(
                "INSERT OR REPLACE INTO team_messages (id, team_id, created_at, payload_json)
                 VALUES (?1, ?2, ?3, ?4)",
                params![msg.id, msg.team_id, msg.created_at_ms, json],
            )?;
            Self::append_local_causal_event_locked(
                &tx,
                origin_node_id,
                "team_message",
                &msg.id,
                &json,
            )?;
        }
        let mut changed = Vec::with_capacity(deliveries.len());
        for delivery in deliveries {
            if let Some(stored) = Self::merge_team_report_locked(&tx, delivery, accept_delivered)? {
                Self::append_local_causal_event_locked(
                    &tx,
                    origin_node_id,
                    TEAM_REPORT_ENTITY_TYPE,
                    &stored.key(),
                    &serde_json::to_string(&stored)?,
                )?;
                changed.push(stored);
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Commit a new locally authored Team message exactly once, together with its deliveries
    /// and an optional new approval card (each with its causal event), in one transaction.
    /// Returns `None` and writes nothing when the message ID already exists, so concurrent
    /// or repeated writers of a deterministic ID never duplicate it.
    pub fn commit_new_team_message(
        &self,
        origin_node_id: &str,
        message: &tmate_domain::TeamMessage,
        deliveries: &[tmate_domain::TeamReportDelivery],
        approval: Option<&ApprovalItem>,
    ) -> Result<Option<Vec<tmate_domain::TeamReportDelivery>>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM team_messages WHERE id = ?1",
                params![message.id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(None);
        }
        let json = serde_json::to_string(message)?;
        tx.execute(
            "INSERT INTO team_messages (id, team_id, created_at, payload_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![message.id, message.team_id, message.created_at_ms, json],
        )?;
        Self::append_local_causal_event_locked(
            &tx,
            origin_node_id,
            "team_message",
            &message.id,
            &json,
        )?;
        if let Some(item) = approval {
            if Self::get_approval_locked(&tx, &item.id)?.is_some() {
                return Err(StorageError::VersionConflict {
                    entity: format!("approval:{}", item.id),
                    expected: 0,
                    actual: item.version,
                });
            }
            let json = Self::write_approval_locked(&tx, item)?;
            Self::append_local_causal_event_locked(
                &tx,
                origin_node_id,
                "approval",
                &item.id,
                &json,
            )?;
        }
        let mut changed = Vec::with_capacity(deliveries.len());
        for delivery in deliveries {
            if let Some(stored) = Self::merge_team_report_locked(&tx, delivery, false)? {
                Self::append_local_causal_event_locked(
                    &tx,
                    origin_node_id,
                    TEAM_REPORT_ENTITY_TYPE,
                    &stored.key(),
                    &serde_json::to_string(&stored)?,
                )?;
                changed.push(stored);
            }
        }
        tx.commit()?;
        Ok(Some(changed))
    }

    pub fn list_team_reports(&self) -> Result<Vec<tmate_domain::TeamReportDelivery>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT value FROM meta WHERE substr(key, 1, ?1) = ?2 ORDER BY key")?;
        let rows = stmt.query_map(
            params![
                TEAM_REPORT_META_PREFIX.len() as i64,
                TEAM_REPORT_META_PREFIX
            ],
            |row| row.get::<_, String>(0),
        )?;
        let mut out = Vec::new();
        for raw in rows {
            if let Ok(d) = serde_json::from_str::<tmate_domain::TeamReportDelivery>(&raw?) {
                out.push(d);
            }
        }
        out.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.message_id.cmp(&b.message_id))
        });
        Ok(out)
    }

    /// Whether a durable inbox record exists for `key` (`message_id:recipient_pane_id`).
    pub fn has_team_report(&self, key: &str) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Ok(conn
            .query_row(
                "SELECT 1 FROM meta WHERE key = ?1",
                params![format!("{TEAM_REPORT_META_PREFIX}{key}")],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether any causal event of `entity_type` was recorded for `entity_id` (tombstones such
    /// as `team_deleted` / `pane_deleted` / `workspace_deleted`).
    pub fn has_causal_event(
        &self,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Ok(conn
            .query_row(
                causal_log::EVENT_OF_ENTITY_SQL,
                params![entity_type, entity_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Drops finished Team reports and returns what was removed:
    /// - delivered reports older than `delivered_before_ms`, and beyond the newest
    ///   `max_delivered` delivered ones;
    /// - reports that can never be delivered: addressed to a pane in `gone_pane_ids`.
    ///
    /// Pending reports of live recipients are never pruned, whatever their age — including those
    /// whose Team was deleted since (they are still delivered to the pane). Deletes run in
    /// one transaction; freed pages are then handed back with `PRAGMA incremental_vacuum`.
    pub fn prune_team_reports(
        &self,
        delivered_before_ms: i64,
        max_delivered: usize,
        gone_pane_ids: &std::collections::HashSet<String>,
    ) -> Result<TeamReportPrune, StorageError> {
        let mut out = TeamReportPrune::default();
        let mut stale: Vec<String> = Vec::new();
        let mut delivered: Vec<(i64, String)> = Vec::new();
        for d in self.list_team_reports()? {
            let key = format!("{TEAM_REPORT_META_PREFIX}{}", d.key());
            if gone_pane_ids.contains(&d.recipient_pane_id) {
                out.undeliverable += 1;
                stale.push(key);
            } else if let Some(at) = d.delivered_at_ms {
                if at < delivered_before_ms {
                    out.expired += 1;
                    stale.push(key);
                } else {
                    delivered.push((at, key));
                }
            }
        }
        if delivered.len() > max_delivered {
            delivered.sort();
            let over = delivered.len() - max_delivered;
            out.over_cap = over;
            stale.extend(delivered.into_iter().take(over).map(|(_, key)| key));
        }
        if stale.is_empty() {
            return Ok(out);
        }
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut del = tx.prepare("DELETE FROM meta WHERE key = ?1")?;
            for key in &stale {
                del.execute(params![key])?;
            }
        }
        tx.commit()?;
        step_incremental_vacuum(&conn)?;
        Ok(out)
    }

    /// Bounds Team Chat history (see [`TEAM_MESSAGE_RETENTION_ACTIVE_DAYS`] and
    /// [`TEAM_MESSAGE_MAX_PER_TEAM`]):
    /// - messages of Teams that no longer exist are dropped once older than
    ///   [`TEAM_MESSAGE_ORPHAN_GRACE_MS`] (a Mesh-replicated message may land before its Team);
    /// - each Team keeps its `active_days` most recent UTC days *that have messages*, so a
    ///   Team that was idle for weeks keeps its history when it wakes up;
    /// - each Team keeps at most `max_per_team` messages, trimming the oldest first.
    ///
    /// Free pages are handed back in bounded `PRAGMA incremental_vacuum(N)` slices on every pass,
    /// also when nothing was deleted, so pages left over by a capped pass follow on the next one
    /// (a no-op unless the DB uses `auto_vacuum = INCREMENTAL`; otherwise SQLite reuses them).
    pub fn prune_team_messages(
        &self,
        now_ms: i64,
        active_days: usize,
        max_per_team: usize,
    ) -> Result<TeamMessagePrune, StorageError> {
        self.prune_team_messages_capped(
            now_ms,
            active_days,
            max_per_team,
            causal_log::MAX_VACUUM_PAGES_PER_PASS,
        )
    }

    pub(crate) fn prune_team_messages_capped(
        &self,
        now_ms: i64,
        active_days: usize,
        max_per_team: usize,
        max_vacuum_pages: u32,
    ) -> Result<TeamMessagePrune, StorageError> {
        const DAY_MS: i64 = 86_400_000;
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut out = TeamMessagePrune {
            orphaned: tx.execute(
                "DELETE FROM team_messages
                 WHERE created_at < ?1 AND team_id NOT IN (SELECT id FROM teams)",
                params![now_ms.saturating_sub(TEAM_MESSAGE_ORPHAN_GRACE_MS)],
            )?,
            ..TeamMessagePrune::default()
        };
        let team_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT DISTINCT team_id FROM team_messages")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<_, _>>()?
        };
        for team_id in &team_ids {
            if active_days > 0 {
                let oldest_kept_day: Option<i64> = tx
                    .query_row(
                        "SELECT DISTINCT created_at / ?2 AS day FROM team_messages
                         WHERE team_id = ?1 ORDER BY day DESC LIMIT 1 OFFSET ?3",
                        params![team_id, DAY_MS, (active_days - 1) as i64],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(day) = oldest_kept_day {
                    out.expired += tx.execute(
                        "DELETE FROM team_messages WHERE team_id = ?1 AND created_at < ?2",
                        params![team_id, day.saturating_mul(DAY_MS)],
                    )?;
                }
            }
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM team_messages WHERE team_id = ?1",
                params![team_id],
                |row| row.get(0),
            )?;
            let excess = count - max_per_team as i64;
            if excess > 0 {
                out.over_cap += tx.execute(
                    "DELETE FROM team_messages WHERE id IN (
                         SELECT id FROM team_messages WHERE team_id = ?1
                         ORDER BY created_at ASC, id ASC LIMIT ?2)",
                    params![team_id, excess],
                )?;
            }
        }
        tx.commit()?;
        drop(conn);
        self.vacuum_freelist(causal_log::VACUUM_PAGES_PER_SLICE, max_vacuum_pages)?;
        Ok(out)
    }

    /// Causal events of one `entity_type` with SQLite `rowid > after_rowid`, oldest first.
    pub fn list_causal_events_of_type_after(
        &self,
        entity_type: &str,
        after_rowid: i64,
    ) -> Result<Vec<(i64, CausalEvent)>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(causal_log::EVENTS_OF_TYPE_AFTER_SQL)?;
        let rows = stmt.query_map(params![entity_type, after_rowid], |row| {
            let origin_node_id: String = row.get(1)?;
            Ok((
                row.get::<_, i64>(0)?,
                CausalEvent {
                    origin_node_id: origin_node_id.clone(),
                    origin_seq: row.get::<_, i64>(2)? as u64,
                    hlc: HlcTimestamp {
                        wall_ms: row.get(3)?,
                        logical: row.get::<_, i64>(4)? as u32,
                        node_id: origin_node_id,
                    },
                    entity_type: entity_type.to_string(),
                    entity_id: row.get(5)?,
                    payload_json: row.get(6)?,
                    extra: Default::default(),
                },
            ))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn get_team_message(
        &self,
        message_id: &str,
    ) -> Result<Option<tmate_domain::TeamMessage>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Self::get_team_message_locked(&conn, message_id)
    }

    /// Newest-first page (returned oldest-first) with a stable `(created_at, id)` order,
    /// so same-millisecond messages page deterministically across requests.
    pub fn list_team_messages(
        &self,
        team_id: &str,
        limit: usize,
        before_ms: Option<i64>,
    ) -> Result<Vec<tmate_domain::TeamMessage>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let cap = limit.clamp(1, 500) as i64;
        let mut out = Vec::new();
        if let Some(before) = before_ms {
            let mut stmt = conn.prepare(
                "SELECT payload_json FROM team_messages
                 WHERE team_id = ?1 AND created_at < ?2
                 ORDER BY created_at DESC, id DESC LIMIT ?3",
            )?;
            let rows =
                stmt.query_map(params![team_id, before, cap], |row| row.get::<_, String>(0))?;
            for row in rows {
                out.push(serde_json::from_str(&row?)?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT payload_json FROM team_messages
                 WHERE team_id = ?1
                 ORDER BY created_at DESC, id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![team_id, cap], |row| row.get::<_, String>(0))?;
            for row in rows {
                out.push(serde_json::from_str(&row?)?);
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Persist a `Dispatch` record (storing the wire-sanitized preview in `payload_json`
    /// and optionally the full payload strictly on the owner in `payload_full`), and mirror
    /// the latest state into its parent `TeamMessage` when `origin` is `TeamMessage`.
    pub fn upsert_dispatch(
        &self,
        dispatch: &tmate_domain::Dispatch,
        full_payload: Option<&str>,
    ) -> Result<(), StorageError> {
        // Main row and its Team Chat projection change in one IMMEDIATE transaction, so no
        // other writer (this process or another handle on the same DB) can interleave.
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::write_dispatch_locked(&tx, dispatch, full_payload)?;
        tx.commit()?;
        Ok(())
    }

    /// Read-modify-write an unfinished dispatch in one IMMEDIATE transaction: the current
    /// record is re-read, `update` merges into it (returning `false` to skip), and the main row
    /// plus its Team Chat projection are written together. A dispatch that is missing or
    /// already terminal is never touched, so a stale writer can never roll a result back.
    /// Returns the written record.
    pub fn update_unfinished_dispatch(
        &self,
        dispatch_id: &str,
        update: impl FnOnce(&mut tmate_domain::Dispatch) -> bool,
    ) -> Result<Option<tmate_domain::Dispatch>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM dispatches
                 WHERE id = ?1 AND status NOT IN ('done', 'failed', 'cancelled')",
                params![dispatch_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut d: tmate_domain::Dispatch = serde_json::from_str(&raw)?;
        if d.status.is_terminal() || !update(&mut d) {
            return Ok(None);
        }
        Self::write_dispatch_locked(&tx, &d, None)?;
        tx.commit()?;
        Ok(Some(d))
    }

    fn write_dispatch_locked(
        tx: &rusqlite::Transaction<'_>,
        dispatch: &tmate_domain::Dispatch,
        full_payload: Option<&str>,
    ) -> Result<(), StorageError> {
        let sanitized = dispatch.wire_sanitized();
        let json = serde_json::to_string(&sanitized)?;
        let (origin_kind, origin_pane_id) = match &sanitized.origin {
            tmate_domain::DispatchOrigin::TeamMessage { .. } => ("team_message", ""),
            tmate_domain::DispatchOrigin::Mcp { caller_pane_id } => {
                ("mcp", caller_pane_id.as_str())
            }
            tmate_domain::DispatchOrigin::Cli => ("cli", ""),
        };
        let status_str = serde_json::to_string(&sanitized.status)
            .unwrap_or_else(|_| "\"queued\"".into())
            .trim_matches('"')
            .to_string();
        let now_ms = chrono::Utc::now().timestamp_millis();
        {
            if let Some(full) = full_payload {
                tx.execute(
                    "INSERT INTO dispatches (
                        id, origin_kind, origin_pane_id, resolved_pane_id, resolved_server_id,
                        status, payload_full, started_at_ms, updated_at_ms, payload_json
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                    ON CONFLICT(id) DO UPDATE SET
                        origin_kind = excluded.origin_kind,
                        origin_pane_id = excluded.origin_pane_id,
                        resolved_pane_id = excluded.resolved_pane_id,
                        resolved_server_id = excluded.resolved_server_id,
                        status = excluded.status,
                        payload_full = excluded.payload_full,
                        started_at_ms = excluded.started_at_ms,
                        updated_at_ms = excluded.updated_at_ms,
                        payload_json = excluded.payload_json",
                    params![
                        sanitized.id,
                        origin_kind,
                        origin_pane_id,
                        sanitized.resolved_pane_id,
                        sanitized.resolved_server_id,
                        status_str,
                        full,
                        sanitized.started_at_ms,
                        now_ms,
                        json,
                    ],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO dispatches (
                        id, origin_kind, origin_pane_id, resolved_pane_id, resolved_server_id,
                        status, payload_full, started_at_ms, updated_at_ms, payload_json
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', ?7, ?8, ?9)
                    ON CONFLICT(id) DO UPDATE SET
                        origin_kind = excluded.origin_kind,
                        origin_pane_id = excluded.origin_pane_id,
                        resolved_pane_id = excluded.resolved_pane_id,
                        resolved_server_id = excluded.resolved_server_id,
                        status = excluded.status,
                        started_at_ms = excluded.started_at_ms,
                        updated_at_ms = excluded.updated_at_ms,
                        payload_json = excluded.payload_json",
                    params![
                        sanitized.id,
                        origin_kind,
                        origin_pane_id,
                        sanitized.resolved_pane_id,
                        sanitized.resolved_server_id,
                        status_str,
                        sanitized.started_at_ms,
                        now_ms,
                        json,
                    ],
                )?;
            }
        }
        // Keep embedded `TeamMessage.dispatches` synchronized for Team Chat rendering.
        if let Some(mid) = Self::dispatch_projection_message_id(&sanitized)
            && let Some(mut msg) = Self::get_team_message_locked(tx, mid)?
            && let Some(existing) = msg.dispatches.iter_mut().find(|e| e.id == sanitized.id)
        {
            *existing = sanitized.clone();
            Self::upsert_team_message_locked(tx, &msg)?;
        }
        Ok(())
    }

    /// Set only `blocked_reason` on a dispatch that is still unfinished and still targets
    /// `pane_id`, atomically (read and conditional write under the store lock, and the write
    /// itself guarded by the `status` column). Never touches any other field, so a concurrent
    /// terminal write (status, `output_excerpt`, …) is never overwritten. Returns the updated
    /// record, or `None` when nothing changed.
    pub fn set_dispatch_blocked_reason(
        &self,
        dispatch_id: &str,
        pane_id: &str,
        reason: Option<&str>,
    ) -> Result<Option<tmate_domain::Dispatch>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        // One IMMEDIATE transaction for the main row and the Team Chat projection: a late
        // blocked write can never land a stale snapshot over a concurrent terminal result.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM dispatches
                 WHERE id = ?1 AND status NOT IN ('done', 'failed', 'cancelled')",
                params![dispatch_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut d: tmate_domain::Dispatch = serde_json::from_str(&raw)?;
        if d.status.is_terminal()
            || d.resolved_pane_id != pane_id
            || d.blocked_reason.as_deref() == reason
        {
            return Ok(None);
        }
        d.blocked_reason = reason.map(str::to_string);
        let changed = tx.execute(
            "UPDATE dispatches SET payload_json = ?2, updated_at_ms = ?3
             WHERE id = ?1 AND status NOT IN ('done', 'failed', 'cancelled')",
            params![
                dispatch_id,
                serde_json::to_string(&d)?,
                chrono::Utc::now().timestamp_millis()
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        if let Some(mid) = Self::dispatch_projection_message_id(&d)
            && let Some(mut msg) = Self::get_team_message_locked(&tx, mid)?
        {
            #[cfg(test)]
            tests::run_before_projection_write(&msg.id);
            if let Some(existing) = msg
                .dispatches
                .iter_mut()
                .find(|e| e.id == d.id && !e.status.is_terminal())
            {
                existing.blocked_reason = d.blocked_reason.clone();
                Self::upsert_team_message_locked(&tx, &msg)?;
            }
        }
        tx.commit()?;
        Ok(Some(d))
    }

    pub fn get_dispatch(
        &self,
        dispatch_id: &str,
    ) -> Result<Option<tmate_domain::Dispatch>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM dispatches WHERE id = ?1",
                params![dispatch_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|s| serde_json::from_str(&s).map_err(StorageError::from))
            .transpose()
    }

    pub fn get_dispatch_full_payload(
        &self,
        dispatch_id: &str,
    ) -> Result<Option<String>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_full FROM dispatches WHERE id = ?1",
                params![dispatch_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.filter(|s| !s.is_empty()))
    }

    pub fn delete_dispatch(&self, dispatch_id: &str) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute("DELETE FROM dispatches WHERE id = ?1", params![dispatch_id])?;
        Ok(())
    }

    pub fn list_dispatches(
        &self,
        origin_pane_id: Option<&str>,
        status: Option<tmate_domain::DispatchStatus>,
        limit: usize,
    ) -> Result<Vec<tmate_domain::Dispatch>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let status_str = status.map(|st| {
            serde_json::to_string(&st)
                .unwrap_or_default()
                .trim_matches('"')
                .to_string()
        });
        let lim = limit.clamp(1, 500) as i64;
        let mut out = Vec::new();
        match (origin_pane_id.filter(|s| !s.is_empty()), status_str) {
            (Some(pid), Some(st)) => {
                let mut stmt = conn.prepare(
                    "SELECT payload_json FROM dispatches
                     WHERE origin_pane_id = ?1 AND status = ?2
                     ORDER BY started_at_ms DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![pid, st, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(d) = serde_json::from_str::<tmate_domain::Dispatch>(&r?) {
                        out.push(d);
                    }
                }
            }
            (Some(pid), None) => {
                let mut stmt = conn.prepare(
                    "SELECT payload_json FROM dispatches
                     WHERE origin_pane_id = ?1
                     ORDER BY started_at_ms DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![pid, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(d) = serde_json::from_str::<tmate_domain::Dispatch>(&r?) {
                        out.push(d);
                    }
                }
            }
            (None, Some(st)) => {
                let mut stmt = conn.prepare(
                    "SELECT payload_json FROM dispatches
                     WHERE status = ?1
                     ORDER BY started_at_ms DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![st, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(d) = serde_json::from_str::<tmate_domain::Dispatch>(&r?) {
                        out.push(d);
                    }
                }
            }
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT payload_json FROM dispatches
                     ORDER BY started_at_ms DESC LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(d) = serde_json::from_str::<tmate_domain::Dispatch>(&r?) {
                        out.push(d);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Return all non-terminal dispatches ordered oldest-first (`started_at_ms ASC`) without any
    /// row limit, so daemon startup recovery and Mesh reconciliation never drop older in-flight
    /// dispatches behind newer completed history.
    pub fn list_non_terminal_dispatches(
        &self,
    ) -> Result<Vec<tmate_domain::Dispatch>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let done = serde_json::to_string(&tmate_domain::DispatchStatus::Done)
            .unwrap_or_default()
            .trim_matches('"')
            .to_string();
        let failed = serde_json::to_string(&tmate_domain::DispatchStatus::Failed)
            .unwrap_or_default()
            .trim_matches('"')
            .to_string();
        let cancelled = serde_json::to_string(&tmate_domain::DispatchStatus::Cancelled)
            .unwrap_or_default()
            .trim_matches('"')
            .to_string();
        let mut stmt = conn.prepare(
            "SELECT payload_json FROM dispatches
             WHERE status NOT IN (?1, ?2, ?3)
             ORDER BY started_at_ms ASC",
        )?;
        let rows = stmt.query_map(params![done, failed, cancelled], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(d) = serde_json::from_str::<tmate_domain::Dispatch>(&r?)
                && !d.status.is_terminal()
            {
                out.push(d);
            }
        }
        Ok(out)
    }

    /// Update a single `Dispatch` inside its parent `TeamMessage` (and `dispatches` table),
    /// returning the updated `(team_id, Dispatch)` if found.
    pub fn update_team_dispatch(
        &self,
        dispatch_id: &str,
        status: tmate_domain::DispatchStatus,
        output_excerpt: Option<String>,
        finished_at_ms: Option<i64>,
    ) -> Result<Option<(String, tmate_domain::Dispatch)>, StorageError> {
        let target_msg: Option<tmate_domain::TeamMessage> = {
            let conn = self.conn.lock().expect("store mutex poisoned");
            let mut stmt = conn.prepare(
                "SELECT payload_json FROM team_messages WHERE payload_json LIKE ?1 ORDER BY created_at DESC LIMIT 5",
            )?;
            let pattern = format!("%{dispatch_id}%");
            let rows = stmt.query_map(params![pattern], |row| row.get::<_, String>(0))?;
            let mut found = None;
            for row in rows {
                if let Ok(msg) = serde_json::from_str::<tmate_domain::TeamMessage>(&row?)
                    && msg.dispatches.iter().any(|d| d.id == dispatch_id)
                {
                    found = Some(msg);
                    break;
                }
            }
            found
        };

        let Some(mut msg) = target_msg else {
            return Ok(None);
        };
        let mut updated_dispatch = None;
        for d in &mut msg.dispatches {
            if d.id == dispatch_id {
                d.status = status;
                if let Some(excerpt) = output_excerpt.clone() {
                    d.output_excerpt = excerpt;
                }
                if let Some(fin) = finished_at_ms {
                    d.finished_at_ms = Some(fin);
                }
                updated_dispatch = Some(d.clone());
                break;
            }
        }
        if let Some(d) = updated_dispatch {
            self.upsert_dispatch(&d, None)?;
            Ok(Some((msg.team_id, d)))
        } else {
            Ok(None)
        }
    }
}

/// Copy unknown L3 fields from `existing` that `incoming` does not carry.
fn merge_missing_extra(
    incoming: &mut serde_json::Map<String, serde_json::Value>,
    existing: serde_json::Map<String, serde_json::Value>,
) {
    for (k, v) in existing {
        incoming.entry(k).or_insert(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tmate_domain::{PaneStatus, new_id};

    fn bound_server(id: &str, node: &str) -> ServerRecord {
        ServerRecord {
            id: id.into(),
            node_id: Some(node.into()),
            ..Default::default()
        }
    }

    fn owned_workspace(id: &str, server: &str) -> WorkspaceRecord {
        WorkspaceRecord {
            id: id.into(),
            name: id.into(),
            primary_server_id: server.into(),
            ..Default::default()
        }
    }

    fn owned_pane(id: &str, server: &str) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            server_id: server.into(),
            ..Default::default()
        }
    }

    #[test]
    fn rekey_never_overwrites_an_occupied_key_and_moves_mirrors() {
        let store = Store::open_in_memory().unwrap();
        store
            .upsert_server(&bound_server("worker", "node-abcdef0123456789"))
            .unwrap();
        // `worker-abcdef` belongs to a third node; `worker-abcdef0123` is referenced only by an
        // orphan mirror. Neither may be reused.
        store
            .upsert_server(&bound_server("worker-abcdef", "node-third"))
            .unwrap();
        store
            .upsert_workspace(&owned_workspace("ws-orphan", "worker-abcdef0123"))
            .unwrap();
        store
            .upsert_workspace(&owned_workspace("ws-old", "worker"))
            .unwrap();
        store
            .upsert_pane(&owned_pane("pane-old", "worker"))
            .unwrap();
        store
            .upsert_pane(&owned_pane("pane-third", "worker-abcdef"))
            .unwrap();

        let old = store.get_server("worker").unwrap().unwrap();
        let new_key = store
            .rekey_server_with_mirrors(
                "worker",
                "node-abcdef0123456789",
                &old,
                &bound_server("worker", "node-new"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(new_key, "worker-abcdef0123456789");
        assert_eq!(
            store
                .get_server("worker")
                .unwrap()
                .unwrap()
                .node_id
                .as_deref(),
            Some("node-new")
        );
        let moved = store.get_server(&new_key).unwrap().unwrap();
        assert_eq!(moved.node_id.as_deref(), Some("node-abcdef0123456789"));
        let third = store.get_server("worker-abcdef").unwrap().unwrap();
        assert_eq!(third.node_id.as_deref(), Some("node-third"));
        assert_eq!(
            store
                .get_workspace("ws-old")
                .unwrap()
                .unwrap()
                .primary_server_id,
            new_key
        );
        assert_eq!(
            store.get_pane("pane-old").unwrap().unwrap().server_id,
            new_key
        );
        assert_eq!(
            store.get_pane("pane-third").unwrap().unwrap().server_id,
            "worker-abcdef"
        );
        assert_eq!(
            store
                .get_workspace("ws-orphan")
                .unwrap()
                .unwrap()
                .primary_server_id,
            "worker-abcdef0123"
        );
    }

    #[test]
    fn rekey_refuses_a_rebound_id_and_ignores_a_missing_one() {
        let store = Store::open_in_memory().unwrap();
        store
            .upsert_server(&bound_server("worker", "node-current"))
            .unwrap();
        store
            .upsert_workspace(&owned_workspace("ws-current", "worker"))
            .unwrap();
        let stale = bound_server("worker", "node-stale");
        let err = store
            .rekey_server_with_mirrors("worker", "node-stale", &stale, &stale)
            .unwrap_err();
        assert!(matches!(err, StorageError::Conflict(_)), "{err:?}");
        assert_eq!(
            store
                .get_server("worker")
                .unwrap()
                .unwrap()
                .node_id
                .as_deref(),
            Some("node-current")
        );
        assert_eq!(store.list_servers().unwrap().len(), 1);
        assert_eq!(
            store
                .get_workspace("ws-current")
                .unwrap()
                .unwrap()
                .primary_server_id,
            "worker"
        );

        assert_eq!(
            store
                .rekey_server_with_mirrors("gone", "node-stale", &stale, &bound_server("gone", "x"))
                .unwrap(),
            None
        );
        assert!(store.get_server("gone").unwrap().is_none());
    }

    fn custom_worker() -> ServerRecord {
        ServerRecord {
            source: tmate_domain::ServerSource::Custom,
            ssh: Some(tmate_domain::SshEndpoint {
                host_alias: "worker".into(),
                hostname: "10.0.0.7".into(),
                port: Some(2224),
                ..Default::default()
            }),
            ..bound_server("worker", "node-old")
        }
    }

    fn team_with(members: &[(&str, &str, &str)]) -> tmate_domain::Team {
        tmate_domain::Team {
            id: "team-x".into(),
            members: members
                .iter()
                .map(|(server, ws, pane)| tmate_domain::TeamMember {
                    id: format!("m-{pane}"),
                    server_id: (*server).into(),
                    workspace_id: (*ws).into(),
                    pane_id: Some((*pane).into()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn rekey_installs_the_replacement_and_moves_old_node_team_members_in_one_step() {
        let store = Store::open_in_memory().unwrap();
        store.upsert_server(&custom_worker()).unwrap();
        store
            .upsert_workspace(&owned_workspace("ws-old", "worker"))
            .unwrap();
        store
            .upsert_pane(&owned_pane("pane-old", "worker"))
            .unwrap();
        // The second member only shares the slug: its pane is not a mirror of the old node.
        store
            .upsert_team(&team_with(&[
                ("worker", "ws-old", "pane-old"),
                ("worker", "ws-elsewhere", "pane-elsewhere"),
            ]))
            .unwrap();

        let mut moved = custom_worker();
        moved.source = tmate_domain::ServerSource::MeshPeer;
        moved.ssh = None;
        let mut active = custom_worker();
        active.node_id = Some("node-new".into());
        let new_key = store
            .rekey_server_with_mirrors("worker", "node-old", &moved, &active)
            .unwrap()
            .unwrap();

        let current = store.get_server("worker").unwrap().unwrap();
        assert_eq!(current.node_id.as_deref(), Some("node-new"));
        assert_eq!(current.source, tmate_domain::ServerSource::Custom);
        assert_eq!(current.ssh.unwrap().port, Some(2224));
        let preserved = store.get_server(&new_key).unwrap().unwrap();
        assert_eq!(preserved.node_id.as_deref(), Some("node-old"));
        let team = store.get_team("team-x").unwrap().unwrap();
        assert_eq!(team.members[0].server_id, new_key);
        assert_eq!(team.members[1].server_id, "worker");
    }

    #[test]
    fn rekey_failing_mid_transaction_keeps_the_old_config_and_references() {
        let store = Store::open_in_memory().unwrap();
        store.upsert_server(&custom_worker()).unwrap();
        store
            .upsert_workspace(&owned_workspace("ws-old", "worker"))
            .unwrap();
        store
            .upsert_pane(&owned_pane("pane-old", "worker"))
            .unwrap();
        store
            .upsert_team(&team_with(&[("worker", "ws-old", "pane-old")]))
            .unwrap();
        // Fail the last statement: the old row is already deleted and every mirror moved.
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_replacement BEFORE INSERT ON servers
                 WHEN NEW.id = 'worker'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();

        let mut active = custom_worker();
        active.node_id = Some("node-new".into());
        assert!(
            store
                .rekey_server_with_mirrors("worker", "node-old", &custom_worker(), &active)
                .is_err()
        );

        let servers = store.list_servers().unwrap();
        assert_eq!(servers.len(), 1, "{servers:?}");
        let kept = &servers[0];
        assert_eq!(kept.id, "worker");
        assert_eq!(kept.node_id.as_deref(), Some("node-old"));
        assert_eq!(kept.source, tmate_domain::ServerSource::Custom);
        assert_eq!(kept.ssh.as_ref().unwrap().hostname, "10.0.0.7");
        assert_eq!(
            store
                .get_workspace("ws-old")
                .unwrap()
                .unwrap()
                .primary_server_id,
            "worker"
        );
        assert_eq!(
            store.get_pane("pane-old").unwrap().unwrap().server_id,
            "worker"
        );
        assert_eq!(
            store.get_team("team-x").unwrap().unwrap().members[0].server_id,
            "worker"
        );
    }

    #[test]
    fn rename_server_id_refuses_a_target_bound_to_another_node() {
        let store = Store::open_in_memory().unwrap();
        store.upsert_server(&custom_worker()).unwrap();
        store
            .upsert_server(&bound_server("dvt02", "node-other"))
            .unwrap();
        store
            .upsert_workspace(&owned_workspace("ws-other", "dvt02"))
            .unwrap();
        store
            .upsert_pane(&owned_pane("pane-old", "worker"))
            .unwrap();
        store
            .upsert_team(&team_with(&[("worker", "ws-old", "pane-old")]))
            .unwrap();
        let mut renamed = custom_worker();
        renamed.id = "dvt02".into();
        assert!(matches!(
            store.rename_server_id("worker", "dvt02", &renamed),
            Err(StorageError::Conflict(_))
        ));
        let other = store.get_server("dvt02").unwrap().unwrap();
        assert_eq!(other.node_id.as_deref(), Some("node-other"));
        let kept = store.get_server("worker").unwrap().unwrap();
        assert_eq!(kept.node_id.as_deref(), Some("node-old"));
        assert_eq!(
            store.get_pane("pane-old").unwrap().unwrap().server_id,
            "worker"
        );
        assert_eq!(
            store
                .get_workspace("ws-other")
                .unwrap()
                .unwrap()
                .primary_server_id,
            "dvt02"
        );
        assert_eq!(
            store.get_team("team-x").unwrap().unwrap().members[0].server_id,
            "worker"
        );
    }

    #[test]
    fn rename_server_id_is_one_transaction_and_carries_team_members() {
        let store = Store::open_in_memory().unwrap();
        store.upsert_server(&custom_worker()).unwrap();
        store
            .upsert_workspace(&owned_workspace("ws-old", "worker"))
            .unwrap();
        store
            .upsert_pane(&owned_pane("pane-old", "worker"))
            .unwrap();
        store
            .upsert_team(&team_with(&[("worker", "ws-old", "pane-old")]))
            .unwrap();
        // Fail the final step (team members): every earlier write must roll back.
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_team BEFORE UPDATE ON teams
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let mut renamed = custom_worker();
        renamed.id = "dvt02".into();
        assert!(store.rename_server_id("worker", "dvt02", &renamed).is_err());
        let ids: Vec<String> = store
            .list_servers()
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, vec!["worker".to_string()]);
        assert_eq!(
            store.get_pane("pane-old").unwrap().unwrap().server_id,
            "worker"
        );
        assert_eq!(
            store
                .get_workspace("ws-old")
                .unwrap()
                .unwrap()
                .primary_server_id,
            "worker"
        );

        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_team;")
            .unwrap();
        store.rename_server_id("worker", "dvt02", &renamed).unwrap();
        assert!(store.get_server("worker").unwrap().is_none());
        assert_eq!(
            store.get_pane("pane-old").unwrap().unwrap().server_id,
            "dvt02"
        );
        assert_eq!(
            store.get_team("team-x").unwrap().unwrap().members[0].server_id,
            "dvt02"
        );
    }

    type ProjectionHook = (String, Box<dyn FnOnce() + Send>);
    static BEFORE_PROJECTION_WRITE: Mutex<Option<ProjectionHook>> = Mutex::new(None);

    pub(super) fn run_before_projection_write(message_id: &str) {
        let hook = {
            let mut slot = BEFORE_PROJECTION_WRITE.lock().unwrap();
            if slot.as_ref().is_some_and(|(m, _)| m == message_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, f)) = hook {
            f();
        }
    }

    #[test]
    fn late_blocked_write_never_overwrites_a_terminal_team_chat_projection() {
        use tmate_domain::{Dispatch, DispatchOrigin, DispatchStatus, TeamMessage};
        let dir = tempdir().unwrap();
        let path = dir.path().join("tmated.db");
        let a = Store::open(&path).unwrap();
        // A second, independent SQLite connection (like another writer on the same DB).
        let b = Store::open(&path).unwrap();
        let running = Dispatch {
            id: "dsp-proj".into(),
            resolved_pane_id: "pane-c".into(),
            status: DispatchStatus::Running,
            origin: DispatchOrigin::TeamMessage {
                team_id: "team-1".into(),
                message_id: "tmsg-proj".into(),
            },
            ..Default::default()
        };
        a.upsert_team_message(&TeamMessage {
            id: "tmsg-proj".into(),
            team_id: "team-1".into(),
            dispatches: vec![running.clone()],
            created_at_ms: 1,
            ..Default::default()
        })
        .unwrap();
        a.upsert_dispatch(&running, Some("task")).unwrap();

        // The terminal result is written from the other connection right while the blocked
        // update holds the projection it read.
        let done = Dispatch {
            status: DispatchStatus::Done,
            output_excerpt: "RESULT".into(),
            ..running
        };
        let writer: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::default();
        let slot = Arc::clone(&writer);
        *BEFORE_PROJECTION_WRITE.lock().unwrap() = Some((
            "tmsg-proj".into(),
            Box::new(move || {
                let h = std::thread::spawn(move || b.upsert_dispatch(&done, None).unwrap());
                std::thread::sleep(std::time::Duration::from_millis(300));
                *slot.lock().unwrap() = Some(h);
            }),
        ));
        let _ = a
            .set_dispatch_blocked_reason("dsp-proj", "pane-c", Some("needs_approval"))
            .unwrap();
        writer
            .lock()
            .unwrap()
            .take()
            .expect("hook ran")
            .join()
            .unwrap();

        let main = a.get_dispatch("dsp-proj").unwrap().unwrap();
        assert_eq!(main.status, DispatchStatus::Done);
        assert_eq!(main.output_excerpt, "RESULT");
        let msg = a.get_team_message("tmsg-proj").unwrap().unwrap();
        assert_eq!(msg.dispatches[0].status, DispatchStatus::Done);
        assert_eq!(msg.dispatches[0].output_excerpt, "RESULT");
    }

    #[test]
    fn blocked_reason_update_never_overwrites_a_terminal_dispatch() {
        use tmate_domain::{Dispatch, DispatchStatus};
        let store = Store::open_in_memory().unwrap();
        let running = Dispatch {
            id: "dsp-1".into(),
            resolved_pane_id: "pane-c".into(),
            status: DispatchStatus::Running,
            ..Default::default()
        };
        store.upsert_dispatch(&running, Some("task")).unwrap();
        let got = store
            .set_dispatch_blocked_reason("dsp-1", "pane-c", Some("needs_approval"))
            .unwrap()
            .expect("unfinished dispatch is updated");
        assert_eq!(got.blocked_reason.as_deref(), Some("needs_approval"));
        assert!(
            store
                .set_dispatch_blocked_reason("dsp-1", "pane-other", None)
                .unwrap()
                .is_none(),
            "a dispatch retargeted elsewhere is left alone"
        );

        // The task finishes; a late blocked update (read before the terminal write) arrives.
        let done = Dispatch {
            status: DispatchStatus::Done,
            output_excerpt: "RESULT".into(),
            blocked_reason: None,
            ..running
        };
        store.upsert_dispatch(&done, None).unwrap();
        assert!(
            store
                .set_dispatch_blocked_reason("dsp-1", "pane-c", Some("waiting_credential"))
                .unwrap()
                .is_none()
        );
        let after = store.get_dispatch("dsp-1").unwrap().unwrap();
        assert_eq!(after.status, DispatchStatus::Done);
        assert_eq!(after.output_excerpt, "RESULT");
        assert_eq!(after.blocked_reason, None);
        assert_eq!(
            store.get_dispatch_full_payload("dsp-1").unwrap().as_deref(),
            Some("task")
        );
    }

    #[test]
    fn meta_batch_updates_and_compare_and_delete() {
        let store = Store::open_in_memory().unwrap();
        store.set_meta("gone", "x").unwrap();
        store
            .apply_meta_updates(&[
                ("a".to_string(), Some("1".to_string())),
                ("gone".to_string(), None),
            ])
            .unwrap();
        assert_eq!(store.get_meta("a").unwrap().as_deref(), Some("1"));
        assert!(store.get_meta("gone").unwrap().is_none());

        assert!(!store.delete_meta_if_value("a", "2").unwrap());
        assert_eq!(store.get_meta("a").unwrap().as_deref(), Some("1"));
        assert!(store.delete_meta_if_value("a", "1").unwrap());
        assert!(store.get_meta("a").unwrap().is_none());
    }

    #[test]
    fn causal_events_and_version_vector_reconcile() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();

        let e1 = store_a
            .append_local_causal_event("node-a", "server", "gpu-01", "{}")
            .unwrap();
        let e2 = store_a
            .append_local_causal_event("node-a", "workspace", "ws-1", "{}")
            .unwrap();
        assert_eq!(e1.origin_seq, 1);
        assert_eq!(e2.origin_seq, 2);

        let missing = store_a
            .events_missing_for(&store_b.version_vector().unwrap())
            .unwrap();
        assert_eq!(missing.len(), 2);
        for ev in &missing {
            assert!(store_b.apply_remote_causal_event(ev).unwrap());
        }
        // Idempotent replay
        assert!(!store_b.apply_remote_causal_event(&e1).unwrap());
        assert_eq!(store_b.version_vector().unwrap().get("node-a"), Some(&2));
    }

    #[test]
    fn approval_cas_rejects_duplicate_concurrent_resolve() {
        let store = Store::open_in_memory().unwrap();
        let item = ApprovalItem {
            id: new_id("apr"),
            server_id: "local".into(),
            kind: "ssh_sign".into(),
            summary: "Sign git push".into(),
            ..Default::default()
        };
        store.insert_approval_and_record("node-a", &item).unwrap();

        let first = store
            .resolve_approval_and_record("node-a", &item.id, true, 1, |_| true)
            .unwrap();
        assert!(matches!(first, ApprovalResolution::Resolved(_)));
        assert_eq!(first.item().status, ApprovalStatus::Approved);
        assert_eq!(first.item().version, 2);

        // The opposite verdict on the same version loses and learns the real decision.
        let err = store
            .resolve_approval_and_record("node-a", &item.id, false, 1, |_| true)
            .unwrap_err();
        assert!(matches!(
            err,
            StorageError::ApprovalDecided { approved: true, .. }
        ));
        // A retry of the winning decision (lost reply) is idempotent and appends nothing.
        let events_before = store
            .list_causal_events_of_type_after("approval", 0)
            .unwrap()
            .len();
        let retry = store
            .resolve_approval_and_record("node-a", &item.id, true, 1, |_| true)
            .unwrap();
        assert!(matches!(retry, ApprovalResolution::AlreadyApplied(_)));
        assert_eq!(
            store
                .list_causal_events_of_type_after("approval", 0)
                .unwrap()
                .len(),
            events_before
        );
        // A decided card is never re-decided, even with its current version.
        assert!(matches!(
            store.resolve_approval_and_record("node-a", &item.id, false, 2, |_| true),
            Err(StorageError::ApprovalDecided { .. })
        ));
    }

    #[test]
    fn approval_replicated_merge_follows_local_protection_and_owner_authority() {
        let store = Store::open_in_memory().unwrap();
        let owner = |sid: &str| sid == "node-a";
        let nobody = |_: &str| false;
        let mut item = ApprovalItem {
            id: "apr-x".into(),
            server_id: "node-a".into(),
            kind: "team_decision".into(),
            pane_id: Some("pane-1".into()),
            ..Default::default()
        };
        assert!(
            store
                .merge_replicated_approval(&item, nobody)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .merge_replicated_approval(&item, owner)
                .unwrap()
                .is_some()
        );
        // Mixed-version upgrade: an N-1 viewer decided its copy locally while the owner was
        // offline. The owner's real same-version decision still replaces it.
        let mut stale = item.clone();
        stale.status = ApprovalStatus::Approved;
        stale.version = 2;
        stale
            .extra
            .insert("future".into(), serde_json::json!("kept"));
        store.upsert_approval(&stale).unwrap();
        item.status = ApprovalStatus::Rejected;
        item.version = 2;
        assert!(
            store
                .merge_replicated_approval(&item, nobody)
                .unwrap()
                .is_none()
        );
        let merged = store
            .merge_replicated_approval(&item, owner)
            .unwrap()
            .unwrap();
        assert_eq!(merged.status, ApprovalStatus::Rejected);
        assert_eq!(merged.extra.get("future"), Some(&serde_json::json!("kept")));
        // Identical replays write nothing; the owner never rolls back to a lower version.
        assert!(
            store
                .merge_replicated_approval(&item, owner)
                .unwrap()
                .is_none()
        );
        let mut older = item.clone();
        older.status = ApprovalStatus::Pending;
        older.version = 1;
        assert!(
            store
                .merge_replicated_approval(&older, owner)
                .unwrap()
                .is_none()
        );
        // A protected card's routing is immutable and it can never be downgraded.
        for forged in [
            ApprovalItem {
                pane_id: Some("pane-2".into()),
                version: 3,
                ..item.clone()
            },
            ApprovalItem {
                kind: "ssh_sign".into(),
                version: 3,
                ..item.clone()
            },
            ApprovalItem {
                bot_run_id: Some("run-1".into()),
                version: 3,
                ..item.clone()
            },
        ] {
            assert!(
                store
                    .merge_replicated_approval(&forged, |_| true)
                    .unwrap()
                    .is_none()
            );
        }
        // Legacy unprotected cards keep strictly-newer merges. A legacy Bot card stored as
        // `"local"` names no owner, so no peer may claim it, not even one it trusts as owner.
        let anonymous = ApprovalItem {
            id: "apr-anon".into(),
            server_id: "local".into(),
            kind: "bot_push_gate".into(),
            bot_run_id: Some("run-1".into()),
            ..Default::default()
        };
        store.upsert_approval(&anonymous).unwrap();
        for claimant in ["node-a", "node-c"] {
            let claim = ApprovalItem {
                executor_node_id: Some(claimant.into()),
                version: 2,
                ..anonymous.clone()
            };
            assert!(
                store
                    .merge_replicated_approval(&claim, |_| true)
                    .unwrap()
                    .is_none(),
                "{claimant} hijacked an unattributed legacy card"
            );
        }
        // Only the owner the legacy card already names may adopt it, and never with a
        // different identity; another peer claiming itself as executor is refused.
        let bot = ApprovalItem {
            id: "apr-bot".into(),
            server_id: "node-a".into(),
            kind: "bot_push_gate".into(),
            bot_run_id: Some("run-1".into()),
            ..Default::default()
        };
        assert!(
            store
                .merge_replicated_approval(&bot, nobody)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .merge_replicated_approval(&bot, nobody)
                .unwrap()
                .is_none()
        );
        let escalated = ApprovalItem {
            executor_node_id: Some("node-a".into()),
            version: 2,
            ..bot.clone()
        };
        let other_identity = ApprovalItem {
            bot_run_id: Some("run-2".into()),
            ..escalated.clone()
        };
        let hijack = ApprovalItem {
            executor_node_id: Some("node-c".into()),
            ..escalated.clone()
        };
        for (candidate, from_owner) in [
            (&escalated, nobody as fn(&str) -> bool),
            (&other_identity, |sid: &str| sid == "node-a"),
            (&hijack, |sid: &str| sid == "node-c"),
        ] {
            assert!(
                store
                    .merge_replicated_approval(candidate, from_owner)
                    .unwrap()
                    .is_none()
            );
        }
        let adopted = store
            .merge_replicated_approval(&escalated, owner)
            .unwrap()
            .unwrap();
        assert!(adopted.is_owner_routed());
        // Once routed, the old unrouted shape can never come back, even from the owner.
        let downgraded = ApprovalItem {
            version: 3,
            ..bot.clone()
        };
        assert!(
            store
                .merge_replicated_approval(&downgraded, owner)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn resolve_rechecks_the_owner_and_the_bot_run_inside_the_transaction() {
        let store = Store::open_in_memory().unwrap();
        let team = ApprovalItem {
            id: "apr-t".into(),
            server_id: "node-b".into(),
            kind: "team_decision".into(),
            ..Default::default()
        };
        store.upsert_approval(&team).unwrap();
        // The caller thought it owned the card, but it is now routed to node-b.
        assert!(matches!(
            store.resolve_approval_and_record("node-a", "apr-t", true, 1, |o| o == "node-a"),
            Err(StorageError::ApprovalNotOwner { ref owner, .. }) if owner == "node-b"
        ));
        let untouched = store.get_approval("apr-t").unwrap().unwrap();
        assert_eq!(untouched.status, ApprovalStatus::Pending);
        assert_eq!(untouched.version, 1);

        // An owned Bot gate whose run is missing is refused and nothing is written.
        let bot = ApprovalItem {
            id: "apr-b".into(),
            server_id: "local".into(),
            kind: "bot_push_gate".into(),
            bot_run_id: Some("run-gone".into()),
            executor_node_id: Some("node-a".into()),
            ..Default::default()
        };
        store.upsert_approval(&bot).unwrap();
        let events_before = store
            .list_causal_events_of_type_after("approval", 0)
            .unwrap()
            .len();
        assert!(matches!(
            store.resolve_approval_and_record("node-a", "apr-b", true, 1, |o| o == "node-a"),
            Err(StorageError::BotRunMissing { .. })
        ));
        assert_eq!(
            store.get_approval("apr-b").unwrap().unwrap().status,
            ApprovalStatus::Pending
        );
        assert_eq!(
            store
                .list_causal_events_of_type_after("approval", 0)
                .unwrap()
                .len(),
            events_before
        );
    }

    #[test]
    fn bot_run_and_its_approval_land_together_or_not_at_all() {
        let store = Store::open_in_memory().unwrap();
        let run = BotRun {
            id: "run-1".into(),
            rule_id: "rule-1".into(),
            idempotency_key: "k".into(),
            status: tmate_domain::BotRunStatus::NeedsApproval,
            started_at: chrono::Utc::now(),
            ..Default::default()
        };
        let card = ApprovalItem {
            id: "apr-1".into(),
            kind: "bot_push_gate".into(),
            bot_run_id: Some("run-1".into()),
            executor_node_id: Some("node-a".into()),
            ..Default::default()
        };
        // A colliding card aborts the whole claim: no run without its card.
        store.upsert_approval(&card).unwrap();
        assert!(
            store
                .insert_bot_run_once_with_approval("node-a", &run, Some(&card))
                .is_err()
        );
        assert!(store.get_bot_run("run-1").unwrap().is_none());
        let card = ApprovalItem {
            id: "apr-2".into(),
            ..card
        };
        assert!(
            store
                .insert_bot_run_once_with_approval("node-a", &run, Some(&card))
                .unwrap()
        );
        assert!(store.get_bot_run("run-1").unwrap().is_some());
        assert!(store.get_approval("apr-2").unwrap().is_some());
        // A second claim of the same key writes nothing.
        let again = ApprovalItem {
            id: "apr-3".into(),
            ..card
        };
        let dup = BotRun {
            id: "run-2".into(),
            ..run
        };
        assert!(
            !store
                .insert_bot_run_once_with_approval("node-a", &dup, Some(&again))
                .unwrap()
        );
        assert!(store.get_approval("apr-3").unwrap().is_none());
    }

    #[test]
    fn expired_card_is_not_mistaken_for_a_retried_rejection() {
        let store = Store::open_in_memory().unwrap();
        let item = ApprovalItem {
            id: "apr-e".into(),
            server_id: "node-a".into(),
            kind: "team_decision".into(),
            ..Default::default()
        };
        store.insert_approval_and_record("node-a", &item).unwrap();
        let expired = store
            .expire_pending_approval_and_record("node-a", "apr-e")
            .unwrap()
            .unwrap();
        assert!(expired.expired && expired.status == ApprovalStatus::Rejected);
        assert!(matches!(
            store.resolve_approval_and_record("node-a", "apr-e", false, 1, |_| true),
            Err(StorageError::ApprovalDecided {
                approved: false,
                ..
            })
        ));
        let rejected = ApprovalItem {
            id: "apr-r".into(),
            ..item
        };
        store
            .insert_approval_and_record("node-a", &rejected)
            .unwrap();
        store
            .resolve_approval_and_record("node-a", "apr-r", false, 1, |_| true)
            .unwrap();
        let card = store.get_approval("apr-r").unwrap().unwrap();
        assert!(!card.expired);
        assert!(matches!(
            store.resolve_approval_and_record("node-a", "apr-r", false, 1, |_| true),
            Ok(ApprovalResolution::AlreadyApplied(_))
        ));
    }

    #[test]
    fn bot_run_idempotency_key_executes_once() {
        let store = Store::open_in_memory().unwrap();
        let run1 = BotRun {
            id: "run-1".into(),
            rule_id: "bot-ci".into(),
            idempotency_key: "bot-ci:sha123:check45".into(),
            owner_node_id: "node-a".into(),
            ..Default::default()
        };
        let run2 = BotRun {
            id: "run-2".into(),
            ..run1.clone()
        };
        assert!(store.insert_bot_run_once(&run1).unwrap());
        assert!(!store.insert_bot_run_once(&run2).unwrap());
    }

    #[test]
    fn wal_checkpoint_and_backup_produces_valid_sqlite() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("tmated.db");
        let backup_path = dir.path().join("backups/pre-upgrade.db");

        let store = Store::open(&db_path).unwrap();
        store.set_meta("node_id", "node-test").unwrap();
        store.checkpoint_and_backup(&backup_path).unwrap();

        let restored = Store::open(&backup_path).unwrap();
        assert_eq!(
            restored.get_meta("node_id").unwrap().as_deref(),
            Some("node-test")
        );
    }

    #[test]
    fn multiple_workspaces_can_coexist_in_same_directory() {
        let store = Store::open_in_memory().unwrap();
        let ws1 = WorkspaceRecord {
            id: "ws-first".to_string(),
            workspace_num: 1,
            name: "teammate".to_string(),
            primary_server_id: "local".to_string(),
            root_path: "/home/dev/teammate/".to_string(),
            auto_checkpoint_enabled: true,
            ..Default::default()
        };
        let ws2 = WorkspaceRecord {
            id: "ws-second".to_string(),
            workspace_num: 2,
            name: "teammate".to_string(),
            primary_server_id: "local".to_string(),
            root_path: "/home/dev/teammate".to_string(),
            auto_checkpoint_enabled: false,
            ..Default::default()
        };
        store.upsert_workspace(&ws1).unwrap();
        store.upsert_workspace(&ws2).unwrap();

        let list = store.list_workspaces().unwrap();
        assert_eq!(list.len(), 2);
        let matches = store
            .find_workspaces_by_server_and_path("local", "/home/dev/teammate/")
            .unwrap();
        assert_eq!(matches.len(), 2);
        assert!(matches.iter().any(|w| w.id == "ws-first"));
        assert!(matches.iter().any(|w| w.id == "ws-second"));
    }

    #[test]
    fn hierarchy_numbers_reuse_smallest_free_live_slot() {
        let store = Store::open_in_memory().unwrap();
        let w1 = store
            .create_workspace("gpu-1", "/work/app-a", None)
            .unwrap();
        let w2 = store
            .create_workspace("gpu-1", "/work/app-b", None)
            .unwrap();
        assert_eq!(w1.workspace_num, 1);
        assert_eq!(w2.workspace_num, 2);
        assert_eq!(w1.addr().to_string(), "gpu-1/w1");
        assert_eq!(w2.addr().to_string(), "gpu-1/w2");

        // Creating another workspace in the same directory allocates a distinct wN (w3).
        let w1_dup = store
            .create_workspace("gpu-1", "/work/app-a/", None)
            .unwrap();
        assert_ne!(w1_dup.id, w1.id);
        assert_eq!(w1_dup.workspace_num, 3);
        assert!(store.delete_workspace(&w1_dup.id).unwrap());

        // Concurrent/sequential allocations reserve distinct slots before upsert_pane.
        let t1 = store.alloc_tab_num(&w1.id).unwrap();
        let t2 = store.alloc_tab_num(&w1.id).unwrap();
        assert_eq!((t1, t2), (1, 2));
        let p1 = store.alloc_pane_num(&w1.id, t1).unwrap();
        let p2 = store.alloc_pane_num(&w1.id, t1).unwrap();
        assert_eq!((p1, p2), (1, 2));
        // Separate tab starts at p1.
        assert_eq!(store.alloc_pane_num(&w1.id, t2).unwrap(), 1);

        // Persist t1 and t2 as Running sessions in w1, then close t1 -> next tab reuses t1!
        let mut s1 = PaneRecord {
            id: "pane-t1".to_string(),
            server_id: "gpu-1".to_string(),
            workspace_id: w1.id.clone(),
            workspace_num: w1.workspace_num,
            tab_num: t1,
            pane_num: 1,
            status: PaneStatus::Running,
            ..Default::default()
        };
        let mut s2 = PaneRecord {
            id: "pane-t2".to_string(),
            server_id: "gpu-1".to_string(),
            workspace_id: w1.id.clone(),
            workspace_num: w1.workspace_num,
            tab_num: t2,
            pane_num: 1,
            status: PaneStatus::Running,
            ..Default::default()
        };
        store.upsert_pane(&s1).unwrap();
        store.upsert_pane(&s2).unwrap();

        s1.status = PaneStatus::Completed;
        store.upsert_pane(&s1).unwrap();
        assert_eq!(store.alloc_tab_num(&w1.id).unwrap(), 1);

        // Close the remaining tab in w1 while w1 is still persisted -> w1 MUST keep its
        // wX slot (no collision); a new workspace gets w3.
        s2.status = PaneStatus::Completed;
        store.upsert_pane(&s2).unwrap();
        let w3 = store
            .create_workspace("gpu-1", "/work/app-c", None)
            .unwrap();
        assert_ne!(w3.id, w1.id);
        assert_eq!(w3.workspace_num, 3);
        assert_eq!(store.alloc_tab_num(&w3.id).unwrap(), 1);

        // Once w1 is explicitly removed from storage, w1 becomes free for reuse.
        assert!(store.delete_workspace(&w1.id).unwrap());
        let w_reused = store
            .create_workspace("gpu-1", "/work/app-d", None)
            .unwrap();
        assert_ne!(w_reused.id, w1.id);
        assert_eq!(w_reused.workspace_num, 1);
    }

    #[test]
    fn idle_and_needs_approval_panes_keep_allocated_numbers() {
        let store = Store::open_in_memory().unwrap();
        let w1 = store
            .create_workspace("gpu-1", "/work/idle-app", None)
            .unwrap();
        let t1 = store.alloc_tab_num(&w1.id).unwrap();
        assert_eq!(t1, 1);
        let mut p1 = PaneRecord {
            id: "pane-idle-1".to_string(),
            server_id: "gpu-1".to_string(),
            workspace_id: w1.id.clone(),
            workspace_num: w1.workspace_num,
            tab_num: t1,
            pane_num: 1,
            status: PaneStatus::Idle,
            ..Default::default()
        };
        store.upsert_pane(&p1).unwrap();
        // Idle pane MUST continue holding t1 and p1 so new tabs/panes never collide.
        assert_eq!(store.alloc_tab_num(&w1.id).unwrap(), 2);
        assert_eq!(store.alloc_pane_num(&w1.id, t1).unwrap(), 2);

        p1.status = PaneStatus::NeedsApproval;
        store.upsert_pane(&p1).unwrap();
        assert_eq!(store.alloc_tab_num(&w1.id).unwrap(), 3);
        assert_eq!(store.alloc_pane_num(&w1.id, t1).unwrap(), 3);

        p1.status = PaneStatus::WaitingCredential;
        store.upsert_pane(&p1).unwrap();
        assert_eq!(store.alloc_tab_num(&w1.id).unwrap(), 4);

        // Once the pane actually finishes, t1 and p1 become free immediately.
        p1.status = PaneStatus::Completed;
        store.upsert_pane(&p1).unwrap();
        assert_eq!(store.alloc_tab_num(&w1.id).unwrap(), 1);
        assert_eq!(store.alloc_pane_num(&w1.id, t1).unwrap(), 1);
    }

    #[test]
    fn backfill_assigns_hierarchy_numbers_to_legacy_records() {
        let store = Store::open_in_memory().unwrap();
        let legacy_sess = PaneRecord {
            id: "pane-legacy".to_string(),
            title: "Shell".to_string(),
            server_id: "local".to_string(),
            working_dir: "/tmp/proj".to_string(),
            workspace_name: "proj".to_string(),
            ..Default::default()
        };
        store.upsert_pane(&legacy_sess).unwrap();
        store.backfill_hierarchy_numbers().unwrap();

        let updated = store.get_pane("pane-legacy").unwrap().unwrap();
        assert!(!updated.workspace_id.is_empty());
        assert_eq!(updated.workspace_num, 1);
        assert_eq!(updated.tab_num, 1);
        assert_eq!(updated.pane_num, 1);
        assert_eq!(updated.addr().to_string(), "local/w1/t1/p1");
        // Next allocation on local must be w2.
        assert_eq!(store.alloc_workspace_num("local").unwrap(), 2);
    }

    #[test]
    fn baseline_v1_tags_matching_existing_db_in_place_and_preserves_data() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("pre_epoch1_dev.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE servers (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at TEXT NOT NULL);
                 INSERT INTO meta (key, value) VALUES ('schema_version', '2');",
            )
            .unwrap();
            let srv = ServerRecord {
                id: "gpu-box".into(),
                node_id: Some("node-gpu-1".into()),
                server_slug: Some("gpu-box".into()),
                display_name: "gpu-box".into(),
                source: tmate_domain::ServerSource::MeshPeer,
                status: tmate_domain::ServerStatus::Online,
                ..Default::default()
            };
            conn.execute(
                "INSERT INTO servers (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                params![
                    srv.id,
                    serde_json::to_string(&srv).unwrap(),
                    "2026-12-01T00:00:00Z"
                ],
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        assert_eq!(store.get_meta("epoch").unwrap().as_deref(), Some("1"));
        assert_eq!(
            store.get_meta("schema_version").unwrap().as_deref(),
            Some(SCHEMA_VERSION.to_string().as_str())
        );
        let srv = store.get_server("gpu-box").unwrap().unwrap();
        assert_eq!(srv.server_slug.as_deref(), Some("gpu-box"));
    }

    #[test]
    fn baseline_v1_rejects_legacy_sessions_table() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("legacy_v03.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE sessions (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at TEXT NOT NULL);",
            )
            .unwrap();
        }

        let err = Store::open(&db_path)
            .err()
            .expect("legacy sessions DB must fail");
        assert!(
            matches!(err, StorageError::IncompatibleSchema(_)),
            "expected IncompatibleSchema, got {err:?}"
        );
        assert!(err.to_string().contains("sessions"), "err={err}");
    }

    #[test]
    fn baseline_v1_rejects_mismatched_table_columns() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("mismatched_cols.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE panes (id TEXT PRIMARY KEY, legacy_blob TEXT NOT NULL);",
            )
            .unwrap();
        }

        let err = Store::open(&db_path)
            .err()
            .expect("mismatched columns DB must fail");
        assert!(matches!(err, StorageError::IncompatibleSchema(_)));
        assert!(err.to_string().contains("panes"), "err={err}");
    }

    #[test]
    fn baseline_v1_rejects_unknown_epoch_and_downgrade_schema_version() {
        let dir = tempdir().unwrap();
        let wrong_epoch_path = dir.path().join("wrong_epoch.db");
        {
            let conn = Connection::open(&wrong_epoch_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta (key, value) VALUES ('epoch', '2');
                 INSERT INTO meta (key, value) VALUES ('schema_version', '1');",
            )
            .unwrap();
        }
        let err = Store::open(&wrong_epoch_path)
            .err()
            .expect("wrong epoch must fail");
        assert!(matches!(err, StorageError::IncompatibleSchema(_)));
        assert!(err.to_string().contains("epoch"), "err={err}");

        let future_schema_path = dir.path().join("future_schema.db");
        {
            let conn = Connection::open(&future_schema_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta (key, value) VALUES ('epoch', '1');
                 INSERT INTO meta (key, value) VALUES ('schema_version', '3');",
            )
            .unwrap();
        }
        let err = Store::open(&future_schema_path)
            .err()
            .expect("downgrade from schema v3 to v2 must fail");
        assert!(matches!(err, StorageError::IncompatibleSchema(_)));
        assert!(err.to_string().contains("schema_version"), "err={err}");
    }

    #[test]
    fn schema_downgrade_rejected_without_matching_backup_and_allowed_with_matching_backup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tmated.db");
        let backups_dir = dir.path().join("backups");
        std::fs::create_dir_all(&backups_dir).unwrap();

        // Create a valid v1 backup first.
        let v1_backup = backups_dir.join("tmated-pre-upgrade-v1.db");
        {
            let store = Store::open(&db_path).unwrap();
            store.set_meta("node_id", "node-downgrade-test").unwrap();
            store.checkpoint_and_backup(&v1_backup).unwrap();
        }
        // The backup stands in for the pre-upgrade v1 copy; the live DB is at v2.
        Connection::open(&v1_backup)
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '1')",
                [],
            )
            .unwrap();
        assert_eq!(Store::read_schema_version(&db_path).unwrap(), Some(2));

        // Same-or-higher schema is not a downgrade -> Ok(None).
        assert_eq!(
            Store::validate_downgrade_backup(&db_path, 2, &backups_dir, None).unwrap(),
            None
        );

        // Downgrade v2 -> v1 with an empty backup dir -> rejected with clear error.
        let empty_backups = dir.path().join("empty_backups");
        std::fs::create_dir_all(&empty_backups).unwrap();
        let err = Store::validate_downgrade_backup(&db_path, 1, &empty_backups, None)
            .expect_err("downgrade without matching backup must be rejected");
        assert!(err.contains("storage_schema v2 to v1"), "err={err}");

        // Backup that is also v2 does NOT qualify for downgrading to v1.
        let v2_backup = empty_backups.join("tmated-v2.db");
        std::fs::copy(&db_path, &v2_backup).unwrap();
        assert!(
            Store::validate_downgrade_backup(&db_path, 1, &empty_backups, Some(&v2_backup))
                .is_err()
        );

        // With matching v1 backup -> allowed and returns the backup path.
        let matched = Store::validate_downgrade_backup(&db_path, 1, &backups_dir, None)
            .expect("matching v1 backup must allow downgrade");
        assert_eq!(matched.as_deref(), Some(v1_backup.as_path()));
    }

    #[test]
    fn existing_retired_prs_table_is_silently_ignored_without_dropping() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_with_prs.db");
        {
            let store = Store::open(&db_path).unwrap();
            store.set_meta("node_id", "node-legacy-prs").unwrap();
        }
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE prs (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at TEXT NOT NULL);
                 INSERT INTO prs (id, payload_json, updated_at) VALUES ('old#1', '{}', '2026-01-01T00:00:00Z');",
            )
            .unwrap();
        }
        let reopened = Store::open(&db_path).expect("retired prs table should be silently ignored");
        assert_eq!(
            reopened.get_meta("node_id").unwrap().as_deref(),
            Some("node-legacy-prs")
        );
        // Verify the table was not dropped.
        let conn = Connection::open(&db_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM prs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn team_report_inbox_dedupes_and_only_moves_forward() {
        let store = Store::open_in_memory().unwrap();
        let pending = tmate_domain::TeamReportDelivery {
            message_id: "tmsg-1".into(),
            team_id: "team-1".into(),
            recipient_pane_id: "pane-lead".into(),
            recipient_server_id: "node-a".into(),
            body: "done".into(),
            created_at_ms: 10,
            ..Default::default()
        };
        assert!(store.merge_team_report(&pending, false).unwrap().is_some());
        // Replays with the same stable key are idempotent, even with a different body/time.
        let mut replay = pending.clone();
        replay.body = "tampered".into();
        replay.created_at_ms = 99;
        assert!(store.merge_team_report(&replay, false).unwrap().is_none());
        // Non-owner "delivered" claims are ignored.
        let mut delivered = pending.clone();
        delivered.delivered_at_ms = Some(20);
        assert!(
            store
                .merge_team_report(&delivered, false)
                .unwrap()
                .is_none()
        );
        assert!(store.list_team_reports().unwrap()[0].is_pending());
        // Owner transition pending -> delivered, then never back.
        assert!(store.merge_team_report(&delivered, true).unwrap().is_some());
        assert!(store.merge_team_report(&pending, true).unwrap().is_none());
        let all = store.list_team_reports().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].body, "done");
        assert_eq!(all[0].delivered_at_ms, Some(20));
        // Inbox rows live in `meta`, so the baseline table set is unchanged.
        let conn = store.conn.lock().unwrap();
        Store::validate_existing_schema_against_baseline_v1(&conn).unwrap();
        drop(conn);
        // Pruning keeps pending, drops old delivered and gone recipients.
        let mut other = pending.clone();
        other.message_id = "tmsg-2".into();
        store.merge_team_report(&other, false).unwrap();
        let none = std::collections::HashSet::new();
        assert_eq!(
            store
                .prune_team_reports(21, TEAM_REPORT_MAX_DELIVERED, &none)
                .unwrap()
                .expired,
            1
        );
        assert_eq!(store.list_team_reports().unwrap().len(), 1);
        let gone = std::collections::HashSet::from(["pane-lead".to_string()]);
        assert_eq!(
            store
                .prune_team_reports(0, TEAM_REPORT_MAX_DELIVERED, &gone)
                .unwrap()
                .undeliverable,
            1
        );
        assert!(store.list_team_reports().unwrap().is_empty());
    }

    fn report(
        msg: &str,
        team: &str,
        pane: &str,
        at: i64,
        delivered: Option<i64>,
    ) -> tmate_domain::TeamReportDelivery {
        tmate_domain::TeamReportDelivery {
            message_id: msg.into(),
            team_id: team.into(),
            recipient_pane_id: pane.into(),
            recipient_server_id: "node-a".into(),
            body: "x".repeat(2_000),
            created_at_ms: at,
            delivered_at_ms: delivered,
            ..Default::default()
        }
    }

    #[test]
    fn team_report_prune_caps_delivered_drops_undeliverable_and_never_touches_pending() {
        let store = Store::open_in_memory().unwrap();
        // Old pending reports for live recipients: never pruned, whatever their age.
        for i in 0..5 {
            let d = report(&format!("tmsg-p{i}"), "team-1", "pane-live", i, None);
            store.merge_team_report(&d, false).unwrap();
        }
        // Delivered within retention: only the newest 3 survive the cap.
        for i in 0..6 {
            let d = report(
                &format!("tmsg-d{i}"),
                "team-1",
                "pane-live",
                100 + i,
                Some(1_000 + i),
            );
            store.merge_team_report(&d, true).unwrap();
        }
        // Delivered before the retention cutoff.
        store
            .merge_team_report(&report("tmsg-old", "team-1", "pane-live", 1, Some(5)), true)
            .unwrap();
        // Pending in a since-deleted Team, live recipient: still delivered, so kept.
        store
            .merge_team_report(&report("tmsg-t", "team-gone", "pane-live", 7, None), false)
            .unwrap();
        store
            .merge_team_report(&report("tmsg-g", "team-1", "pane-gone", 8, None), false)
            .unwrap();

        let gone_panes = std::collections::HashSet::from(["pane-gone".to_string()]);
        let pruned = store.prune_team_reports(500, 3, &gone_panes).unwrap();
        assert_eq!(
            pruned,
            TeamReportPrune {
                expired: 1,
                over_cap: 3,
                undeliverable: 1,
            }
        );
        assert_eq!(pruned.total(), 5);
        let left = store.list_team_reports().unwrap();
        let pending: Vec<_> = left
            .iter()
            .filter(|d| d.is_pending())
            .map(|d| d.message_id.as_str())
            .collect();
        assert_eq!(
            pending,
            [
                "tmsg-p0", "tmsg-p1", "tmsg-p2", "tmsg-p3", "tmsg-p4", "tmsg-t"
            ]
        );
        let mut delivered: Vec<_> = left
            .iter()
            .filter(|d| !d.is_pending())
            .map(|d| d.message_id.as_str())
            .collect();
        delivered.sort();
        assert_eq!(
            delivered,
            ["tmsg-d3", "tmsg-d4", "tmsg-d5"],
            "newest delivered kept"
        );
        // Idempotent: nothing left to prune.
        assert_eq!(
            store
                .prune_team_reports(500, 3, &gone_panes)
                .unwrap()
                .total(),
            0
        );
    }

    #[test]
    fn team_and_team_message_crud_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        let team = tmate_domain::Team {
            id: "team-01".into(),
            name: "payments-v2".into(),
            description: "Backend + GPU test".into(),
            kind: Some(tmate_domain::TeamKind::Agent),
            members: vec![tmate_domain::TeamMember {
                id: "tm-1".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-1".into(),
                pane_id: Some("pane-1".into()),
                alias: "backend".into(),
                role_label: "Coder".into(),
                local_dirty: false,
                ..Default::default()
            }],
            active_group_id: Some("ws-1".into()),
            require_chain_approval: false,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
            ..Default::default()
        };
        store.upsert_team(&team).unwrap();
        assert_eq!(store.list_teams().unwrap().len(), 1);
        assert_eq!(
            store.find_team_by_workspace("ws-1").unwrap().map(|t| t.id),
            Some("team-01".into())
        );

        let msg = tmate_domain::TeamMessage {
            id: "tmsg-1".into(),
            team_id: "team-01".into(),
            author: tmate_domain::TeamMessageAuthor::User,
            body: "@backend cargo test".into(),
            mentions: vec![tmate_domain::MentionTarget::Workspace {
                server_id: "node-a".into(),
                workspace_id: "ws-1".into(),
                label: "backend".into(),
            }],
            dispatches: vec![tmate_domain::Dispatch {
                id: "tdsp-1".into(),
                message_id: "tmsg-1".into(),
                target: tmate_domain::MentionTarget::Pane {
                    server_id: "node-a".into(),
                    pane_id: "pane-1".into(),
                    label: "p1".into(),
                },
                resolved_pane_id: "pane-1".into(),
                resolved_server_id: "node-a".into(),
                status: tmate_domain::DispatchStatus::Running,
                output_excerpt: String::new(),
                started_at_ms: 1_010,
                finished_at_ms: None,
                ..Default::default()
            }],
            reply_to_message_id: None,
            hop_depth: 0,
            created_at_ms: 1_010,
            ..Default::default()
        };
        store.upsert_team_message(&msg).unwrap();
        let msgs = store.list_team_messages("team-01", 20, None).unwrap();
        assert_eq!(msgs.len(), 1);

        let updated = store
            .update_team_dispatch(
                "tdsp-1",
                tmate_domain::DispatchStatus::Done,
                Some("all tests passed".into()),
                Some(1_500),
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.0, "team-01");
        assert_eq!(updated.1.status, tmate_domain::DispatchStatus::Done);
        assert_eq!(updated.1.output_excerpt, "all tests passed");

        assert!(store.delete_team("team-01").unwrap());
        assert!(
            store
                .list_team_messages("team-01", 20, None)
                .unwrap()
                .is_empty()
        );
    }

    fn seed_team_messages(store: &Store, team_id: &str, stamps: &[i64]) {
        for (i, at) in stamps.iter().enumerate() {
            store
                .upsert_team_message(&tmate_domain::TeamMessage {
                    id: format!("{team_id}-m{i}"),
                    team_id: team_id.into(),
                    created_at_ms: *at,
                    ..Default::default()
                })
                .unwrap();
        }
    }

    fn team_message_stamps(store: &Store, team_id: &str) -> Vec<i64> {
        store
            .list_team_messages(team_id, 500, None)
            .unwrap()
            .iter()
            .map(|m| m.created_at_ms)
            .collect()
    }

    #[test]
    fn list_team_messages_orders_same_millisecond_messages_by_id() {
        let store = Store::open_in_memory().unwrap();
        // Inserted out of id order, all in one millisecond.
        for id in ["m-c", "m-a", "m-d", "m-b"] {
            store
                .upsert_team_message(&tmate_domain::TeamMessage {
                    id: id.into(),
                    team_id: "team-ms".into(),
                    created_at_ms: 5_000,
                    ..Default::default()
                })
                .unwrap();
        }
        let ids = |page: Vec<tmate_domain::TeamMessage>| -> Vec<String> {
            page.into_iter().map(|m| m.id).collect()
        };
        assert_eq!(
            ids(store.list_team_messages("team-ms", 2, None).unwrap()),
            ["m-c", "m-d"]
        );
        assert_eq!(
            ids(store.list_team_messages("team-ms", 3, Some(5_001)).unwrap()),
            ["m-b", "m-c", "m-d"]
        );
    }

    #[test]
    fn prune_team_messages_keeps_active_days_across_idle_gaps_and_evicts_the_31st() {
        const DAY: i64 = 86_400_000;
        let store = Store::open_in_memory().unwrap();
        store
            .upsert_team(&tmate_domain::Team {
                id: "team-days".into(),
                ..Default::default()
            })
            .unwrap();
        // 30 active days spread over ~6 months (idle gaps of 5 days), two messages each.
        let base = 20_000 * DAY;
        let mut stamps = Vec::new();
        for d in 0..30 {
            stamps.push(base + d * 5 * DAY + 1_000);
            stamps.push(base + d * 5 * DAY + 2_000);
        }
        seed_team_messages(&store, "team-days", &stamps);
        let now = base + 400 * DAY;
        let pruned = store
            .prune_team_messages(
                now,
                TEAM_MESSAGE_RETENTION_ACTIVE_DAYS,
                TEAM_MESSAGE_MAX_PER_TEAM,
            )
            .unwrap();
        assert_eq!(pruned, TeamMessagePrune::default());
        assert_eq!(team_message_stamps(&store, "team-days"), stamps);

        // Waking up weeks later creates the 31st active day: only the oldest day goes.
        let wake = base + 300 * DAY;
        store
            .upsert_team_message(&tmate_domain::TeamMessage {
                id: "team-days-wake".into(),
                team_id: "team-days".into(),
                created_at_ms: wake,
                ..Default::default()
            })
            .unwrap();
        let pruned = store
            .prune_team_messages(
                now,
                TEAM_MESSAGE_RETENTION_ACTIVE_DAYS,
                TEAM_MESSAGE_MAX_PER_TEAM,
            )
            .unwrap();
        assert_eq!(pruned.expired, 2);
        let mut expected = stamps[2..].to_vec();
        expected.push(wake);
        assert_eq!(team_message_stamps(&store, "team-days"), expected);
    }

    #[test]
    fn prune_team_messages_caps_each_team_by_trimming_the_oldest() {
        let store = Store::open_in_memory().unwrap();
        for team in ["team-cap", "team-small"] {
            store
                .upsert_team(&tmate_domain::Team {
                    id: team.into(),
                    ..Default::default()
                })
                .unwrap();
        }
        let day0 = 20_000 * 86_400_000_i64;
        let stamps: Vec<i64> = (0..8).map(|i| day0 + i * 1_000).collect();
        seed_team_messages(&store, "team-cap", &stamps);
        seed_team_messages(&store, "team-small", &stamps[..3]);
        let pruned = store.prune_team_messages(day0, 30, 5).unwrap();
        assert_eq!(pruned.over_cap, 3);
        assert_eq!(
            team_message_stamps(&store, "team-cap"),
            stamps[3..].to_vec()
        );
        assert_eq!(
            team_message_stamps(&store, "team-small"),
            stamps[..3].to_vec()
        );
    }

    #[test]
    fn prune_team_messages_drops_orphans_after_the_grace_period_only() {
        let store = Store::open_in_memory().unwrap();
        store
            .upsert_team(&tmate_domain::Team {
                id: "team-live".into(),
                ..Default::default()
            })
            .unwrap();
        let now = 20_000 * 86_400_000_i64;
        let old = now - TEAM_MESSAGE_ORPHAN_GRACE_MS - 1;
        let fresh = now - 1_000;
        seed_team_messages(&store, "team-live", &[old]);
        seed_team_messages(&store, "team-gone", &[old]);
        // Replicated before its Team row arrived: still inside the grace window.
        seed_team_messages(&store, "team-pending", &[fresh]);
        let pruned = store
            .prune_team_messages(
                now,
                TEAM_MESSAGE_RETENTION_ACTIVE_DAYS,
                TEAM_MESSAGE_MAX_PER_TEAM,
            )
            .unwrap();
        assert_eq!(pruned.orphaned, 1);
        assert!(team_message_stamps(&store, "team-gone").is_empty());
        assert_eq!(team_message_stamps(&store, "team-live"), vec![old]);
        assert_eq!(team_message_stamps(&store, "team-pending"), vec![fresh]);
    }

    #[test]
    fn purge_server_state_deletes_server_workspaces_panes_and_counters() {
        let store = Store::open_in_memory().unwrap();
        let srv = ServerRecord {
            id: "gpu01".to_string(),
            ..Default::default()
        };
        let local_srv = ServerRecord {
            id: "local".to_string(),
            ..Default::default()
        };
        store.upsert_server(&srv).unwrap();
        store.upsert_server(&local_srv).unwrap();

        let ws_gpu = store
            .create_workspace("gpu01", "/home/u/proj", Some("proj".to_string()))
            .unwrap();
        let ws_loc = store
            .create_workspace("local", "/home/u/proj", Some("proj".to_string()))
            .unwrap();
        let _ = store.alloc_tab_num(&ws_gpu.id).unwrap();

        let mut s_gpu = PaneRecord {
            id: "pane-gpu".to_string(),
            server_id: "gpu01".to_string(),
            workspace_id: ws_gpu.id.clone(),
            workspace_num: ws_gpu.workspace_num,
            tab_num: 1,
            pane_num: 1,
            ..Default::default()
        };
        let s_loc = PaneRecord {
            id: "pane-loc".to_string(),
            server_id: "local".to_string(),
            workspace_id: ws_loc.id.clone(),
            workspace_num: ws_loc.workspace_num,
            tab_num: 1,
            pane_num: 1,
            ..Default::default()
        };
        store.upsert_pane(&s_gpu).unwrap();
        s_gpu.id = "pane-gpu-2".to_string();
        store.upsert_pane(&s_gpu).unwrap();
        store.upsert_pane(&s_loc).unwrap();

        let (ws_del, sess_del) = store.purge_server_state("gpu01").unwrap();
        assert_eq!(ws_del, 1);
        assert_eq!(sess_del, 2);
        assert!(store.get_server("gpu01").unwrap().is_none());
        assert!(store.get_server("local").unwrap().is_some());
        assert_eq!(store.list_workspaces().unwrap().len(), 1);
        assert_eq!(store.list_panes().unwrap().len(), 1);
        // Counter for gpu01 was reset so a freshly re-added gpu01 starts cleanly at w1.
        assert_eq!(store.alloc_workspace_num("gpu01").unwrap(), 1);
    }

    #[test]
    fn reopen_purges_teams_left_behind_by_a_recorded_team_deleted_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tmated.db");
        let team = |id: &str| tmate_domain::Team {
            id: id.into(),
            name: id.into(),
            ..Default::default()
        };
        {
            let store = Store::open(&path).unwrap();
            store.upsert_team(&team("team-gone")).unwrap();
            store.upsert_team(&team("team-live")).unwrap();
            store
                .upsert_team_message(&tmate_domain::TeamMessage {
                    id: "tmsg-1".into(),
                    team_id: "team-gone".into(),
                    ..Default::default()
                })
                .unwrap();
            // Crash after the tombstone was recorded but before the row was removed (or a row
            // revived by an older build).
            store
                .append_local_causal_event("node-a", "team_deleted", "team-gone", "{}")
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert!(store.get_team("team-gone").unwrap().is_none());
        assert!(
            store
                .list_team_messages("team-gone", 10, None)
                .unwrap()
                .is_empty()
        );
        assert!(store.get_team("team-live").unwrap().is_some());
    }

    #[test]
    fn migrate_local_server_id_canonicalizes_workspaces_panes_and_teams() {
        let store = Store::open_in_memory().unwrap();
        let ws = store
            .create_workspace("local", "/tmp/project", Some("project".into()))
            .unwrap();
        let sess = PaneRecord {
            id: "pane-legacy-local".into(),
            title: "Shell".into(),
            server_id: "local".into(),
            workspace_id: ws.id.clone(),
            workspace_num: ws.workspace_num,
            tab_num: 1,
            pane_num: 1,
            ..Default::default()
        };
        store.upsert_pane(&sess).unwrap();
        let team = tmate_domain::Team {
            id: "team-legacy".into(),
            name: "Legacy".into(),
            members: vec![tmate_domain::TeamMember {
                id: "tm-1".into(),
                server_id: "local".into(),
                workspace_id: ws.id.clone(),
                alias: "dev".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        store.upsert_team(&team).unwrap();

        let (ws_count, sess_count) = store.migrate_local_server_id("node-canon-42").unwrap();
        assert_eq!(ws_count, 1);
        assert_eq!(sess_count, 1);
        assert_eq!(
            store
                .get_workspace(&ws.id)
                .unwrap()
                .unwrap()
                .primary_server_id,
            "node-canon-42"
        );
        assert_eq!(
            store
                .get_pane("pane-legacy-local")
                .unwrap()
                .unwrap()
                .server_id,
            "node-canon-42"
        );
        assert_eq!(
            store.get_team("team-legacy").unwrap().unwrap().members[0].server_id,
            "node-canon-42"
        );
        // Idempotent on second run.
        assert_eq!(
            store.migrate_local_server_id("node-canon-42").unwrap(),
            (0, 0)
        );
    }

    #[test]
    fn l3_storage_roundtrip_preserves_unknown_extra_fields_across_writes() {
        let store = Store::open_in_memory().unwrap();

        // 1. ServerRecord + nested ServerCapabilities
        let mut srv: ServerRecord = serde_json::from_value(serde_json::json!({
            "id": "peer-n",
            "node_id": "node-peer-n",
            "server_slug": "peer-n",
            "display_name": "peer-n",
            "source": "mesh_peer",
            "status": "online",
            "capabilities": {
                "os": "linux",
                "arch": "x86_64",
                "future_cap": "avx512"
            },
            "future_server_field": { "region": "us-west" }
        }))
        .unwrap();
        store.upsert_server(&srv).unwrap();
        let mut loaded_srv = store.get_server("peer-n").unwrap().unwrap();
        assert_eq!(
            loaded_srv.extra.get("future_server_field"),
            Some(&serde_json::json!({ "region": "us-west" }))
        );
        assert_eq!(
            loaded_srv.capabilities.extra.get("future_cap"),
            Some(&serde_json::json!("avx512"))
        );
        loaded_srv.display_name = "peer-n-renamed".into();
        store.upsert_server(&loaded_srv).unwrap();
        srv = store.get_server("peer-n").unwrap().unwrap();
        assert_eq!(srv.display_name, "peer-n-renamed");
        assert_eq!(
            srv.extra.get("future_server_field"),
            Some(&serde_json::json!({ "region": "us-west" }))
        );

        // 2. WorkspaceRecord + nested TabLayout
        let ws: WorkspaceRecord = serde_json::from_value(serde_json::json!({
            "id": "ws-extra",
            "name": "repo-x",
            "primary_server_id": "peer-n",
            "root_path": "/work/repo-x",
            "tab_layouts": {
                "1": {
                    "root": { "kind": "leaf", "pane_id": "pane-extra" },
                    "revision": 1,
                    "updated_at": "2026-04-01T00:00:00Z",
                    "future_tab_meta": 7
                }
            },
            "future_ws_meta": "keep-me"
        }))
        .unwrap();
        store.upsert_workspace(&ws).unwrap();
        let mut loaded_ws = store.get_workspace("ws-extra").unwrap().unwrap();
        loaded_ws.name = "repo-x-updated".into();
        store.upsert_workspace(&loaded_ws).unwrap();
        let reloaded_ws = store.get_workspace("ws-extra").unwrap().unwrap();
        assert_eq!(
            reloaded_ws.extra.get("future_ws_meta"),
            Some(&serde_json::json!("keep-me"))
        );
        assert_eq!(
            reloaded_ws.tab_layouts[&1].extra.get("future_tab_meta"),
            Some(&serde_json::json!(7))
        );

        // 3. PaneRecord
        let pane: PaneRecord = serde_json::from_value(serde_json::json!({
            "id": "pane-extra",
            "workspace_id": "ws-extra",
            "server_id": "peer-n",
            "workspace_num": 1,
            "tab_num": 1,
            "pane_num": 1,
            "future_pane_meta": [10, 20]
        }))
        .unwrap();
        store.upsert_pane(&pane).unwrap();
        let mut loaded_pane = store.get_pane("pane-extra").unwrap().unwrap();
        loaded_pane.title = "updated-title".into();
        store.upsert_pane(&loaded_pane).unwrap();
        let reloaded_pane = store.get_pane("pane-extra").unwrap().unwrap();
        assert_eq!(
            reloaded_pane.extra.get("future_pane_meta"),
            Some(&serde_json::json!([10, 20]))
        );

        // 4. Team + TeamMessage + nested Dispatch
        let team: tmate_domain::Team = serde_json::from_value(serde_json::json!({
            "id": "team-extra",
            "name": "t-extra",
            "members": [{
                "id": "m-1",
                "server_id": "peer-n",
                "workspace_id": "ws-extra",
                "alias": "gpu",
                "future_member_role": "lead"
            }],
            "future_team_policy": true
        }))
        .unwrap();
        store.upsert_team(&team).unwrap();
        let reloaded_team = store.get_team("team-extra").unwrap().unwrap();
        assert_eq!(
            reloaded_team.extra.get("future_team_policy"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            reloaded_team.members[0].extra.get("future_member_role"),
            Some(&serde_json::json!("lead"))
        );

        let msg: tmate_domain::TeamMessage = serde_json::from_value(serde_json::json!({
            "id": "msg-extra",
            "team_id": "team-extra",
            "body": "hello",
            "dispatches": [{
                "id": "dsp-extra",
                "message_id": "msg-extra",
                "resolved_pane_id": "pane-extra",
                "resolved_server_id": "peer-n",
                "future_dispatch_trace": "trace-99"
            }],
            "future_msg_tag": "urgent"
        }))
        .unwrap();
        store.upsert_team_message(&msg).unwrap();
        let reloaded_msgs = store.list_team_messages("team-extra", 10, None).unwrap();
        assert_eq!(
            reloaded_msgs[0].extra.get("future_msg_tag"),
            Some(&serde_json::json!("urgent"))
        );
        assert_eq!(
            reloaded_msgs[0].dispatches[0]
                .extra
                .get("future_dispatch_trace"),
            Some(&serde_json::json!("trace-99"))
        );
    }

    #[test]
    fn causal_event_envelope_extra_roundtrips_through_apply_and_export() {
        let store = Store::open_in_memory().unwrap();

        let ev_with_extra: CausalEvent = serde_json::from_value(serde_json::json!({
            "origin_node_id": "node-n-envelope",
            "origin_seq": 1,
            "hlc": { "wall_ms": 1_700_000_000_000_i64, "logical": 0, "node_id": "node-n-envelope" },
            "entity_type": "workspace",
            "entity_id": "ws-env-1",
            "payload_json": "{\"id\":\"ws-env-1\"}",
            "future_envelope_trace": "trace-abc",
            "future_envelope_meta": { "hop": 2, "flags": ["relay"] }
        }))
        .unwrap();
        assert!(store.apply_remote_causal_event(&ev_with_extra).unwrap());

        let ev_plain: CausalEvent = serde_json::from_value(serde_json::json!({
            "origin_node_id": "node-n-envelope",
            "origin_seq": 2,
            "hlc": { "wall_ms": 1_700_000_000_001_i64, "logical": 0, "node_id": "node-n-envelope" },
            "entity_type": "workspace",
            "entity_id": "ws-env-2",
            "payload_json": "{\"id\":\"ws-env-2\"}"
        }))
        .unwrap();
        assert!(store.apply_remote_causal_event(&ev_plain).unwrap());

        let exported = store.events_missing_for(&VersionVector::new()).unwrap();
        assert_eq!(exported.len(), 2);
        assert_eq!(
            exported[0].extra.get("future_envelope_trace"),
            Some(&serde_json::json!("trace-abc"))
        );
        assert_eq!(
            exported[0].extra.get("future_envelope_meta"),
            Some(&serde_json::json!({ "hop": 2, "flags": ["relay"] }))
        );
        assert!(exported[1].extra.is_empty());

        // Verify empty `extra` is stored as SQL NULL (not "{}") to avoid overhead.
        let conn = store.conn.lock().unwrap();
        let plain_raw: Option<String> = conn
            .query_row(
                "SELECT extra_json FROM causal_events WHERE origin_node_id = 'node-n-envelope' AND origin_seq = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(plain_raw.is_none());
    }

    #[test]
    fn causal_events_expand_migration_adds_extra_json_to_existing_v1_db() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("pre_expand_v1.db");

        // Create a real v1 DB first, then replace `causal_events` with the pre-expand 7-column layout.
        {
            let _store = Store::open(&db_path).unwrap();
        }
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "DROP TABLE causal_events;
                 CREATE TABLE causal_events (
                     origin_node_id TEXT NOT NULL,
                     origin_seq INTEGER NOT NULL,
                     hlc_wall_ms INTEGER NOT NULL,
                     hlc_logical INTEGER NOT NULL,
                     entity_type TEXT NOT NULL,
                     entity_id TEXT NOT NULL,
                     payload_json TEXT NOT NULL,
                     PRIMARY KEY (origin_node_id, origin_seq)
                 );
                 INSERT INTO causal_events VALUES (
                     'node-legacy', 1, 1000, 0, 'workspace', 'ws-old', '{\"id\":\"ws-old\"}'
                 );",
            )
            .unwrap();
        }

        // Re-opening must succeed via additive Expand migration and preserve old + new events.
        let store = Store::open(&db_path).unwrap();
        let ev_new: CausalEvent = serde_json::from_value(serde_json::json!({
            "origin_node_id": "node-new",
            "origin_seq": 1,
            "hlc": { "wall_ms": 2000, "logical": 0, "node_id": "node-new" },
            "entity_type": "workspace",
            "entity_id": "ws-new",
            "payload_json": "{\"id\":\"ws-new\"}",
            "future_env_key": 42
        }))
        .unwrap();
        assert!(store.apply_remote_causal_event(&ev_new).unwrap());

        let exported = store.events_missing_for(&VersionVector::new()).unwrap();
        assert_eq!(exported.len(), 2);
        assert_eq!(exported[0].entity_id, "ws-old");
        assert!(exported[0].extra.is_empty());
        assert_eq!(exported[1].entity_id, "ws-new");
        assert_eq!(
            exported[1].extra.get("future_env_key"),
            Some(&serde_json::json!(42))
        );
    }

    fn lifecycle_ws(id: &str) -> WorkspaceRecord {
        WorkspaceRecord {
            id: id.into(),
            workspace_num: 1,
            name: "proj".into(),
            primary_server_id: "owner".into(),
            ..WorkspaceRecord::default()
        }
    }

    fn lifecycle_pane(id: &str, ws: &str) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            workspace_id: ws.into(),
            status: PaneStatus::Completed,
            ..PaneRecord::default()
        }
    }

    #[test]
    fn retire_pane_deletes_record_tombstone_meta_and_emptied_workspace_atomically() {
        let store = Store::open_in_memory().unwrap();
        store.upsert_workspace(&lifecycle_ws("ws-1")).unwrap();
        store
            .upsert_pane(&lifecycle_pane("pane-1", "ws-1"))
            .unwrap();
        store
            .upsert_pane(&lifecycle_pane("pane-2", "ws-1"))
            .unwrap();
        store.set_meta("retire_pending:pane-1", "{}").unwrap();

        let updates = vec![
            ("retire_pending:pane-1".to_string(), None),
            (
                "runner_terminate_pending:pane-1".to_string(),
                Some("ep".into()),
            ),
        ];
        let retired = store
            .retire_pane("owner", "pane-1", true, &updates)
            .unwrap()
            .unwrap();
        assert!(retired.workspace.is_none(), "pane-2 keeps the workspace");
        assert!(store.get_pane("pane-1").unwrap().is_none());
        assert!(store.has_causal_event("pane_deleted", "pane-1").unwrap());
        assert!(store.get_meta("retire_pending:pane-1").unwrap().is_none());
        assert_eq!(
            store
                .list_meta_with_prefix("runner_terminate_pending:")
                .unwrap(),
            vec![(
                "runner_terminate_pending:pane-1".to_string(),
                "ep".to_string()
            )]
        );
        assert!(
            store
                .retire_pane("owner", "pane-1", true, &[])
                .unwrap()
                .is_none()
        );

        // Deferred close (a pane is being created): the workspace is kept, then closed later.
        let retired = store
            .retire_pane("owner", "pane-2", false, &[])
            .unwrap()
            .unwrap();
        assert!(retired.workspace.is_none());
        assert!(store.get_workspace("ws-1").unwrap().is_some());
        store
            .upsert_pane(&lifecycle_pane("pane-3", "ws-1"))
            .unwrap();
        assert!(
            store
                .delete_workspace_if_empty("owner", "ws-1", &[])
                .unwrap()
                .is_none()
        );
        store.delete_pane("pane-3").unwrap();
        assert_eq!(
            store
                .delete_workspace_if_empty("owner", "ws-1", &[])
                .unwrap()
                .map(|w| w.id),
            Some("ws-1".to_string())
        );
        assert!(store.has_causal_event("workspace_deleted", "ws-1").unwrap());
    }

    #[test]
    fn mirror_upserts_keep_unknown_fields_an_older_snapshot_lacks() {
        let store = Store::open_in_memory().unwrap();
        let mut newer = lifecycle_pane("pane-1", "ws-1");
        newer
            .extra
            .insert("future_field".into(), serde_json::json!({"v": 2}));
        assert!(
            store
                .upsert_mirror_pane_unless_deleted(&newer, Some("owner"))
                .unwrap()
        );
        let mut ws = lifecycle_ws("ws-1");
        ws.extra.insert("future_ws".into(), serde_json::json!(true));
        assert!(
            store
                .upsert_mirror_workspace_unless_deleted(&ws, Some("owner"))
                .unwrap()
        );

        // A late snapshot from an older owner build carries no unknown fields.
        let mut older = lifecycle_pane("pane-1", "ws-1");
        older.title = "renamed".into();
        older.extra.insert("other".into(), serde_json::json!(1));
        assert!(
            store
                .upsert_mirror_pane_unless_deleted(&older, Some("owner"))
                .unwrap()
        );
        assert!(
            store
                .upsert_mirror_workspace_unless_deleted(&lifecycle_ws("ws-1"), Some("owner"))
                .unwrap()
        );

        let pane = store.get_pane("pane-1").unwrap().unwrap();
        assert_eq!(pane.title, "renamed");
        assert_eq!(
            pane.extra.get("future_field"),
            Some(&serde_json::json!({"v": 2}))
        );
        assert_eq!(pane.extra.get("other"), Some(&serde_json::json!(1)));
        let ws = store.get_workspace("ws-1").unwrap().unwrap();
        assert_eq!(ws.extra.get("future_ws"), Some(&serde_json::json!(true)));
    }

    #[test]
    fn atomic_workspace_update_writes_row_and_event_together_or_not_at_all() {
        let store = Store::open_in_memory().unwrap();
        let mut ws = lifecycle_ws("ws-1");
        ws.name = "old".into();
        store.upsert_workspace(&ws).unwrap();
        let events = |s: &Store| {
            s.list_causal_events_of_type_after("workspace", 0)
                .unwrap()
                .len()
        };

        assert!(
            store
                .update_workspace_atomic("ws-missing", Some("me"), |_| true)
                .unwrap()
                .is_none()
        );
        // Declined: nothing written.
        let (seen, written) = store
            .update_workspace_atomic("ws-1", Some("me"), |ws| {
                ws.name = "ignored".into();
                false
            })
            .unwrap()
            .unwrap();
        assert!(!written);
        assert_eq!(seen.name, "ignored");
        assert_eq!(store.get_workspace("ws-1").unwrap().unwrap().name, "old");
        assert_eq!(events(&store), 0);

        // The causal append fails: the row change is rolled back with it.
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_ws_event BEFORE INSERT ON causal_events
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        assert!(
            store
                .update_workspace_atomic("ws-1", Some("me"), |ws| {
                    ws.name = "new".into();
                    true
                })
                .is_err()
        );
        assert_eq!(store.get_workspace("ws-1").unwrap().unwrap().name, "old");
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_ws_event;")
            .unwrap();

        let (ws, written) = store
            .update_workspace_atomic("ws-1", Some("me"), |ws| {
                ws.name = "new".into();
                true
            })
            .unwrap()
            .unwrap();
        assert!(written);
        assert_eq!(store.get_workspace("ws-1").unwrap().unwrap(), ws);
        let logged = store
            .list_causal_events_of_type_after("workspace", 0)
            .unwrap();
        assert_eq!(logged.len(), 1);
        let payload: WorkspaceRecord = serde_json::from_str(&logged[0].1.payload_json).unwrap();
        assert_eq!(payload.name, "new");
    }

    #[test]
    fn late_older_workspace_mirrors_never_roll_back_a_newer_rename() {
        let store = Store::open_in_memory().unwrap();
        let t0 = chrono::Utc::now();
        let mut old = lifecycle_ws("ws-1");
        old.name = "old".into();
        old.updated_at = t0;
        let mut renamed = old.clone();
        renamed.name = "new".into();
        renamed.name_pinned = true;
        renamed.updated_at = t0 + chrono::Duration::seconds(1);
        assert!(
            store
                .upsert_mirror_workspace_unless_deleted(&renamed, Some("owner"))
                .unwrap()
        );
        // A snapshot taken before the rename arrives late.
        assert!(
            !store
                .upsert_mirror_workspace_unless_deleted(&old, Some("owner"))
                .unwrap()
        );
        assert_eq!(store.get_workspace("ws-1").unwrap().unwrap().name, "new");

        // A late replicated `workspace` event: stored (the log advances) but not projected.
        let event = |seq: u64, ws: &WorkspaceRecord| CausalEvent {
            origin_node_id: "owner".into(),
            origin_seq: seq,
            hlc: HlcTimestamp {
                wall_ms: seq as i64,
                logical: 0,
                node_id: "owner".into(),
            },
            entity_type: "workspace".into(),
            entity_id: ws.id.clone(),
            payload_json: serde_json::to_string(ws).unwrap(),
            extra: Default::default(),
        };
        assert_eq!(
            store
                .apply_remote_mirror_event(
                    &event(1, &old),
                    MirrorRecord::Workspace(&old),
                    Some("owner"),
                )
                .unwrap(),
            Some(false)
        );
        let ws = store.get_workspace("ws-1").unwrap().unwrap();
        assert_eq!((ws.name.as_str(), ws.name_pinned), ("new", true));

        // Same-stamp and newer records still update the mirror.
        let mut same = renamed.clone();
        same.root_path = "/tmp/same".into();
        assert!(
            store
                .upsert_mirror_workspace_unless_deleted(&same, Some("owner"))
                .unwrap()
        );
        let mut newer = same.clone();
        newer.name = "newer".into();
        newer.updated_at = renamed.updated_at + chrono::Duration::seconds(1);
        assert_eq!(
            store
                .apply_remote_mirror_event(
                    &event(2, &newer),
                    MirrorRecord::Workspace(&newer),
                    Some("owner"),
                )
                .unwrap(),
            Some(true)
        );
        let ws = store.get_workspace("ws-1").unwrap().unwrap();
        assert_eq!(
            (ws.name.as_str(), ws.root_path.as_str()),
            ("newer", "/tmp/same")
        );
    }

    #[test]
    fn mirror_upserts_respect_only_owner_tombstones() {
        let store = Store::open_in_memory().unwrap();
        store
            .append_local_causal_event("intruder", "pane_deleted", "pane-1", "{}")
            .unwrap();
        // A tombstone from a non-owner never hides the owner's record.
        assert!(
            store
                .upsert_mirror_pane_unless_deleted(&lifecycle_pane("pane-1", "ws-1"), Some("owner"))
                .unwrap()
        );
        store
            .append_local_causal_event("owner", "workspace_deleted", "ws-1", "{}")
            .unwrap();
        store.delete_pane("pane-1").unwrap();
        // The owner deleted the workspace: no late pane or workspace replay revives it.
        assert!(
            !store
                .upsert_mirror_pane_unless_deleted(&lifecycle_pane("pane-1", "ws-1"), Some("owner"))
                .unwrap()
        );
        assert!(
            !store
                .upsert_mirror_workspace_unless_deleted(&lifecycle_ws("ws-1"), Some("owner"))
                .unwrap()
        );
        assert!(
            !store
                .upsert_mirror_pane_unless_deleted(&lifecycle_pane("pane-2", "ws-1"), None)
                .unwrap()
        );
        assert!(store.get_pane("pane-1").unwrap().is_none());
        assert!(store.get_workspace("ws-1").unwrap().is_none());
    }
}
