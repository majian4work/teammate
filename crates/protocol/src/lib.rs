//! Versioned wire protocols for Teammate (Three-Layer Architecture):
//! - **L0 (`l0`)**: Bootstrap / Upgrade plane (long compatibility window: `>= 12 months` / `>= 2 minor releases`).
//! - **L1 (`control`)**: Full management control plane (`ClientEnvelope` / `ClientRequest` / `ClientResponse`).
//! - **L2 (`data`)**: Data plane (PTY streams, events, Mesh sync, file/diff transfer).

pub mod l0;
pub use l0::*;
pub mod ssh_contract;

/// L1 Full Control Plane re-exports (management RPCs governed by `PROTOCOL_VERSION`).
pub mod control {
    pub use crate::{
        AgentDiagnosticsSnapshot, AgentHookEvent, AgentHookEventKind, BootstrapPlanSummary,
        ClientEnvelope, ClientRequest, ClientResponse, CompatibilityState, CredentialCatalogView,
        DaemonStatus, DevContainerInfoView, HandoffReport, IncompatibleEntitiesReport,
        IncompatiblePeerInfo, IncompatibleRunnerInfo, MemoryConfigView, MeshSyncReport,
        NodeUpgradeOutcome, RemoteBootstrapOutcome, RemoteSshProbeResult, SelfEvolveLaunchView,
        SelfEvolvePlanView, UpdateCheckReport, UpdateSource,
    };
}

/// L2 Data Plane re-exports (PTY streams, live events, Mesh sync, file/diff transfer).
pub mod data {
    pub use crate::{
        DaemonEvent, MeshFrame, RepoDiffFile, RunnerRequest, RunnerResponse, TerminalChunk,
        WorkspaceFileContent, WorkspaceFileEntry,
    };
}

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use tmate_domain::{
    ApprovalId, ApprovalItem, AuditEntry, BotRule, BotRuleId, BotRun, CausalEvent, Dispatch,
    DispatchMode, DispatchOrigin, DispatchStatus, DynamicCredentialKind, DynamicCredentialState,
    HindsightConfig, LocalVenv, MemoryEntry, MemoryKind, MentionTarget, NodeId, PaneId, PaneRecord,
    PathAlias, PrRecord, RuntimeKind, ServerCapabilities, ServerId, ServerRecord, Team, TeamId,
    TeamMember, TeamMessage, TeamMessageAuthor, VersionVector, WorkspaceId, WorkspaceRecord,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const L1_VERSION: u32 = 1;
pub const L1_MIN_COMPAT_VERSION: u32 = 1;
pub const L2_VERSION: u32 = 1;
pub const L2_MIN_COMPAT_VERSION: u32 = 1;
pub const L3_VERSION: u32 = 1;
pub const L3_MIN_COMPAT_VERSION: u32 = 1;

pub const PROTOCOL_VERSION: u32 = L1_VERSION;
pub const MIN_COMPAT_PROTOCOL_VERSION: u32 = L1_MIN_COMPAT_VERSION;
pub const MIN_COMPAT_VERSION: &str = "0.4.0";
/// Hard cap on a single wire frame (16 MiB) to bound memory usage.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("frame too large: {0} bytes (max {MAX_FRAME_BYTES})")]
    FrameTooLarge(usize),
    #[error(
        "protocol version mismatch: peer={peer}, supported={MIN_COMPAT_PROTOCOL_VERSION}..={PROTOCOL_VERSION} (peer needs upgrade to {MIN_COMPAT_VERSION})"
    )]
    VersionMismatch { peer: u32 },
    #[error("unexpected EOF while reading frame")]
    Eof,
}

pub fn is_compatible_version(peer: u32) -> bool {
    (MIN_COMPAT_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&peer)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityState {
    /// Exact same protocol & app version (or peer is newer within the supported window).
    Matched,
    /// Protocol compatible (`N` / `N-1`), older app version -> eligible for rolling auto-upgrade.
    CompatibleUpgradeAvailable,
    /// Protocol incompatible -> must be isolated & hidden from main views.
    Incompatible,
}

/// Parse leading `major.minor.patch` numeric tuple from a version string (e.g. `"v0.2.5+dev"`).
pub fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+', ' ']).next().unwrap_or("").trim();
    if core.is_empty() {
        return None;
    }
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

/// Compare two version strings by their `(major, minor, patch)` tuple.
pub fn compare_semver_version(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    Some(parse_semver_tuple(a)?.cmp(&parse_semver_tuple(b)?))
}

/// Classify a peer or runner against our protocol compatibility window and local app version.
pub fn classify_compatibility(
    peer_protocol: u32,
    peer_min_protocol: Option<u32>,
    local_app_version: &str,
    peer_app_version: &str,
) -> CompatibilityState {
    if !is_compatible_version(peer_protocol) {
        return CompatibilityState::Incompatible;
    }
    if let Some(peer_min) = peer_min_protocol
        && peer_min > 0
        && peer_min > PROTOCOL_VERSION
    {
        return CompatibilityState::Incompatible;
    }
    if let Some(std::cmp::Ordering::Less) =
        compare_semver_version(peer_app_version, local_app_version)
    {
        return CompatibilityState::CompatibleUpgradeAvailable;
    }
    CompatibilityState::Matched
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IncompatiblePeerInfo {
    pub node_id: NodeId,
    pub server_id: ServerId,
    pub display_name: String,
    pub mesh_addr: String,
    pub protocol_version: u32,
    pub min_supported_protocol: u32,
    pub app_version: String,
    pub reason: String,
    pub detected_at_ms: i64,
    /// True when the peer omitted `epoch` or advertised an unsupported epoch (Foreign: SSH reinstall only).
    #[serde(default)]
    pub foreign: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IncompatibleRunnerInfo {
    pub runner_id: String,
    pub pane_id: PaneId,
    pub pid: u32,
    pub endpoint: String,
    pub protocol_version: u32,
    pub app_version: String,
    pub reason: String,
    pub detected_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IncompatibleEntitiesReport {
    pub peers: Vec<IncompatiblePeerInfo>,
    pub runners: Vec<IncompatibleRunnerInfo>,
    pub ignore_incompatible: bool,
    pub local_protocol_version: u32,
    pub min_supported_protocol: u32,
    pub local_app_version: String,
}

impl IncompatibleEntitiesReport {
    pub fn total_count(&self) -> usize {
        self.peers.len() + self.runners.len()
    }
}

/// Write a 4-byte big-endian length-prefixed JSON frame.
pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload.len()));
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a raw 4-byte big-endian length-prefixed frame payload (outer L0/L1/L2 transport).
pub async fn read_raw_frame<R>(reader: &mut R) -> Result<Vec<u8>, ProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(ProtocolError::Eof),
        Err(e) => return Err(ProtocolError::Io(e)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

/// Read a 4-byte big-endian length-prefixed JSON frame.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, ProtocolError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let payload = read_raw_frame(reader).await?;
    Ok(serde_json::from_slice(&payload)?)
}

// ============================================================================
// 1. Client <-> Local `tmated` IPC Protocol
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientEnvelope {
    pub protocol_version: u32,
    pub request_id: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    pub request: ClientRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientRequest {
    GetStatus,
    ListServers,
    AddCustomServer {
        id: String,
        display_name: String,
        hostname: String,
        user: Option<String>,
        port: Option<u16>,
        identity_file: Option<String>,
        default_workspace_root: Option<String>,
        #[serde(default)]
        verify_ssh: bool,
    },
    RemoveServer {
        server_id: ServerId,
    },
    /// Gracefully tear down the target node: terminate all local runner/inline panes,
    /// purge local workspace/pane state, and exit `tmated` after replying `Ok`.
    TeardownNode,
    SetServerAliases {
        server_id: ServerId,
        path_aliases: Vec<PathAlias>,
        local_venvs: Vec<LocalVenv>,
    },
    ProbeLocalServer,
    ProbeRemoteSsh {
        server_id: ServerId,
    },
    BuildBootstrapPlan {
        server_id: ServerId,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
    },
    ExecuteRemoteBootstrap {
        server_id: ServerId,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
        /// Optional SSH target host override used when delegated over Mesh L3 to a same-platform
        /// peer that may not have `server_id` in its own SSH config.
        #[serde(default)]
        target_host: Option<String>,
        #[serde(default)]
        target_user: Option<String>,
        #[serde(default)]
        target_port: Option<u16>,
        /// Set to `true` when forwarded from another peer to prevent recursive delegation loops.
        #[serde(default)]
        delegated: bool,
        /// Initiator's advertised Mesh address so a delegated peer can instruct the reinstalled
        /// target to join the initiator directly using `initiator_join_token`.
        #[serde(default)]
        initiator_mesh_addr: Option<String>,
        /// One-time join token issued by the initiator (bound to `server_id` in initiator memory)
        /// so the target pairs directly with the initiator without changing the Mesh trust model.
        #[serde(default)]
        initiator_join_token: Option<String>,
    },
    /// Push local compiled binaries (`tmated`, `tmate-runner`, `tmate`) over SCP,
    /// start remote `tmated`, and join it to this Mesh (for dev/air-gapped workflows).
    PushLocalBootstrap {
        server_id: ServerId,
    },
    /// Check GitHub Releases latest version (cached unless `force_refresh` is true) and
    /// inspect whether a newer local developer build exists on this machine.
    CheckUpdates {
        #[serde(default)]
        force_refresh: bool,
    },
    ListWorkspaces,
    ScanWorkspace {
        server_id: ServerId,
        root_path: String,
        name: Option<String>,
    },
    SetWorkspaceAutoCheckpoint {
        workspace_id: WorkspaceId,
        enabled: bool,
    },
    ListWorkspaceFiles {
        working_dir: String,
        #[serde(default)]
        server_id: Option<ServerId>,
        #[serde(default)]
        subpath: Option<String>,
        #[serde(default)]
        max_entries: Option<usize>,
    },
    /// Register or renew a non-recursive filesystem watch on a workspace directory (FU54).
    WatchWorkspaceFiles {
        workspace_id: WorkspaceId,
        #[serde(default)]
        working_dir: String,
        #[serde(default)]
        server_id: Option<ServerId>,
        #[serde(default)]
        rel_dir: String,
        #[serde(default)]
        viewer_id: String,
        #[serde(default)]
        viewer_node_id: Option<NodeId>,
        #[serde(default)]
        lease_secs: Option<u64>,
    },
    /// Release a viewer's filesystem watch on a workspace directory (FU54).
    UnwatchWorkspaceFiles {
        #[serde(default)]
        workspace_id: WorkspaceId,
        #[serde(default)]
        server_id: Option<ServerId>,
        #[serde(default)]
        rel_dir: String,
        #[serde(default)]
        viewer_id: String,
        #[serde(default)]
        viewer_node_id: Option<NodeId>,
    },
    ReadWorkspaceFile {
        working_dir: String,
        #[serde(default)]
        server_id: Option<ServerId>,
        relative_path: String,
    },
    GetWorkspaceDiff {
        working_dir: String,
        #[serde(default)]
        server_id: Option<ServerId>,
    },
    InspectDevContainer {
        working_dir: String,
        #[serde(default)]
        server_id: Option<ServerId>,
    },
    ListPanes,
    CreatePane {
        server_id: ServerId,
        working_dir: String,
        workspace_name: Option<String>,
        title: Option<String>,
        runtime: RuntimeKind,
        use_devcontainer: bool,
        aliases: Vec<String>,
        venv: Option<String>,
        #[serde(default)]
        extra_args: Vec<String>,
        #[serde(default)]
        workspace_id: Option<WorkspaceId>,
        #[serde(default)]
        tab_num: Option<u32>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
    },
    StopPane {
        pane_id: PaneId,
    },
    ReadTerminal {
        pane_id: PaneId,
        since_offset: u64,
        /// Optional server-side long-poll wait budget in milliseconds (capped at 1000ms).
        /// When set, the owning `tmated` returns immediately once PTY bytes arrive, giving
        /// push-like remote terminal latency without polling empty buffers over the network.
        #[serde(default)]
        wait_ms: Option<u64>,
    },
    WriteTerminal {
        pane_id: PaneId,
        data: Vec<u8>,
    },
    ResizeTerminal {
        pane_id: PaneId,
        cols: u16,
        rows: u16,
    },
    /// Paginated read of runner-authoritative terminal scrollback history (newest-first bounded
    /// by absolute `before_seq`; oldest-to-newest order inside the returned page).
    ReadTerminalHistory {
        pane_id: PaneId,
        /// Exclusive upper bound using the runner's absolute monotonic line `seq`
        /// (`evicted_lines + index`). Omit to read the newest page.
        #[serde(default)]
        before_seq: Option<u64>,
        limit: u32,
        #[serde(default)]
        generation: Option<u64>,
    },
    /// Full-scrollback search executed on the pane's owning runner (excludes alternate screen).
    SearchTerminalHistory {
        pane_id: PaneId,
        query: String,
        #[serde(default)]
        case_sensitive: bool,
        #[serde(default)]
        max_matches: Option<u32>,
    },
    /// Update `terminal.scrollback_lines` (1,000–100,000), persist in daemon config, and apply
    /// live to all local runners without restarting login shells.
    SetTerminalScrollbackLines {
        lines: u32,
    },
    ListPrs,
    LinkPr {
        repo: String,
        number: u64,
        title: String,
        branch: String,
        workspace_id: Option<WorkspaceId>,
        pane_id: Option<PaneId>,
    },
    SyncPrs {
        #[serde(default)]
        repo: Option<String>,
    },
    ListCredentials,
    ToggleDynamicCredential {
        kind: DynamicCredentialKind,
        enabled: bool,
    },
    /// Request permission to use a Dynamic credential (`Local SSH Agent` or `GitHub CLI (gh)`).
    RequestDynamicCredentialUse {
        kind: DynamicCredentialKind,
        reason: String,
        #[serde(default)]
        target_host: Option<String>,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    ListBots,
    UpsertBotRule {
        rule: BotRule,
    },
    DeleteBotRule {
        rule_id: BotRuleId,
    },
    TriggerBotNow {
        rule_id: BotRuleId,
    },
    ListApprovals,
    ResolveApproval {
        approval_id: ApprovalId,
        approved: bool,
        expected_version: u64,
    },
    HandoffWorkspace {
        workspace_id: WorkspaceId,
        target_server_id: ServerId,
        target_root_path: Option<String>,
    },
    RemoteVerify {
        workspace_id: WorkspaceId,
        target_server_id: ServerId,
        command: String,
    },
    PlanSelfEvolve {
        idea: String,
        agent: RuntimeKind,
        target_server_id: ServerId,
    },
    LaunchSelfEvolve {
        idea: String,
        agent: RuntimeKind,
        target_server_id: ServerId,
        /// Optional extensible agent profile ID (e.g. `"copilot"`, `"claude"`, `"codex"`,
        /// `"opencode"`, `"gemini"`, `"aider"`, `"shell"`). Falls back to `agent` when `None`.
        #[serde(default)]
        agent_profile: Option<String>,
    },
    /// Remove a Self-Evolve workspace's git worktree, `self-evolve/<slug>` branch, and
    /// daemon records. Enforces strict path/branch guards on `tmated`.
    DeleteSelfEvolveWorktree {
        #[serde(default)]
        workspace_id: WorkspaceId,
    },
    RememberNote {
        workspace_name: String,
        kind: MemoryKind,
        content: String,
        #[serde(default)]
        tags: Vec<String>,
    },
    RecallMemory {
        #[serde(default)]
        workspace_name: Option<String>,
        query: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    GetMemoryConfig,
    SetMemoryConfig {
        config: HindsightConfig,
    },
    GetDotenvConfig,
    SaveDotenvConfig {
        config: tmate_domain::DotenvConfig,
    },
    /// Fetch the Mesh-wide shared user settings document (`.env` + dynamic credential sources).
    GetSharedUserSettings,
    /// Apply a targeted per-key LWW patch to the Mesh-wide shared user settings document.
    UpdateSharedUserSettings {
        patch: tmate_domain::SharedUserSettingsPatch,
    },
    /// Merge the archived local `.env` backup into the Mesh-wide shared user settings document.
    ImportLocalSettingsBackup,
    /// Split an existing Pane in its Tab along `direction` (`Row` = left/right, `Column` = top/bottom).
    /// Always executed on the Workspace's owner daemon (auto-forwarded across Mesh).
    SplitPane {
        target_pane_id: PaneId,
        direction: tmate_domain::SplitDirection,
        #[serde(default)]
        runtime: Option<RuntimeKind>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        extra_args: Vec<String>,
    },
    /// Commit a Tab's split layout tree (ratios/structure) on the Workspace's owner daemon.
    UpdateTabLayout {
        workspace_id: WorkspaceId,
        tab_num: u32,
        root: tmate_domain::LayoutNode,
        #[serde(default)]
        expected_revision: Option<u64>,
    },
    /// Rename (pin) a Workspace or reset it to auto-naming (`name: None`) on the Workspace's
    /// owner daemon (auto-forwarded across Mesh).
    RenameWorkspace {
        workspace_id: WorkspaceId,
        #[serde(default)]
        name: Option<String>,
    },
    /// Mesh-forwarded in-memory dotenv sync (never persisted to remote disk).
    // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 rolling upgrade fallback for peers without SyncUserSettings)
    SyncRemoteDotenv {
        enabled: bool,
        #[serde(default)]
        vars: std::collections::BTreeMap<String, String>,
        #[serde(default)]
        generation: u64,
    },
    ListAuditLog {
        limit: usize,
    },
    CreateJoinToken,
    JoinPeer {
        peer_addr: String,
        token: String,
    },
    SyncMeshNow,
    /// Open a long-lived L1 push subscription stream (Epoch 1).
    Subscribe {
        #[serde(default)]
        since_revision: u64,
        /// Optional daemon `instance_id` from the last snapshot/status so `tmated` restarts
        /// trigger an immediate `Resync` even if the new instance's revision catches up.
        #[serde(default)]
        expected_instance_id: Option<String>,
        /// Pane IDs currently visible to this subscriber; receives full `PaneOutput` chunks.
        /// Non-visible panes receive only coalesced `PaneOutputAvailable` dirty flags.
        #[serde(default)]
        visible_panes: Vec<String>,
    },
    /// Dynamically update the visible pane set on an already-open L1 subscription stream.
    UpdateSubscription {
        #[serde(default)]
        visible_panes: Vec<String>,
    },
    /// Rename any server's user-facing display name (synced across Mesh without modifying `~/.ssh/config`).
    RenameServer {
        server_id: ServerId,
        display_name: String,
    },
    ListTeams,
    CreateTeam {
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        members: Vec<TeamMember>,
    },
    UpdateTeam {
        team_id: TeamId,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        handoff_generation: Option<u64>,
        #[serde(default)]
        active_group_id: Option<String>,
        #[serde(default)]
        require_chain_approval: Option<bool>,
    },
    DeleteTeam {
        team_id: TeamId,
    },
    AddTeamMember {
        team_id: TeamId,
        member: TeamMember,
    },
    RemoveTeamMember {
        team_id: TeamId,
        workspace_id: WorkspaceId,
        #[serde(default)]
        pane_id: Option<PaneId>,
    },
    ListTeamMessages {
        team_id: TeamId,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        before_ms: Option<i64>,
    },
    SendTeamMessage {
        team_id: TeamId,
        body: String,
        #[serde(default)]
        mentions: Vec<MentionTarget>,
        #[serde(default)]
        author: Option<TeamMessageAuthor>,
        #[serde(default)]
        reply_to_message_id: Option<String>,
        #[serde(default)]
        hop_depth: u32,
    },
    CreateDispatch {
        target_pane_id: PaneId,
        payload: String,
        #[serde(default)]
        mode: DispatchMode,
        #[serde(default)]
        origin: DispatchOrigin,
        #[serde(default)]
        deadline_s: Option<u32>,
        #[serde(default)]
        parent_dispatch_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch_id: Option<String>,
    },
    AwaitDispatch {
        #[serde(default)]
        dispatch_ids: Vec<String>,
        #[serde(default)]
        timeout_s: Option<u32>,
    },
    ListDispatches {
        #[serde(default)]
        origin_pane_id: Option<PaneId>,
        #[serde(default)]
        status: Option<DispatchStatus>,
    },
    CancelDispatch {
        dispatch_id: String,
        #[serde(default)]
        interrupt_and_send: bool,
    },
    SetIncompatiblePolicy {
        ignore_incompatible: bool,
    },
    CleanupIncompatibleRunner {
        pane_id: PaneId,
    },
    ForgetIncompatiblePeer {
        node_id: NodeId,
    },
    /// Queue invisible `additionalContext` to be injected into an agent pane on its next hook turn.
    EnqueuePaneContext {
        pane_id: PaneId,
        context: String,
        #[serde(default)]
        source: Option<String>,
    },
    /// Mark a pane's completed-turn indicator (`unread_completed`) as read when focused.
    MarkPaneRead {
        pane_id: PaneId,
    },
    /// Fetch strictly local, sanitized Layer 1/2 Agent Hook & MCP observability diagnostics.
    GetAgentDiagnostics,
    /// Write a consistent SQLite WAL checkpoint backup of `tmated.db` to `destination`
    /// (used by `tmate evolve sandbox-trial` without linking `tmate-storage` into CLI).
    BackupDatabase {
        destination: String,
    },
}

/// Canonical Layer 1 lifecycle event emitted by any coding agent hook (Copilot, Claude, Codex, Gemini, OpenCode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHookEventKind {
    SessionStarted,
    TurnStarted,
    ToolStarted,
    ToolFinished,
    ApprovalRequested,
    TurnCompleted,
    SessionEnded,
    Notification,
}

/// Optional permission/approval decision returned synchronously from a hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookDecision {
    Allow,
    Deny,
    Ask,
}

/// Normalized Layer 1 agent hook event processed by `tmated`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentHookEvent {
    pub pane_id: PaneId,
    pub agent_kind: String,
    pub kind: Option<AgentHookEventKind>,
    pub raw_event_name: Option<String>,
    pub agent_session_id: Option<String>,
    pub model: Option<String>,
    pub tool_name: Option<String>,
    pub summary: Option<String>,
    pub stop_reason: Option<String>,
}

/// Canonical response produced by `tmated`'s `/agent-hook` endpoint before vendor formatting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentHookResponse {
    pub ok: bool,
    pub additional_context: Option<String>,
    pub decision: Option<HookDecision>,
    pub reason: Option<String>,
}

/// Category of a strictly local, metadata-only Layer 1/2 diagnostic event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentDiagnosticKind {
    #[default]
    Hook,
    Mcp,
}

/// Per-pane Hook connectivity health computed locally by `tmated`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PaneHookHealthState {
    /// At least one hook event has been received for this pane.
    Connected,
    /// Running a hook-capable agent for > 30s with 0 hook events received.
    SilentWarning,
    /// Newly started pane or plain shell not expected to emit hooks.
    #[default]
    NoHooks,
}

/// Strictly sanitized, metadata-only local diagnostic event.
/// By design, never stores prompts, file contents, tool arguments, or environment values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentDiagnosticEvent {
    pub timestamp: Option<chrono::DateTime<chrono::Utc>>,
    pub kind: AgentDiagnosticKind,
    pub pane_id: String,
    pub agent_kind: String,
    /// Canonical hook event name or MCP JSON-RPC method (e.g. `turn_started`, `tools/call`).
    pub action: String,
    /// Allowlisted tool identifier only (never arguments or output).
    pub tool_name: Option<String>,
    pub injected_context: bool,
    pub duration_ms: Option<u64>,
    pub ok: bool,
    pub error_code: Option<String>,
}

/// Per-pane live Hook & MCP health summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneHookHealth {
    pub pane_id: PaneId,
    pub title: String,
    pub agent_kind: String,
    pub state: PaneHookHealthState,
    pub hook_count: u64,
    pub injected_count: u64,
    pub mcp_call_count: u64,
    pub error_count: u64,
    pub last_hook_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_event: Option<String>,
}

/// Snapshot returned by `ClientRequest::GetAgentDiagnostics`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentDiagnosticsSnapshot {
    pub endpoint_active: bool,
    pub total_hooks: u64,
    pub total_injections: u64,
    pub total_mcp_calls: u64,
    pub total_errors: u64,
    pub silent_warning_count: u64,
    pub panes: Vec<PaneHookHealth>,
    pub recent_events: Vec<AgentDiagnosticEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub node_id: NodeId,
    /// Readable slug for this local server (default: sanitized short hostname, `[a-z0-9._-]`),
    /// used in hierarchical addresses, CLI output, and the desktop status bar while `node_id`
    /// remains the internal cryptographic Mesh identity.
    pub server_slug: String,
    pub daemon_version: String,
    pub protocol_version: u32,
    pub pid: u32,
    pub sandbox_mode: bool,
    pub ipc_endpoint: String,
    pub mesh_listen_addr: Option<String>,
    #[serde(default)]
    pub mesh_tls: bool,
    pub online_servers: usize,
    pub total_servers: usize,
    /// Number of uninitialized `~/.ssh/config` candidate hosts excluded from `total_servers`.
    #[serde(default)]
    pub ssh_candidates: usize,
    pub active_panes: usize,
    pub pending_approvals: usize,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub executable_path: Option<String>,
    #[serde(default)]
    pub build_mtime: Option<DateTime<Utc>>,
    #[serde(default)]
    pub incompatible_count: usize,
    #[serde(default)]
    pub ignore_incompatible: bool,
    /// Ephemeral random ID generated per `tmated` process start for restart detection on L1 Subscribe.
    #[serde(default)]
    pub instance_id: String,
    /// Current monotonic L1 event revision on this `tmated` instance.
    #[serde(default)]
    pub current_revision: u64,
    /// Authoritative runner scrollback limit (`terminal.scrollback_lines`) configured on this daemon.
    #[serde(default)]
    pub terminal_scrollback_lines: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapPlanSummary {
    pub server_id: ServerId,
    pub target_os: String,
    pub target_arch: String,
    pub release_tag: String,
    pub archive_url: String,
    pub checksums_url: String,
    pub auto_ssh_command: String,
    pub manual_desktop_scp_commands: Vec<String>,
    pub manual_direct_commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteSshProbeResult {
    pub server_id: ServerId,
    pub ssh_target: String,
    pub reachable: bool,
    pub detected_os: Option<String>,
    pub detected_arch: Option<String>,
    pub hostname: Option<String>,
    pub tmated_installed: bool,
    pub tmate_installed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateSource {
    /// Same OS/arch prefers local binary copy over Mesh; cross-OS/arch falls back to GitHub Release.
    #[default]
    Auto,
    /// Force copying local binaries (over Mesh mTLS for remote nodes, atomic install for local).
    LocalCopy,
    /// Force downloading official GitHub Release artifacts with SHA-256 verification.
    GithubRelease,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedBinaryDigest {
    pub binary_name: String,
    pub sha256: String,
    pub total_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeUpgradeOutcome {
    pub server_id: ServerId,
    pub succeeded: bool,
    pub method: String,
    #[serde(default)]
    pub previous_version: Option<String>,
    #[serde(default)]
    pub new_version: Option<String>,
    #[serde(default)]
    pub restarted_daemon: bool,
    #[serde(default)]
    pub desktop_updated: bool,
    #[serde(default)]
    pub desktop_bin_path: Option<String>,
    pub message: String,
    /// Optional structured error code (e.g. `"install_dir_not_writable"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl NodeUpgradeOutcome {
    pub fn is_install_dir_not_writable(&self) -> bool {
        self.error_code.as_deref() == Some("install_dir_not_writable")
            || self.message.contains("install_dir_not_writable:")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateCheckReport {
    /// Latest official GitHub Release tag (e.g. `"v0.2.4"`).
    #[serde(default)]
    pub latest_release_tag: Option<String>,
    /// Normalized latest official GitHub Release version without leading `v` (e.g. `"0.2.4"`).
    #[serde(default)]
    pub latest_release_version: Option<String>,
    #[serde(default)]
    pub latest_release_url: Option<String>,
    #[serde(default)]
    pub checked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub error: Option<String>,
    /// Discovered local build directory (`target/release`, `target/debug`, etc.) if present.
    #[serde(default)]
    pub local_dev_build_dir: Option<String>,
    /// Version reported by the local build's `tmated` binary (if discovered).
    #[serde(default)]
    pub local_dev_build_version: Option<String>,
    /// True when the local build (or running daemon) is strictly newer than the latest GitHub Release.
    #[serde(default)]
    pub has_newer_local_dev_build: bool,
}

/// Parse a Teammate version string (`v0.2.4`, `0.3.0-dev+20260420.abc`, `0.2.4+...`) into
/// `((major, minor, patch), is_prerelease)`.
pub fn parse_semver_key(raw: &str) -> Option<((u64, u64, u64), bool)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, is_pre) = match without_build.split_once('-') {
        Some((c, pre)) => (c, !pre.is_empty()),
        None => (without_build, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts
        .next()
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0);
    Some(((major, minor, patch), is_pre))
}

/// Compare two Teammate version strings according to semver precedence
/// (build metadata after `+` ignored; prerelease `<` final release for the same `M.m.p`).
pub fn compare_semver_versions(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let (ka, pre_a) = parse_semver_key(a)?;
    let (kb, pre_b) = parse_semver_key(b)?;
    Some(ka.cmp(&kb).then_with(|| (!pre_a).cmp(&(!pre_b))))
}

/// Returns `true` when `current` is strictly older than `target`.
pub fn is_version_older(current: &str, target: &str) -> bool {
    compare_semver_versions(current, target) == Some(std::cmp::Ordering::Less)
}

/// Returns `true` when `candidate` is strictly newer than `baseline`.
pub fn is_version_newer(candidate: &str, baseline: &str) -> bool {
    compare_semver_versions(candidate, baseline) == Some(std::cmp::Ordering::Greater)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteBootstrapOutcome {
    pub succeeded: bool,
    pub fallback_required: bool,
    pub stdout: String,
    pub stderr: String,
    pub plan: BootstrapPlanSummary,
    /// Server slug of the node that actually executed the SSH bootstrap (e.g. a delegated
    /// same-platform peer like `"bmg-dev"`, or the local server when run directly).
    #[serde(default)]
    pub executed_by: Option<String>,
    /// How the target binaries were sourced (`"delegated_peer"`, `"peer_fetch"`,
    /// `"local_artifact"`, `"local_binaries"`, `"github_release"`).
    #[serde(default)]
    pub artifact_source: Option<String>,
}

/// L2 capability advertising runner-authoritative paginated scrollback & history search.
pub const CAP_SCROLLBACK_PAGING: &str = "scrollback_paging";
/// Default runner scrollback limit (`terminal.scrollback_lines`).
pub const DEFAULT_SCROLLBACK_LINES: u32 = 10_000;
/// Minimum allowed `terminal.scrollback_lines`.
pub const MIN_SCROLLBACK_LINES: u32 = 1_000;
/// Maximum allowed `terminal.scrollback_lines`.
pub const MAX_SCROLLBACK_LINES: u32 = 100_000;
/// Server-side cap on lines returned by a single `ReadHistory` / `ReadTerminalHistory` page.
pub const MAX_HISTORY_PAGE_LIMIT: u32 = 500;
/// Approximate byte budget (~1 MB) for a single serialized history page response.
pub const MAX_HISTORY_PAGE_BYTES: usize = 1_024 * 1_024;
/// Maximum length (in bytes) of a scrollback search query.
pub const MAX_HISTORY_SEARCH_QUERY_LEN: usize = 256;
/// Default `max_matches` when omitted on history search.
pub const DEFAULT_HISTORY_SEARCH_MAX_MATCHES: u32 = 1_000;
/// Hard ceiling on `max_matches` for history search.
pub const MAX_HISTORY_SEARCH_MAX_MATCHES: u32 = 5_000;

/// Clamp `terminal.scrollback_lines` to the supported `[MIN_SCROLLBACK_LINES, MAX_SCROLLBACK_LINES]` range.
pub fn clamp_scrollback_lines(lines: u32) -> u32 {
    lines.clamp(MIN_SCROLLBACK_LINES, MAX_SCROLLBACK_LINES)
}

/// Default L2 `control_capabilities` advertised by `tmate-runner` in `HelloAck`.
/// Kept separate from `l0::default_control_capabilities()` so L0 golden snapshots stay untouched.
pub fn default_runner_control_capabilities() -> Vec<String> {
    let mut caps = crate::l0::default_control_capabilities();
    caps.push(CAP_SCROLLBACK_PAGING.to_string());
    caps
}

/// A single styled scrollback line returned by both L2 (`RunnerResponse::HistoryPage`) and L1
/// (`ClientResponse::TerminalHistoryPage`). Neutral naming shared across both layers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalHistoryLine {
    /// Absolute monotonic 0-based line sequence within the current `history_generation`
    /// (`evicted_lines + index`, increasing toward newer lines). Normal ring eviction at the
    /// scrollback limit advances `oldest_seq` without shifting existing `seq` values or bumping
    /// `history_generation`.
    pub seq: u64,
    /// Self-contained ANSI SGR-encoded line text (no trailing CR/LF).
    pub ansi: String,
    /// `true` when this visual line soft-wrapped onto the following visual line.
    #[serde(default)]
    pub wrapped: bool,
}

/// A single match location within runner-authoritative scrollback history, shared across L1/L2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalHistoryMatch {
    /// Absolute line sequence number matching [`TerminalHistoryLine::seq`].
    pub seq: u64,
    /// Inclusive 0-based start column.
    pub col_start: u16,
    /// Exclusive 0-based end column.
    pub col_end: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalChunk {
    pub pane_id: PaneId,
    pub next_offset: u64,
    pub data: Vec<u8>,
    pub exited: bool,
    pub exit_code: Option<i32>,
    /// Exit code reported by shell integration OSC 133 D inside this chunk's byte range, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_command_exit_code: Option<i32>,
    /// Present only when runner's `total_history_lines` changed since the previous frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_history_lines: Option<u64>,
    /// Present only when runner's `history_oldest_seq` (`evicted_lines`) changed since the previous frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_oldest_seq: Option<u64>,
    /// Present only when runner's `history_generation` changed since the previous frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_generation: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialCatalogView {
    pub dynamic: Vec<DynamicCredentialState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffReport {
    pub workspace_id: WorkspaceId,
    pub from_server_id: ServerId,
    pub to_server_id: ServerId,
    pub target_path: String,
    pub repos_packaged: usize,
    pub patches_packaged: usize,
    pub delta_bytes: usize,
    pub source_marked_read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfEvolvePlanView {
    pub slug: String,
    pub branch: String,
    pub worktree_path: String,
    pub trial_mode: String,
    pub bootstrap_prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfEvolveLaunchView {
    pub plan: SelfEvolvePlanView,
    pub worktree_created: bool,
    pub brief_path: String,
    pub pane: PaneRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryConfigView {
    pub hindsight: HindsightConfig,
    pub local_entries_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MeshSyncReport {
    pub peers_checked: usize,
    pub peers_online: usize,
    pub peers_offline: usize,
    pub events_pulled: usize,
    pub events_pushed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrSyncReport {
    pub repos_synced: Vec<String>,
    pub prs_updated: usize,
    pub prs: Vec<PrRecord>,
    #[serde(default)]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFileEntry {
    pub relative_path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFileContent {
    pub relative_path: String,
    pub content: String,
    pub truncated: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffFile {
    pub repo: String,
    pub relative_path: String,
    pub status: String,
    pub diff_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevContainerInfoView {
    pub detected: bool,
    pub config_path: Option<String>,
    pub name: Option<String>,
    pub image: String,
    pub workspace_folder: String,
    pub remote_user: Option<String>,
    pub forward_ports: Vec<u16>,
    pub container_engine: Option<String>,
    pub running_container: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonEvent {
    pub seq: u64,
    pub timestamp: DateTime<Utc>,
    pub event_type: String,
    pub entity_id: String,
    pub summary: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ClientResponse {
    Status(DaemonStatus),
    Servers(Vec<ServerRecord>),
    Server(Box<ServerRecord>),
    RemoteSshProbe(RemoteSshProbeResult),
    BootstrapPlan(BootstrapPlanSummary),
    BootstrapOutcome(RemoteBootstrapOutcome),
    UpdateCheck(UpdateCheckReport),
    Workspaces(Vec<WorkspaceRecord>),
    Workspace(WorkspaceRecord),
    WorkspaceFiles(Vec<WorkspaceFileEntry>),
    WorkspaceFileContent(WorkspaceFileContent),
    WorkspaceDiff(Vec<RepoDiffFile>),
    DevContainerInfo(DevContainerInfoView),
    Panes(Vec<PaneRecord>),
    Pane(PaneRecord),
    Terminal(TerminalChunk),
    TerminalHistoryPage {
        lines: Vec<TerminalHistoryLine>,
        total_history_lines: u64,
        /// Absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
        #[serde(default)]
        oldest_seq: u64,
        history_generation: u64,
        has_more: bool,
    },
    TerminalHistorySearchMatches {
        matches: Vec<TerminalHistoryMatch>,
        total_history_lines: u64,
        /// Absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
        #[serde(default)]
        oldest_seq: u64,
        history_generation: u64,
        truncated: bool,
    },
    Prs(Vec<PrRecord>),
    Pr(PrRecord),
    PrSync(PrSyncReport),
    Credentials(CredentialCatalogView),
    Bots {
        rules: Vec<BotRule>,
        runs: Vec<BotRun>,
    },
    BotRun(BotRun),
    Approvals(Vec<ApprovalItem>),
    Approval(ApprovalItem),
    Handoff(HandoffReport),
    SelfEvolvePlan(SelfEvolvePlanView),
    SelfEvolveLaunched(Box<SelfEvolveLaunchView>),
    MemoryEntry(MemoryEntry),
    MemoryEntries(Vec<MemoryEntry>),
    MemoryConfig(MemoryConfigView),
    DotenvConfig(tmate_domain::DotenvConfig),
    SharedUserSettings(Box<tmate_domain::SharedUserSettingsView>),
    AuditLog(Vec<AuditEntry>),
    JoinToken {
        token: String,
        mesh_addr: String,
    },
    MeshSync(MeshSyncReport),
    Teams(Vec<Team>),
    Team(Box<Team>),
    TeamMessages(Vec<TeamMessage>),
    TeamMessage(Box<TeamMessage>),
    Dispatch(Box<Dispatch>),
    Dispatches(Vec<Dispatch>),
    AwaitDispatchResult {
        #[serde(default)]
        dispatches: Vec<Dispatch>,
        #[serde(default)]
        timed_out: bool,
    },
    IncompatibleEntities(IncompatibleEntitiesReport),
    AgentDiagnostics(AgentDiagnosticsSnapshot),
    DatabaseBackedUp {
        path: String,
    },
    Event(DaemonEvent),
    /// Explicit resync signal emitted when `since_revision` falls behind the daemon's
    /// bounded ring buffer, exceeds `current_revision`, the daemon restarted (`instance_id`
    /// changed), or the live broadcast channel lagged.
    Resync {
        current_revision: u64,
        #[serde(default)]
        instance_id: String,
        reason: String,
    },
    /// Live terminal output bytes pushed for a pane in the subscriber's `visible_panes` set.
    PaneOutput(TerminalChunk),
    /// Lightweight coalesced dirty flag pushed when a non-visible pane produces new output.
    PaneOutputAvailable {
        pane_id: String,
        next_offset: u64,
        #[serde(default)]
        exited: bool,
    },
    Ok {
        message: String,
    },
    Error {
        code: String,
        message: String,
    },
}

// ============================================================================
// 2. Peer-to-Peer Mesh Protocol
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MeshFrame {
    /// **L0 Mesh Handshake** (long compatibility window — NO L1/L2 business structs).
    /// Capabilities, peer lists, and version vectors are exchanged post-handshake via
    /// [`MeshFrame::ExchangeState`] / [`MeshFrame::Welcome`].
    Hello {
        /// Protocol epoch (`1` for Epoch 1); missing (`0`) or mismatched epoch is Foreign.
        #[serde(default)]
        epoch: u32,
        #[serde(default = "l0::default_l0_supported")]
        l0_supported: [u32; 2],
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        node_id: NodeId,
        /// Canonical lowercase server name declared by the peer.
        #[serde(default)]
        server_slug: Option<String>,
        /// True when `server_slug` is an established canonical name (first-come-first-served,
        /// `node_name`, or renamed), false when it is still an unclaimed hostname default.
        #[serde(default)]
        server_slug_claimed: bool,
        daemon_version: String,
        mesh_addr: String,
        #[serde(default)]
        control_capabilities: Vec<String>,
        #[serde(default)]
        join_token: Option<String>,
    },
    /// **L0 Mesh Handshake Acknowledgment** (long compatibility window — NO L1/L2 business structs).
    /// Returned for both full sessions (`control_only: false`) and authenticated
    /// connected-but-incompatible sessions (`control_only: true`).
    HelloAck {
        /// Protocol epoch (`1` for Epoch 1); missing (`0`) or mismatched epoch is Foreign.
        #[serde(default)]
        epoch: u32,
        #[serde(default = "l0::default_l0_version")]
        l0_version: u32,
        #[serde(default = "l0::default_l0_supported")]
        l0_supported: [u32; 2],
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        app_version: String,
        node_id: NodeId,
        #[serde(default)]
        control_capabilities: Vec<String>,
        #[serde(default)]
        assigned_server_slug: Option<String>,
        /// True when mTLS identity & pairing succeeded, but L1/L2 `PROTOCOL_VERSION` is
        /// incompatible: the connection stays open in L0 control-only mode (heartbeat + upgrade).
        #[serde(default)]
        control_only: bool,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Post-handshake L1/L2 business state exchange (capabilities + version vector).
    ExchangeState {
        node_id: NodeId,
        capabilities: Box<ServerCapabilities>,
        #[serde(default)]
        version_vector: VersionVector,
    },
    Welcome {
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        app_version: String,
        node_id: NodeId,
        /// Canonical server name assigned by the welcoming peer when this node joined unclaimed
        /// or when its name collided with an existing server in the Mesh.
        #[serde(default)]
        assigned_server_slug: Option<String>,
        peers: Vec<ServerRecord>,
        version_vector: VersionVector,
    },
    GossipPeers {
        peers: Vec<ServerRecord>,
    },
    SyncRequest {
        version_vector: VersionVector,
    },
    SyncBatch {
        events: Vec<CausalEvent>,
    },
    /// Authoritative cross-server request relay (panes, on-demand terminal streams, workspace files/diffs).
    ForwardRequest {
        origin_node_id: NodeId,
        request: Box<ClientRequest>,
    },
    ForwardResponse {
        response: Box<ClientResponse>,
    },
    /// Push a serialized on-demand `WorkspaceDelta` over Mesh for Handoff or Remote Verify.
    ApplyWorkspaceDelta {
        workspace_name: String,
        target_root: Option<String>,
        delta_json: String,
        read_only_slot: bool,
    },
    ApplyWorkspaceDeltaAck {
        target_path: String,
        patches_applied: usize,
        workspace: Option<WorkspaceRecord>,
    },
    /// Bidirectional in-memory replication of Mesh-wide shared user settings (`.env` + dynamic
    /// credential toggles) over paired mTLS. Never persisted into `causal_events` SQLite.
    SyncUserSettings {
        #[serde(default)]
        doc: Box<tmate_domain::SharedUserSettingsDoc>,
    },
    /// Ephemeral in-memory dynamic credential variables (e.g. `GH_TOKEN`) pushed exclusively by
    /// the designated `source_node_id` over paired mTLS.
    SyncDynamicVars {
        kind: tmate_domain::DynamicCredentialKind,
        source_node_id: NodeId,
        /// Per-boot random instance ID of `source_node_id` so receivers can safely reset
        /// monotonic `generation` tracking when the source daemon restarts.
        #[serde(default)]
        source_instance_id: Option<String>,
        #[serde(default)]
        vars: std::collections::BTreeMap<String, String>,
        #[serde(default)]
        generation: u64,
    },
    /// Stream a binary chunk over mTLS Mesh for OTA node upgrade.
    StageBinaryChunk {
        transfer_id: String,
        binary_name: String,
        offset: u64,
        total_size: u64,
        data: Vec<u8>,
    },
    StageBinaryChunkAck {
        transfer_id: String,
        bytes_written: u64,
        #[serde(default)]
        error: Option<String>,
    },
    /// Verify SHA-256 digests of staged binaries, atomically replace them, and optionally restart `tmated`.
    CommitBinaryUpgrade {
        transfer_id: String,
        files: Vec<StagedBinaryDigest>,
        restart_daemon: bool,
    },
    CommitBinaryUpgradeAck {
        succeeded: bool,
        installed_dir: String,
        #[serde(default)]
        new_version: Option<String>,
        #[serde(default)]
        restarting: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// **L0 Mesh Upgrade Trigger**: asks the target `tmated` to download the
    /// matching os/arch release artifact, verify SHA256SUMS, install in-place with `*.prev` + DB backup, and restart.
    ControlUpgrade {
        #[serde(default)]
        target_version: Option<String>,
        #[serde(default)]
        artifact_url: Option<String>,
        #[serde(default)]
        sha256: Option<String>,
        #[serde(default)]
        dry_run: bool,
    },
    ControlUpgradeAck {
        #[serde(default)]
        accepted: bool,
        #[serde(default)]
        strategy: String,
        #[serde(default)]
        message: String,
    },
    /// **L0 Mesh Restart Trigger**: asks the target `tmated` to cleanly restart
    /// itself while keeping detached `tmate-runner` panes alive for zero-loss re-attach.
    /// Permitted in `control_only` sessions; accepted ONLY from authenticated + paired peers.
    ControlRestart {
        #[serde(default)]
        request_id: String,
    },
    ControlRestartAck {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        accepted: bool,
        #[serde(default)]
        strategy: String,
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        app_version: Option<String>,
        #[serde(default)]
        message: String,
    },
    ControlUpgradeStatus {
        #[serde(default)]
        request_id: String,
    },
    ControlUpgradeStatusAck {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        accepted: bool,
        #[serde(default)]
        has_record: bool,
        #[serde(default)]
        phase: String,
        #[serde(default)]
        result: String,
        #[serde(default)]
        rolled_back: bool,
        #[serde(default)]
        previous_version: Option<String>,
        #[serde(default)]
        target_version: Option<String>,
        #[serde(default)]
        message: String,
        #[serde(default)]
        started_at: Option<String>,
        #[serde(default)]
        completed_at: Option<String>,
    },
    ControlRollback {
        #[serde(default)]
        request_id: String,
    },
    ControlRollbackAck {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        accepted: bool,
        #[serde(default)]
        restored_binaries: Vec<String>,
        #[serde(default)]
        message: String,
    },
    ControlDiagnostics {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        tail_lines: Option<u32>,
    },
    ControlDiagnosticsAck {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        accepted: bool,
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        pid: u32,
        #[serde(default)]
        uptime_secs: u64,
        #[serde(default)]
        last_upgrade_result: Option<String>,
        #[serde(default)]
        log_tail: Vec<String>,
        #[serde(default)]
        message: String,
    },
    /// **L0 Mesh Artifact Discovery**: list release/running binary manifests available on a peer.
    ListArtifacts {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        version: Option<String>,
        #[serde(default)]
        os: Option<String>,
        #[serde(default)]
        arch: Option<String>,
    },
    ListArtifactsAck {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        accepted: bool,
        #[serde(default)]
        manifests: Vec<l0::ArtifactManifest>,
        #[serde(default)]
        error: Option<String>,
    },
    /// **L0 Mesh Artifact Chunk Fetch**: pull a bounded byte range of a verified artifact binary.
    FetchArtifactChunk {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        manifest_id: String,
        #[serde(default)]
        file_name: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        max_len: u32,
    },
    FetchArtifactChunkAck {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        manifest_id: String,
        #[serde(default)]
        file_name: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        total_size: u64,
        #[serde(default)]
        sha256: String,
        #[serde(default)]
        data: Vec<u8>,
        #[serde(default)]
        eof: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// **L0 Stage/Activate Split (Stage)**: verify SHA-256 digests of previously streamed
    /// `StageBinaryChunk` files and seal them ready for activation without swapping live binaries.
    StageUpgrade {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        transfer_id: String,
        #[serde(default)]
        files: Vec<StagedBinaryDigest>,
        #[serde(default)]
        target_version: Option<String>,
    },
    StageUpgradeAck {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        transfer_id: String,
        #[serde(default)]
        staged: bool,
        #[serde(default)]
        verified_files: Vec<String>,
        #[serde(default)]
        error: Option<String>,
    },
    /// **L0 Stage/Activate Split (Activate)**: atomically swap previously staged & verified
    /// binaries into place (with `*.prev` + DB WAL backup and automatic rollback on failure)
    /// and optionally restart `tmated`.
    ActivateUpgrade {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        transfer_id: String,
        #[serde(default)]
        restart_daemon: bool,
    },
    ActivateUpgradeAck {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        transfer_id: String,
        #[serde(default)]
        activated: bool,
        #[serde(default)]
        installed_dir: String,
        #[serde(default)]
        new_version: Option<String>,
        #[serde(default)]
        restarting: bool,
        #[serde(default)]
        rolled_back: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// **L3 Files Panel Invalidation (FU54)**: lightweight owner-to-viewer push notification
    /// when files in a watched workspace directory change on disk (no file list payload).
    WorkspaceFilesChanged {
        #[serde(default)]
        workspace_id: WorkspaceId,
        #[serde(default)]
        rel_dir: String,
    },
    /// **L3 Dispatch State Replication**: owner-authoritative push of a sanitized `Dispatch`
    /// record (`payload` truncated to `<= 200` chars). Receivers MUST verify the authenticated
    /// sender matches `dispatch.resolved_server_id`.
    DispatchUpdated {
        #[serde(default)]
        dispatch: Box<Dispatch>,
    },
    Heartbeat {
        node_id: NodeId,
        timestamp: DateTime<Utc>,
    },
    Unsupported {
        #[serde(default)]
        message: String,
    },
    Reject {
        reason: String,
    },
    #[serde(other)]
    Unknown,
}

impl MeshFrame {
    /// Returns true if this frame belongs to the L0 control set permitted on an
    /// authenticated control-only session (version-mismatched peer).
    pub fn is_l0_control_frame(&self) -> bool {
        matches!(
            self,
            Self::Hello { .. }
                | Self::HelloAck { .. }
                | Self::Heartbeat { .. }
                | Self::ControlUpgrade { .. }
                | Self::ControlUpgradeAck { .. }
                | Self::ControlRestart { .. }
                | Self::ControlRestartAck { .. }
                | Self::ControlUpgradeStatus { .. }
                | Self::ControlUpgradeStatusAck { .. }
                | Self::ControlRollback { .. }
                | Self::ControlRollbackAck { .. }
                | Self::ControlDiagnostics { .. }
                | Self::ControlDiagnosticsAck { .. }
                | Self::StageBinaryChunk { .. }
                | Self::StageBinaryChunkAck { .. }
                | Self::CommitBinaryUpgrade { .. }
                | Self::CommitBinaryUpgradeAck { .. }
                | Self::ListArtifacts { .. }
                | Self::ListArtifactsAck { .. }
                | Self::FetchArtifactChunk { .. }
                | Self::FetchArtifactChunkAck { .. }
                | Self::StageUpgrade { .. }
                | Self::StageUpgradeAck { .. }
                | Self::ActivateUpgrade { .. }
                | Self::ActivateUpgradeAck { .. }
        )
    }
}

// ============================================================================
// 3. `tmated` <-> `tmate-runner` Protocol (Zero-Loss Re-Attach)
// ============================================================================

/// **L0-style Long-Compat Runner Control Plane** (`tmated` ↔ `tmate-runner`).
///
/// Compatibility window: `>= 12 months` or `>= 2 minor releases` (whichever is longer).
/// Rules:
/// - Only add optional fields (`#[serde(default)]`); never rename/remove/retype existing fields.
/// - Re-attach compatibility is negotiated via `l0_supported` so `tmated` upgrades across
///   L1/L2 `PROTOCOL_VERSION` bumps keep live terminal panes attached without terminal loss.
/// - Unknown future variants deserialize to `Unknown` and receive `RunnerResponse::Unsupported`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunnerRequest {
    Hello {
        /// Protocol epoch (`1` for Epoch 1); missing (`0`) or mismatched epoch is Foreign.
        #[serde(default)]
        epoch: u32,
        #[serde(default = "crate::l0::default_l0_supported")]
        l0_supported: [u32; 2],
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        control_capabilities: Vec<String>,
    },
    GetInfo,
    ReadOutput {
        since_offset: u64,
        /// Optional long-poll wait budget in ms (event-driven via `Notify` in `tmate-runner`).
        /// Defaults to `None` for full L0 long-compat with older runners/daemons.
        #[serde(default)]
        wait_ms: Option<u64>,
    },
    WriteInput {
        data: Vec<u8>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Two-phase PTY start: `tmated` queries runner's loopback HTTP endpoint & token via
    /// `GetInfo`, materializes per-pane agent wiring, and then starts the PTY child.
    StartPty {
        program: String,
        args: Vec<String>,
        working_dir: String,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
        cols: u16,
        rows: u16,
        /// Initial runner scrollback limit (`terminal.scrollback_lines`); avoids post-start race.
        #[serde(default)]
        scrollback_lines: Option<u32>,
    },
    /// Paginated read of runner-authoritative primary-screen scrollback history.
    ReadHistory {
        /// Exclusive upper bound using the runner's absolute monotonic line `seq`
        /// (`evicted_lines + index`). Omit to read the newest page.
        #[serde(default)]
        before_seq: Option<u64>,
        limit: u32,
        #[serde(default)]
        generation: Option<u64>,
    },
    /// Full primary-screen scrollback search (excludes alternate screen).
    SearchHistory {
        query: String,
        #[serde(default)]
        case_sensitive: bool,
        #[serde(default)]
        max_matches: Option<u32>,
    },
    /// Dynamically adjust the runner's scrollback limit without restarting the PTY child.
    SetScrollbackLines {
        lines: u32,
    },
    /// Upgrade this L2 IPC stream into the long-lived bidirectional Agent HTTP Forwarding
    /// & bounded Hook Queue Drain bridge.
    AttachAgentBridge,
    Terminate,
    #[serde(other)]
    Unknown,
}

/// Frames sent from `tmate-runner` to `tmated` over an attached L2 Agent Bridge stream.
/// Runner stays 100% content-agnostic: it forwards raw HTTP heads/chunks and opaque hook bodies.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentBridgeRunnerFrame {
    HttpRequestHead {
        stream_id: u64,
        method: String,
        path: String,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        end_of_stream: bool,
    },
    HttpRequestBody {
        stream_id: u64,
        chunk: Vec<u8>,
        #[serde(default)]
        end_of_stream: bool,
    },
    HttpRequestCancel {
        stream_id: u64,
    },
    HookEvent {
        seq: u64,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        #[serde(default)]
        queued_at_ms: i64,
        #[serde(default)]
        expects_response: bool,
    },
    #[serde(other)]
    Unknown,
}

/// Frames sent from `tmated` to `tmate-runner` over an attached L2 Agent Bridge stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentBridgeDaemonFrame {
    HttpResponseHead {
        stream_id: u64,
        status: u16,
        reason: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        end_of_stream: bool,
    },
    HttpResponseBody {
        stream_id: u64,
        chunk: Vec<u8>,
        #[serde(default)]
        end_of_stream: bool,
    },
    HttpResponseError {
        stream_id: u64,
        status: u16,
        message: String,
    },
    HookResponse {
        seq: u64,
        status: u16,
        #[serde(default)]
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    HookAck {
        seq: u64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerInfo {
    pub runner_id: String,
    pub pane_id: PaneId,
    pub pid: u32,
    pub command: String,
    pub working_dir: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub total_bytes_written: u64,
    pub ring_start_offset: u64,
    /// Coding agent CLI currently detected in this PTY's descendant process tree
    /// (e.g. `"Copilot"`, `"OpenCode"`, `"Claude"`).
    #[serde(default)]
    pub detected_agent: Option<String>,
    #[serde(default)]
    pub runner_version: Option<String>,
    #[serde(default)]
    pub executable_path: Option<String>,
    #[serde(default)]
    pub build_mtime: Option<DateTime<Utc>>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    /// `true` when this runner maintains a live `alacritty_terminal` VT screen snapshot for
    /// zero-scrambling reconnects; defaults to `false` for older `N-1` runners.
    #[serde(default)]
    pub vt_snapshot_supported: bool,
    /// Loopback HTTP/1.1 address (`127.0.0.1:<port>`) owned by this runner for Agent MCP & Hook access.
    #[serde(default)]
    pub agent_http_addr: Option<String>,
    /// Per-runner bearer token authenticating Agent HTTP requests (immutable for runner lifetime).
    #[serde(default)]
    pub agent_token: Option<String>,
    /// Current primary-screen scrollback line count retained by this runner.
    #[serde(default)]
    pub total_history_lines: u64,
    /// Absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
    #[serde(default)]
    pub history_oldest_seq: u64,
    /// Monotonic generation incremented on resize reflow, ED3 clear (`\e[3J`), or scrollback shrink.
    #[serde(default)]
    pub history_generation: u64,
    /// Effective scrollback limit (`terminal.scrollback_lines`) on this runner.
    #[serde(default)]
    pub scrollback_limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum RunnerResponse {
    HelloAck {
        /// Protocol epoch (`1` for Epoch 1); missing (`0`) or mismatched epoch is Foreign.
        #[serde(default)]
        epoch: u32,
        #[serde(default = "crate::l0::default_l0_version")]
        l0_version: u32,
        #[serde(default = "crate::l0::default_l0_supported")]
        l0_supported: [u32; 2],
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        control_capabilities: Vec<String>,
        runner_id: String,
    },
    Info(RunnerInfo),
    Output {
        next_offset: u64,
        data: Vec<u8>,
        exited: bool,
        exit_code: Option<i32>,
        /// Live working directory observed by `tmate-runner` (from OSC 7 / OSC 9;9 or OS cwd)
        /// piggybacked on non-empty output or exit frames to avoid periodic `GetInfo` polling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
        /// Live child agent detected by `tmate-runner` when `detected_agent_checked` is true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detected_agent: Option<String>,
        /// True when `detected_agent` was evaluated on this frame (distinguishes "cleared to
        /// None" from "omitted by an older runner").
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        detected_agent_checked: bool,
        /// Exit code reported by shell integration OSC 133 D within `(since_offset, next_offset]`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_command_exit_code: Option<i32>,
        /// Present only when `total_history_lines` changed since the previous frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_history_lines: Option<u64>,
        /// Present only when `history_oldest_seq` (`evicted_lines`) changed since the previous frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_oldest_seq: Option<u64>,
        /// Present only when `history_generation` changed since the previous frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_generation: Option<u64>,
    },
    HistoryPage {
        lines: Vec<TerminalHistoryLine>,
        total_history_lines: u64,
        /// Absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
        #[serde(default)]
        oldest_seq: u64,
        history_generation: u64,
        has_more: bool,
    },
    SearchMatches {
        matches: Vec<TerminalHistoryMatch>,
        total_history_lines: u64,
        /// Absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
        #[serde(default)]
        oldest_seq: u64,
        history_generation: u64,
        truncated: bool,
    },
    Ok,
    Unsupported {
        message: String,
    },
    Error {
        message: String,
    },
    #[serde(other)]
    Unknown,
}

/// Metadata written to `<runners_dir>/<runner_id>.json` so a restarted or upgraded `tmated`
/// can rediscover and re-attach every live `tmate-runner` seamlessly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerDescriptor {
    pub runner_id: String,
    pub pane_id: String,
    pub endpoint: String,
    pub pid: u32,
    pub command: String,
    pub working_dir: String,
    #[serde(default)]
    pub agent_http_addr: Option<String>,
    #[serde(default)]
    pub agent_token: Option<String>,
}

/// Platform-abstracted L2 runner IPC stream for long-lived connections (e.g. `AttachAgentBridge`).
#[cfg(unix)]
pub type RunnerIpcStream = tokio::net::UnixStream;

/// Platform-abstracted L2 runner IPC stream for long-lived connections (e.g. `AttachAgentBridge`).
#[cfg(windows)]
pub type RunnerIpcStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Connect to a live `tmate-runner` L2 IPC endpoint.
pub async fn connect_runner_stream(endpoint: &str) -> Result<RunnerIpcStream, ProtocolError> {
    #[cfg(unix)]
    {
        Ok(tokio::net::UnixStream::connect(endpoint).await?)
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        const ERROR_PIPE_BUSY: i32 = 231;
        let mut attempts = 0u32;
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(s) => return Ok(s),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 200 => {
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Client helper used by `tmated` to send a single request to a live `tmate-runner`
/// (works seamlessly both for newly spawned runners and re-attached runners after online upgrade).
pub async fn send_runner_request(
    endpoint: &str,
    req: &RunnerRequest,
) -> Result<RunnerResponse, ProtocolError> {
    let mut stream = connect_runner_stream(endpoint).await?;
    write_frame(&mut stream, req).await?;
    let resp: RunnerResponse = read_frame(&mut stream).await?;
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn length_prefixed_frame_roundtrip() {
        let env = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "req-1".into(),
            idempotency_key: Some("idem-1".into()),
            request: ClientRequest::GetStatus,
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &env).await.unwrap();
        let mut cursor = &buf[..];
        let decoded: ClientEnvelope = read_frame(&mut cursor).await.unwrap();
        assert_eq!(decoded.request_id, "req-1");
        assert!(matches!(decoded.request, ClientRequest::GetStatus));
    }

    #[test]
    fn add_custom_server_verify_ssh_defaults_false_for_n_minus_1_clients() {
        let legacy_json = r#"{
            "type": "add_custom_server",
            "id": "gpu-box",
            "display_name": "gpu-box",
            "hostname": "10.0.0.5",
            "user": "dev",
            "port": 2222,
            "identity_file": null,
            "default_workspace_root": null
        }"#;
        let parsed: ClientRequest = serde_json::from_str(legacy_json).unwrap();
        match parsed {
            ClientRequest::AddCustomServer {
                id,
                hostname,
                port,
                verify_ssh,
                ..
            } => {
                assert_eq!(id, "gpu-box");
                assert_eq!(hostname, "10.0.0.5");
                assert_eq!(port, Some(2222));
                assert!(!verify_ssh);
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let with_verify = ClientRequest::AddCustomServer {
            id: "gpu-box".into(),
            display_name: "gpu-box".into(),
            hostname: "10.0.0.5".into(),
            user: Some("dev".into()),
            port: Some(2222),
            identity_file: None,
            default_workspace_root: None,
            verify_ssh: true,
        };
        let encoded = serde_json::to_string(&with_verify).unwrap();
        let roundtrip: ClientRequest = serde_json::from_str(&encoded).unwrap();
        assert!(matches!(
            roundtrip,
            ClientRequest::AddCustomServer {
                verify_ssh: true,
                ..
            }
        ));
    }

    #[test]
    fn protocol_version_compatibility_check() {
        assert_eq!(l0::EPOCH, 1);
        assert_eq!(l0::L0_VERSION, 1);
        assert_eq!(L1_VERSION, 1);
        assert_eq!(L2_VERSION, 1);
        assert_eq!(L3_VERSION, 1);
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(MIN_COMPAT_PROTOCOL_VERSION, 1);
        assert!(is_compatible_version(PROTOCOL_VERSION));
        assert!(!is_compatible_version(0));
        assert!(!is_compatible_version(PROTOCOL_VERSION + 1));
        assert!(!is_compatible_version(999));
        let msg = ProtocolError::VersionMismatch { peer: 0 }.to_string();
        assert!(msg.contains("upgrade to 0.4"));
    }

    #[test]
    fn classify_compatibility_distinguishes_matched_upgrade_and_incompatible() {
        assert_eq!(
            classify_compatibility(
                PROTOCOL_VERSION,
                Some(MIN_COMPAT_PROTOCOL_VERSION),
                "0.4.1",
                "0.4.1"
            ),
            CompatibilityState::Matched
        );
        assert_eq!(
            classify_compatibility(
                PROTOCOL_VERSION,
                Some(MIN_COMPAT_PROTOCOL_VERSION),
                "0.4.1",
                "0.4.0"
            ),
            CompatibilityState::CompatibleUpgradeAvailable
        );
        assert_eq!(
            classify_compatibility(
                PROTOCOL_VERSION,
                Some(MIN_COMPAT_PROTOCOL_VERSION),
                "0.4.1",
                "0.4.2"
            ),
            CompatibilityState::Matched
        );
        // Peer with protocol 0 or out-of-range version is strictly incompatible.
        assert_eq!(
            classify_compatibility(0, Some(0), "0.4.0", "0.3.1"),
            CompatibilityState::Incompatible
        );
        assert_eq!(
            classify_compatibility(99, Some(1), "0.4.0", "0.4.0"),
            CompatibilityState::Incompatible
        );
        assert_eq!(
            classify_compatibility(
                PROTOCOL_VERSION,
                Some(PROTOCOL_VERSION + 1),
                "0.4.0",
                "0.4.0"
            ),
            CompatibilityState::Incompatible
        );
    }

    #[test]
    fn delete_self_evolve_worktree_request_serde_roundtrip() {
        let req = ClientRequest::DeleteSelfEvolveWorktree {
            workspace_id: "ws-evolve-1".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: ClientRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            ClientRequest::DeleteSelfEvolveWorktree { workspace_id } => {
                assert_eq!(workspace_id, "ws-evolve-1");
            }
            other => panic!("unexpected decoded variant: {other:?}"),
        }

        // Backwards-compatible default when `workspace_id` is omitted.
        let defaulted: ClientRequest =
            serde_json::from_str(r#"{"type":"delete_self_evolve_worktree"}"#).unwrap();
        assert!(matches!(
            defaulted,
            ClientRequest::DeleteSelfEvolveWorktree { workspace_id } if workspace_id.is_empty()
        ));
    }

    #[test]
    fn workspace_record_n_minus_1_deserialization_and_rename_request_roundtrip() {
        let legacy_json = r#"{
            "id": "ws-legacy",
            "workspace_num": 1,
            "name": "code",
            "primary_server_id": "node-1",
            "root_path": "/home/majian/code"
        }"#;
        let ws: WorkspaceRecord = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(ws.id, "ws-legacy");
        assert_eq!(ws.name, "code");
        assert!(!ws.name_pinned);
        let serialized = serde_json::to_string(&ws).unwrap();
        assert!(!serialized.contains("name_pinned"));

        let pinned = WorkspaceRecord {
            name_pinned: true,
            ..ws
        };
        let pinned_json = serde_json::to_string(&pinned).unwrap();
        assert!(pinned_json.contains("\"name_pinned\":true"));
        let roundtrip: WorkspaceRecord = serde_json::from_str(&pinned_json).unwrap();
        assert!(roundtrip.name_pinned);

        let pin_req = ClientRequest::RenameWorkspace {
            workspace_id: "ws-1".into(),
            name: Some("code1".into()),
        };
        let pin_json = serde_json::to_string(&pin_req).unwrap();
        let decoded_pin: ClientRequest = serde_json::from_str(&pin_json).unwrap();
        assert!(matches!(
            decoded_pin,
            ClientRequest::RenameWorkspace { workspace_id, name }
                if workspace_id == "ws-1" && name.as_deref() == Some("code1")
        ));

        let reset_req: ClientRequest =
            serde_json::from_str(r#"{"type":"rename_workspace","workspace_id":"ws-1"}"#).unwrap();
        assert!(matches!(
            reset_req,
            ClientRequest::RenameWorkspace { workspace_id, name }
                if workspace_id == "ws-1" && name.is_none()
        ));
    }

    #[tokio::test]
    async fn mesh_forward_response_workspace_with_tab_layouts_round_trips() {
        use std::collections::BTreeMap;
        use tmate_domain::{LayoutNode, SplitDirection, TabLayout};

        let mut tab_layouts = BTreeMap::new();
        tab_layouts.insert(
            3,
            TabLayout {
                revision: 7,
                root: LayoutNode::Split {
                    direction: SplitDirection::Row,
                    ratio_milli: 500,
                    first: Box::new(LayoutNode::Leaf {
                        pane_id: "pane-a".into(),
                    }),
                    second: Box::new(LayoutNode::Leaf {
                        pane_id: "pane-b".into(),
                    }),
                },
                updated_at: chrono::Utc::now(),
            },
        );
        tab_layouts.insert(
            12,
            TabLayout {
                revision: 2,
                root: LayoutNode::Leaf {
                    pane_id: "pane-c".into(),
                },
                updated_at: chrono::Utc::now(),
            },
        );
        let ws = WorkspaceRecord {
            id: "ws-win-1".into(),
            workspace_num: 2,
            name: "Pinned Win".into(),
            name_pinned: true,
            primary_server_id: "win-peer".into(),
            root_path: r"C:\Users\majian\code".into(),
            tab_layouts,
            ..Default::default()
        };

        // 1. Exact Mesh forward framing path (`MeshFrame::ForwardResponse` -> `ClientResponse::Workspace`),
        //    which buffers through serde's internal `Content` for both internally & adjacently tagged enums.
        let frame = MeshFrame::ForwardResponse {
            response: Box::new(ClientResponse::Workspace(ws.clone())),
        };
        let raw_json = serde_json::to_string(&frame).unwrap();
        assert!(
            raw_json.contains("\"3\":"),
            "wire format must stay string keys: {raw_json}"
        );
        let mut wire = Vec::new();
        write_frame(&mut wire, &frame).await.unwrap();
        let decoded: MeshFrame = read_frame(&mut &wire[..]).await.unwrap();
        match decoded {
            MeshFrame::ForwardResponse { response } => match *response {
                ClientResponse::Workspace(got) => {
                    assert_eq!(got.id, ws.id);
                    assert_eq!(got.name, ws.name);
                    assert!(got.name_pinned);
                    assert_eq!(got.tab_layouts, ws.tab_layouts);
                }
                other => panic!("expected ClientResponse::Workspace, got {other:?}"),
            },
            other => panic!("expected MeshFrame::ForwardResponse, got {other:?}"),
        }

        // 2. `ClientResponse::Workspaces` through `serde_json::Value` round-trip.
        let list_frame = MeshFrame::ForwardResponse {
            response: Box::new(ClientResponse::Workspaces(vec![ws.clone()])),
        };
        let val = serde_json::to_value(&list_frame).unwrap();
        let decoded_list: MeshFrame = serde_json::from_value(val).unwrap();
        match decoded_list {
            MeshFrame::ForwardResponse { response } => match *response {
                ClientResponse::Workspaces(list) => {
                    assert_eq!(list.len(), 1);
                    assert_eq!(list[0].tab_layouts, ws.tab_layouts);
                }
                other => panic!("expected ClientResponse::Workspaces, got {other:?}"),
            },
            other => panic!("expected MeshFrame::ForwardResponse, got {other:?}"),
        }

        // 3. `#[serde(flatten)]` extra wrapper path (used by forward-compatible L3 envelopes).
        #[derive(Debug, Serialize, Deserialize)]
        struct FlattenedEnvelope {
            ws: WorkspaceRecord,
            #[serde(flatten)]
            extra: BTreeMap<String, serde_json::Value>,
        }
        let env_json = serde_json::json!({
            "ws": ws,
            "future_field": true
        });
        let decoded_env: FlattenedEnvelope = serde_json::from_value(env_json).unwrap();
        assert_eq!(decoded_env.ws.tab_layouts, ws.tab_layouts);
        assert_eq!(
            decoded_env.extra.get("future_field"),
            Some(&serde_json::Value::Bool(true))
        );

        // 4. Invalid non-integer key must error cleanly rather than being silently dropped.
        let bad_json = r#"{
            "id": "ws-bad",
            "workspace_num": 1,
            "name": "bad",
            "primary_server_id": "node-1",
            "root_path": "/tmp",
            "tab_layouts": { "not-a-u32": { "revision": 1, "root": { "type": "leaf", "pane_id": "p1" } } }
        }"#;
        assert!(serde_json::from_str::<WorkspaceRecord>(bad_json).is_err());
    }

    fn find_unguarded_int_key_map_fields(file_label: &str, src: &str) -> Vec<String> {
        let int_types = [
            "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
        ];
        let is_comment = |t: &str| t.starts_with("//") || t.starts_with("/*") || t.starts_with('*');
        let is_non_field_stmt = |t: &str| {
            t.starts_with("fn ")
                || t.starts_with("pub fn ")
                || t.starts_with("pub(crate) fn ")
                || t.starts_with("async fn ")
                || t.starts_with("pub async fn ")
                || t.starts_with("let ")
                || t.starts_with("const ")
                || t.starts_with("static ")
                || t.starts_with("type ")
                || t.starts_with("use ")
                || t.starts_with("impl ")
                || t.starts_with("return ")
                || t.starts_with("where ")
        };

        // Stop scanning at `#[cfg(test)]` so test-only structs are excluded.
        let prod_src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let lines: Vec<&str> = prod_src.lines().collect();
        let mut violations = Vec::new();
        let mut idx = 0;
        while idx < lines.len() {
            let trimmed = lines[idx].trim();
            if trimmed.is_empty() || is_comment(trimmed) {
                idx += 1;
                continue;
            }
            // Join a line ending in `:` with the next line so multi-line field types are caught.
            let (candidate, advance) = if trimmed.ends_with(':') && idx + 1 < lines.len() {
                let next_trimmed = lines[idx + 1].trim();
                (format!("{trimmed} {next_trimmed}"), 2)
            } else {
                (trimmed.to_string(), 1)
            };
            if !is_non_field_stmt(&candidate) {
                let has_int_map = int_types.iter().any(|ty| {
                    candidate.contains(&format!("BTreeMap<{ty},"))
                        || candidate.contains(&format!("HashMap<{ty},"))
                });
                if has_int_map {
                    // Look back across contiguous attribute/comment lines above this field.
                    let mut lookback = idx;
                    let mut has_helper = false;
                    while lookback > 0 {
                        lookback -= 1;
                        let prev = lines[lookback].trim();
                        if prev.contains("serde_int_key_map") {
                            has_helper = true;
                            break;
                        }
                        if prev.is_empty()
                            || prev.ends_with('{')
                            || prev.ends_with('}')
                            || prev.ends_with(';')
                            || (prev.ends_with(',')
                                && prev.contains(':')
                                && !prev.starts_with('#')
                                && !is_comment(prev))
                        {
                            break;
                        }
                    }
                    if !has_helper {
                        violations.push(format!("{file_label}:{}: {candidate}", idx + 1));
                    }
                }
            }
            idx += advance;
        }
        violations
    }

    #[test]
    fn wire_int_key_maps_use_tolerant_serde_helper() {
        // Negative & positive self-test: enum struct-variant, private, and multi-line fields.
        let sample_bad = r#"
enum SampleWire {
    VariantWithIntMap {
        tab_map: BTreeMap<u32, String>,
    },
}
struct PrivateAndMultiline {
    priv_map: HashMap<u64, String>,
    multiline_map:
        BTreeMap<usize, String>,
}
"#;
        let caught = find_unguarded_int_key_map_fields("<sample_bad>", sample_bad);
        assert_eq!(
            caught.len(),
            3,
            "expected enum variant, private, and multiline int-key maps to be caught, got: {caught:?}"
        );
        assert!(caught.iter().any(|v| v.contains("tab_map")));
        assert!(caught.iter().any(|v| v.contains("priv_map")));
        assert!(caught.iter().any(|v| v.contains("multiline_map")));

        let sample_good = r#"
enum SampleWireOk {
    VariantWithIntMap {
        #[serde(default, with = "serde_int_key_map")]
        tab_map: BTreeMap<u32, String>,
    },
}
struct MultilineOk {
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_int_key_map"
    )]
    multiline_map:
        BTreeMap<u32, String>,
}
"#;
        assert!(
            find_unguarded_int_key_map_fields("<sample_good>", sample_good).is_empty(),
            "guarded int-key maps must pass static guard"
        );

        let protocol_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = protocol_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root");
        let dirs = [
            workspace_root.join("crates/domain/src"),
            workspace_root.join("crates/protocol/src"),
        ];

        let mut violations = Vec::new();
        for dir in &dirs {
            for entry in std::fs::read_dir(dir).expect("read src dir") {
                let path = entry.expect("dir entry").path();
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let src = std::fs::read_to_string(&path).expect("read rs file");
                violations.extend(find_unguarded_int_key_map_fields(
                    &path.display().to_string(),
                    &src,
                ));
            }
        }
        assert!(
            violations.is_empty(),
            "integer-keyed map fields in wire types must use `serde_int_key_map`:\n{}",
            violations.join("\n")
        );
    }
}
