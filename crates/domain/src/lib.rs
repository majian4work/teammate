//! Pure domain models for Teammate.
//!
//! This crate has zero IO, networking, storage, or UI dependencies.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub type NodeId = String;
pub type ServerId = String;
pub type WorkspaceId = String;
pub type SessionId = String;
pub type PrId = String;
pub type BotRuleId = String;
pub type CredentialId = String;
pub type ApprovalId = String;

/// Semantic Cargo package version (e.g. `"0.1.0"`).
pub const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Short git commit SHA baked in at compile time (e.g. `"8e2bb8a"` or `"8e2bb8a-dirty"`).
pub const GIT_SHA: &str = env!("TMATE_GIT_SHA");

/// Cargo build profile baked in at compile time (e.g. `"debug"` or `"release"`).
pub const BUILD_PROFILE: &str = env!("TMATE_BUILD_PROFILE");

/// Semver with git SHA build metadata (e.g. `"0.1.0+8e2bb8a"`).
pub const BUILD_VERSION: &str = env!("TMATE_BUILD_VERSION");

/// Full human-readable version string with build profile (e.g. `"0.1.0+8e2bb8a (release)"`).
pub const FULL_VERSION: &str = env!("TMATE_FULL_VERSION");

/// Generate a prefixed short unique identifier suitable for logs and CLI usage.
pub fn new_id(prefix: &str) -> String {
    let raw = Uuid::new_v4().simple().to_string();
    format!("{prefix}-{}", &raw[..12])
}

/// Hybrid Logical Clock timestamp for causal event ordering across nodes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HlcTimestamp {
    pub wall_ms: i64,
    pub logical: u32,
    pub node_id: NodeId,
}

impl HlcTimestamp {
    pub fn now(node_id: impl Into<String>) -> Self {
        Self {
            wall_ms: Utc::now().timestamp_millis(),
            logical: 0,
            node_id: node_id.into(),
        }
    }

    pub fn tick(&self, node_id: impl Into<String>) -> Self {
        let now_ms = Utc::now().timestamp_millis();
        if now_ms > self.wall_ms {
            Self {
                wall_ms: now_ms,
                logical: 0,
                node_id: node_id.into(),
            }
        } else {
            Self {
                wall_ms: self.wall_ms,
                logical: self.logical.saturating_add(1),
                node_id: node_id.into(),
            }
        }
    }

    pub fn merge(&self, remote: &Self, local_node_id: impl Into<String>) -> Self {
        let now_ms = Utc::now().timestamp_millis();
        let max_wall = now_ms.max(self.wall_ms).max(remote.wall_ms);
        let logical = if max_wall == self.wall_ms && max_wall == remote.wall_ms {
            self.logical.max(remote.logical).saturating_add(1)
        } else if max_wall == self.wall_ms {
            self.logical.saturating_add(1)
        } else if max_wall == remote.wall_ms {
            remote.logical.saturating_add(1)
        } else {
            0
        };
        Self {
            wall_ms: max_wall,
            logical,
            node_id: local_node_id.into(),
        }
    }
}

/// Where a server entry originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerSource {
    /// Local auto-spawned `tmated`.
    Local,
    /// Read-only auto-discovered entry from `~/.ssh/config`.
    SshConfig,
    /// Manually added entry saved strictly in Teammate's own `servers.toml`.
    Custom,
    /// Dynamically discovered via peer-to-peer Mesh gossip.
    MeshPeer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerStatus {
    Online,
    NotInitialized,
    Offline,
    Upgrading,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolProbe {
    pub installed: bool,
    pub version: Option<String>,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GpuInfo {
    pub index: u32,
    pub name: String,
    pub memory_total_mb: u64,
    pub memory_used_mb: u64,
    pub utilization_pct: u8,
}

/// Live-probed host capabilities. Teammate never silently installs third-party CLIs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerCapabilities {
    pub os: String,
    pub arch: String,
    pub hostname: String,
    pub default_shell: String,
    pub git: ToolProbe,
    pub gh: ToolProbe,
    pub copilot_cli: ToolProbe,
    pub opencode: ToolProbe,
    /// Installed well-known coding agent profile IDs detected on this host
    /// (e.g. `["copilot", "claude", "codex", "opencode", "gemini", "aider"]`).
    pub detected_agents: Vec<String>,
    pub docker: ToolProbe,
    pub docker_daemon_running: bool,
    pub podman: ToolProbe,
    pub podman_daemon_running: bool,
    pub cargo: ToolProbe,
    pub gpus: Vec<GpuInfo>,
    pub probed_at: Option<DateTime<Utc>>,
}

impl ServerCapabilities {
    pub fn container_engine_ready(&self) -> bool {
        (self.docker.installed && self.docker_daemon_running)
            || (self.podman.installed && self.podman_daemon_running)
    }

    pub fn preferred_container_engine(&self) -> Option<&'static str> {
        if self.docker.installed && self.docker_daemon_running {
            Some("docker")
        } else if self.podman.installed && self.podman_daemon_running {
            Some("podman")
        } else {
            None
        }
    }
}

/// Server-local path alias (never synced across machines).
/// Projected into sessions as `.tm/<name>`, `$TM_<UPPER_NAME>`, and `/tm/<name>:ro` in containers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathAlias {
    pub name: String,
    pub local_path: String,
    pub read_only: bool,
    pub description: String,
}

impl Default for PathAlias {
    fn default() -> Self {
        Self {
            name: String::new(),
            local_path: String::new(),
            read_only: true,
            description: String::new(),
        }
    }
}

impl PathAlias {
    pub fn env_var_name(&self) -> String {
        let upper: String = self
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        format!("TM_{upper}")
    }
}

/// Server-local Python virtual environment (never synced across machines).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalVenv {
    pub name: String,
    pub local_path: String,
    pub python_version: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshEndpoint {
    pub host_alias: String,
    pub hostname: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
    pub proxy_jump: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerRecord {
    pub id: ServerId,
    pub node_id: Option<NodeId>,
    pub display_name: String,
    pub source: ServerSource,
    pub status: ServerStatus,
    pub ssh: Option<SshEndpoint>,
    pub mesh_addr: Option<String>,
    pub daemon_version: Option<String>,
    pub default_workspace_root: Option<String>,
    pub capabilities: ServerCapabilities,
    pub path_aliases: Vec<PathAlias>,
    pub local_venvs: Vec<LocalVenv>,
    pub last_seen_at: Option<DateTime<Utc>>,
    /// Transient presentation flag: set only on the `ListServers` response when this record was
    /// merged with the daemon's own `local` entry because it resolved to the same physical
    /// machine (e.g. a `~/.ssh/config` alias pointing at localhost). Never persisted as `true`.
    #[serde(default)]
    pub is_local_alias: bool,
}

impl Default for ServerRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            node_id: None,
            display_name: String::new(),
            source: ServerSource::Custom,
            status: ServerStatus::NotInitialized,
            ssh: None,
            mesh_addr: None,
            daemon_version: None,
            default_workspace_root: None,
            capabilities: ServerCapabilities::default(),
            path_aliases: Vec::new(),
            local_venvs: Vec::new(),
            last_seen_at: None,
            is_local_alias: false,
        }
    }
}

/// Member Git repository inside a Multi-Repo Workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoMember {
    pub name: String,
    pub relative_path: String,
    pub branch: Option<String>,
    pub head_commit: Option<String>,
    pub remote_url: Option<String>,
    pub dirty_files: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceOwnership {
    #[default]
    Active,
    HandedOffReadOnly,
}

/// Multi-Repo Workspace (may be a plain non-Git parent directory containing multiple cloned repos).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceRecord {
    pub id: WorkspaceId,
    pub name: String,
    pub primary_server_id: ServerId,
    pub root_path: String,
    pub ownership: WorkspaceOwnership,
    pub repos: Vec<RepoMember>,
    pub root_files: Vec<String>,
    /// Opt-in background auto-checkpointing. Strictly OFF by default.
    pub auto_checkpoint_enabled: bool,
    pub updated_at: DateTime<Utc>,
}

impl Default for WorkspaceRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            primary_server_id: String::new(),
            root_path: String::new(),
            ownership: WorkspaceOwnership::Active,
            repos: Vec::new(),
            root_files: Vec::new(),
            auto_checkpoint_enabled: false,
            updated_at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    LoginShell,
    CopilotCli,
    OpenCode,
    DevContainer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Starting,
    Running,
    Idle,
    NeedsApproval,
    WaitingCredential,
    Completed,
    Failed,
    UnknownOffline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRecord {
    pub id: SessionId,
    pub title: String,
    pub workspace_id: Option<WorkspaceId>,
    pub workspace_name: String,
    pub server_id: ServerId,
    pub working_dir: String,
    pub task_folder_path: Option<String>,
    pub runtime: RuntimeKind,
    pub agent_label: String,
    pub use_devcontainer: bool,
    pub status: SessionStatus,
    pub runner_id: Option<String>,
    pub runner_socket: Option<String>,
    pub attached_aliases: Vec<String>,
    pub selected_venv: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub version: u64,
    /// Logical Session group ID shared by all shell tabs inside the same Session.
    /// `None` (legacy `N-1` records) defaults to `self.id`.
    #[serde(default)]
    pub session_group_id: Option<String>,
    /// Live coding agent CLI detected in this tab's process tree (e.g. `"Copilot"`, `"OpenCode"`).
    #[serde(default)]
    pub detected_agent: Option<String>,
    /// Transient diagnostics populated live from `tmate-runner` on `ListSessions`.
    #[serde(default)]
    pub runner_version: Option<String>,
    #[serde(default)]
    pub runner_pid: Option<u32>,
    #[serde(default)]
    pub runner_vt_snapshot: Option<bool>,
    #[serde(default)]
    pub runner_started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub runner_build_mtime: Option<DateTime<Utc>>,
}

impl SessionRecord {
    /// Returns the logical Session group ID this shell tab belongs to.
    pub fn group_id(&self) -> &str {
        self.session_group_id.as_deref().unwrap_or(&self.id)
    }
}

impl Default for SessionRecord {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            id: String::new(),
            title: String::new(),
            workspace_id: None,
            workspace_name: String::new(),
            server_id: String::new(),
            working_dir: String::new(),
            task_folder_path: None,
            runtime: RuntimeKind::LoginShell,
            agent_label: "Login Shell".to_string(),
            use_devcontainer: false,
            status: SessionStatus::Starting,
            runner_id: None,
            runner_socket: None,
            attached_aliases: Vec::new(),
            selected_venv: None,
            created_at: now,
            updated_at: now,
            version: 1,
            session_group_id: None,
            detected_agent: None,
            runner_version: None,
            runner_pid: None,
            runner_vt_snapshot: None,
            runner_started_at: None,
            runner_build_mtime: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Draft,
    Merged,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiStatus {
    Passing,
    Failing,
    Pending,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrRecord {
    pub id: PrId,
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub branch: String,
    pub url: String,
    pub state: PrState,
    pub ci_status: CiStatus,
    pub review_decision: ReviewDecision,
    pub has_conflicts: bool,
    pub workspace_id: Option<WorkspaceId>,
    pub workspace_name: Option<String>,
    pub session_id: Option<SessionId>,
    pub server_id: Option<ServerId>,
    pub etag: Option<String>,
    pub synced_at: DateTime<Utc>,
    pub stale: bool,
}

impl Default for PrRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            repo: String::new(),
            number: 0,
            title: String::new(),
            branch: String::new(),
            url: String::new(),
            state: PrState::Open,
            ci_status: CiStatus::Unknown,
            review_decision: ReviewDecision::None,
            has_conflicts: false,
            workspace_id: None,
            workspace_name: None,
            session_id: None,
            server_id: None,
            etag: None,
            synced_at: Utc::now(),
            stale: false,
        }
    }
}

/// Strictly two-zone Credentials model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicCredentialKind {
    SshAgent,
    GithubCli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationPolicy {
    #[default]
    ConfirmEveryUse,
    AllowForSession,
}

/// Zone 1: Dynamic / External credential — Teammate ONLY manages On/Off & policy, NEVER content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DynamicCredentialState {
    pub id: CredentialId,
    pub kind: DynamicCredentialKind,
    pub display_name: String,
    pub enabled: bool,
    pub detected_locally: bool,
    pub policy: ConfirmationPolicy,
    pub provider_clients: Vec<String>,
}

impl Default for DynamicCredentialState {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: DynamicCredentialKind::SshAgent,
            display_name: String::new(),
            enabled: false,
            detected_locally: false,
            policy: ConfirmationPolicy::ConfirmEveryUse,
            provider_clients: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardingMode {
    /// Zero plaintext on remote: HTTP proxy injects Authorization headers only for allowlisted domains.
    #[default]
    HttpProxyHeader,
    /// Opt-in ephemeral child-process memory injection with live output redaction.
    EphemeralEnvMemory,
}

/// Zone 2: Custom forwarded credential metadata (plaintext value stays strictly in client vault).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomCredentialMetadata {
    pub id: CredentialId,
    pub name: String,
    pub enabled: bool,
    pub mode: ForwardingMode,
    pub domain_allowlist: Vec<String>,
    pub header_name: String,
    pub header_prefix: String,
    pub provider_clients: Vec<String>,
    pub updated_at: DateTime<Utc>,
}

impl Default for CustomCredentialMetadata {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            mode: ForwardingMode::HttpProxyHeader,
            domain_allowlist: Vec::new(),
            header_name: "Authorization".to_string(),
            header_prefix: "Bearer ".to_string(),
            provider_clients: Vec::new(),
            updated_at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotTrigger {
    Schedule { cron: String },
    Event { event_type: String },
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BotRule {
    pub id: BotRuleId,
    pub name: String,
    /// New rules always start paused until explicitly enabled or tested via `Run now`.
    pub enabled: bool,
    pub trigger: BotTrigger,
    pub target_server_id: ServerId,
    pub workspace_id: Option<WorkspaceId>,
    pub precheck_command: Option<String>,
    pub instructions_md: String,
    pub memory_md: String,
    pub cooldown_secs: u64,
    pub max_retries: u32,
    pub require_approval_before_push: bool,
    pub updated_at: DateTime<Utc>,
}

impl Default for BotRule {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: false,
            trigger: BotTrigger::Manual,
            target_server_id: "local".to_string(),
            workspace_id: None,
            precheck_command: None,
            instructions_md: String::new(),
            memory_md: String::new(),
            cooldown_secs: 300,
            max_retries: 2,
            require_approval_before_push: true,
            updated_at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotRunStatus {
    SkippedPrecheck,
    Running,
    NeedsApproval,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BotRun {
    pub id: String,
    pub rule_id: BotRuleId,
    pub idempotency_key: String,
    pub owner_node_id: NodeId,
    pub status: BotRunStatus,
    pub summary: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl Default for BotRun {
    fn default() -> Self {
        Self {
            id: String::new(),
            rule_id: String::new(),
            idempotency_key: String::new(),
            owner_node_id: String::new(),
            status: BotRunStatus::Running,
            summary: String::new(),
            started_at: Utc::now(),
            finished_at: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalItem {
    pub id: ApprovalId,
    pub session_id: Option<SessionId>,
    pub bot_run_id: Option<String>,
    pub server_id: ServerId,
    pub kind: String,
    pub summary: String,
    pub status: ApprovalStatus,
    pub version: u64,
    pub created_at: DateTime<Utc>,
}

impl Default for ApprovalItem {
    fn default() -> Self {
        Self {
            id: String::new(),
            session_id: None,
            bot_run_id: None,
            server_id: String::new(),
            kind: String::new(),
            summary: String::new(),
            status: ApprovalStatus::Pending,
            version: 1,
            created_at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: String,
}

/// Classification of a workspace-scoped agent memory item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    #[default]
    Fact,
    Experience,
    Decision,
    Handoff,
}

/// Scrubbed Layer 1 / Layer 2 agent memory record (secrets strictly stripped before storage).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryEntry {
    pub id: String,
    pub workspace_name: String,
    pub kind: MemoryKind,
    pub content: String,
    pub tags: Vec<String>,
    pub source_server_id: ServerId,
    pub provider: String,
    pub created_at: DateTime<Utc>,
}

impl Default for MemoryEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            workspace_name: String::new(),
            kind: MemoryKind::Fact,
            content: String::new(),
            tags: Vec::new(),
            source_server_id: "local".to_string(),
            provider: "local-sqlite-fts5".to_string(),
            created_at: Utc::now(),
        }
    }
}

/// Optional Layer 2 external Hindsight integration config (OFF by default; never embeds Python/Postgres).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HindsightConfig {
    pub enabled: bool,
    pub base_url: String,
    pub bank_prefix: String,
    /// Optional Custom Credential name (e.g. `HINDSIGHT_API_TOKEN`) for Hindsight Cloud auth.
    pub api_key_credential_name: Option<String>,
    pub auto_retain_on_handoff: bool,
    pub memory_defense_enabled: bool,
}

impl Default for HindsightConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://localhost:8888".to_string(),
            bank_prefix: "tm-ws-".to_string(),
            api_key_credential_name: None,
            auto_retain_on_handoff: true,
            memory_defense_enabled: true,
        }
    }
}

/// Version vector mapping each origin `NodeId` to the highest `origin_seq` applied locally.
pub type VersionVector = BTreeMap<NodeId, u64>;

/// Causal replicated control-plane event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CausalEvent {
    pub origin_node_id: NodeId,
    pub origin_seq: u64,
    pub hlc: HlcTimestamp,
    pub entity_type: String,
    pub entity_id: String,
    pub payload_json: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_alias_env_var_name_normalizes_symbols() {
        let alias = PathAlias {
            name: "hf-models.v2".into(),
            local_path: "/mnt/nvme/models".into(),
            read_only: true,
            description: "Local weights".into(),
        };
        assert_eq!(alias.env_var_name(), "TM_HF_MODELS_V2");
    }

    #[test]
    fn hlc_tick_and_merge_are_monotonic() {
        let t1 = HlcTimestamp::now("node-a");
        let t2 = t1.tick("node-a");
        assert!(t2 > t1);

        let remote = HlcTimestamp {
            wall_ms: t2.wall_ms + 5_000,
            logical: 4,
            node_id: "node-b".into(),
        };
        let merged = t2.merge(&remote, "node-a");
        assert!(merged.wall_ms >= remote.wall_ms);
        assert!(merged > remote);
    }

    #[test]
    fn workspace_auto_checkpoint_defaults_off() {
        let ws = WorkspaceRecord::default();
        assert!(!ws.auto_checkpoint_enabled);
    }
}
