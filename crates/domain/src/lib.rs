//! Pure domain models for Teammate.
//!
//! This crate has zero IO, networking, storage, or UI dependencies.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub mod authz;
pub mod layout;
pub mod pty_submit;
pub mod todo;
pub mod user_settings;
pub use layout::*;
pub use pty_submit::*;
pub use todo::*;
pub use user_settings::*;

pub type NodeId = String;
pub type ServerId = String;
pub type WorkspaceId = String;
pub type PaneId = String;
pub type BotRuleId = String;
pub type CredentialId = String;
pub type ApprovalId = String;

/// Semantic Cargo package version (e.g. `"0.1.0"`).
pub const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Short git commit SHA baked in at compile time (e.g. `"8e2bb8a"` or `"8e2bb8a-dirty"`).
pub const GIT_SHA: &str = env!("TMATE_GIT_SHA");

/// Cargo build profile baked in at compile time (e.g. `"debug"` or `"release"`).
pub const BUILD_PROFILE: &str = env!("TMATE_BUILD_PROFILE");

/// UTC build timestamp baked in at compile time (e.g. `"2026-12-24 07:20Z"`).
pub const BUILD_TIME: &str = env!("TMATE_BUILD_TIME");

/// Semver with git SHA and build timestamp (e.g. `"0.1.0+8e2bb8a (2026-12-24 07:20Z)"`).
pub const BUILD_VERSION: &str = env!("TMATE_BUILD_VERSION");

/// Full human-readable version string with build profile and timestamp.
pub const FULL_VERSION: &str = env!("TMATE_FULL_VERSION");

/// Generate a prefixed short unique identifier suitable for logs and CLI usage.
pub fn new_id(prefix: &str) -> String {
    let raw = Uuid::new_v4().simple().to_string();
    format!("{prefix}-{}", &raw[..12])
}

/// Hybrid Logical Clock timestamp for causal event ordering across nodes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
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
    Foreign,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolProbe {
    pub installed: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GpuInfo {
    pub index: u32,
    pub name: String,
    pub memory_total_mb: u64,
    pub memory_used_mb: u64,
    pub utilization_pct: u8,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// L3 Mesh data-plane capability indicating that a daemon handles `ClientRequest::RenameWorkspace`.
pub const MESH_CAP_WORKSPACE_RENAME: &str = "workspace_rename";

/// L3 Mesh data-plane capability indicating that a daemon speaks the SSH agent relay frames
/// (`SshAgentRelay` / `SshAgentRelayResult` / `SshAgentClose`).
pub const MESH_CAP_SSH_AGENT_RELAY: &str = "ssh_agent_relay";

/// L3 Mesh data-plane capability indicating that a daemon enforces
/// `ClientRequest::ExecuteRemoteBootstrap.expected_node_id` on delegated bootstraps.
pub const MESH_CAP_PINNED_BOOTSTRAP: &str = "pinned_bootstrap";

/// Default L3 Mesh data-plane capabilities advertised by this build in `ServerCapabilities`.
pub fn default_mesh_capabilities() -> Vec<String> {
    vec![
        MESH_CAP_WORKSPACE_RENAME.to_string(),
        MESH_CAP_SSH_AGENT_RELAY.to_string(),
        MESH_CAP_PINNED_BOOTSTRAP.to_string(),
    ]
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
    pub claude_cli: ToolProbe,
    pub codex_cli: ToolProbe,
    pub gemini_cli: ToolProbe,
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
    /// L3 Mesh data-plane capabilities advertised by this daemon in `ExchangeState`
    /// (e.g. `["workspace_rename"]`). Empty on N-1 peers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mesh_capabilities: Vec<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl ServerCapabilities {
    pub fn has_mesh_capability(&self, capability: &str) -> bool {
        self.mesh_capabilities.iter().any(|c| c == capability)
    }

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
/// Projected into panes as `.tm/<name>`, `$TM_<UPPER_NAME>`, and `/tm/<name>:ro` in containers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathAlias {
    pub name: String,
    pub local_path: String,
    pub read_only: bool,
    pub description: String,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for PathAlias {
    fn default() -> Self {
        Self {
            name: String::new(),
            local_path: String::new(),
            read_only: true,
            description: String::new(),
            extra: serde_json::Map::new(),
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
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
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
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerRecord {
    pub id: ServerId,
    pub node_id: Option<NodeId>,
    /// Single canonical lowercase server name (`[a-z0-9._-]`) shared across the entire Mesh
    /// (first-come-first-served on initial add/join, updatable via `servers rename`).
    /// Local SSH / `servers.toml` alias stays in `id` as an input/connection alias only.
    #[serde(default)]
    pub server_slug: Option<ServerId>,
    /// True once `server_slug` has been established (pushed by the first adder, configured via
    /// `node_name`, or explicitly renamed). False while still using an unclaimed hostname default.
    #[serde(default)]
    pub server_slug_claimed: bool,
    /// LWW timestamp (epoch ms) of the last explicit server rename, used to converge renames
    /// across Mesh peers without stale `Hello`/gossip frames reverting them.
    #[serde(default)]
    pub name_updated_at_ms: i64,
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
    /// True when this record's canonical `server_slug` has been rebound to a newer distinct
    /// `node_id` (e.g. container rebuild / fresh reinstall), marking this older node record as
    /// superseded so users can identify and remove it manually.
    #[serde(default)]
    pub superseded: bool,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Payload for `entity_type = "server_tombstone"` causal events emitted by `servers rm`.
/// Carries the removed server's key (`server_id` + `node_id`); ordering is governed by the
/// enclosing `CausalEvent.hlc`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerTombstone {
    pub server_id: ServerId,
    #[serde(default)]
    pub node_id: Option<NodeId>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl ServerTombstone {
    /// Return `true` when this tombstone targets the candidate `(_server_id, node_id)`.
    ///
    /// Tombstones apply strictly by `node_id`: both sides must carry a non-empty, matching
    /// `node_id`. A nameless/legacy tombstone without `node_id` never matches a paired peer
    /// that happens to share the same slug.
    pub fn matches(&self, _server_id: &str, node_id: Option<&str>) -> bool {
        let tomb_nid = self
            .node_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cand_nid = node_id.map(str::trim).filter(|s| !s.is_empty());
        match (tomb_nid, cand_nid) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        }
    }
}

impl Default for ServerRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            node_id: None,
            server_slug: None,
            server_slug_claimed: false,
            name_updated_at_ms: 0,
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
            superseded: false,
            extra: serde_json::Map::new(),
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
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceOwnership {
    #[default]
    Active,
    HandedOffReadOnly,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Wire-compatible serde helper for integer-keyed `BTreeMap<K, V>` in JSON wire types.
///
/// JSON object keys are always strings (e.g. `"3"`). `serde_json` parses string keys into
/// integers when deserializing directly, but fails with `invalid type: string "3", expected u32`
/// whenever the value is buffered through serde's internal `Content` (e.g. internally/adjacently
/// tagged enums like `MeshFrame::ForwardResponse` / `ClientResponse`, `#[serde(flatten)]`, or
/// `serde_json::from_value`).
///
/// This module always serializes keys as decimal strings (preserving exact wire compatibility)
/// and accepts either string or integer keys during deserialization.
pub mod serde_int_key_map {
    use serde::de::{self, Deserializer, MapAccess, Visitor};
    use serde::ser::{SerializeMap, Serializer};
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;
    use std::fmt;
    use std::marker::PhantomData;
    use std::str::FromStr;

    struct IntKey<K>(K);

    impl<'de, K> Deserialize<'de> for IntKey<K>
    where
        K: FromStr + TryFrom<u64> + TryFrom<i64>,
        K::Err: fmt::Display,
    {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct KeyVisitor<K>(PhantomData<K>);

            impl<'de, K> Visitor<'de> for KeyVisitor<K>
            where
                K: FromStr + TryFrom<u64> + TryFrom<i64>,
                K::Err: fmt::Display,
            {
                type Value = IntKey<K>;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("an integer or decimal integer string map key")
                }

                fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    v.parse::<K>().map(IntKey).map_err(E::custom)
                }

                fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                    K::try_from(v)
                        .map(IntKey)
                        .map_err(|_| E::custom(format!("integer key {v} out of range")))
                }

                fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                    K::try_from(v)
                        .map(IntKey)
                        .map_err(|_| E::custom(format!("integer key {v} out of range")))
                }
            }

            deserializer.deserialize_any(KeyVisitor(PhantomData))
        }
    }

    pub fn serialize<S, K, V>(map: &BTreeMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        K: fmt::Display,
        V: Serialize,
    {
        let mut ser_map = serializer.serialize_map(Some(map.len()))?;
        for (k, v) in map {
            ser_map.serialize_entry(&k.to_string(), v)?;
        }
        ser_map.end()
    }

    pub fn deserialize<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        D: Deserializer<'de>,
        K: Ord + FromStr + TryFrom<u64> + TryFrom<i64>,
        K::Err: fmt::Display,
        V: Deserialize<'de>,
    {
        struct MapVisitor<K, V>(PhantomData<(K, V)>);

        impl<'de, K, V> Visitor<'de> for MapVisitor<K, V>
        where
            K: Ord + FromStr + TryFrom<u64> + TryFrom<i64>,
            K::Err: fmt::Display,
            V: Deserialize<'de>,
        {
            type Value = BTreeMap<K, V>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map with integer or decimal-string keys")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = BTreeMap::new();
                while let Some((IntKey(k), v)) = access.next_entry::<IntKey<K>, V>()? {
                    out.insert(k, v);
                }
                Ok(out)
            }
        }

        deserializer.deserialize_map(MapVisitor(PhantomData))
    }
}

/// Multi-Repo Workspace (may be a plain non-Git parent directory containing multiple cloned repos).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceRecord {
    pub id: WorkspaceId,
    /// 1-based smallest-free workspace number on `primary_server_id` (`w1`, `w2`, ...).
    pub workspace_num: u32,
    pub name: String,
    /// True when the user explicitly renamed (pinned) this Workspace's display name.
    /// While `true`, the owner daemon never auto-renames `name` when the Lead pane `cd`s.
    #[serde(default, skip_serializing_if = "is_false")]
    pub name_pinned: bool,
    pub primary_server_id: ServerId,
    pub root_path: String,
    /// Stable pane ID of the currently elected Lead pane, decided exclusively by the owning `tmated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_pane_id: Option<PaneId>,
    pub ownership: WorkspaceOwnership,
    pub repos: Vec<RepoMember>,
    pub root_files: Vec<String>,
    /// Opt-in background auto-checkpointing. Strictly OFF by default.
    pub auto_checkpoint_enabled: bool,
    /// Shared per-tab split layouts owned by the Workspace's owner daemon (B1/B2/B3).
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_int_key_map"
    )]
    pub tab_layouts: BTreeMap<u32, TabLayout>,
    pub updated_at: DateTime<Utc>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl WorkspaceRecord {
    pub fn short_label(&self) -> String {
        format!("w{}", self.workspace_num.max(1))
    }

    pub fn addr(&self) -> TargetAddr {
        TargetAddr::workspace(self.primary_server_id.clone(), self.workspace_num.max(1))
    }
}

impl Default for WorkspaceRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            workspace_num: 0,
            name: String::new(),
            name_pinned: false,
            primary_server_id: String::new(),
            root_path: String::new(),
            lead_pane_id: None,
            ownership: WorkspaceOwnership::Active,
            repos: Vec::new(),
            root_files: Vec::new(),
            auto_checkpoint_enabled: false,
            tab_layouts: BTreeMap::new(),
            updated_at: Utc::now(),
            extra: serde_json::Map::new(),
        }
    }
}

/// Compute the automatic display name for a Workspace path using the **owner's** OS path
/// semantics and home directory — never `std::path::Path` on the viewer's OS.
///
/// Rules:
/// - Empty or `"~"` → `"~"`
/// - Matches `home_dir` (case-insensitive on Windows, exact on Unix, ignoring trailing separators) → `"~"`
/// - Windows drive root (`C:\`, `C:/`, `C:`) → `"C:\\"`
/// - Windows UNC (`\\server\share`, `\\server\share\sub`) → last non-empty component (`share` / `sub`)
/// - Unix root (`/`) → `"/"`
/// - Otherwise → last non-empty path component using owner-OS separator rules.
pub fn compute_workspace_auto_name(path: &str, home_dir: Option<&str>, is_windows: bool) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return "~".to_string();
    }

    if is_windows {
        let stripped = trimmed.trim_end_matches(['\\', '/']);
        if let Some(home) = home_dir {
            let home_stripped = home.trim().trim_end_matches(['\\', '/']);
            if !home_stripped.is_empty() {
                let p_norm = stripped.replace('\\', "/");
                let h_norm = home_stripped.replace('\\', "/");
                if p_norm.eq_ignore_ascii_case(&h_norm) {
                    return "~".to_string();
                }
            }
        }
        // Drive root: `C:\`, `C:/`, `C:`
        let bytes = stripped.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return format!("{stripped}\\");
        }
        if stripped.is_empty() {
            return "\\".to_string();
        }
        // UNC / normal Windows path: split on both `\` and `/`
        if let Some(last) = stripped.rsplit(['\\', '/']).find(|seg| !seg.is_empty()) {
            return last.to_string();
        }
        stripped.to_string()
    } else {
        let stripped = trimmed.trim_end_matches('/');
        if stripped.is_empty() {
            return "/".to_string();
        }
        if let Some(home) = home_dir {
            let home_stripped = home.trim().trim_end_matches('/');
            if !home_stripped.is_empty() && stripped == home_stripped {
                return "~".to_string();
            }
        }
        stripped
            .rsplit('/')
            .find(|seg| !seg.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| "/".to_string())
    }
}

/// Compute the automatic display name for a path owned by the current local process.
pub fn compute_local_workspace_auto_name(path: &str) -> String {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| h.to_string_lossy().to_string());
    compute_workspace_auto_name(path, home.as_deref(), cfg!(windows))
}

/// Normalize a `ServerId` to canonical lowercase (trimmed) so hierarchical addresses like
/// `dvt02/w1/t2/p1` are always case-consistent while `ServerRecord.display_name` and
/// `SshEndpoint.host_alias` preserve the user's original casing from `~/.ssh/config`.
pub fn normalize_server_id(raw: &str) -> ServerId {
    raw.trim().to_ascii_lowercase()
}

/// Sanitize an arbitrary string (such as a hostname) into a valid lowercase `ServerId` slug
/// matching `[a-z0-9._-]` (never containing `/`). Falls back to `"local"` when no valid
/// ASCII characters remain.
pub fn sanitize_server_slug(raw: &str) -> ServerId {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_') {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| matches!(c, '-' | '.'));
    if trimmed.is_empty() {
        "local".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Derive the default readable local server slug from an OS hostname (using the short label
/// before the first `.` for FQDNs like `devbox.corp.internal` -> `devbox`).
pub fn default_local_server_slug(hostname: &str) -> ServerId {
    let short = hostname.trim().split('.').next().unwrap_or("");
    sanitize_server_slug(short)
}

/// Returns `true` if `candidate` refers to the local server via `"local"`, the readable
/// `local_slug`, the daemon's internal `local_node_id`, or a local-alias `ServerRecord`.
pub fn is_local_server_ref(
    candidate: &str,
    local_slug: &str,
    local_node_id: &str,
    servers: &[ServerRecord],
) -> bool {
    let norm = normalize_server_id(candidate);
    if norm.is_empty() || norm == "local" {
        return true;
    }
    if !local_slug.is_empty() && norm == normalize_server_id(local_slug) {
        return true;
    }
    if !local_node_id.is_empty() && norm == normalize_server_id(local_node_id) {
        return true;
    }
    servers.iter().any(|s| {
        (s.id == "local" || s.is_local_alias)
            && (normalize_server_id(&s.id) == norm
                || s.node_id
                    .as_deref()
                    .is_some_and(|nid| normalize_server_id(nid) == norm))
    })
}

/// Check whether a record's `server_id` matches a parsed `TargetAddr.server_id`,
/// accepting the readable local `server_slug`, `"local"`, and `node_id`
/// interchangeably for the local server, as well as a remote server's `id` and `node_id`.
pub fn server_id_matches_target(
    record_server_id: &str,
    target_server_id: &str,
    local_slug: &str,
    local_node_id: &str,
    servers: &[ServerRecord],
) -> bool {
    let rec = normalize_server_id(record_server_id);
    let tgt = normalize_server_id(target_server_id);
    if rec == tgt {
        return true;
    }
    if is_local_server_ref(&rec, local_slug, local_node_id, servers)
        && is_local_server_ref(&tgt, local_slug, local_node_id, servers)
    {
        return true;
    }
    servers.iter().any(|s| {
        let matches_rec = normalize_server_id(&s.id) == rec
            || s.server_slug
                .as_deref()
                .is_some_and(|slug| normalize_server_id(slug) == rec)
            || s.node_id
                .as_deref()
                .is_some_and(|nid| normalize_server_id(nid) == rec);
        let matches_tgt = normalize_server_id(&s.id) == tgt
            || s.server_slug
                .as_deref()
                .is_some_and(|slug| normalize_server_id(slug) == tgt)
            || s.node_id
                .as_deref()
                .is_some_and(|nid| normalize_server_id(nid) == tgt);
        matches_rec && matches_tgt
    })
}

/// Returns `true` if `name` is reserved and cannot be used as a server name:
/// - `"local"` (always refers to the current machine as an input alias)
/// - `"node-*"` (internal mTLS node identifier prefix)
/// - `^[wtp][0-9]+$` (hierarchical workspace/tab/pane address segments like `w1`, `t2`, `p3`)
/// - `"."` or `".."`
pub fn is_reserved_server_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower == "local" || lower == "." || lower == ".." || lower.starts_with("node-") {
        return true;
    }
    let bytes = lower.as_bytes();
    bytes.len() >= 2
        && matches!(bytes[0], b'w' | b't' | b'p')
        && bytes[1..].iter().all(|b| b.is_ascii_digit())
}

/// Strict validation error codes for user-entered server names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerNameError {
    Empty,
    InvalidChars,
    Reserved,
}

impl std::fmt::Display for ServerNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerNameError::Empty => write!(f, "Server name cannot be empty"),
            ServerNameError::InvalidChars => write!(
                f,
                "Server name may only contain lowercase letters, digits, '.', '_', and '-'"
            ),
            ServerNameError::Reserved => write!(
                f,
                "Server name is reserved ('local', 'node-*', or 'w/t/p'+digits)"
            ),
        }
    }
}

impl std::error::Error for ServerNameError {}

impl ServerNameError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "Server name cannot be empty",
            Self::InvalidChars => {
                "Server name may only contain lowercase letters, digits, '.', '_', and '-'"
            }
            Self::Reserved => {
                "Server name cannot be 'local', start with 'node-', or match wN/tN/pN"
            }
        }
    }
}

/// Validate an explicit user-chosen server name against `[a-z0-9._-]+` and reserved names.
pub fn validate_server_name(raw: &str) -> Result<ServerId, ServerNameError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ServerNameError::Empty);
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ServerNameError::InvalidChars);
    }
    if is_reserved_server_name(trimmed) {
        return Err(ServerNameError::Reserved);
    }
    Ok(trimmed.to_string())
}

/// Allocate a unique valid server name from `preferred` against `existing` known names.
/// Sanitizes to `[a-z0-9._-]`, avoids reserved names (`local`, `node-*`, `wN`/`tN`/`pN`),
/// and appends `-2`, `-3`, ... on collision.
pub fn allocate_unique_server_name<'a, I>(preferred: &str, existing: I) -> ServerId
where
    I: IntoIterator<Item = &'a str>,
{
    let used: std::collections::HashSet<String> = existing
        .into_iter()
        .map(normalize_server_id)
        .filter(|s| !s.is_empty())
        .collect();
    let sanitized = sanitize_server_slug(preferred);
    let base = if sanitized.is_empty() || is_reserved_server_name(&sanitized) {
        "server".to_string()
    } else {
        sanitized
    };
    if !used.contains(&base) {
        return base;
    }
    for n in 2u32.. {
        let candidate = format!("{base}-{n}");
        if !used.contains(&candidate) && !is_reserved_server_name(&candidate) {
            return candidate;
        }
    }
    unreachable!("u32 suffix space exhausted")
}

/// Map a stored `server_id` (which may be `"local"` or an internal `node-…` Mesh ID)
/// to its single canonical readable name for addresses, lists, sidebars, events, and errors.
/// Never returns an internal `node-…` identifier.
pub fn format_display_server_id(
    server_id: &str,
    local_slug: &str,
    local_node_id: &str,
    servers: &[ServerRecord],
) -> ServerId {
    if is_local_server_ref(server_id, local_slug, local_node_id, servers) {
        if let Some(local_rec) = servers
            .iter()
            .find(|s| s.id == "local" || s.source == ServerSource::Local)
            && let Some(slug) = local_rec
                .server_slug
                .as_deref()
                .map(sanitize_server_slug)
                .filter(|s| !s.is_empty() && !is_reserved_server_name(s))
        {
            return slug;
        }
        let slug = sanitize_server_slug(local_slug);
        return if slug.is_empty() || slug.starts_with("node-") {
            "local".to_string()
        } else {
            slug
        };
    }
    let norm = normalize_server_id(server_id);
    if let Some(srv) = servers.iter().find(|s| {
        normalize_server_id(&s.id) == norm
            || s.server_slug
                .as_deref()
                .is_some_and(|slug| normalize_server_id(slug) == norm)
            || s.node_id
                .as_deref()
                .is_some_and(|nid| normalize_server_id(nid) == norm)
    }) {
        if let Some(peer_slug) = srv
            .server_slug
            .as_deref()
            .map(sanitize_server_slug)
            .filter(|s| !s.is_empty() && !s.starts_with("node-"))
        {
            return peer_slug;
        }
        let id_slug = normalize_server_id(&srv.id);
        if !id_slug.is_empty() && !id_slug.starts_with("node-") {
            return id_slug;
        }
        for candidate in [
            srv.display_name.as_str(),
            srv.capabilities.hostname.as_str(),
        ] {
            let s = sanitize_server_slug(candidate);
            if !s.is_empty() && !s.starts_with("node-") {
                return s;
            }
        }
        return "remote".to_string();
    }
    if norm.starts_with("node-") || norm.is_empty() {
        "remote".to_string()
    } else {
        norm
    }
}

/// Single-representation server display name helper: always matches [`format_display_server_id`]
/// so server lists, sidebars, address prefixes, events, teams, and error messages display the
/// exact same canonical server name everywhere. Never returns an internal `node-…` ID.
pub fn format_display_server_name(
    server_id: &str,
    local_slug: &str,
    local_node_id: &str,
    servers: &[ServerRecord],
) -> String {
    format_display_server_id(server_id, local_slug, local_node_id, servers)
}

/// Canonical hierarchical address:
/// - `server_id`           -> whole Server
/// - `server_id/w1`        -> Workspace #1 on that Server
/// - `server_id/w1/t2`     -> entire Tab #2 in Workspace #1
/// - `server_id/w1/t2/p1`  -> Pane #1 in Tab #2
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetAddr {
    pub server_id: ServerId,
    pub workspace_num: Option<u32>,
    pub tab_num: Option<u32>,
    pub pane_num: Option<u32>,
}

impl TargetAddr {
    pub fn server(server_id: impl Into<String>) -> Self {
        Self {
            server_id: normalize_server_id(&server_id.into()),
            workspace_num: None,
            tab_num: None,
            pane_num: None,
        }
    }

    pub fn workspace(server_id: impl Into<String>, workspace_num: u32) -> Self {
        Self {
            server_id: normalize_server_id(&server_id.into()),
            workspace_num: Some(workspace_num),
            tab_num: None,
            pane_num: None,
        }
    }

    pub fn tab(server_id: impl Into<String>, workspace_num: u32, tab_num: u32) -> Self {
        Self {
            server_id: normalize_server_id(&server_id.into()),
            workspace_num: Some(workspace_num),
            tab_num: Some(tab_num),
            pane_num: None,
        }
    }

    pub fn pane(
        server_id: impl Into<String>,
        workspace_num: u32,
        tab_num: u32,
        pane_num: u32,
    ) -> Self {
        Self {
            server_id: normalize_server_id(&server_id.into()),
            workspace_num: Some(workspace_num),
            tab_num: Some(tab_num),
            pane_num: Some(pane_num),
        }
    }

    /// Returns `true` if `s` is a valid `server_id` (non-empty, ASCII `[a-zA-Z0-9._-]`, no `/`).
    pub fn is_valid_server_id(s: &str) -> bool {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }
}

impl std::fmt::Display for TargetAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.server_id)?;
        if let Some(w) = self.workspace_num {
            write!(f, "/w{w}")?;
            if let Some(t) = self.tab_num {
                write!(f, "/t{t}")?;
                if let Some(p) = self.pane_num {
                    write!(f, "/p{p}")?;
                }
            }
        }
        Ok(())
    }
}

impl std::str::FromStr for TargetAddr {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let s = raw.trim();
        if s.is_empty() {
            return Err("empty target address".to_string());
        }
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() > 4 {
            return Err(format!("too many segments in target address '{raw}'"));
        }
        let server_id = normalize_server_id(parts[0]);
        if !Self::is_valid_server_id(&server_id) {
            return Err(format!("invalid server_id '{}' in '{raw}'", parts[0]));
        }
        let parse_prefixed = |seg: &str, prefix: char| -> Result<u32, String> {
            let num_str = seg
                .strip_prefix(prefix)
                .ok_or_else(|| format!("expected '{prefix}<num>' segment, got '{seg}'"))?;
            let n: u32 = num_str
                .parse()
                .map_err(|_| format!("invalid number in segment '{seg}'"))?;
            if n == 0 {
                return Err(format!("address indices are 1-based, got '{seg}'"));
            }
            Ok(n)
        };
        let workspace_num = if parts.len() >= 2 {
            Some(parse_prefixed(parts[1], 'w')?)
        } else {
            None
        };
        let tab_num = if parts.len() >= 3 {
            Some(parse_prefixed(parts[2], 't')?)
        } else {
            None
        };
        let pane_num = if parts.len() == 4 {
            Some(parse_prefixed(parts[3], 'p')?)
        } else {
            None
        };
        Ok(Self {
            server_id,
            workspace_num,
            tab_num,
            pane_num,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    LoginShell,
    CopilotCli,
    OpenCode,
    ClaudeCode,
    CodexCli,
    GeminiCli,
    DevContainer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneStatus {
    Starting,
    Running,
    Idle,
    NeedsApproval,
    WaitingCredential,
    Completed,
    Failed,
    UnknownOffline,
}

impl PaneStatus {
    /// Returns `true` while the pane's `tmate-runner` process is still alive and the pane
    /// remains interactive (even if an agent is waiting between turns in `Idle`, or paused
    /// for user input in `NeedsApproval` / `WaitingCredential`).
    ///
    /// This is the single source of truth for pane liveness across numbering allocation,
    /// address resolution, output pumping, exit detection, Team Chat dispatch, and Desktop
    /// tab/member state. Terminal and unreachable states (`Completed`, `Failed`,
    /// `UnknownOffline`) return `false`.
    #[inline]
    pub const fn is_live(&self) -> bool {
        matches!(
            self,
            Self::Starting
                | Self::Running
                | Self::Idle
                | Self::NeedsApproval
                | Self::WaitingCredential
        )
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// A live interactive Pane inside a Tab inside a Workspace (`server_id/wX/tY/pZ`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneRecord {
    pub id: PaneId,
    pub title: String,
    /// Parent Workspace ID on `server_id` (unique per `(server_id, root_path)`).
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub workspace_id: WorkspaceId,
    pub workspace_name: String,
    /// 1-based smallest-free Workspace number on `server_id` (`wX`).
    pub workspace_num: u32,
    /// 1-based smallest-free Tab number inside `workspace_id` (`tY`).
    pub tab_num: u32,
    /// 1-based smallest-free Pane number inside `(workspace_id, tab_num)` (`pZ`).
    pub pane_num: u32,
    pub server_id: ServerId,
    pub working_dir: String,
    pub task_folder_path: Option<String>,
    pub runtime: RuntimeKind,
    pub agent_label: String,
    pub use_devcontainer: bool,
    pub status: PaneStatus,
    pub runner_id: Option<String>,
    pub runner_socket: Option<String>,
    pub attached_aliases: Vec<String>,
    pub selected_venv: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub version: u64,
    /// Live coding agent CLI detected in this pane's process tree (e.g. `"Copilot"`, `"OpenCode"`).
    #[serde(default)]
    pub detected_agent: Option<String>,
    /// Transient diagnostics populated live from `tmate-runner` on `ListPanes`.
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
    /// Active tool currently invoked by an agent (reported via Layer 1 hook `ToolStarted`).
    #[serde(default)]
    pub active_tool: Option<String>,
    /// True when an agent finished a turn while the pane was unfocused (powers Attention Flow).
    #[serde(default)]
    pub unread_completed: bool,
    /// True while an agent in this pane is handling a request (owner-authoritative: set on hook
    /// `TurnStarted`, cleared on turn/session end, agent exit, runner restart, or pane exit).
    /// N-1 owners never set it, so clients show no working indicator for their panes.
    #[serde(default)]
    pub agent_turn_active: bool,
    /// Delegation provenance: set by the owner when this pane was spawned by a parent pane
    /// (`docs/design/DELEGATION.md` §3). Children are found by reverse lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<Box<PaneSpawn>>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Maximum delegation depth: a root pane's child has depth 1, its grandchild depth 2, ...
pub const MAX_DELEGATION_DEPTH: u8 = 3;
/// Maximum number of live children a single parent pane may have at the same time.
pub const MAX_LIVE_CHILDREN_PER_PARENT: usize = 8;
/// Maximum characters kept in [`PaneSpawn::task_title`].
pub const MAX_DELEGATION_TASK_TITLE_CHARS: usize = 60;

/// Parent → child spawn provenance of a pane. All references are stable IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneSpawn {
    pub parent_pane_id: PaneId,
    /// Mesh node that owns the parent pane.
    pub parent_node_id: String,
    /// Launch task Dispatch (`dsp-*`); `None` when the child was opened without a task.
    pub launch_dispatch_id: Option<String>,
    /// Display title, derived from the task's first line (truncated).
    pub task_title: String,
    /// Close the child once its launch task is terminal and the parent has received the result.
    pub close_when_done: bool,
    /// Depth in the delegation tree (a root pane's child is 1).
    pub depth: u8,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Derive a delegation task title: the first non-empty line of `task`, truncated to
/// [`MAX_DELEGATION_TASK_TITLE_CHARS`] characters (with a trailing `…` when cut).
pub fn delegation_task_title(task: &str) -> String {
    let line = task
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut chars = line.chars();
    let head: String = chars
        .by_ref()
        .take(MAX_DELEGATION_TASK_TITLE_CHARS)
        .collect();
    if chars.next().is_none() {
        return head;
    }
    let mut out: String = head
        .chars()
        .take(MAX_DELEGATION_TASK_TITLE_CHARS - 1)
        .collect();
    out.push('…');
    out
}

/// Match an executable name (e.g. `copilot.exe`, `claude`, `opencode`) against known coding agents.
pub fn detect_agent_from_exe_name(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    let base = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    match base {
        "copilot" | "github-copilot" | "copilot-cli" => Some("Copilot"),
        "opencode" | "opencode-cli" => Some("OpenCode"),
        "claude" | "claude-code" => Some("Claude"),
        "codex" | "codex-cli" => Some("Codex"),
        "gemini" | "gemini-cli" => Some("Gemini"),
        "aider" => Some("Aider"),
        "goose" => Some("Goose"),
        "amp" => Some("Amp"),
        "cursor-agent" => Some("Cursor"),
        "kiro-cli" | "kiro" => Some("Kiro"),
        "cline" => Some("Cline"),
        _ => None,
    }
}

/// Match a terminal OSC/tab title against known coding agents.
pub fn detect_agent_from_title(title: &str) -> Option<&'static str> {
    let lower = title.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("copilot") {
        Some("Copilot")
    } else if lower.contains("opencode") {
        Some("OpenCode")
    } else if lower.contains("claude") {
        Some("Claude")
    } else if lower.contains("codex") {
        Some("Codex")
    } else if lower.contains("gemini") {
        Some("Gemini")
    } else if lower.contains("aider") {
        Some("Aider")
    } else if lower.contains("goose") {
        Some("Goose")
    } else {
        None
    }
}

impl PaneRecord {
    /// Returns true when this pane is currently running a coding agent: launched with an agent
    /// runtime, or detected from its live process tree / agent hooks (`detected_agent`). The
    /// pane `title` is never consulted: it can be any user or task text (a delegated child is
    /// titled after its task), so it says nothing about the process.
    pub fn is_agent_pane(&self) -> bool {
        self.detected_agent
            .as_deref()
            .is_some_and(|a| !a.trim().is_empty())
            || matches!(
                self.runtime,
                RuntimeKind::CopilotCli
                    | RuntimeKind::OpenCode
                    | RuntimeKind::ClaudeCode
                    | RuntimeKind::CodexCli
                    | RuntimeKind::GeminiCli
            )
    }

    /// Clear `agent_turn_active` and `active_tool` when they can no longer be true: the pane is
    /// not live, or a Login Shell pane no longer hosts a detected agent (the agent exited back
    /// to the shell). Returns `true` if anything was cleared.
    pub fn clear_stale_agent_turn(&mut self) -> bool {
        let agent_gone = self.runtime == RuntimeKind::LoginShell
            && self
                .detected_agent
                .as_deref()
                .is_none_or(|a| a.trim().is_empty());
        if (self.agent_turn_active || self.active_tool.is_some())
            && (!self.status.is_live() || agent_gone)
        {
            self.agent_turn_active = false;
            self.active_tool = None;
            return true;
        }
        false
    }

    /// True while an agent in this live pane is handling a request.
    pub fn is_agent_working(&self) -> bool {
        self.agent_turn_active && self.status.is_live()
    }

    pub fn team_kind(&self) -> TeamKind {
        if self.is_agent_pane() {
            TeamKind::Agent
        } else {
            TeamKind::Shell
        }
    }

    /// Returns the parent Workspace ID (falls back to `self.id` only if uninitialized).
    pub fn workspace_key(&self) -> &str {
        if self.workspace_id.is_empty() {
            &self.id
        } else {
            &self.workspace_id
        }
    }

    pub fn workspace_addr(&self) -> TargetAddr {
        TargetAddr::workspace(self.server_id.clone(), self.workspace_num.max(1))
    }

    pub fn tab_addr(&self) -> TargetAddr {
        TargetAddr::tab(
            self.server_id.clone(),
            self.workspace_num.max(1),
            self.tab_num.max(1),
        )
    }

    pub fn addr(&self) -> TargetAddr {
        TargetAddr::pane(
            self.server_id.clone(),
            self.workspace_num.max(1),
            self.tab_num.max(1),
            self.pane_num.max(1),
        )
    }

    /// Display address: omits `/p1` when the tab is not split (`!is_split && pane_num <= 1`).
    pub fn display_addr(&self, is_split: bool) -> TargetAddr {
        if is_split || self.pane_num > 1 {
            self.addr()
        } else {
            self.tab_addr()
        }
    }

    /// Display address using an explicit readable `display_server_id` (e.g. local hostname slug
    /// instead of `"local"` or an internal `node-…` Mesh ID).
    pub fn display_addr_with_server(&self, display_server_id: &str, is_split: bool) -> TargetAddr {
        if is_split || self.pane_num > 1 {
            TargetAddr::pane(
                display_server_id,
                self.workspace_num.max(1),
                self.tab_num.max(1),
                self.pane_num.max(1),
            )
        } else {
            TargetAddr::tab(
                display_server_id,
                self.workspace_num.max(1),
                self.tab_num.max(1),
            )
        }
    }

    pub fn workspace_label(&self) -> String {
        format!("w{}", self.workspace_num.max(1))
    }

    pub fn tab_label(&self) -> String {
        format!("t{}", self.tab_num.max(1))
    }

    pub fn pane_label(&self) -> String {
        format!("p{}", self.pane_num.max(1))
    }
}

impl Default for PaneRecord {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            id: String::new(),
            title: String::new(),
            workspace_id: String::new(),
            workspace_name: String::new(),
            workspace_num: 0,
            tab_num: 0,
            pane_num: 0,
            server_id: String::new(),
            working_dir: String::new(),
            task_folder_path: None,
            runtime: RuntimeKind::LoginShell,
            agent_label: "Login Shell".to_string(),
            use_devcontainer: false,
            status: PaneStatus::Starting,
            runner_id: None,
            runner_socket: None,
            attached_aliases: Vec::new(),
            selected_venv: None,
            created_at: now,
            updated_at: now,
            version: 1,
            detected_agent: None,
            runner_version: None,
            runner_pid: None,
            runner_vt_snapshot: None,
            runner_started_at: None,
            runner_build_mtime: None,
            active_tool: None,
            unread_completed: false,
            agent_turn_active: false,
            extra: serde_json::Map::new(),
            spawn: None,
        }
    }
}

/// Dynamic / external credentials managed strictly as On/Off toggles (never reading key/token contents).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicCredentialKind {
    SshAgent,
    GithubCli,
}

/// Dynamic / external credential — Teammate ONLY manages On/Off availability, NEVER content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DynamicCredentialState {
    pub id: CredentialId,
    pub kind: DynamicCredentialKind,
    pub display_name: String,
    pub enabled: bool,
    pub detected_locally: bool,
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
            provider_clients: Vec::new(),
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
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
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
            extra: serde_json::Map::new(),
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
    pub pane_id: Option<PaneId>,
    pub bot_run_id: Option<String>,
    pub server_id: ServerId,
    pub kind: String,
    pub summary: String,
    pub status: ApprovalStatus,
    pub version: u64,
    pub created_at: DateTime<Utc>,
    /// Set by the owner when it rejected a pending card because nobody answered in time, so a
    /// timeout is never reported as a user's rejection (and vice versa) after a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expired: bool,
    /// Node ID of the `tmated` that holds a Bot card's `BotRun` and decides the card there.
    /// Absent on older Bot cards, which keep local CAS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_node_id: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// `ApprovalItem::kind` of an Agent's decision request (`tmate team post --decision`).
pub const APPROVAL_KIND_TEAM_DECISION: &str = "team_decision";
/// `ApprovalItem::kind` of a cross-hop Team chain dispatch gate.
pub const APPROVAL_KIND_TEAM_CHAIN: &str = "team_chain";

impl ApprovalItem {
    /// An Agent's Needs You question: handled only inside the asking pane, never in the global
    /// notification bell, counter, history, or banner.
    pub fn is_agent_needs_you(&self) -> bool {
        self.kind == APPROVAL_KIND_TEAM_DECISION
    }

    /// A live interactive card whose waiter lives only on its owner `tmated` (see
    /// [`Self::routing_owner`]): it is decided and replicated exclusively by that owner.
    pub fn is_owner_routed(&self) -> bool {
        self.routing_owner().is_some()
    }

    /// The server (team gate) or node (Bot gate) that exclusively decides this card, if any.
    pub fn routing_owner(&self) -> Option<&str> {
        if self.is_team_gate() {
            Some(&self.server_id)
        } else if self.is_owned_bot_gate() {
            self.executor_node_id.as_deref()
        } else {
            None
        }
    }

    /// A Team decision / chain gate whose waiter lives on the owner named in `server_id`.
    pub fn is_team_gate(&self) -> bool {
        self.bot_run_id.is_none()
            && (self.kind == APPROVAL_KIND_TEAM_DECISION || self.kind == APPROVAL_KIND_TEAM_CHAIN)
    }

    /// A Bot push gate stamped with the node ID of the `tmated` that holds its `BotRun`
    /// (`executor_node_id`), so it is decided there. Older Bot cards keep local CAS.
    pub fn is_owned_bot_gate(&self) -> bool {
        self.bot_run_id.is_some()
            && self
                .executor_node_id
                .as_deref()
                .is_some_and(|n| !n.is_empty())
    }

    /// The fields that identify where a card belongs and who decides it; a replicated update
    /// of an owner-routed card may never change them.
    fn same_routing(&self, other: &ApprovalItem) -> bool {
        self.kind == other.kind
            && self.pane_id == other.pane_id
            && self.server_id == other.server_id
            && self.bot_run_id == other.bot_run_id
            && self.executor_node_id == other.executor_node_id
    }

    /// Same card identity except for who decides it: an owner may adopt a legacy unrouted
    /// copy of its own card (e.g. one stored before routing existed), but only when that copy
    /// already names the claimant as its server. A copy without such history (e.g. a Bot card
    /// stored as `"local"`) keeps its legacy local CAS instead of being claimed by any peer.
    fn adoptable_by(&self, routed: &ApprovalItem, owner: &str) -> bool {
        self.kind == routed.kind
            && self.pane_id == routed.pane_id
            && self.bot_run_id == routed.bot_run_id
            && self.server_id == routed.server_id
            && self.server_id == owner
    }
}

/// Merge a replicated (or owner-returned) approval card into the local copy. `from_owner(sid)`
/// tells whether the sender is the authoritative owner of server `sid`.
///
/// Protection follows the **local** copy: once a card is owner-routed, only its owner may
/// update it, its routing fields are immutable, and it can never be downgraded. The owner's
/// copy also replaces a same-version local one (e.g. an N-1 viewer's offline CAS) but never
/// rolls back to a lower version. A local unrouted copy is upgraded to routed only by the
/// routed copy's own owner, only for the same card identity, and only when the local copy
/// already names that owner as its server. Unknown `extra` fields of the local copy are kept.
pub fn merge_replicated_approval(
    existing: Option<&ApprovalItem>,
    incoming: &ApprovalItem,
    from_owner: impl Fn(&str) -> bool,
) -> Option<ApprovalItem> {
    let Some(cur) = existing else {
        return incoming
            .routing_owner()
            .is_none_or(&from_owner)
            .then(|| incoming.clone());
    };
    let newer = if let Some(owner) = cur.routing_owner() {
        if !from_owner(owner) || !cur.same_routing(incoming) {
            return None;
        }
        incoming.version >= cur.version
    } else if let Some(owner) = incoming.routing_owner() {
        if !from_owner(owner) || !cur.adoptable_by(incoming, owner) {
            return None;
        }
        incoming.version >= cur.version
    } else {
        incoming.version > cur.version
    };
    let mut merged = incoming.clone();
    for (k, v) in &cur.extra {
        merged.extra.entry(k.clone()).or_insert_with(|| v.clone());
    }
    (newer && merged != *cur).then_some(merged)
}

impl Default for ApprovalItem {
    fn default() -> Self {
        Self {
            id: String::new(),
            pane_id: None,
            bot_run_id: None,
            server_id: String::new(),
            kind: String::new(),
            summary: String::new(),
            status: ApprovalStatus::Pending,
            version: 1,
            created_at: Utc::now(),
            expired: false,
            executor_node_id: None,
            extra: serde_json::Map::new(),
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
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Global dotenv environment configuration injected into Login Shells with live refresh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DotenvConfig {
    /// Master switch to enable or disable dotenv injection across all machines.
    #[serde(default = "default_dotenv_enabled")]
    pub enabled: bool,
    /// Server IDs (e.g. `"local"`, `"gpu-lab"`) where dotenv injection & shell hooks are disabled.
    #[serde(default)]
    pub disabled_servers: Vec<String>,
    /// Raw `.env` text (`KEY=VALUE`, `# comments`, optional `export KEY=VALUE`, single/double quotes).
    #[serde(default)]
    pub raw_dotenv: String,
    /// Per-server `.env` overrides layered on top of `raw_dotenv` (keyed by server_id).
    #[serde(default)]
    pub server_overrides: BTreeMap<String, String>,
    /// Per-server disabled variable keys (keyed by server_id -> sorted env var keys).
    #[serde(default)]
    pub server_disabled_keys: BTreeMap<String, Vec<String>>,
    /// Monotonically increasing generation bumped on every save so running shells detect updates.
    #[serde(default)]
    pub generation: u64,
}

fn default_dotenv_enabled() -> bool {
    true
}

impl Default for DotenvConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            disabled_servers: Vec::new(),
            raw_dotenv: String::new(),
            server_overrides: BTreeMap::new(),
            server_disabled_keys: BTreeMap::new(),
            generation: 0,
        }
    }
}

/// Default upstream GitHub repository for Teammate release downloads.
pub const DEFAULT_GITHUB_REPO: &str = "majian4work/teammate";

/// Normalize a release tag (`"latest"` or empty -> `"latest"`, `"0.4.0"` -> `"v0.4.0"`).
pub fn normalize_release_tag(release_tag: &str) -> String {
    let trimmed = release_tag.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("latest") {
        "latest".to_string()
    } else if trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    }
}

/// Shared release server-archive filename matching `.github/workflows/release.yml`:
/// - `tmate-server-{TAG}-{os}-{arch}.{tar.gz|zip}`
/// - `tmate-server-latest-{os}-{arch}.{tar.gz|zip}`
pub fn server_release_artifact_filename(
    release_tag: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<String, String> {
    let (norm_os, ext) = match target_os.to_ascii_lowercase().as_str() {
        "windows" | "win32" | "win64" => ("windows", "zip"),
        "darwin" | "macos" => ("macos", "tar.gz"),
        "linux" => ("linux", "tar.gz"),
        other => return Err(format!("unsupported release OS '{other}'")),
    };
    let norm_arch = match target_arch.to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        other => return Err(format!("unsupported release arch '{other}'")),
    };
    let norm_tag = normalize_release_tag(release_tag);
    Ok(format!(
        "tmate-server-{norm_tag}-{norm_os}-{norm_arch}.{ext}"
    ))
}

/// Build `(archive_url, checksums_url, archive_filename)` for a Teammate server release asset.
pub fn server_release_urls(
    repo: &str,
    release_tag: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<(String, String, String), String> {
    let norm_tag = normalize_release_tag(release_tag);
    let filename = server_release_artifact_filename(&norm_tag, target_os, target_arch)?;
    let base_url = if norm_tag == "latest" {
        format!("https://github.com/{repo}/releases/latest/download")
    } else {
        format!("https://github.com/{repo}/releases/download/{norm_tag}")
    };
    Ok((
        format!("{base_url}/{filename}"),
        format!("{base_url}/SHA256SUMS.txt"),
        filename,
    ))
}

/// Extract a concrete release tag (e.g. `"v0.4.0"`) from a server archive filename
/// (`tmate-server-<TAG>-<os>-<arch>.{tar.gz|zip}`). Returns `None` for `"latest"` or unrecognized names.
pub fn extract_release_tag_from_archive_name(filename: &str) -> Option<String> {
    let rest = filename.strip_prefix("tmate-server-")?;
    for os_marker in ["-linux-", "-windows-", "-macos-"] {
        if let Some(idx) = rest.find(os_marker) {
            let tag = &rest[..idx];
            if !tag.is_empty() && !tag.eq_ignore_ascii_case("latest") {
                return Some(tag.to_string());
            }
        }
    }
    None
}

impl DotenvConfig {
    pub fn is_enabled_for_server(&self, server_id: &str) -> bool {
        self.enabled && !self.disabled_servers.iter().any(|s| s == server_id)
    }

    pub fn parsed_vars(&self) -> BTreeMap<String, String> {
        parse_dotenv(&self.raw_dotenv)
    }

    /// Compute the effective merged env vars for a specific server:
    /// global `raw_dotenv` overridden by `server_overrides[server_id]`,
    /// minus any keys in `server_disabled_keys[server_id]`.
    /// Returns empty when dotenv is disabled globally or for `server_id`.
    pub fn effective_vars_for(&self, server_id: &str) -> BTreeMap<String, String> {
        if !self.is_enabled_for_server(server_id) {
            return BTreeMap::new();
        }
        let mut merged = parse_dotenv(&self.raw_dotenv);
        if let Some(override_raw) = self.server_overrides.get(server_id) {
            merged.extend(parse_dotenv(override_raw));
        }
        if let Some(disabled) = self.server_disabled_keys.get(server_id) {
            for key in disabled {
                merged.remove(key);
            }
        }
        merged
    }
}

/// Format key-value pairs into valid `.env` lines that round-trip through [`parse_dotenv`].
pub fn format_dotenv(vars: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (k, v) in vars {
        if !is_valid_env_key(k) {
            continue;
        }
        out.push_str(k);
        out.push('=');
        let needs_quote = v.is_empty()
            || v.chars()
                .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '#' | '\\' | '\n' | '\r'));
        if needs_quote {
            out.push('"');
            for ch in v.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    other => out.push(other),
                }
            }
            out.push('"');
        } else {
            out.push_str(v);
        }
        out.push('\n');
    }
    out
}

/// Parse `.env` text into validated POSIX environment variable key-value pairs.
/// Supports `#` comments, blank lines, optional `export ` prefix, and single/double-quoted values.
pub fn parse_dotenv(raw: &str) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed
            .strip_prefix("export ")
            .or_else(|| trimmed.strip_prefix("export\t"))
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((key_raw, val_raw)) = body.split_once('=') else {
            continue;
        };
        let key = key_raw.trim();
        if !is_valid_env_key(key) {
            continue;
        }
        let val_trimmed = val_raw.trim();
        let value =
            if val_trimmed.len() >= 2 && val_trimmed.starts_with('"') && val_trimmed.ends_with('"')
            {
                unescape_double_quoted(&val_trimmed[1..val_trimmed.len() - 1])
            } else if val_trimmed.len() >= 2
                && val_trimmed.starts_with('\'')
                && val_trimmed.ends_with('\'')
            {
                val_trimmed[1..val_trimmed.len() - 1].to_string()
            } else {
                // Strip inline `# comment` preceded by whitespace on unquoted values.
                match val_trimmed.find(" #") {
                    Some(idx) => val_trimmed[..idx].trim_end().to_string(),
                    None => val_trimmed.to_string(),
                }
            };
        vars.insert(key.to_string(), value);
    }
    vars
}

pub fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn unescape_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Safely single-quote a string for POSIX shells (`sh`/`bash`/`zsh`).
pub fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub type TeamId = String;

/// First-class, daemon-managed Team entity synced across the Mesh.
/// Evolves UI-only VirtualPaneGroup into a collaborative multi-machine Team with Team Chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamKind {
    Agent,
    Shell,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Team {
    pub id: TeamId,
    pub name: String,
    pub description: String,
    /// Locked pane kind determined by the first added member (`Agent` or `Shell`).
    /// `None` when the team has no members yet (unlocked).
    pub kind: Option<TeamKind>,
    pub members: Vec<TeamMember>,
    pub active_group_id: Option<String>,
    /// When true, multi-hop agent-to-agent `@mention` dispatches (`hop_depth > 0`)
    /// must be approved via the Needs You queue before being injected into target panes.
    pub require_chain_approval: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TeamMember {
    pub id: String,
    /// Canonical server identifier (`node_id` preferred, or server slug).
    pub server_id: ServerId,
    pub workspace_id: WorkspaceId,
    /// Exact Pane (`PaneId`) bound to this member. When `Some`, routing and
    /// lifecycle tracking bind directly to this pane rather than the whole workspace.
    pub pane_id: Option<PaneId>,
    /// Optional handle alias for `@mentions` (e.g. `"backend"`, `"gpu-test"`).
    pub alias: String,
    /// Optional role hint (e.g. `"Coder"`, `"Reviewer"`, `"Test Runner"`).
    pub role_label: String,
    pub local_dirty: bool,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MentionTarget {
    All,
    Workspace {
        server_id: ServerId,
        workspace_id: WorkspaceId,
        #[serde(default)]
        label: String,
    },
    Tab {
        server_id: ServerId,
        workspace_id: WorkspaceId,
        tab_id: String,
        #[serde(default)]
        label: String,
    },
    Pane {
        server_id: ServerId,
        pane_id: PaneId,
        #[serde(default)]
        label: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeamMessageAuthor {
    #[default]
    User,
    Member {
        server_id: ServerId,
        pane_id: PaneId,
        #[serde(default)]
        label: String,
    },
    System,
}

/// Agent-to-agent Team hop guard: `Member` posts at or beyond this depth never dispatch.
/// Shared with clients so report posts can fence pre-report daemons (see `post_team_report`).
pub const MAX_TEAM_HOP_DEPTH: u32 = 3;

/// Maximum full dispatch payload size accepted on creation (64 KiB).
pub const MAX_DISPATCH_PAYLOAD_BYTES: usize = 64 * 1024;
/// Maximum payload preview length carried over wire / mirrors / list responses.
pub const MAX_DISPATCH_WIRE_PREVIEW_CHARS: usize = 200;
/// Maximum retained terminal output excerpt size per dispatch (64 KiB tail).
pub const MAX_DISPATCH_EXCERPT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    #[default]
    Queued,
    Sent,
    Running,
    Undelivered,
    Done,
    Failed,
    Cancelled,
}

impl DispatchStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DispatchOrigin {
    TeamMessage {
        #[serde(default)]
        team_id: TeamId,
        #[serde(default)]
        message_id: String,
    },
    Mcp {
        #[serde(default)]
        caller_pane_id: PaneId,
    },
    #[default]
    Cli,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchMode {
    #[default]
    Pty,
    Context,
}

/// Truncate a dispatch payload to at most `MAX_DISPATCH_WIRE_PREVIEW_CHARS` characters
/// for wire replication, mirror storage, and list responses. Full payloads live only on the owner.
pub fn truncate_dispatch_payload_preview(payload: &str) -> String {
    let mut chars = payload.chars();
    let preview: String = chars
        .by_ref()
        .take(MAX_DISPATCH_WIRE_PREVIEW_CHARS)
        .collect();
    if chars.next().is_some() {
        let mut out: String = preview
            .chars()
            .take(MAX_DISPATCH_WIRE_PREVIEW_CHARS.saturating_sub(1))
            .collect();
        out.push('…');
        out
    } else {
        preview
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dispatch {
    pub id: String,
    pub message_id: String,
    pub origin: DispatchOrigin,
    pub mode: DispatchMode,
    pub target: MentionTarget,
    pub resolved_pane_id: PaneId,
    pub resolved_server_id: ServerId,
    pub resolved_addr: String,
    /// Wire-safe preview (<= 200 chars); full payload is stored strictly on the owner daemon.
    pub payload: String,
    pub status: DispatchStatus,
    pub output_excerpt: String,
    pub started_at_ms: i64,
    pub sent_at_ms: Option<i64>,
    pub acked_at_ms: Option<i64>,
    pub last_activity_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    pub deadline_s: Option<u32>,
    pub parent_dispatch_id: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub exit_code: Option<i32>,
    pub no_completion_signal: bool,
    /// Why the target is stuck (e.g. `needs_approval: <tool>`, `waiting_credential`). Set by the
    /// owner while the target pane waits for approval/credentials and cleared once it resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for Dispatch {
    fn default() -> Self {
        Self {
            id: String::new(),
            message_id: String::new(),
            origin: DispatchOrigin::Cli,
            mode: DispatchMode::Pty,
            target: MentionTarget::All,
            resolved_pane_id: String::new(),
            resolved_server_id: String::new(),
            resolved_addr: String::new(),
            payload: String::new(),
            status: DispatchStatus::Queued,
            output_excerpt: String::new(),
            started_at_ms: 0,
            sent_at_ms: None,
            acked_at_ms: None,
            last_activity_ms: None,
            finished_at_ms: None,
            deadline_s: None,
            parent_dispatch_id: None,
            error_code: None,
            error_message: None,
            exit_code: None,
            no_completion_signal: false,
            blocked_reason: None,
            extra: serde_json::Map::new(),
        }
    }
}

impl Dispatch {
    /// Return a wire-safe copy whose `payload` is guaranteed to be truncated to `<= 200` chars.
    pub fn wire_sanitized(&self) -> Self {
        let mut copy = self.clone();
        copy.payload = truncate_dispatch_payload_preview(&self.payload);
        copy
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TeamMessage {
    pub id: String,
    pub team_id: TeamId,
    pub author: TeamMessageAuthor,
    pub body: String,
    pub mentions: Vec<MentionTarget>,
    pub dispatches: Vec<Dispatch>,
    /// Optional parent message ID for agent replies.
    pub reply_to_message_id: Option<String>,
    /// Hop counter for agent-to-agent `@mention` loop prevention.
    pub hop_depth: u32,
    pub created_at_ms: i64,
    /// Post intent. `None` is a legacy post (pre-report peers): `@mentions` may dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<TeamPostIntent>,
    /// Stable pane IDs that received a durable [`TeamReportDelivery`] for this report.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub report_recipients: Vec<PaneId>,
    /// Dispatch (`dsp-*`) this report answers, verified against the sender pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_dispatch_id: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl TeamMessage {
    pub fn is_report(&self) -> bool {
        self.intent.is_some_and(TeamPostIntent::is_report)
    }
}

/// Why a Team post was sent. Reports never reach a terminal; only `Dispatch` may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamPostIntent {
    /// Explicit task dispatch: `@mentions` create PTY dispatches under hop/approval guards.
    Dispatch,
    /// Member report: delivered via durable inbox + hook context, never typed into a PTY.
    Report,
    /// Explicit decision request for the user: goes to Needs You; the answer returns to the
    /// asking pane as a report. Never creates a dispatch.
    Decision,
    /// Unknown future intent from a newer peer; handled as a non-dispatching report.
    #[serde(other)]
    Unknown,
}

impl TeamPostIntent {
    pub fn is_report(self) -> bool {
        !matches!(self, Self::Dispatch)
    }
}

/// Durable per-recipient Team report record, keyed by `(message_id, recipient_pane_id)`.
/// Replicated as the `"team_report"` causal entity; only the recipient's owner may set
/// `delivered_at_ms`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TeamReportDelivery {
    pub message_id: String,
    pub team_id: TeamId,
    pub recipient_pane_id: PaneId,
    /// Canonical owner node of `recipient_pane_id` at creation time.
    pub recipient_server_id: ServerId,
    pub author: TeamMessageAuthor,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_dispatch_id: Option<String>,
    pub created_at_ms: i64,
    /// Set by the recipient owner once the report was handed to the agent. Queuing never
    /// sets it; it is not a "read by the model" acknowledgement.
    pub delivered_at_ms: Option<i64>,
    /// How it was handed over: `"hook_context"` (injected at a turn boundary) or `"inbox"`
    /// (fetched by the agent via `team inbox` / `tmate_team_inbox`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_via: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl TeamReportDelivery {
    pub fn key(&self) -> String {
        team_report_key(&self.message_id, &self.recipient_pane_id)
    }

    pub fn is_pending(&self) -> bool {
        self.delivered_at_ms.is_none()
    }
}

pub fn team_report_key(message_id: &str, recipient_pane_id: &str) -> String {
    format!("{message_id}:{recipient_pane_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_pane_ignores_title_text() {
        let shell = PaneRecord {
            title: "Ask Copilot to fix the Claude tests".into(),
            runtime: RuntimeKind::LoginShell,
            ..Default::default()
        };
        assert!(!shell.is_agent_pane());
        assert_eq!(shell.team_kind(), TeamKind::Shell);
        let detected = PaneRecord {
            detected_agent: Some("Copilot".into()),
            ..shell.clone()
        };
        assert!(detected.is_agent_pane());
        let runtime = PaneRecord {
            runtime: RuntimeKind::ClaudeCode,
            title: "bash".into(),
            ..Default::default()
        };
        assert!(runtime.is_agent_pane());
    }

    #[test]
    fn delegation_task_title_uses_first_line_and_truncates() {
        assert_eq!(delegation_task_title("\n  Fix tests  \nmore"), "Fix tests");
        assert_eq!(delegation_task_title("   "), "");
        let long = "修".repeat(MAX_DELEGATION_TASK_TITLE_CHARS + 5);
        let title = delegation_task_title(&long);
        assert_eq!(title.chars().count(), MAX_DELEGATION_TASK_TITLE_CHARS);
        assert!(title.ends_with('…'));
        let exact = "a".repeat(MAX_DELEGATION_TASK_TITLE_CHARS);
        assert_eq!(delegation_task_title(&exact), exact);
    }

    #[test]
    fn agent_turn_active_defaults_false_and_round_trips_with_unknown_fields() {
        // N-1 owner payload: no `agent_turn_active`, plus a future unknown field.
        let old = r#"{"id":"pane-a","status":"running","future_field":7}"#;
        let pane: PaneRecord = serde_json::from_str(old).unwrap();
        assert!(!pane.agent_turn_active);
        assert!(!pane.is_agent_working());
        assert_eq!(pane.extra.get("future_field"), Some(&serde_json::json!(7)));

        let mut busy = pane.clone();
        busy.agent_turn_active = true;
        let json = serde_json::to_value(&busy).unwrap();
        assert_eq!(json["agent_turn_active"], true);
        assert_eq!(json["future_field"], 7);
        let back: PaneRecord = serde_json::from_value(json).unwrap();
        assert!(back.is_agent_working());
        assert_eq!(back, busy);
    }

    #[test]
    fn clear_stale_agent_turn_only_when_exited_or_agent_gone() {
        let busy = PaneRecord {
            runtime: RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            detected_agent: Some("Copilot".into()),
            agent_turn_active: true,
            ..Default::default()
        };
        let mut live = busy.clone();
        assert!(!live.clear_stale_agent_turn());
        assert!(live.agent_turn_active);

        let mut exited = busy.clone();
        exited.status = PaneStatus::Completed;
        assert!(exited.clear_stale_agent_turn());

        let mut back_to_shell = busy.clone();
        back_to_shell.detected_agent = None;
        assert!(back_to_shell.clear_stale_agent_turn());

        // A leftover tool name is stale too, even when the turn flag is already false.
        let mut stale_tool = busy.clone();
        stale_tool.agent_turn_active = false;
        stale_tool.active_tool = Some("bash".into());
        stale_tool.status = PaneStatus::Failed;
        assert!(stale_tool.clear_stale_agent_turn());
        assert!(stale_tool.active_tool.is_none());

        // Dedicated agent runtimes keep the flag while the pane is live.
        let mut agent_pane = busy;
        agent_pane.runtime = RuntimeKind::CopilotCli;
        agent_pane.detected_agent = None;
        assert!(!agent_pane.clear_stale_agent_turn());
    }

    #[test]
    fn pane_status_is_live_matches_interactive_states() {
        let all = [
            PaneStatus::Starting,
            PaneStatus::Running,
            PaneStatus::Idle,
            PaneStatus::NeedsApproval,
            PaneStatus::WaitingCredential,
            PaneStatus::Completed,
            PaneStatus::Failed,
            PaneStatus::UnknownOffline,
        ];
        for status in all {
            let expected = match status {
                PaneStatus::Starting
                | PaneStatus::Running
                | PaneStatus::Idle
                | PaneStatus::NeedsApproval
                | PaneStatus::WaitingCredential => true,
                PaneStatus::Completed | PaneStatus::Failed | PaneStatus::UnknownOffline => false,
            };
            assert_eq!(
                status.is_live(),
                expected,
                "unexpected is_live for {status:?}"
            );
        }
    }

    #[test]
    fn no_adhoc_pane_status_running_starting_liveness_outside_domain() {
        // Static regression guard: pane liveness must go through `PaneStatus::is_live()`
        // defined in `crates/domain` rather than ad-hoc `Running | Starting` patterns that
        // silently treat `Idle` / `NeedsApproval` / `WaitingCredential` panes as dead.
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("crates/domain must live two levels under workspace root");

        fn collect_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if matches!(name, "target" | ".git") {
                        continue;
                    }
                    collect_rs(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }

        let domain_dir = repo_root.join("crates").join("domain");
        let mut files = Vec::new();
        collect_rs(&repo_root.join("apps"), &mut files);
        collect_rs(&repo_root.join("crates"), &mut files);

        let forbidden = [
            "PaneStatus::Running|PaneStatus::Starting",
            "PaneStatus::Starting|PaneStatus::Running",
            "PaneStatus::Running|tmate_domain::PaneStatus::Starting",
            "PaneStatus::Starting|tmate_domain::PaneStatus::Running",
        ];
        let mut offenders = Vec::new();
        for file in files {
            if file.starts_with(&domain_dir) {
                continue;
            }
            let Ok(src) = std::fs::read_to_string(&file) else {
                continue;
            };
            let compact: String = src.chars().filter(|c| !c.is_whitespace()).collect();
            for pat in forbidden {
                if compact.contains(pat) {
                    let rel = file.strip_prefix(repo_root).unwrap_or(&file);
                    offenders.push(format!("{} (matched `{pat}`)", rel.display()));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "Found ad-hoc PaneStatus::Running | PaneStatus::Starting liveness check(s) outside crates/domain; use `status.is_live()` instead:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn parse_dotenv_handles_comments_export_and_quotes() {
        let raw = r#"
# Proxy settings
HTTP_PROXY=http://127.0.0.1:7890 # inline comment
export OPENAI_BASE_URL="https://api.example.com/v1"
SINGLE='raw $VALUE with spaces'
INVALID-KEY=ignored
EMPTY=
"#;
        let parsed = parse_dotenv(raw);
        assert_eq!(
            parsed.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            parsed.get("OPENAI_BASE_URL").map(String::as_str),
            Some("https://api.example.com/v1")
        );
        assert_eq!(
            parsed.get("SINGLE").map(String::as_str),
            Some("raw $VALUE with spaces")
        );
        assert_eq!(parsed.get("EMPTY").map(String::as_str), Some(""));
        assert!(!parsed.contains_key("INVALID-KEY"));
        assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn path_alias_env_var_name_normalizes_symbols() {
        let alias = PathAlias {
            name: "hf-models.v2".into(),
            local_path: "/mnt/nvme/models".into(),
            read_only: true,
            description: "Local weights".into(),
            ..Default::default()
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

    #[test]
    fn dotenv_effective_vars_layers_server_overrides_and_respects_disable() {
        let mut cfg = DotenvConfig {
            enabled: true,
            disabled_servers: vec!["gpu-off".into()],
            raw_dotenv: "HTTP_PROXY=http://127.0.0.1:7890\nSHARED=1\nTOKEN=abc\n".into(),
            server_overrides: BTreeMap::from([(
                "bmg-dev".into(),
                "HTTP_PROXY=http://10.0.0.2:7890\nCUDA_VISIBLE_DEVICES=0\n".into(),
            )]),
            server_disabled_keys: BTreeMap::from([("bmg-dev".into(), vec!["TOKEN".into()])]),
            generation: 1,
        };
        let local_vars = cfg.effective_vars_for("local");
        assert_eq!(
            local_vars.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(local_vars.get("SHARED").map(String::as_str), Some("1"));
        assert_eq!(local_vars.get("TOKEN").map(String::as_str), Some("abc"));
        assert!(!local_vars.contains_key("CUDA_VISIBLE_DEVICES"));

        let bmg_vars = cfg.effective_vars_for("bmg-dev");
        assert_eq!(
            bmg_vars.get("HTTP_PROXY").map(String::as_str),
            Some("http://10.0.0.2:7890")
        );
        assert_eq!(bmg_vars.get("SHARED").map(String::as_str), Some("1"));
        assert!(!bmg_vars.contains_key("TOKEN"));
        assert_eq!(
            bmg_vars.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
            Some("0")
        );

        assert!(cfg.effective_vars_for("gpu-off").is_empty());

        let formatted = format_dotenv(&bmg_vars);
        assert_eq!(parse_dotenv(&formatted), bmg_vars);

        cfg.enabled = false;
        assert!(cfg.effective_vars_for("bmg-dev").is_empty());
    }

    #[test]
    fn target_addr_roundtrip_and_validation() {
        let cases = [
            ("bmg-dev", TargetAddr::server("bmg-dev")),
            ("bmg-dev/w1", TargetAddr::workspace("bmg-dev", 1)),
            ("bmg-dev/w1/t2", TargetAddr::tab("bmg-dev", 1, 2)),
            ("bmg-dev/w1/t2/p3", TargetAddr::pane("bmg-dev", 1, 2, 3)),
        ];
        for (raw, expected) in cases {
            let parsed: TargetAddr = raw.parse().unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), raw);
        }
        // server_id is canonical lowercase.
        assert_eq!(
            "BMG-Dev/w1/t2/p3"
                .parse::<TargetAddr>()
                .unwrap()
                .to_string(),
            "bmg-dev/w1/t2/p3"
        );
        // display_addr omits /p1 when unsplit and preserves /pZ when split.
        let unsplit = PaneRecord {
            server_id: "DVT02".to_string(),
            workspace_num: 1,
            tab_num: 2,
            pane_num: 1,
            ..Default::default()
        };
        assert_eq!(unsplit.display_addr(false).to_string(), "dvt02/w1/t2");
        assert_eq!(unsplit.display_addr(true).to_string(), "dvt02/w1/t2/p1");
        for bad in ["", "a/w0", "a/t1", "a/w1/p1", "a/w1/t2/p3/x4", "a b/w1"] {
            assert!(bad.parse::<TargetAddr>().is_err(), "expected err for {bad}");
        }
    }

    #[test]
    fn local_server_slug_and_dual_identity_address_matching() {
        assert_eq!(default_local_server_slug("MAJIAN-PC"), "majian-pc");
        assert_eq!(default_local_server_slug("devbox.corp.internal"), "devbox");
        assert_eq!(default_local_server_slug("  My Work PC! "), "my-work-pc");
        assert_eq!(default_local_server_slug("   "), "local");

        let servers = vec![
            ServerRecord {
                id: "local".to_string(),
                node_id: Some("node-2232e8d7d1ae".to_string()),
                ..Default::default()
            },
            ServerRecord {
                id: "bmg-dev".to_string(),
                node_id: Some("node-remote9988".to_string()),
                ..Default::default()
            },
        ];

        // Local record stored as "local" or "node-2232e8d7d1ae" matches slug, "local", and node-id.
        for stored in ["local", "node-2232e8d7d1ae", "majian-pc"] {
            for target in ["majian-pc", "MAJIAN-PC", "local", "node-2232e8d7d1ae"] {
                assert!(
                    server_id_matches_target(
                        stored,
                        target,
                        "majian-pc",
                        "node-2232e8d7d1ae",
                        &servers
                    ),
                    "expected stored='{stored}' to match target='{target}'"
                );
            }
            assert!(!server_id_matches_target(
                stored,
                "bmg-dev",
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ));
        }

        // Remote server matches by both slug and node-id.
        assert!(server_id_matches_target(
            "bmg-dev",
            "node-remote9988",
            "majian-pc",
            "node-2232e8d7d1ae",
            &servers
        ));
        assert!(server_id_matches_target(
            "node-remote9988",
            "bmg-dev",
            "majian-pc",
            "node-2232e8d7d1ae",
            &servers
        ));

        // Display server ID maps local/"node-…" to readable slug and remote node-id to remote id.
        assert_eq!(
            format_display_server_id("local", "majian-pc", "node-2232e8d7d1ae", &servers),
            "majian-pc"
        );
        assert_eq!(
            format_display_server_id(
                "node-2232e8d7d1ae",
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "majian-pc"
        );
        assert_eq!(
            format_display_server_id(
                "node-remote9988",
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "bmg-dev"
        );

        let local_pane = PaneRecord {
            server_id: "node-2232e8d7d1ae".to_string(),
            workspace_num: 2,
            tab_num: 1,
            pane_num: 1,
            ..Default::default()
        };
        let srv = format_display_server_id(
            &local_pane.server_id,
            "majian-pc",
            "node-2232e8d7d1ae",
            &servers,
        );
        assert_eq!(
            local_pane.display_addr_with_server(&srv, false).to_string(),
            "majian-pc/w2/t1"
        );
        assert_eq!(
            local_pane.display_addr_with_server(&srv, true).to_string(),
            "majian-pc/w2/t1/p1"
        );

        // Neither helper may ever leak raw `node-*` IDs to user-facing strings.
        assert_eq!(
            format_display_server_id(
                "node-unknown999",
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "remote"
        );
        assert_eq!(
            format_display_server_name(
                "node-unknown999",
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "remote"
        );

        let servers_with_slug = vec![
            ServerRecord {
                id: "local".to_string(),
                node_id: Some("node-2232e8d7d1ae".to_string()),
                ..Default::default()
            },
            ServerRecord {
                id: "node-rawpeer123".to_string(),
                server_slug: Some("lab-a100".to_string()),
                server_slug_claimed: true,
                display_name: "lab-a100".to_string(),
                node_id: Some("node-rawpeer123".to_string()),
                ..Default::default()
            },
        ];
        assert_eq!(
            format_display_server_id(
                "node-rawpeer123",
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers_with_slug
            ),
            "lab-a100"
        );
        assert_eq!(
            format_display_server_name(
                "node-rawpeer123",
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers_with_slug
            ),
            "lab-a100"
        );

        // Single-representation consistency: a peer linked to local SSH alias `bmg-dev` whose
        // canonical `server_slug` is `jf-bmg-01` renders as `jf-bmg-01` everywhere while
        // accepting both `bmg-dev` (SSH alias) and `jf-bmg-01` (canonical name) as inputs.
        let cross_perspective = vec![
            ServerRecord {
                id: "local".to_string(),
                node_id: Some("node-local".to_string()),
                ..Default::default()
            },
            ServerRecord {
                id: "bmg-dev".to_string(),
                node_id: Some("node-bmg".to_string()),
                server_slug: Some("jf-bmg-01".to_string()),
                server_slug_claimed: true,
                display_name: "jf-bmg-01".to_string(),
                ..Default::default()
            },
        ];
        for input in ["bmg-dev", "jf-bmg-01", "node-bmg"] {
            assert_eq!(
                format_display_server_id(input, "majian-pc", "node-local", &cross_perspective),
                "jf-bmg-01"
            );
            assert_eq!(
                format_display_server_name(input, "majian-pc", "node-local", &cross_perspective),
                "jf-bmg-01"
            );
        }
        assert!(server_id_matches_target(
            "bmg-dev",
            "jf-bmg-01",
            "majian-pc",
            "node-local",
            &cross_perspective
        ));
        assert!(server_id_matches_target(
            "jf-bmg-01",
            "bmg-dev",
            "majian-pc",
            "node-local",
            &cross_perspective
        ));
    }

    #[test]
    fn server_name_validation_rejects_reserved_and_invalid_and_allocates_unique_suffixes() {
        for ok in ["gpu-01", "lab.a100_2", "bmg", "w1a", "t-1", "p_2"] {
            assert_eq!(validate_server_name(ok), Ok(ok.to_string()));
        }
        assert_eq!(validate_server_name(""), Err(ServerNameError::Empty));
        assert_eq!(validate_server_name("   "), Err(ServerNameError::Empty));
        for bad_chars in ["GPU-01", "my box", "a/b", "lab@1", "主机"] {
            assert_eq!(
                validate_server_name(bad_chars),
                Err(ServerNameError::InvalidChars),
                "expected InvalidChars for {bad_chars}"
            );
        }
        for reserved in [
            "local", "w1", "w12", "t1", "t0", "p1", "p99", "node-abc", ".", "..",
        ] {
            assert_eq!(
                validate_server_name(reserved),
                Err(ServerNameError::Reserved),
                "expected Reserved for {reserved}"
            );
        }

        // Uniqueness allocation appends -2, -3, ... and avoids reserved names.
        assert_eq!(allocate_unique_server_name("gpu", []), "gpu");
        assert_eq!(allocate_unique_server_name("gpu", ["gpu"]), "gpu-2");
        assert_eq!(
            allocate_unique_server_name("gpu", ["gpu", "gpu-2"]),
            "gpu-3"
        );
        assert_eq!(allocate_unique_server_name("local", []), "server");
        assert_eq!(allocate_unique_server_name("w1", ["server"]), "server-2");
    }

    #[test]
    fn compute_workspace_auto_name_handles_linux_and_windows_paths() {
        // Linux paths
        assert_eq!(
            compute_workspace_auto_name("/home/majian", Some("/home/majian"), false),
            "~"
        );
        assert_eq!(
            compute_workspace_auto_name("/home/majian/", Some("/home/majian/"), false),
            "~"
        );
        assert_eq!(
            compute_workspace_auto_name("/home/majian/code/teammate/", Some("/home/majian"), false),
            "teammate"
        );
        assert_eq!(
            compute_workspace_auto_name("/", Some("/home/majian"), false),
            "/"
        );
        assert_eq!(
            compute_workspace_auto_name("///", Some("/home/majian"), false),
            "/"
        );
        assert_eq!(
            compute_workspace_auto_name("", Some("/home/majian"), false),
            "~"
        );
        assert_eq!(
            compute_workspace_auto_name("~", Some("/home/majian"), false),
            "~"
        );

        // Windows paths (including case-insensitive home, mixed separators, drive root, UNC)
        assert_eq!(
            compute_workspace_auto_name(r"C:\Users\majian", Some(r"c:\users\majian\"), true),
            "~"
        );
        assert_eq!(
            compute_workspace_auto_name(r"C:/Users/majian/", Some(r"C:\Users\majian"), true),
            "~"
        );
        assert_eq!(
            compute_workspace_auto_name(r"C:\Users\majian\code\", Some(r"C:\Users\majian"), true),
            "code"
        );
        assert_eq!(
            compute_workspace_auto_name(r"C:/Users/majian/code", Some(r"C:\Users\majian"), true),
            "code"
        );
        assert_eq!(
            compute_workspace_auto_name(r"C:\", Some(r"C:\Users\majian"), true),
            r"C:\"
        );
        assert_eq!(
            compute_workspace_auto_name("C:/", Some(r"C:\Users\majian"), true),
            r"C:\"
        );
        assert_eq!(
            compute_workspace_auto_name("D:", Some(r"C:\Users\majian"), true),
            r"D:\"
        );
        assert_eq!(
            compute_workspace_auto_name(r"\\filesrv\share", Some(r"C:\Users\majian"), true),
            "share"
        );
        assert_eq!(
            compute_workspace_auto_name(
                r"\\filesrv\share\project\",
                Some(r"C:\Users\majian"),
                true
            ),
            "project"
        );
        // Cross-OS fallback on Linux (no home_dir): Windows path still splits on `\`.
        assert_eq!(
            compute_workspace_auto_name(r"C:\Users\majian\code", None, true),
            "code"
        );
    }

    fn assert_unknown_fields_roundtrip_val<T>(sample: &T)
    where
        T: Serialize + for<'de> Deserialize<'de>,
    {
        // 1. Sample instance has empty `extra` and emits no unexpected keys.
        let mut base = serde_json::to_value(sample).expect("serialize sample");
        let obj = base
            .as_object_mut()
            .expect("L3 struct must serialize as JSON object");
        assert!(
            !obj.contains_key("extra"),
            "extra must be flattened, never serialized as a literal `extra` key"
        );

        // 2. Inject unknown scalar + nested object fields and verify lossless roundtrip.
        obj.insert(
            "future_scalar_v2".into(),
            serde_json::json!("hello-from-v0.5"),
        );
        obj.insert(
            "future_nested_v2".into(),
            serde_json::json!({ "flag": true, "scores": [1, 2, 3] }),
        );
        let parsed: T = serde_json::from_value(base).expect("deserialize with unknown fields");
        let reserialized = serde_json::to_value(&parsed).expect("reserialize with unknown fields");
        let out = reserialized.as_object().expect("reserialized object");
        assert_eq!(
            out.get("future_scalar_v2"),
            Some(&serde_json::json!("hello-from-v0.5")),
            "unknown scalar field lost for {}",
            std::any::type_name::<T>()
        );
        assert_eq!(
            out.get("future_nested_v2"),
            Some(&serde_json::json!({ "flag": true, "scores": [1, 2, 3] })),
            "unknown nested field lost for {}",
            std::any::type_name::<T>()
        );
    }

    fn assert_unknown_fields_roundtrip<T>()
    where
        T: Default + Serialize + for<'de> Deserialize<'de>,
    {
        assert_unknown_fields_roundtrip_val(&T::default());
    }

    #[test]
    fn l3_all_20_structs_preserve_unknown_fields_on_roundtrip() {
        // 10 top-level L3 replicated/persisted records
        assert_unknown_fields_roundtrip::<ServerRecord>();
        assert_unknown_fields_roundtrip::<ServerTombstone>();
        assert_unknown_fields_roundtrip::<WorkspaceRecord>();
        assert_unknown_fields_roundtrip::<PaneRecord>();
        assert_unknown_fields_roundtrip::<BotRule>();
        assert_unknown_fields_roundtrip::<ApprovalItem>();
        assert_unknown_fields_roundtrip::<Team>();
        assert_unknown_fields_roundtrip::<TeamMessage>();
        assert_unknown_fields_roundtrip::<Dispatch>();

        // 10 nested / envelope L3 structs
        assert_unknown_fields_roundtrip::<ServerCapabilities>();
        assert_unknown_fields_roundtrip::<ToolProbe>();
        assert_unknown_fields_roundtrip::<GpuInfo>();
        assert_unknown_fields_roundtrip::<PathAlias>();
        assert_unknown_fields_roundtrip::<LocalVenv>();
        assert_unknown_fields_roundtrip::<SshEndpoint>();
        assert_unknown_fields_roundtrip::<RepoMember>();
        assert_unknown_fields_roundtrip::<TabLayout>();
        assert_unknown_fields_roundtrip::<TeamMember>();
        let sample_ev = CausalEvent {
            origin_node_id: "node-a".into(),
            origin_seq: 1,
            hlc: HlcTimestamp {
                wall_ms: 1,
                logical: 0,
                node_id: "node-a".into(),
            },
            entity_type: "workspace".into(),
            entity_id: "ws-1".into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        assert_unknown_fields_roundtrip_val(&sample_ev);

        // Edge case 1: WorkspaceRecord combines #[serde(flatten)] with serde_int_key_map on tab_layouts.
        let ws_json = serde_json::json!({
            "id": "ws-edge",
            "name": "edge",
            "primary_server_id": "node-a",
            "root_path": "/work/edge",
            "tab_layouts": {
                "1": {
                    "root": { "kind": "leaf", "pane_id": "pane-1" },
                    "revision": 3,
                    "updated_at": "2026-04-01T00:00:00Z",
                    "future_layout_hint": "tiled-v2"
                }
            },
            "future_ws_flag": 42
        });
        let ws: WorkspaceRecord = serde_json::from_value(ws_json).expect("deserialize ws edge");
        assert_eq!(ws.tab_layouts.len(), 1);
        assert_eq!(
            ws.tab_layouts[&1].extra.get("future_layout_hint"),
            Some(&serde_json::json!("tiled-v2"))
        );
        assert_eq!(ws.extra.get("future_ws_flag"), Some(&serde_json::json!(42)));
        let ws_back = serde_json::to_value(&ws).expect("reserialize ws edge");
        assert_eq!(
            ws_back["tab_layouts"]["1"]["future_layout_hint"],
            "tiled-v2"
        );
        assert_eq!(ws_back["future_ws_flag"], 42);

        // Edge case 2: PaneRecord combines #[serde(flatten)] with deserialize_null_default on workspace_id.
        let pane_json = serde_json::json!({
            "id": "pane-edge",
            "workspace_id": null,
            "server_id": "node-a",
            "future_pane_tag": { "tier": "gpu" }
        });
        let pane: PaneRecord = serde_json::from_value(pane_json).expect("deserialize pane edge");
        assert_eq!(pane.workspace_id, "");
        assert_eq!(
            pane.extra.get("future_pane_tag"),
            Some(&serde_json::json!({ "tier": "gpu" }))
        );
        let pane_back = serde_json::to_value(&pane).expect("reserialize pane edge");
        assert_eq!(pane_back["future_pane_tag"]["tier"], "gpu");
    }

    #[test]
    fn l3_structs_static_guard_all_carry_serde_flatten_extra() {
        // Compile-time check: every L3 struct exposes `pub extra: serde_json::Map<String, serde_json::Value>`.
        fn has_extra_map(_: &serde_json::Map<String, serde_json::Value>) {}
        has_extra_map(&ServerRecord::default().extra);
        has_extra_map(&ServerTombstone::default().extra);
        has_extra_map(&WorkspaceRecord::default().extra);
        has_extra_map(&PaneRecord::default().extra);
        has_extra_map(&BotRule::default().extra);
        has_extra_map(&ApprovalItem::default().extra);
        has_extra_map(&Team::default().extra);
        has_extra_map(&TeamMessage::default().extra);
        has_extra_map(&Dispatch::default().extra);
        has_extra_map(&ServerCapabilities::default().extra);
        has_extra_map(&ToolProbe::default().extra);
        has_extra_map(&GpuInfo::default().extra);
        has_extra_map(&PathAlias::default().extra);
        has_extra_map(&LocalVenv::default().extra);
        has_extra_map(&SshEndpoint::default().extra);
        has_extra_map(&RepoMember::default().extra);
        has_extra_map(&TabLayout::default().extra);
        has_extra_map(&TeamMember::default().extra);
        has_extra_map(&PaneSpawn::default().extra);
        has_extra_map(&TodoItem::default().extra);
        let ev = CausalEvent {
            origin_node_id: String::new(),
            origin_seq: 0,
            hlc: HlcTimestamp {
                wall_ms: 0,
                logical: 0,
                node_id: String::new(),
            },
            entity_type: String::new(),
            entity_id: String::new(),
            payload_json: String::new(),
            extra: Default::default(),
        };
        has_extra_map(&ev.extra);

        // Source-level check: each of the 20 structs annotates `extra` with flatten + default + skip_serializing_if.
        let combined = format!(
            "{}\n{}\n{}",
            include_str!("lib.rs"),
            include_str!("layout.rs"),
            include_str!("todo.rs")
        )
        .replace("\r\n", "\n");
        let expected_structs = [
            "ServerRecord",
            "ServerTombstone",
            "WorkspaceRecord",
            "PaneRecord",
            "BotRule",
            "ApprovalItem",
            "Team",
            "TeamMessage",
            "Dispatch",
            "ServerCapabilities",
            "ToolProbe",
            "GpuInfo",
            "PathAlias",
            "LocalVenv",
            "SshEndpoint",
            "RepoMember",
            "TabLayout",
            "TeamMember",
            "CausalEvent",
            "TodoItem",
        ];
        for name in expected_structs {
            let marker = format!("pub struct {name} {{");
            let start = combined
                .find(&marker)
                .unwrap_or_else(|| panic!("missing struct definition for {name}"));
            let rest = &combined[start..];
            let end = rest
                .find("\n}")
                .unwrap_or_else(|| panic!("unterminated struct definition for {name}"));
            let body = &rest[..end];
            assert!(
                body.contains(
                    r#"#[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]"#
                ) && body.contains("pub extra: serde_json::Map<String, serde_json::Value>"),
                "L3 struct {name} must carry #[serde(flatten, default, skip_serializing_if = \"serde_json::Map::is_empty\")] pub extra"
            );
        }
    }
}
