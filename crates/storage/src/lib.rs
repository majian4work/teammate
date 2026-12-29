//! SQLite storage engine for `tmated` using WAL mode, Expand-Contract migrations,
//! causal event log replication, and online-upgrade WAL checkpoint + snapshot backup.

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tmate_domain::{
    ApprovalItem, ApprovalStatus, AuditEntry, BotRule, BotRun, CausalEvent, DynamicCredentialState,
    HlcTimestamp, PaneRecord, PaneStatus, PrRecord, ServerRecord, VersionVector, WorkspaceRecord,
};

pub const SCHEMA_VERSION: i64 = 2;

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
}

type RecentAllocsMap = std::collections::HashMap<String, Vec<(u32, std::time::Instant)>>;

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    db_path: Option<PathBuf>,
    recent_allocs: Arc<Mutex<RecentAllocsMap>>,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&path)?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: Some(path),
            recent_allocs: Arc::new(Mutex::new(RecentAllocsMap::new())),
        };
        store.configure_and_migrate()?;
        let _ = store.deduplicate_workspaces()?;
        store.backfill_hierarchy_numbers()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: None,
            recent_allocs: Arc::new(Mutex::new(RecentAllocsMap::new())),
        };
        store.configure_and_migrate()?;
        let _ = store.deduplicate_workspaces()?;
        store.backfill_hierarchy_numbers()?;
        Ok(store)
    }

    fn configure_and_migrate(&self) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000i64)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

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

            CREATE TABLE IF NOT EXISTS prs (
                id TEXT PRIMARY KEY,
                repo TEXT NOT NULL,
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
            "#,
        )?;

        Self::migrate_v03_sessions_to_v04_panes(&conn)?;
        Self::migrate_custom_display_name_to_server_slug(&conn)?;

        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )?;
        Ok(())
    }

    /// One-shot idempotent migration: promote legacy `custom_display_name` on `ServerRecord`
    /// rows into the single canonical `server_slug` + `display_name` with `server_slug_claimed = true`,
    /// then drop the legacy `custom_display_name` JSON field.
    fn migrate_custom_display_name_to_server_slug(conn: &Connection) -> Result<(), StorageError> {
        let mut stmt = conn.prepare("SELECT id, payload_json FROM servers")?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        for (id, payload) in rows {
            if !payload.contains("\"custom_display_name\"") {
                continue;
            }
            let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&payload) else {
                continue;
            };
            let Some(obj) = val.as_object_mut() else {
                continue;
            };
            let legacy = obj
                .remove("custom_display_name")
                .and_then(|v| v.as_str().map(str::to_string));
            if let Some(custom) = legacy
                .as_deref()
                .map(tmate_domain::sanitize_server_slug)
                .filter(|s| !s.is_empty() && !tmate_domain::is_reserved_server_name(s))
            {
                obj.insert(
                    "server_slug".to_string(),
                    serde_json::Value::String(custom.clone()),
                );
                obj.insert(
                    "display_name".to_string(),
                    serde_json::Value::String(custom),
                );
                obj.insert(
                    "server_slug_claimed".to_string(),
                    serde_json::Value::Bool(true),
                );
                let prev_ts = obj
                    .get("name_updated_at_ms")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if prev_ts <= 0 {
                    obj.insert(
                        "name_updated_at_ms".to_string(),
                        serde_json::Value::Number(Utc::now().timestamp_millis().into()),
                    );
                }
            }
            if let Ok(updated) = serde_json::to_string(&val) {
                conn.execute(
                    "UPDATE servers SET payload_json = ?1 WHERE id = ?2",
                    params![updated, id],
                )?;
            }
        }
        Ok(())
    }

    /// One-shot forward migration from v0.3.x (`sessions` table + `sess-*` IDs + `session_id` JSON keys)
    /// to v0.4.0 (`panes` table + `pane-*` IDs + `pane_id` JSON keys). Idempotent.
    fn migrate_v03_sessions_to_v04_panes(conn: &Connection) -> Result<(), StorageError> {
        let has_legacy_sessions_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions')",
            [],
            |row| row.get::<_, i64>(0),
        )? != 0;
        let current_schema: i64 = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);

        if !has_legacy_sessions_table && current_schema >= SCHEMA_VERSION {
            return Ok(());
        }

        if has_legacy_sessions_table {
            let mut stmt = conn.prepare("SELECT id, payload_json, updated_at FROM sessions")?;
            let rows: Vec<(String, String, String)> = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);

            for (old_id, payload, updated_at) in rows {
                let new_id = rewrite_sess_id(&old_id);
                let new_payload = rewrite_v03_json_to_v04(&payload);
                conn.execute(
                    "INSERT OR IGNORE INTO panes (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![new_id, new_payload, updated_at],
                )?;
            }
            conn.execute("DROP TABLE sessions", [])?;
        }

        // Rewrite JSON payloads in all tables that may contain `session_id`, `resolved_session_id`, or `sess-*` IDs.
        for table in [
            "panes",
            "teams",
            "team_messages",
            "audit_log",
            "approvals",
            "bot_runs",
            "workspaces",
            "servers",
            "prs",
            "bot_rules",
        ] {
            let select_sql = format!("SELECT id, payload_json FROM {table}");
            let update_sql = format!("UPDATE {table} SET payload_json = ?1 WHERE id = ?2");
            let mut stmt = conn.prepare(&select_sql)?;
            let rows: Vec<(String, String)> = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            for (id, payload) in rows {
                let rewritten = rewrite_v03_json_to_v04(&payload);
                if rewritten != payload {
                    conn.execute(&update_sql, params![rewritten, id])?;
                }
            }
        }

        // Rewrite causal_events: entity_type 'session' -> 'pane', entity_id 'sess-*' -> 'pane-*', and payload_json.
        {
            let mut stmt = conn.prepare(
                "SELECT origin_node_id, origin_seq, entity_type, entity_id, payload_json FROM causal_events",
            )?;
            let rows: Vec<(String, i64, String, String, String)> = stmt
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            for (origin_node_id, origin_seq, entity_type, entity_id, payload) in rows {
                let new_type = if entity_type == "session" {
                    "pane".to_string()
                } else {
                    entity_type.clone()
                };
                let new_eid = rewrite_sess_id(&entity_id);
                let new_payload = rewrite_v03_json_to_v04(&payload);
                if new_type != entity_type || new_eid != entity_id || new_payload != payload {
                    conn.execute(
                        "UPDATE causal_events SET entity_type = ?1, entity_id = ?2, payload_json = ?3
                         WHERE origin_node_id = ?4 AND origin_seq = ?5",
                        params![new_type, new_eid, new_payload, origin_node_id, origin_seq],
                    )?;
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
        let mut pane_ids = Vec::new();
        {
            let mut stmt = conn.prepare("SELECT id, payload_json FROM panes")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, json) = row?;
                if let Ok(pane) = serde_json::from_str::<PaneRecord>(&json)
                    && pane.workspace_id == workspace_id
                {
                    pane_ids.push(id);
                }
            }
        }
        for pid in &pane_ids {
            conn.execute("DELETE FROM panes WHERE id = ?1", params![pid])?;
        }
        conn.execute(
            "DELETE FROM workspaces WHERE id = ?1",
            params![workspace_id],
        )?;
        conn.execute(
            "DELETE FROM meta WHERE key = ?1 OR key LIKE ?2",
            params![
                format!("next_num:t:{workspace_id}"),
                format!("next_num:p:{workspace_id}:%"),
            ],
        )?;
        drop(conn);
        let mut recent = self
            .recent_allocs
            .lock()
            .expect("recent_allocs mutex poisoned");
        recent.remove(&format!("t:{workspace_id}"));
        let p_prefix = format!("p:{workspace_id}:");
        recent.retain(|k, _| !k.starts_with(&p_prefix));
        Ok(pane_ids.len())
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

    /// Atomically migrate a server record from `old_id` to canonical `new_id`, updating all
    /// referencing `workspaces`, `sessions`, and `next_num:w:*` counters in SQLite.
    pub fn rename_server_id(
        &self,
        old_id: &str,
        new_id: &str,
        updated_server: &ServerRecord,
    ) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let now = Utc::now().to_rfc3339();
        let json = serde_json::to_string(updated_server)?;
        conn.execute(
            "INSERT OR REPLACE INTO servers (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![new_id, json, now],
        )?;
        if old_id != new_id {
            conn.execute("DELETE FROM servers WHERE id = ?1", params![old_id])?;

            // Migrate workspaces referencing old_id.
            let mut ws_stmt = conn.prepare("SELECT payload_json FROM workspaces")?;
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
                    conn.execute(
                        "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![ws.id, wj, ws.updated_at.to_rfc3339()],
                    )?;
                }
            }

            // Migrate sessions referencing old_id.
            let mut sess_stmt = conn.prepare("SELECT payload_json FROM panes")?;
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
                    conn.execute(
                        "INSERT OR REPLACE INTO panes (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![sess.id, sj, sess.updated_at.to_rfc3339()],
                    )?;
                }
            }

            // Merge workspace monotonic counter key `next_num:w:<old_id>` -> `next_num:w:<new_id>`.
            let old_key = format!("next_num:w:{old_id}");
            let new_key = format!("next_num:w:{new_id}");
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
        if ws_migrated > 0 {
            let _ = self.deduplicate_workspaces()?;
        }
        Ok((ws_migrated, sess_migrated))
    }

    // --- Workspaces & Smallest-Free Hierarchy Addressing (wX / tY / pZ) ---
    fn normalize_workspace_path(path: &str) -> String {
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
                    && matches!(sess.status, PaneStatus::Running | PaneStatus::Starting)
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

    /// Allocate the smallest free 1-based tab number (`tY`) among live (`Running`/`Starting`)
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
                    && matches!(sess.status, PaneStatus::Running | PaneStatus::Starting)
                    && sess.tab_num > 0
                {
                    used.insert(sess.tab_num);
                }
            }
        }
        Ok(self.reserve_smallest_free(&format!("t:{workspace_id}"), &mut used))
    }

    /// Allocate the smallest free 1-based pane number (`pZ`) among live (`Running`/`Starting`)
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
                    && matches!(sess.status, PaneStatus::Running | PaneStatus::Starting)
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
        let ws_name = name_override
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| {
                Path::new(&norm_path)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "workspace".to_string())
            });
        let workspace_num = self.alloc_workspace_num(server_id)?;
        let ws = WorkspaceRecord {
            id: id_override
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| tmate_domain::new_id("ws")),
            workspace_num,
            name: ws_name,
            primary_server_id: server_id.to_string(),
            root_path: norm_path,
            ..Default::default()
        };
        self.upsert_workspace(&ws)?;
        Ok(ws)
    }

    /// Ensure a `WorkspaceRecord` exists for `(server_id, root_path)`, allocating the smallest free
    /// `wX` number on creation or returning the existing workspace unchanged.
    pub fn ensure_workspace(
        &self,
        server_id: &str,
        root_path: &str,
        name_override: Option<String>,
    ) -> Result<WorkspaceRecord, StorageError> {
        if let Some(existing) = self.find_workspace_by_server_and_path(server_id, root_path)? {
            return Ok(existing);
        }
        self.create_workspace(server_id, root_path, name_override)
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
                            Path::new(&norm_dir)
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| "workspace".to_string())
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

    pub fn find_workspace_by_server_and_path(
        &self,
        server_id: &str,
        root_path: &str,
    ) -> Result<Option<WorkspaceRecord>, StorageError> {
        let target = Self::normalize_workspace_path(root_path);
        let workspaces = self.list_workspaces()?;
        Ok(workspaces.into_iter().find(|w| {
            w.primary_server_id == server_id
                && Self::normalize_workspace_path(&w.root_path) == target
        }))
    }

    pub fn deduplicate_workspaces(&self) -> Result<usize, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT payload_json FROM workspaces ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut all = Vec::new();
        for row in rows {
            all.push(serde_json::from_str::<WorkspaceRecord>(&row?)?);
        }
        drop(stmt);

        let mut kept: std::collections::HashMap<(String, String), WorkspaceRecord> =
            std::collections::HashMap::new();
        let mut remap: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let mut removed = 0usize;

        for ws in all {
            let key = (
                ws.primary_server_id.clone(),
                Self::normalize_workspace_path(&ws.root_path),
            );
            if let Some(primary) = kept.get_mut(&key) {
                if ws.auto_checkpoint_enabled && !primary.auto_checkpoint_enabled {
                    primary.auto_checkpoint_enabled = true;
                }
                remap.insert(ws.id.clone(), primary.id.clone());
                conn.execute("DELETE FROM workspaces WHERE id = ?1", params![ws.id])?;
                removed += 1;
            } else {
                kept.insert(key, ws);
            }
        }

        if removed > 0 {
            for primary in kept.values() {
                let json = serde_json::to_string(primary)?;
                conn.execute(
                    "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![primary.id, json, primary.updated_at.to_rfc3339()],
                )?;
            }
            let mut sess_stmt = conn.prepare("SELECT payload_json FROM panes")?;
            let sess_rows = sess_stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut panes_to_update = Vec::new();
            for row in sess_rows {
                let mut sess: PaneRecord = serde_json::from_str(&row?)?;
                if let Some(new_wid) = remap.get(&sess.workspace_id) {
                    sess.workspace_id = new_wid.clone();
                    panes_to_update.push(sess);
                }
            }
            drop(sess_stmt);
            for sess in panes_to_update {
                let json = serde_json::to_string(&sess)?;
                conn.execute(
                    "INSERT OR REPLACE INTO panes (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![sess.id, json, sess.updated_at.to_rfc3339()],
                )?;
            }
        }

        Ok(removed)
    }

    pub fn upsert_workspace(&self, ws: &WorkspaceRecord) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let target_key = (
            ws.primary_server_id.clone(),
            Self::normalize_workspace_path(&ws.root_path),
        );
        let mut stmt = conn.prepare("SELECT id, payload_json FROM workspaces")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut stale_ids = Vec::new();
        for row in rows {
            let (id, raw) = row?;
            if id != ws.id
                && let Ok(existing) = serde_json::from_str::<WorkspaceRecord>(&raw)
                && (
                    existing.primary_server_id,
                    Self::normalize_workspace_path(&existing.root_path),
                ) == target_key
            {
                stale_ids.push(id);
            }
        }
        drop(stmt);
        for stale_id in stale_ids {
            conn.execute("DELETE FROM workspaces WHERE id = ?1", params![stale_id])?;
        }
        let json = serde_json::to_string(ws)?;
        conn.execute(
            "INSERT OR REPLACE INTO workspaces (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![ws.id, json, ws.updated_at.to_rfc3339()],
        )?;
        Ok(())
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
        if !matches!(pane.status, PaneStatus::Running | PaneStatus::Starting) {
            self.release_recent_alloc(&format!("t:{}", pane.workspace_id), pane.tab_num);
            self.release_recent_alloc(
                &format!("p:{}:{}", pane.workspace_id, pane.tab_num),
                pane.pane_num,
            );
            self.release_recent_alloc(&format!("w:{}", pane.server_id), pane.workspace_num);
        }
        Ok(())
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

    // --- PRs ---
    pub fn upsert_pr(&self, pr: &PrRecord) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(pr)?;
        conn.execute(
            "INSERT OR REPLACE INTO prs (id, repo, payload_json, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params![pr.id, pr.repo, json, pr.synced_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn list_prs(&self) -> Result<Vec<PrRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT payload_json FROM prs ORDER BY repo ASC, updated_at DESC")?;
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
        let json = serde_json::to_string(rule)?;
        conn.execute(
            "INSERT OR REPLACE INTO bot_rules (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![rule.id, json, rule.updated_at.to_rfc3339()],
        )?;
        Ok(())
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
        Ok(())
    }

    pub fn resolve_approval_cas(
        &self,
        id: &str,
        approved: bool,
        expected_version: u64,
    ) -> Result<ApprovalItem, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM approvals WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        let mut item: ApprovalItem = match raw {
            Some(s) => serde_json::from_str(&s)?,
            None => return Err(StorageError::NotFound(format!("approval {id}"))),
        };
        if item.version != expected_version {
            return Err(StorageError::VersionConflict {
                entity: format!("approval:{id}"),
                expected: expected_version,
                actual: item.version,
            });
        }
        item.status = if approved {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Rejected
        };
        item.version += 1;
        let json = serde_json::to_string(&item)?;
        let status = serde_json::to_string(&item.status)?;
        conn.execute(
            "UPDATE approvals SET status = ?1, version = ?2, payload_json = ?3 WHERE id = ?4",
            params![status, item.version as i64, json, id],
        )?;
        Ok(item)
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
        let last_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(origin_seq), 0) FROM causal_events WHERE origin_node_id = ?1",
            params![origin_node_id],
            |row| row.get(0),
        )?;
        let next_seq = (last_seq as u64) + 1;
        let hlc = HlcTimestamp::now(origin_node_id);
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
        })
    }

    pub fn apply_remote_causal_event(&self, event: &CausalEvent) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let changed = conn.execute(
            "INSERT OR IGNORE INTO causal_events (origin_node_id, origin_seq, hlc_wall_ms, hlc_logical, entity_type, entity_id, payload_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                event.origin_node_id,
                event.origin_seq as i64,
                event.hlc.wall_ms,
                event.hlc.logical as i64,
                event.entity_type,
                event.entity_id,
                event.payload_json
            ],
        )?;
        Ok(changed == 1)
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
            let mut ws_stmt = conn.prepare(
                "SELECT DISTINCT entity_id FROM causal_events
                 WHERE origin_node_id = ?1 AND entity_type = 'workspace'",
            )?;
            let ws_ids = ws_stmt
                .query_map(params![origin_node_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut sess_stmt = conn.prepare(
                "SELECT DISTINCT entity_id FROM causal_events
                 WHERE origin_node_id = ?1 AND entity_type = 'pane'",
            )?;
            let sess_ids = sess_stmt
                .query_map(params![origin_node_id], |row| row.get::<_, String>(0))?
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
        let mut stmt = conn.prepare(
            "SELECT origin_node_id, MAX(origin_seq) FROM causal_events GROUP BY origin_node_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut vv = VersionVector::new();
        for row in rows {
            let (node, seq) = row?;
            vv.insert(node, seq as u64);
        }
        Ok(vv)
    }

    pub fn events_missing_for(
        &self,
        remote_vv: &VersionVector,
    ) -> Result<Vec<CausalEvent>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT origin_node_id, origin_seq, hlc_wall_ms, hlc_logical, entity_type, entity_id, payload_json
             FROM causal_events
             ORDER BY hlc_wall_ms ASC, hlc_logical ASC, origin_seq ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let origin_node_id: String = row.get(0)?;
            let origin_seq: i64 = row.get(1)?;
            let wall_ms: i64 = row.get(2)?;
            let logical: i64 = row.get(3)?;
            let entity_type: String = row.get(4)?;
            let entity_id: String = row.get(5)?;
            let payload_json: String = row.get(6)?;
            Ok(CausalEvent {
                origin_node_id: origin_node_id.clone(),
                origin_seq: origin_seq as u64,
                hlc: HlcTimestamp {
                    wall_ms,
                    logical: logical as u32,
                    node_id: origin_node_id,
                },
                entity_type,
                entity_id,
                payload_json,
            })
        })?;
        let mut missing = Vec::new();
        for row in rows {
            let ev = row?;
            let seen = remote_vv.get(&ev.origin_node_id).copied().unwrap_or(0);
            if ev.origin_seq > seen {
                missing.push(ev);
            }
        }
        Ok(missing)
    }

    pub fn upsert_team(&self, team: &tmate_domain::Team) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(team)?;
        conn.execute(
            "INSERT OR REPLACE INTO teams (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![team.id, json, team.updated_at_ms],
        )?;
        Ok(())
    }

    pub fn get_team(&self, team_id: &str) -> Result<Option<tmate_domain::Team>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM teams WHERE id = ?1",
                params![team_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|j| serde_json::from_str(&j).map_err(StorageError::from))
            .transpose()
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
        conn.execute(
            "DELETE FROM team_messages WHERE team_id = ?1",
            params![team_id],
        )?;
        let changed = conn.execute("DELETE FROM teams WHERE id = ?1", params![team_id])?;
        Ok(changed > 0)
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
        let json = serde_json::to_string(msg)?;
        conn.execute(
            "INSERT OR REPLACE INTO team_messages (id, team_id, created_at, payload_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![msg.id, msg.team_id, msg.created_at_ms, json],
        )?;
        Ok(())
    }

    pub fn get_team_message(
        &self,
        message_id: &str,
    ) -> Result<Option<tmate_domain::TeamMessage>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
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
                 ORDER BY created_at DESC LIMIT ?3",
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
                 ORDER BY created_at DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![team_id, cap], |row| row.get::<_, String>(0))?;
            for row in rows {
                out.push(serde_json::from_str(&row?)?);
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Update a single `TeamDispatch` inside its parent `TeamMessage`, returning the updated
    /// `(team_id, TeamDispatch)` if found.
    pub fn update_team_dispatch(
        &self,
        dispatch_id: &str,
        status: tmate_domain::DispatchStatus,
        output_excerpt: Option<String>,
        finished_at_ms: Option<i64>,
    ) -> Result<Option<(String, tmate_domain::TeamDispatch)>, StorageError> {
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
            self.upsert_team_message(&msg)?;
            Ok(Some((msg.team_id, d)))
        } else {
            Ok(None)
        }
    }
}

fn rewrite_sess_id(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("sess-") {
        format!("pane-{rest}")
    } else {
        raw.to_string()
    }
}

fn rewrite_v03_value_to_v04(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::String(s) => {
            if s.contains("sess-") {
                *s = s.replace("sess-", "pane-");
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                rewrite_v03_value_to_v04(item);
            }
        }
        serde_json::Value::Object(map) => {
            let old_entries: Vec<(String, serde_json::Value)> =
                std::mem::take(map).into_iter().collect();
            for (k, mut v) in old_entries {
                rewrite_v03_value_to_v04(&mut v);
                let new_key = match k.as_str() {
                    "session_id" => "pane_id".to_string(),
                    "resolved_session_id" => "resolved_pane_id".to_string(),
                    _ => k,
                };
                map.insert(new_key, v);
            }
        }
        _ => {}
    }
}

fn rewrite_v03_json_to_v04(raw: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(mut val) => {
            rewrite_v03_value_to_v04(&mut val);
            serde_json::to_string(&val).unwrap_or_else(|_| raw.to_string())
        }
        Err(_) => raw.replace("sess-", "pane-"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tmate_domain::new_id;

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
        store.upsert_approval(&item).unwrap();

        let first = store.resolve_approval_cas(&item.id, true, 1).unwrap();
        assert_eq!(first.status, ApprovalStatus::Approved);
        assert_eq!(first.version, 2);

        let err = store.resolve_approval_cas(&item.id, false, 1).unwrap_err();
        assert!(matches!(err, StorageError::VersionConflict { .. }));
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
    fn workspaces_deduplicate_by_server_and_normalized_path() {
        let store = Store::open_in_memory().unwrap();
        let ws1 = WorkspaceRecord {
            id: "ws-old".to_string(),
            name: "teammate".to_string(),
            primary_server_id: "local".to_string(),
            root_path: "/home/dev/teammate/".to_string(),
            auto_checkpoint_enabled: true,
            ..Default::default()
        };
        let ws2 = WorkspaceRecord {
            id: "ws-new".to_string(),
            name: "teammate".to_string(),
            primary_server_id: "local".to_string(),
            root_path: "/home/dev/teammate".to_string(),
            auto_checkpoint_enabled: false,
            ..Default::default()
        };
        store.upsert_workspace(&ws1).unwrap();
        store.upsert_workspace(&ws2).unwrap();

        let list = store.list_workspaces().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "ws-new");
        assert!(
            store
                .find_workspace_by_server_and_path("local", "/home/dev/teammate/")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn hierarchy_numbers_reuse_smallest_free_live_slot() {
        let store = Store::open_in_memory().unwrap();
        let w1 = store
            .ensure_workspace("gpu-1", "/work/app-a", None)
            .unwrap();
        let w2 = store
            .ensure_workspace("gpu-1", "/work/app-b", None)
            .unwrap();
        assert_eq!(w1.workspace_num, 1);
        assert_eq!(w2.workspace_num, 2);
        assert_eq!(w1.addr().to_string(), "gpu-1/w1");
        assert_eq!(w2.addr().to_string(), "gpu-1/w2");

        // Re-ensuring the same path reuses w1 instead of allocating w3.
        let w1_again = store
            .ensure_workspace("gpu-1", "/work/app-a/", None)
            .unwrap();
        assert_eq!(w1_again.id, w1.id);
        assert_eq!(w1_again.workspace_num, 1);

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
        // wX slot (no collision); a new workspace gets w3, and reopening /work/app-a reuses w1.
        s2.status = PaneStatus::Completed;
        store.upsert_pane(&s2).unwrap();
        let w3 = store
            .create_workspace("gpu-1", "/work/app-c", None)
            .unwrap();
        assert_ne!(w3.id, w1.id);
        assert_eq!(w3.workspace_num, 3);
        assert_eq!(store.alloc_tab_num(&w3.id).unwrap(), 1);

        let w1_reopened = store
            .ensure_workspace("gpu-1", "/work/app-a", None)
            .unwrap();
        assert_eq!(w1_reopened.id, w1.id);
        assert_eq!(w1_reopened.workspace_num, 1);

        // Once w1 is explicitly removed from storage, w1 becomes free for reuse.
        assert!(store.delete_workspace(&w1.id).unwrap());
        let w_reused = store
            .create_workspace("gpu-1", "/work/app-d", None)
            .unwrap();
        assert_ne!(w_reused.id, w1.id);
        assert_eq!(w_reused.workspace_num, 1);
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
    fn migrates_legacy_custom_display_name_to_server_slug() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("legacy_custom_name.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE servers (
                    id TEXT PRIMARY KEY,
                    payload_json TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
            )
            .unwrap();
            let legacy_json = serde_json::json!({
                "id": "bmg-ssh",
                "node_id": "node-bmg-99",
                "server_slug": null,
                "display_name": "Old Label",
                "custom_display_name": "My GPU Box",
                "source": "mesh_peer",
                "status": "online"
            })
            .to_string();
            conn.execute(
                "INSERT INTO servers (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                params!["bmg-ssh", legacy_json, "2026-01-01T00:00:00Z"],
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        let srv = store.get_server("bmg-ssh").unwrap().unwrap();
        assert_eq!(srv.server_slug.as_deref(), Some("my-gpu-box"));
        assert_eq!(srv.display_name, "my-gpu-box");
        assert!(srv.server_slug_claimed);
        assert!(srv.name_updated_at_ms > 0);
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
                synced_generation: 0,
                local_dirty: false,
            }],
            handoff_generation: 1,
            active_group_id: Some("ws-1".into()),
            require_chain_approval: false,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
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
            dispatches: vec![tmate_domain::TeamDispatch {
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
            }],
            reply_to_message_id: None,
            hop_depth: 0,
            created_at_ms: 1_010,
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
    fn migrates_v03_sessions_db_to_v04_panes_and_rewrites_ids() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-v03.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                INSERT INTO meta (key, value) VALUES ('schema_version', '1');
                CREATE TABLE servers (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at TEXT NOT NULL);
                CREATE TABLE workspaces (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at TEXT NOT NULL);
                CREATE TABLE sessions (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at TEXT NOT NULL);
                CREATE TABLE teams (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at INTEGER NOT NULL);
                CREATE TABLE team_messages (id TEXT PRIMARY KEY, team_id TEXT NOT NULL, created_at INTEGER NOT NULL, payload_json TEXT NOT NULL);
                CREATE TABLE audit_log (id TEXT PRIMARY KEY, timestamp TEXT NOT NULL, payload_json TEXT NOT NULL);
                CREATE TABLE causal_events (
                    origin_node_id TEXT NOT NULL, origin_seq INTEGER NOT NULL,
                    hlc_wall_ms INTEGER NOT NULL, hlc_logical INTEGER NOT NULL,
                    entity_type TEXT NOT NULL, entity_id TEXT NOT NULL, payload_json TEXT NOT NULL,
                    PRIMARY KEY (origin_node_id, origin_seq)
                );
                "#,
            )
            .unwrap();

            let now = Utc::now().to_rfc3339();
            let sess_json = serde_json::json!({
                "id": "sess-abc123",
                "server_id": "node-local",
                "workspace_id": "ws-1",
                "workspace_num": 1,
                "tab_num": 1,
                "pane_num": 1,
                "name": "Shell",
                "root_path": "/tmp/proj",
                "runtime": "login_shell",
                "status": "running",
                "updated_at": now
            })
            .to_string();
            conn.execute(
                "INSERT INTO sessions (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                params!["sess-abc123", sess_json, now],
            )
            .unwrap();

            let team_json = serde_json::json!({
                "id": "team-1",
                "name": "core",
                "members": [{
                    "alias": "coder",
                    "server_id": "node-local",
                    "workspace_id": "ws-1",
                    "session_id": "sess-abc123"
                }],
                "created_at_ms": 1,
                "updated_at_ms": 1
            })
            .to_string();
            conn.execute(
                "INSERT INTO teams (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                params!["team-1", team_json, 1i64],
            )
            .unwrap();

            let msg_json = serde_json::json!({
                "id": "msg-1",
                "team_id": "team-1",
                "author": { "kind": "user" },
                "body": "hi @coder",
                "mentions": [{ "kind": "pane", "server_id": "node-local", "session_id": "sess-abc123", "display": "coder" }],
                "dispatches": [{
                    "target_display": "coder",
                    "resolved_session_id": "sess-abc123",
                    "status": "done",
                    "updated_at_ms": 1
                }],
                "created_at_ms": 1
            })
            .to_string();
            conn.execute(
                "INSERT INTO team_messages (id, team_id, created_at, payload_json) VALUES (?1, ?2, ?3, ?4)",
                params!["msg-1", "team-1", 1i64, msg_json],
            )
            .unwrap();

            let audit_json = serde_json::json!({
                "id": "aud-1",
                "timestamp": now,
                "actor": "user",
                "action": "pane.created",
                "target": "sess-abc123",
                "server_id": "node-local",
                "session_id": "sess-abc123",
                "detail": "opened sess-abc123"
            })
            .to_string();
            conn.execute(
                "INSERT INTO audit_log (id, timestamp, payload_json) VALUES (?1, ?2, ?3)",
                params!["aud-1", now, audit_json],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO causal_events (origin_node_id, origin_seq, hlc_wall_ms, hlc_logical, entity_type, entity_id, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params!["node-local", 1i64, 100i64, 0i64, "session", "sess-abc123", sess_json],
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        assert_eq!(
            store.get_meta("schema_version").unwrap().as_deref(),
            Some("2")
        );

        // Legacy sessions table must be dropped.
        let has_sessions_table: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_sessions_table, 0);

        // Pane migrated with pane-abc123 id.
        let pane = store
            .get_pane("pane-abc123")
            .unwrap()
            .expect("migrated pane");
        assert_eq!(pane.id, "pane-abc123");

        // Team member migrated.
        let team = store.get_team("team-1").unwrap().expect("migrated team");
        assert_eq!(team.members[0].pane_id.as_deref(), Some("pane-abc123"));

        // Team message dispatch migrated.
        let msgs = store.list_team_messages("team-1", 10, None).unwrap();
        assert_eq!(msgs[0].dispatches[0].resolved_pane_id, "pane-abc123");

        // Audit log migrated.
        let audits = store.list_audit(10).unwrap();
        assert_eq!(audits[0].target, "pane-abc123");
        assert!(audits[0].detail.contains("pane-abc123"));

        // Causal event migrated.
        let evs = store.events_missing_for(&VersionVector::default()).unwrap();
        assert_eq!(evs[0].entity_type, "pane");
        assert_eq!(evs[0].entity_id, "pane-abc123");
        let ev_pane: PaneRecord = serde_json::from_str(&evs[0].payload_json).unwrap();
        assert_eq!(ev_pane.id, "pane-abc123");
    }
}
