//! SQLite storage engine for `tmated` using WAL mode, Expand-Contract migrations,
//! causal event log replication, and online-upgrade WAL checkpoint + snapshot backup.

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tmate_domain::{
    ApprovalItem, ApprovalStatus, AuditEntry, BotRule, BotRun, CausalEvent, DynamicCredentialState,
    HlcTimestamp, PrRecord, ServerRecord, SessionRecord, VersionVector, WorkspaceRecord,
};

pub const SCHEMA_VERSION: i64 = 1;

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

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    db_path: Option<PathBuf>,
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
        };
        store.configure_and_migrate()?;
        let _ = store.deduplicate_workspaces()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: None,
        };
        store.configure_and_migrate()?;
        let _ = store.deduplicate_workspaces()?;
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

            CREATE TABLE IF NOT EXISTS sessions (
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
            "#,
        )?;

        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )?;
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

    // --- Workspaces ---
    fn normalize_workspace_path(path: &str) -> String {
        let trimmed = path.trim();
        let stripped = trimmed.trim_end_matches(['/', '\\']);
        if stripped.is_empty() && !trimmed.is_empty() {
            "/".to_string()
        } else {
            stripped.to_string()
        }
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
            let mut sess_stmt = conn.prepare("SELECT payload_json FROM sessions")?;
            let sess_rows = sess_stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut sessions_to_update = Vec::new();
            for row in sess_rows {
                let mut sess: SessionRecord = serde_json::from_str(&row?)?;
                if let Some(wid) = sess.workspace_id.as_deref()
                    && let Some(new_wid) = remap.get(wid)
                {
                    sess.workspace_id = Some(new_wid.clone());
                    sessions_to_update.push(sess);
                }
            }
            drop(sess_stmt);
            for sess in sessions_to_update {
                let json = serde_json::to_string(&sess)?;
                conn.execute(
                    "INSERT OR REPLACE INTO sessions (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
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

    // --- Sessions ---
    pub fn upsert_session(&self, session: &SessionRecord) -> Result<(), StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let json = serde_json::to_string(session)?;
        conn.execute(
            "INSERT OR REPLACE INTO sessions (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![session.id, json, session.updated_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM sessions WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT payload_json FROM sessions ORDER BY updated_at DESC")?;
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
}
