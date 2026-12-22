//! Two-Tier Agent Memory for Teammate:
//!
//! - **Layer 1 (Built-in, zero external dependencies)**:
//!   - Built-in secret/PII scrubbing (`scrub_sensitive_text`).
//!   - Deterministic `HandoffDossier` -> Git-friendly `HANDOFF.md` bundled into Workspace Deltas on
//!     server switches (`Handoff` & `Remote Verify`) so agents resume cleanly even offline.
//!   - Local SQLite FTS5 full-text memory store (`LocalMemoryStore`) scoped per Workspace.
//! - **Layer 2 (Optional pluggable `MemoryProvider` — First-Class Hindsight MCP / HTTP integration)**:
//!   - Connects to a user-hosted Docker `hindsight` instance or Hindsight Cloud without embedding
//!     Python or PostgreSQL inside `teammated`.
//!   - Maps each Multi-Repo Workspace to an isolated `bank_id`, injects the per-bank MCP endpoint
//!     (`{base_url}/mcp/{bank_id}/`) into launched agents/Dev Containers, and calls Hindsight REST
//!     `retain` / `sync_retain` / `recall` APIs cleanly.

use chrono::{DateTime, Utc};
use regex::Regex;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use teammate_domain::{HindsightConfig, MemoryEntry, MemoryKind, new_id};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("http provider error: {0}")]
    Http(String),
}

// ============================================================================
// Secret Hygiene (Never persist tokens / private keys into memory or HANDOFF.md)
// ============================================================================

static SECRET_PATTERNS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "private_key",
            Regex::new(
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
            )
            .expect("valid pem regex"),
        ),
        (
            "github_token",
            Regex::new(
                r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b|\bgithub_pat_[A-Za-z0-9_]{20,}\b",
            )
            .expect("valid github token regex"),
        ),
        (
            "hf_token",
            Regex::new(r"\bhf_[A-Za-z0-9]{16,}\b").expect("valid hf token regex"),
        ),
        (
            "api_key",
            Regex::new(r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{16,}\b").expect("valid sk token regex"),
        ),
        (
            "aws_access_key",
            Regex::new(r"\bAKIA[0-9A-Z]{16}\b").expect("valid aws key regex"),
        ),
        (
            "bearer_token",
            Regex::new(r"(?i)Bearer\s+[A-Za-z0-9._\-+/=]{16,}").expect("valid bearer regex"),
        ),
    ]
});

/// Scrub common API keys, GitHub/HF tokens, Bearer headers, and PEM private keys before storing
/// memory notes or writing `HANDOFF.md`.
pub fn scrub_sensitive_text(input: &str) -> String {
    let mut out = input.to_string();
    for (label, re) in SECRET_PATTERNS.iter() {
        out = re
            .replace_all(&out, format!("[REDACTED:{label}]"))
            .into_owned();
    }
    out
}

// ============================================================================
// Layer 1A: Deterministic Handoff Dossier -> Git-friendly `HANDOFF.md`
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffDossier {
    pub workspace_name: String,
    pub from_server_id: String,
    pub to_server_id: String,
    pub goal: String,
    pub touched_repos: Vec<String>,
    pub recent_notes: Vec<String>,
    pub next_steps: Vec<String>,
    pub hindsight_mcp_url: Option<String>,
    pub generated_at: DateTime<Utc>,
}

impl HandoffDossier {
    pub fn render_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!("# Teammate Handoff — {}\n\n", self.workspace_name));
        md.push_str(&format!(
            "- **Transferred**: `{}` -> `{}`\n",
            self.from_server_id, self.to_server_id
        ));
        md.push_str(&format!(
            "- **Generated At**: `{}`\n",
            self.generated_at.to_rfc3339()
        ));
        if let Some(url) = &self.hindsight_mcp_url {
            md.push_str(&format!(
                "- **Long-Term Memory Bank (Hindsight MCP)**: `{url}`\n"
            ));
        }
        md.push_str("\n## Active Goal\n\n");
        md.push_str(&scrub_sensitive_text(&self.goal));
        md.push_str("\n\n## Modified / Member Repositories\n\n");
        if self.touched_repos.is_empty() {
            md.push_str("- _(none detected)_\n");
        } else {
            for r in &self.touched_repos {
                md.push_str(&format!("- `{r}`\n"));
            }
        }
        md.push_str("\n## Recent Workspace Memory & Decisions\n\n");
        if self.recent_notes.is_empty() {
            md.push_str("- _(no recorded workspace notes yet)_\n");
        } else {
            for n in &self.recent_notes {
                md.push_str(&format!("- {}\n", scrub_sensitive_text(n)));
            }
        }
        md.push_str("\n## Recommended Next Steps\n\n");
        if self.next_steps.is_empty() {
            md.push_str("1. Verify server-local aliases (`.tm/<alias>` / `$TM_<ALIAS>`) and venv on the new server.\n");
            md.push_str("2. Review restored uncommitted patches via `git status` / `git diff`.\n");
            md.push_str("3. Continue tests and implementation.\n");
        } else {
            for (idx, step) in self.next_steps.iter().enumerate() {
                md.push_str(&format!("{}. {}\n", idx + 1, scrub_sensitive_text(step)));
            }
        }
        md
    }
}

// ============================================================================
// Layer 1B: Built-In Local SQLite FTS5 Memory Store
// ============================================================================

#[derive(Clone)]
pub struct LocalMemoryStore {
    conn: Arc<Mutex<Connection>>,
}

impl LocalMemoryStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MemoryError> {
        let p = path.as_ref();
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(p)?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, MemoryError> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<(), MemoryError> {
        let conn = self.conn.lock().expect("memory store mutex poisoned");
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS memory_entries (
                rowid INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                workspace_name TEXT NOT NULL,
                kind TEXT NOT NULL,
                content TEXT NOT NULL,
                tags_json TEXT NOT NULL,
                source_server_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
                workspace_name,
                content,
                tags,
                content='memory_entries',
                content_rowid='rowid'
            );

            CREATE TRIGGER IF NOT EXISTS memory_entries_ai AFTER INSERT ON memory_entries BEGIN
                INSERT INTO memory_fts(rowid, workspace_name, content, tags)
                VALUES (new.rowid, new.workspace_name, new.content, new.tags_json);
            END;

            CREATE TRIGGER IF NOT EXISTS memory_entries_ad AFTER DELETE ON memory_entries BEGIN
                INSERT INTO memory_fts(memory_fts, rowid, workspace_name, content, tags)
                VALUES ('delete', old.rowid, old.workspace_name, old.content, old.tags_json);
            END;
            "#,
        )?;
        Ok(())
    }

    /// Persist a scrubbed memory entry and index it into SQLite FTS5.
    pub fn remember(
        &self,
        workspace_name: impl Into<String>,
        kind: MemoryKind,
        content: &str,
        tags: Vec<String>,
        source_server_id: impl Into<String>,
    ) -> Result<MemoryEntry, MemoryError> {
        let entry = MemoryEntry {
            id: new_id("mem"),
            workspace_name: workspace_name.into(),
            kind,
            content: scrub_sensitive_text(content),
            tags,
            source_server_id: source_server_id.into(),
            provider: "local-sqlite-fts5".to_string(),
            created_at: Utc::now(),
        };
        let kind_str = serde_json::to_string(&entry.kind)?;
        let tags_json = serde_json::to_string(&entry.tags)?;

        let conn = self.conn.lock().expect("memory store mutex poisoned");
        conn.execute(
            "INSERT INTO memory_entries (id, workspace_name, kind, content, tags_json, source_server_id, provider, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                entry.id,
                entry.workspace_name,
                kind_str,
                entry.content,
                tags_json,
                entry.source_server_id,
                entry.provider,
                entry.created_at.to_rfc3339()
            ],
        )?;
        Ok(entry)
    }

    pub fn count(&self) -> Result<usize, MemoryError> {
        let conn = self.conn.lock().expect("memory store mutex poisoned");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM memory_entries", [], |r| r.get(0))?;
        Ok(n.max(0) as usize)
    }

    /// Recall matching workspace memories using SQLite FTS5 full-text search (or recent entries when `query` is empty).
    pub fn recall(
        &self,
        workspace_name: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        let cap = limit.clamp(1, 200) as i64;
        let conn = self.conn.lock().expect("memory store mutex poisoned");
        let trimmed = query.trim();

        if trimmed.is_empty() {
            return match workspace_name {
                Some(ws) if !ws.is_empty() => query_rows(
                    &conn,
                    "SELECT id, workspace_name, kind, content, tags_json, source_server_id, provider, created_at
                     FROM memory_entries WHERE workspace_name = ?1 ORDER BY created_at DESC LIMIT ?2",
                    params![ws, cap],
                ),
                _ => query_rows(
                    &conn,
                    "SELECT id, workspace_name, kind, content, tags_json, source_server_id, provider, created_at
                     FROM memory_entries ORDER BY created_at DESC LIMIT ?1",
                    params![cap],
                ),
            };
        }

        // Convert plain user text into safe FTS5 terms joined by spaces to prevent syntax errors.
        let fts_query = sanitize_fts_query(trimmed);
        if !fts_query.is_empty() {
            let fts_res = match workspace_name {
                Some(ws) if !ws.is_empty() => query_rows(
                    &conn,
                    "SELECT e.id, e.workspace_name, e.kind, e.content, e.tags_json, e.source_server_id, e.provider, e.created_at
                     FROM memory_fts f
                     JOIN memory_entries e ON e.rowid = f.rowid
                     WHERE memory_fts MATCH ?1 AND e.workspace_name = ?2
                     ORDER BY bm25(memory_fts) ASC, e.created_at DESC
                     LIMIT ?3",
                    params![fts_query, ws, cap],
                ),
                _ => query_rows(
                    &conn,
                    "SELECT e.id, e.workspace_name, e.kind, e.content, e.tags_json, e.source_server_id, e.provider, e.created_at
                     FROM memory_fts f
                     JOIN memory_entries e ON e.rowid = f.rowid
                     WHERE memory_fts MATCH ?1
                     ORDER BY bm25(memory_fts) ASC, e.created_at DESC
                     LIMIT ?2",
                    params![fts_query, cap],
                ),
            };
            if let Ok(rows) = fts_res
                && !rows.is_empty()
            {
                return Ok(rows);
            }
        }

        // Graceful fallback: LIKE substring search (handles CJK / punctuation queries cleanly).
        let like_pattern = format!("%{trimmed}%");
        match workspace_name {
            Some(ws) if !ws.is_empty() => query_rows(
                &conn,
                "SELECT id, workspace_name, kind, content, tags_json, source_server_id, provider, created_at
                 FROM memory_entries WHERE workspace_name = ?1 AND content LIKE ?2
                 ORDER BY created_at DESC LIMIT ?3",
                params![ws, like_pattern, cap],
            ),
            _ => query_rows(
                &conn,
                "SELECT id, workspace_name, kind, content, tags_json, source_server_id, provider, created_at
                 FROM memory_entries WHERE content LIKE ?1
                 ORDER BY created_at DESC LIMIT ?2",
                params![like_pattern, cap],
            ),
        }
    }
}

fn sanitize_fts_query(raw: &str) -> String {
    raw.split_whitespace()
        .map(|tok| {
            let clean: String = tok
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            clean
        })
        .filter(|s| !s.is_empty())
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn query_rows<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<MemoryEntry>, MemoryError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, |row| {
        let id: String = row.get(0)?;
        let workspace_name: String = row.get(1)?;
        let kind_str: String = row.get(2)?;
        let content: String = row.get(3)?;
        let tags_json: String = row.get(4)?;
        let source_server_id: String = row.get(5)?;
        let provider: String = row.get(6)?;
        let created_str: String = row.get(7)?;
        Ok((
            id,
            workspace_name,
            kind_str,
            content,
            tags_json,
            source_server_id,
            provider,
            created_str,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            workspace_name,
            kind_str,
            content,
            tags_json,
            source_server_id,
            provider,
            created_str,
        ) = row?;
        let kind: MemoryKind = serde_json::from_str(&kind_str).unwrap_or(MemoryKind::Fact);
        let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
        let created_at = DateTime::parse_from_rfc3339(&created_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        out.push(MemoryEntry {
            id,
            workspace_name,
            kind,
            content,
            tags,
            source_server_id,
            provider,
            created_at,
        });
    }
    Ok(out)
}

// ============================================================================
// Layer 2: Pluggable `MemoryProvider` Trait + First-Class Hindsight Integration
// ============================================================================

pub trait MemoryProvider: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn workspace_bank_id(&self, workspace_name: &str) -> String;
    fn mcp_endpoint(&self, workspace_name: &str) -> String;

    fn retain<'a>(
        &'a self,
        bank_id: &'a str,
        content: &'a str,
        context: &'a str,
        tags: &'a [String],
        sync_wait: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), MemoryError>> + Send + 'a>>;

    fn recall<'a>(
        &'a self,
        bank_id: &'a str,
        workspace_name: &'a str,
        query: &'a str,
        limit: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<MemoryEntry>, MemoryError>> + Send + 'a>>;
}

/// First-class optional client for [Hindsight](https://github.com/hindsightai/hindsight)
/// (self-hosted Docker `hindsight` or Hindsight Cloud).
#[derive(Debug, Clone)]
pub struct HindsightProvider {
    config: HindsightConfig,
    bearer_token: Option<String>,
    http: reqwest::Client,
}

impl HindsightProvider {
    pub fn new(config: HindsightConfig, bearer_token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            config,
            bearer_token,
            http,
        }
    }

    pub fn config(&self) -> &HindsightConfig {
        &self.config
    }

    fn normalized_base_url(&self) -> String {
        self.config.base_url.trim_end_matches('/').to_string()
    }

    /// Environment variables automatically injected into `copilot-cli`, `opencode`, and Dev Container
    /// sessions when Hindsight integration is enabled.
    pub fn build_agent_env_vars(&self, workspace_name: &str) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if !self.config.enabled {
            return env;
        }
        let bank_id = self.workspace_bank_id(workspace_name);
        let mcp_url = self.mcp_endpoint(workspace_name);
        env.insert("HINDSIGHT_API_URL".to_string(), self.normalized_base_url());
        env.insert("HINDSIGHT_BANK_ID".to_string(), bank_id);
        env.insert("TEAMMATE_MEMORY_MCP_URL".to_string(), mcp_url);
        env
    }
}

pub fn normalize_bank_id(prefix: &str, workspace_name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in workspace_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let clean = slug.trim_matches('-');
    let suffix = if clean.is_empty() { "default" } else { clean };
    format!("{prefix}{suffix}")
}

#[derive(Debug, Deserialize)]
struct HindsightRecallEnvelope {
    #[serde(default)]
    results: Vec<HindsightRecallHit>,
}

#[derive(Debug, Deserialize)]
struct HindsightRecallHit {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    content: Option<String>,
}

impl MemoryProvider for HindsightProvider {
    fn provider_name(&self) -> &'static str {
        "hindsight"
    }

    fn workspace_bank_id(&self, workspace_name: &str) -> String {
        normalize_bank_id(&self.config.bank_prefix, workspace_name)
    }

    fn mcp_endpoint(&self, workspace_name: &str) -> String {
        let bank = self.workspace_bank_id(workspace_name);
        format!("{}/mcp/{bank}/", self.normalized_base_url())
    }

    fn retain<'a>(
        &'a self,
        bank_id: &'a str,
        content: &'a str,
        context: &'a str,
        tags: &'a [String],
        sync_wait: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), MemoryError>> + Send + 'a>> {
        Box::pin(async move {
            let safe_content = if self.config.memory_defense_enabled {
                scrub_sensitive_text(content)
            } else {
                content.to_string()
            };
            let url = format!(
                "{}/v1/default/banks/{bank_id}/memories",
                self.normalized_base_url()
            );
            let body = serde_json::json!({
                "items": [{
                    "content": safe_content,
                    "context": context,
                    "tags": tags,
                    "timestamp": Utc::now().to_rfc3339(),
                }],
                "async": !sync_wait
            });
            let mut req = self.http.post(&url).json(&body);
            if let Some(tok) = &self.bearer_token {
                req = req.bearer_auth(tok);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| MemoryError::Http(e.to_string()))?;
            if !resp.status().is_success() {
                let code = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                return Err(MemoryError::Http(format!(
                    "Hindsight retain HTTP {code}: {txt}"
                )));
            }
            Ok(())
        })
    }

    fn recall<'a>(
        &'a self,
        bank_id: &'a str,
        workspace_name: &'a str,
        query: &'a str,
        limit: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<MemoryEntry>, MemoryError>> + Send + 'a>> {
        Box::pin(async move {
            let url = format!(
                "{}/v1/default/banks/{bank_id}/memories/recall",
                self.normalized_base_url()
            );
            let body = serde_json::json!({
                "query": query,
                "max_tokens": (limit.clamp(1, 50) * 160),
            });
            let mut req = self.http.post(&url).json(&body);
            if let Some(tok) = &self.bearer_token {
                req = req.bearer_auth(tok);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| MemoryError::Http(e.to_string()))?;
            if !resp.status().is_success() {
                let code = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                return Err(MemoryError::Http(format!(
                    "Hindsight recall HTTP {code}: {txt}"
                )));
            }
            let env: HindsightRecallEnvelope = resp
                .json()
                .await
                .map_err(|e| MemoryError::Http(e.to_string()))?;
            Ok(env
                .results
                .into_iter()
                .take(limit)
                .map(|hit| MemoryEntry {
                    id: hit.id.unwrap_or_else(|| new_id("hs")),
                    workspace_name: workspace_name.to_string(),
                    kind: MemoryKind::Experience,
                    content: if !hit.text.is_empty() {
                        hit.text
                    } else {
                        hit.content.unwrap_or_default()
                    },
                    tags: vec!["hindsight".to_string()],
                    source_server_id: "hindsight".to_string(),
                    provider: "hindsight".to_string(),
                    created_at: Utc::now(),
                })
                .collect())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn scrubs_secrets_from_memory_and_handoff_markdown() {
        let raw = "Used ghp_1234567890abcdef1234567890abcdef1234 and hf_abcdefghijklmnopqrstuvwxyz12 with Bearer supersecretjwtvalue123456";
        let scrubbed = scrub_sensitive_text(raw);
        assert!(!scrubbed.contains("ghp_1234"));
        assert!(!scrubbed.contains("hf_abc"));
        assert!(!scrubbed.contains("supersecretjwtvalue"));
        assert!(scrubbed.contains("[REDACTED:github_token]"));
        assert!(scrubbed.contains("[REDACTED:hf_token]"));
        assert!(scrubbed.contains("[REDACTED:bearer_token]"));

        let dossier = HandoffDossier {
            workspace_name: "rag-platform".into(),
            from_server_id: "gpu-01".into(),
            to_server_id: "gpu-02".into(),
            goal: "Fix KV-cache quantization with sk-ant-secretvalue1234567890".into(),
            touched_repos: vec!["inference-engine".into()],
            recent_notes: vec!["CUDA 12.4 venv required".into()],
            next_steps: vec!["Re-run benchmark suite".into()],
            hindsight_mcp_url: Some("http://localhost:8888/mcp/tm-ws-rag-platform/".into()),
            generated_at: Utc::now(),
        };
        let md = dossier.render_markdown();
        assert!(md.contains("# Teammate Handoff — rag-platform"));
        assert!(md.contains("[REDACTED:api_key]"));
        assert!(!md.contains("sk-ant-secretvalue"));
        assert!(md.contains("http://localhost:8888/mcp/tm-ws-rag-platform/"));
    }

    #[test]
    fn local_sqlite_fts5_remembers_and_recalls_by_workspace() {
        let store = LocalMemoryStore::open_in_memory().unwrap();
        store
            .remember(
                "rag-platform",
                MemoryKind::Decision,
                "Switch quantizer from FP16 to AWQ 4-bit to fit 24GB VRAM",
                vec!["gpu".into(), "quantization".into()],
                "gpu-01",
            )
            .unwrap();
        store
            .remember(
                "other-project",
                MemoryKind::Fact,
                "Uses PostgreSQL 16 for billing ledger",
                vec!["db".into()],
                "dev-01",
            )
            .unwrap();

        let hits = store.recall(Some("rag-platform"), "AWQ VRAM", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].content.contains("AWQ 4-bit"));

        let cross = store.recall(Some("other-project"), "AWQ", 5).unwrap();
        assert!(cross.is_empty());
        assert_eq!(store.count().unwrap(), 2);
    }

    #[tokio::test]
    async fn hindsight_provider_retains_recalls_and_builds_mcp_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mock_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("/memories/recall") {
                    r#"{"results":[{"id":"m1","text":"Prefer AWQ 4-bit on 24GB GPUs"}]}"#
                } else {
                    assert!(req.contains("/v1/default/banks/tm-ws-rag-platform/memories"));
                    assert!(!req.contains("hf_secret1234567890123456"));
                    r#"{"status":"ok"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let cfg = HindsightConfig {
            enabled: true,
            base_url: format!("http://{addr}"),
            bank_prefix: "tm-ws-".into(),
            ..Default::default()
        };
        let provider = HindsightProvider::new(cfg, None);
        assert_eq!(
            provider.mcp_endpoint("RAG Platform"),
            format!("http://{addr}/mcp/tm-ws-rag-platform/")
        );
        let env = provider.build_agent_env_vars("RAG Platform");
        assert_eq!(
            env.get("HINDSIGHT_BANK_ID").map(String::as_str),
            Some("tm-ws-rag-platform")
        );

        provider
            .retain(
                "tm-ws-rag-platform",
                "Learned with token hf_secret1234567890123456",
                "handoff",
                &["handoff".into()],
                true,
            )
            .await
            .unwrap();

        let recalled = provider
            .recall("tm-ws-rag-platform", "RAG Platform", "AWQ", 5)
            .await
            .unwrap();
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0].provider, "hindsight");
        assert!(recalled[0].content.contains("AWQ 4-bit"));

        mock_srv.await.unwrap();
    }
}
