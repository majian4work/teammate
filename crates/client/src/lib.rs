//! Shared Client Control Crate (`tmate-client`).
//!
//! Reused by BOTH `apps/desktop` (GPUI) and `apps/tmate` (CLI) to talk strictly to the local
//! `tmated` over Local IPC (Linux UDS / Windows Named Pipe), including automatic detached
//! daemon spawning and protocol version handshake.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

fn spawn_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}
use thiserror::Error;
use tmate_domain::{
    ApprovalId, ApprovalItem, AuditEntry, BotRule, BotRuleId, BotRun, DynamicCredentialKind,
    HindsightConfig, LocalVenv, MemoryEntry, MemoryKind, MentionTarget, PathAlias, PrRecord,
    RuntimeKind, ServerId, ServerRecord, SessionId, SessionRecord, Team, TeamDispatch, TeamId,
    TeamMember, TeamMessage, TeamMessageAuthor, WorkspaceId, WorkspaceRecord,
};
use tmate_protocol::{
    BootstrapPlanSummary, ClientEnvelope, ClientRequest, ClientResponse, CredentialCatalogView,
    DaemonEvent, DaemonStatus, DevContainerInfoView, HandoffReport, IncompatibleEntitiesReport,
    MemoryConfigView, MeshSyncReport, NodeUpgradeOutcome, PROTOCOL_VERSION, PrSyncReport,
    RemoteBootstrapOutcome, RemoteSshProbeResult, RepoDiffFile, SelfEvolveLaunchView,
    SelfEvolvePlanView, TerminalChunk, UpdateCheckReport, UpdateSource, WorkspaceFileContent,
    WorkspaceFileEntry, read_frame, write_frame,
};
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] tmate_protocol::ProtocolError),
    #[error("tmated returned error ({code}): {message}")]
    Remote { code: String, message: String },
    #[error("could not connect to or auto-spawn local tmated at {endpoint}: {reason}")]
    DaemonUnavailable { endpoint: String, reason: String },
    #[error("unexpected response from tmated")]
    UnexpectedResponse,
}

#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub ipc_endpoint: String,
    pub data_dir: Option<PathBuf>,
    pub sandbox_mode: bool,
    pub auto_spawn: bool,
    pub daemon_binary: Option<PathBuf>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        let sandbox_mode = false;
        let data_dir = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("tmate");
        let ipc_endpoint = default_client_ipc_endpoint(&data_dir, sandbox_mode);
        Self {
            ipc_endpoint,
            data_dir: Some(data_dir),
            sandbox_mode,
            auto_spawn: true,
            daemon_binary: find_daemon_binary(),
        }
    }
}

pub fn default_client_ipc_endpoint(data_dir: &Path, sandbox_mode: bool) -> String {
    #[cfg(unix)]
    {
        let _ = sandbox_mode;
        data_dir.join("tmated.sock").to_string_lossy().to_string()
    }
    #[cfg(windows)]
    {
        if sandbox_mode {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in data_dir.to_string_lossy().as_bytes() {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            format!(r"\\.\pipe\tmated-sandbox-{h:016x}")
        } else {
            let _ = data_dir;
            r"\\.\pipe\tmated".to_string()
        }
    }
}

pub fn find_daemon_binary() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "tmated.exe"
    } else {
        "tmated"
    };
    if let Ok(curr) = std::env::current_exe()
        && let Some(dir) = curr.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct TmateClient {
    options: ClientOptions,
}

impl TmateClient {
    pub fn new(options: ClientOptions) -> Self {
        Self { options }
    }

    pub fn connect_default() -> Self {
        Self::new(ClientOptions::default())
    }

    pub fn ipc_endpoint(&self) -> &str {
        &self.options.ipc_endpoint
    }

    /// Ensure the local `tmated` is reachable, auto-spawning it detached if configured.
    pub async fn ensure_connected(&self) -> Result<(), ClientError> {
        if self.ping().await.is_ok() {
            return Ok(());
        }
        if !self.options.auto_spawn {
            return Err(ClientError::DaemonUnavailable {
                endpoint: self.options.ipc_endpoint.clone(),
                reason: "auto_spawn disabled and daemon is not running".into(),
            });
        }

        // Serialize concurrent startup callers (e.g. desktop initial refresh + event stream)
        // so only one `tmated` process is ever spawned.
        let _guard = spawn_lock().lock().await;
        if self.ping().await.is_ok() {
            return Ok(());
        }

        let Some(bin) = self
            .options
            .daemon_binary
            .clone()
            .or_else(find_daemon_binary)
        else {
            return Err(ClientError::DaemonUnavailable {
                endpoint: self.options.ipc_endpoint.clone(),
                reason: "tmated binary not found alongside executable or in PATH".into(),
            });
        };

        spawn_detached_daemon(&bin, &self.options).map_err(|e| ClientError::DaemonUnavailable {
            endpoint: self.options.ipc_endpoint.clone(),
            reason: e.to_string(),
        })?;

        for _ in 0..120 {
            if self.ping().await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Err(ClientError::DaemonUnavailable {
            endpoint: self.options.ipc_endpoint.clone(),
            reason: "timed out waiting for auto-spawned tmated to accept IPC".into(),
        })
    }

    pub async fn send(&self, request: ClientRequest) -> Result<ClientResponse, ClientError> {
        let env = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::new_v4().simple().to_string(),
            idempotency_key: None,
            request,
        };
        let resp = send_ipc_frame(&self.options.ipc_endpoint, &env).await?;
        match resp {
            ClientResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Ok(other),
        }
    }

    pub async fn ping(&self) -> Result<(u32, String), ClientError> {
        match self.send(ClientRequest::Ping).await? {
            ClientResponse::Pong {
                protocol_version,
                daemon_version,
            } => Ok((protocol_version, daemon_version)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn status(&self) -> Result<DaemonStatus, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::GetStatus).await? {
            ClientResponse::Status(s) => Ok(s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_servers(&self) -> Result<Vec<ServerRecord>, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListServers).await? {
            ClientResponse::Servers(s) => Ok(s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_custom_server(
        &self,
        id: String,
        display_name: String,
        hostname: String,
        user: Option<String>,
        port: Option<u16>,
        identity_file: Option<String>,
        default_workspace_root: Option<String>,
    ) -> Result<ServerRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::AddCustomServer {
                id,
                display_name,
                hostname,
                user,
                port,
                identity_file,
                default_workspace_root,
            })
            .await?
        {
            ClientResponse::Server(s) => Ok(*s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn remove_server(&self, server_id: ServerId) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::RemoveServer { server_id }).await? {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn set_server_aliases(
        &self,
        server_id: ServerId,
        path_aliases: Vec<PathAlias>,
        local_venvs: Vec<LocalVenv>,
    ) -> Result<ServerRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SetServerAliases {
                server_id,
                path_aliases,
                local_venvs,
            })
            .await?
        {
            ClientResponse::Server(s) => Ok(*s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn probe_local_server(&self) -> Result<ServerRecord, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ProbeLocalServer).await? {
            ClientResponse::Server(s) => Ok(*s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn probe_remote_ssh(
        &self,
        server_id: ServerId,
    ) -> Result<RemoteSshProbeResult, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ProbeRemoteSsh { server_id })
            .await?
        {
            ClientResponse::RemoteSshProbe(p) => Ok(p),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn build_bootstrap_plan(
        &self,
        server_id: ServerId,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
    ) -> Result<BootstrapPlanSummary, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::BuildBootstrapPlan {
                server_id,
                target_os,
                target_arch,
                release_tag,
            })
            .await?
        {
            ClientResponse::BootstrapPlan(p) => Ok(p),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn execute_remote_bootstrap(
        &self,
        server_id: ServerId,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
    ) -> Result<RemoteBootstrapOutcome, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ExecuteRemoteBootstrap {
                server_id,
                target_os,
                target_arch,
                release_tag,
            })
            .await?
        {
            ClientResponse::BootstrapOutcome(o) => Ok(o),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn push_local_bootstrap(
        &self,
        server_id: ServerId,
    ) -> Result<RemoteBootstrapOutcome, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::PushLocalBootstrap { server_id })
            .await?
        {
            ClientResponse::BootstrapOutcome(o) => Ok(o),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn upgrade_node(
        &self,
        server_id: ServerId,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
    ) -> Result<NodeUpgradeOutcome, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::UpgradeNode {
                server_id,
                source,
                local_bin_dir,
                release_tag,
            })
            .await?
        {
            ClientResponse::UpgradeNodeOutcome(o) => Ok(o),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn check_updates(
        &self,
        force_refresh: bool,
    ) -> Result<UpdateCheckReport, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::CheckUpdates { force_refresh })
            .await?
        {
            ClientResponse::UpdateCheck(r) => Ok(r),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListWorkspaces).await? {
            ClientResponse::Workspaces(w) => Ok(w),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn scan_workspace(
        &self,
        server_id: ServerId,
        root_path: String,
        name: Option<String>,
    ) -> Result<WorkspaceRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ScanWorkspace {
                server_id,
                root_path,
                name,
            })
            .await?
        {
            ClientResponse::Workspace(w) => Ok(w),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn set_workspace_auto_checkpoint(
        &self,
        workspace_id: WorkspaceId,
        enabled: bool,
    ) -> Result<WorkspaceRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SetWorkspaceAutoCheckpoint {
                workspace_id,
                enabled,
            })
            .await?
        {
            ClientResponse::Workspace(w) => Ok(w),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_workspace_files(
        &self,
        working_dir: String,
        server_id: Option<ServerId>,
        subpath: Option<String>,
        max_entries: Option<usize>,
    ) -> Result<Vec<WorkspaceFileEntry>, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ListWorkspaceFiles {
                working_dir,
                server_id,
                subpath,
                max_entries,
            })
            .await?
        {
            ClientResponse::WorkspaceFiles(files) => Ok(files),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn read_workspace_file(
        &self,
        working_dir: String,
        server_id: Option<ServerId>,
        relative_path: String,
    ) -> Result<WorkspaceFileContent, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ReadWorkspaceFile {
                working_dir,
                server_id,
                relative_path,
            })
            .await?
        {
            ClientResponse::WorkspaceFileContent(content) => Ok(content),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn get_workspace_diff(
        &self,
        working_dir: String,
        server_id: Option<ServerId>,
    ) -> Result<Vec<RepoDiffFile>, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::GetWorkspaceDiff {
                working_dir,
                server_id,
            })
            .await?
        {
            ClientResponse::WorkspaceDiff(diffs) => Ok(diffs),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn inspect_devcontainer(
        &self,
        working_dir: String,
        server_id: Option<ServerId>,
    ) -> Result<DevContainerInfoView, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::InspectDevContainer {
                working_dir,
                server_id,
            })
            .await?
        {
            ClientResponse::DevContainerInfo(info) => Ok(info),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionRecord>, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListSessions).await? {
            ClientResponse::Sessions(s) => Ok(s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session(
        &self,
        server_id: ServerId,
        working_dir: String,
        workspace_name: Option<String>,
        title: Option<String>,
        runtime: RuntimeKind,
        use_devcontainer: bool,
        aliases: Vec<String>,
        venv: Option<String>,
        extra_args: Vec<String>,
    ) -> Result<SessionRecord, ClientError> {
        self.create_session_in_workspace(
            server_id,
            working_dir,
            workspace_name,
            title,
            runtime,
            use_devcontainer,
            aliases,
            venv,
            extra_args,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session_in_workspace(
        &self,
        server_id: ServerId,
        working_dir: String,
        workspace_name: Option<String>,
        title: Option<String>,
        runtime: RuntimeKind,
        use_devcontainer: bool,
        aliases: Vec<String>,
        venv: Option<String>,
        extra_args: Vec<String>,
        workspace_id: Option<WorkspaceId>,
        tab_num: Option<u32>,
    ) -> Result<SessionRecord, ClientError> {
        self.create_session_with_size(
            server_id,
            working_dir,
            workspace_name,
            title,
            runtime,
            use_devcontainer,
            aliases,
            venv,
            extra_args,
            workspace_id,
            tab_num,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session_with_size(
        &self,
        server_id: ServerId,
        working_dir: String,
        workspace_name: Option<String>,
        title: Option<String>,
        runtime: RuntimeKind,
        use_devcontainer: bool,
        aliases: Vec<String>,
        venv: Option<String>,
        extra_args: Vec<String>,
        workspace_id: Option<WorkspaceId>,
        tab_num: Option<u32>,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<SessionRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::CreateSession {
                server_id,
                working_dir,
                workspace_name,
                title,
                runtime,
                use_devcontainer,
                aliases,
                venv,
                extra_args,
                workspace_id,
                tab_num,
                cols,
                rows,
            })
            .await?
        {
            ClientResponse::Session(s) => Ok(s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn stop_session(&self, session_id: SessionId) -> Result<SessionRecord, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::StopSession { session_id }).await? {
            ClientResponse::Session(s) => Ok(s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn read_terminal(
        &self,
        session_id: SessionId,
        since_offset: u64,
    ) -> Result<TerminalChunk, ClientError> {
        self.read_terminal_wait(session_id, since_offset, None)
            .await
    }

    pub async fn read_terminal_wait(
        &self,
        session_id: SessionId,
        since_offset: u64,
        wait_ms: Option<u64>,
    ) -> Result<TerminalChunk, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ReadTerminal {
                session_id,
                since_offset,
                wait_ms,
            })
            .await?
        {
            ClientResponse::Terminal(t) => Ok(t),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn write_terminal(
        &self,
        session_id: SessionId,
        data: Vec<u8>,
    ) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::WriteTerminal { session_id, data })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn resize_terminal(
        &self,
        session_id: SessionId,
        cols: u16,
        rows: u16,
    ) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ResizeTerminal {
                session_id,
                cols,
                rows,
            })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn enqueue_session_context(
        &self,
        session_id: SessionId,
        context: String,
        source: Option<String>,
    ) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::EnqueueSessionContext {
                session_id,
                context,
                source,
            })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn mark_session_read(&self, session_id: SessionId) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::MarkSessionRead { session_id })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn get_agent_diagnostics(
        &self,
    ) -> Result<tmate_protocol::AgentDiagnosticsSnapshot, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::GetAgentDiagnostics).await? {
            ClientResponse::AgentDiagnostics(snap) => Ok(snap),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_prs(&self) -> Result<Vec<PrRecord>, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListPrs).await? {
            ClientResponse::Prs(prs) => Ok(prs),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn link_pr(
        &self,
        repo: String,
        number: u64,
        title: String,
        branch: String,
        workspace_id: Option<WorkspaceId>,
        session_id: Option<SessionId>,
    ) -> Result<PrRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::LinkPr {
                repo,
                number,
                title,
                branch,
                workspace_id,
                session_id,
            })
            .await?
        {
            ClientResponse::Pr(pr) => Ok(pr),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn sync_prs(&self, repo: Option<String>) -> Result<PrSyncReport, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::SyncPrs { repo }).await? {
            ClientResponse::PrSync(report) => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_credentials(&self) -> Result<CredentialCatalogView, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListCredentials).await? {
            ClientResponse::Credentials(c) => Ok(c),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn toggle_dynamic_credential(
        &self,
        kind: DynamicCredentialKind,
        enabled: bool,
    ) -> Result<CredentialCatalogView, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ToggleDynamicCredential { kind, enabled })
            .await?
        {
            ClientResponse::Credentials(c) => Ok(c),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn request_dynamic_credential_use(
        &self,
        kind: DynamicCredentialKind,
        reason: String,
        target_host: Option<String>,
        timeout_secs: Option<u64>,
    ) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::RequestDynamicCredentialUse {
                kind,
                reason,
                target_host,
                timeout_secs,
            })
            .await?
        {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_bots(&self) -> Result<(Vec<BotRule>, Vec<BotRun>), ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListBots).await? {
            ClientResponse::Bots { rules, runs } => Ok((rules, runs)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn upsert_bot_rule(&self, rule: BotRule) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::UpsertBotRule { rule }).await? {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn delete_bot_rule(&self, rule_id: BotRuleId) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::DeleteBotRule { rule_id }).await? {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn trigger_bot_now(&self, rule_id: BotRuleId) -> Result<BotRun, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::TriggerBotNow { rule_id }).await? {
            ClientResponse::BotRun(run) => Ok(run),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_approvals(&self) -> Result<Vec<ApprovalItem>, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListApprovals).await? {
            ClientResponse::Approvals(a) => Ok(a),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn resolve_approval(
        &self,
        approval_id: ApprovalId,
        approved: bool,
        expected_version: u64,
    ) -> Result<ApprovalItem, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ResolveApproval {
                approval_id,
                approved,
                expected_version,
            })
            .await?
        {
            ClientResponse::Approval(a) => Ok(a),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn handoff_workspace(
        &self,
        workspace_id: WorkspaceId,
        target_server_id: ServerId,
        target_root_path: Option<String>,
    ) -> Result<HandoffReport, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::HandoffWorkspace {
                workspace_id,
                target_server_id,
                target_root_path,
            })
            .await?
        {
            ClientResponse::Handoff(h) => Ok(h),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn remote_verify(
        &self,
        workspace_id: WorkspaceId,
        target_server_id: ServerId,
        command: String,
    ) -> Result<HandoffReport, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::RemoteVerify {
                workspace_id,
                target_server_id,
                command,
            })
            .await?
        {
            ClientResponse::Handoff(h) => Ok(h),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn plan_self_evolve(
        &self,
        idea: String,
        agent: RuntimeKind,
        target_server_id: ServerId,
    ) -> Result<SelfEvolvePlanView, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::PlanSelfEvolve {
                idea,
                agent,
                target_server_id,
            })
            .await?
        {
            ClientResponse::SelfEvolvePlan(p) => Ok(p),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn launch_self_evolve(
        &self,
        idea: String,
        agent: RuntimeKind,
        target_server_id: ServerId,
    ) -> Result<SelfEvolveLaunchView, ClientError> {
        self.launch_self_evolve_with_profile(idea, agent, target_server_id, None)
            .await
    }

    pub async fn launch_self_evolve_with_profile(
        &self,
        idea: String,
        agent: RuntimeKind,
        target_server_id: ServerId,
        agent_profile: Option<String>,
    ) -> Result<SelfEvolveLaunchView, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::LaunchSelfEvolve {
                idea,
                agent,
                target_server_id,
                agent_profile,
            })
            .await?
        {
            ClientResponse::SelfEvolveLaunched(v) => Ok(*v),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn remember_note(
        &self,
        workspace_name: String,
        kind: MemoryKind,
        content: String,
        tags: Vec<String>,
    ) -> Result<MemoryEntry, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::RememberNote {
                workspace_name,
                kind,
                content,
                tags,
            })
            .await?
        {
            ClientResponse::MemoryEntry(entry) => Ok(entry),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn recall_memory(
        &self,
        workspace_name: Option<String>,
        query: String,
        limit: Option<usize>,
    ) -> Result<Vec<MemoryEntry>, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::RecallMemory {
                workspace_name,
                query,
                limit,
            })
            .await?
        {
            ClientResponse::MemoryEntries(entries) => Ok(entries),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn get_memory_config(&self) -> Result<MemoryConfigView, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::GetMemoryConfig).await? {
            ClientResponse::MemoryConfig(cfg) => Ok(cfg),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn set_memory_config(
        &self,
        config: HindsightConfig,
    ) -> Result<MemoryConfigView, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::SetMemoryConfig { config }).await? {
            ClientResponse::MemoryConfig(cfg) => Ok(cfg),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn get_dotenv_config(&self) -> Result<tmate_domain::DotenvConfig, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::GetDotenvConfig).await? {
            ClientResponse::DotenvConfig(cfg) => Ok(cfg),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn save_dotenv_config(
        &self,
        config: tmate_domain::DotenvConfig,
    ) -> Result<tmate_domain::DotenvConfig, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SaveDotenvConfig { config })
            .await?
        {
            ClientResponse::DotenvConfig(cfg) => Ok(cfg),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn create_join_token(&self) -> Result<(String, String), ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::CreateJoinToken).await? {
            ClientResponse::JoinToken { token, mesh_addr } => Ok((token, mesh_addr)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn join_peer(&self, peer_addr: String, token: String) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::JoinPeer { peer_addr, token })
            .await?
        {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn sync_mesh_now(&self) -> Result<MeshSyncReport, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::SyncMeshNow).await? {
            ClientResponse::MeshSync(report) => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_audit_log(&self, limit: usize) -> Result<Vec<AuditEntry>, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListAuditLog { limit }).await? {
            ClientResponse::AuditLog(entries) => Ok(entries),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn rename_server(
        &self,
        server_id: ServerId,
        display_name: String,
    ) -> Result<ServerRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::RenameServer {
                server_id,
                display_name,
            })
            .await?
        {
            ClientResponse::Server(s) => Ok(*s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_teams(&self) -> Result<Vec<Team>, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListTeams).await? {
            ClientResponse::Teams(teams) => Ok(teams),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn create_team(
        &self,
        name: String,
        description: String,
        members: Vec<TeamMember>,
    ) -> Result<Team, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::CreateTeam {
                name,
                description,
                members,
            })
            .await?
        {
            ClientResponse::Team(t) => Ok(*t),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn update_team(
        &self,
        team_id: TeamId,
        name: Option<String>,
        description: Option<String>,
        handoff_generation: Option<u64>,
        active_group_id: Option<String>,
        require_chain_approval: Option<bool>,
    ) -> Result<Team, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::UpdateTeam {
                team_id,
                name,
                description,
                handoff_generation,
                active_group_id,
                require_chain_approval,
            })
            .await?
        {
            ClientResponse::Team(t) => Ok(*t),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn delete_team(&self, team_id: TeamId) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::DeleteTeam { team_id }).await? {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn add_team_member(
        &self,
        team_id: TeamId,
        member: TeamMember,
    ) -> Result<Team, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::AddTeamMember { team_id, member })
            .await?
        {
            ClientResponse::Team(t) => Ok(*t),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn remove_team_member(
        &self,
        team_id: TeamId,
        workspace_id: WorkspaceId,
    ) -> Result<Team, ClientError> {
        self.remove_team_member_pane(team_id, workspace_id, None)
            .await
    }

    pub async fn remove_team_member_pane(
        &self,
        team_id: TeamId,
        workspace_id: WorkspaceId,
        session_id: Option<SessionId>,
    ) -> Result<Team, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::RemoveTeamMember {
                team_id,
                workspace_id,
                session_id,
            })
            .await?
        {
            ClientResponse::Team(t) => Ok(*t),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_team_messages(
        &self,
        team_id: TeamId,
        limit: Option<usize>,
        before_ms: Option<i64>,
    ) -> Result<Vec<TeamMessage>, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ListTeamMessages {
                team_id,
                limit,
                before_ms,
            })
            .await?
        {
            ClientResponse::TeamMessages(msgs) => Ok(msgs),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn send_team_message(
        &self,
        team_id: TeamId,
        body: String,
        mentions: Vec<MentionTarget>,
        author: Option<TeamMessageAuthor>,
        reply_to_message_id: Option<String>,
        hop_depth: u32,
    ) -> Result<TeamMessage, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SendTeamMessage {
                team_id,
                body,
                mentions,
                author,
                reply_to_message_id,
                hop_depth,
            })
            .await?
        {
            ClientResponse::TeamMessage(msg) => Ok(*msg),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn cancel_team_dispatch(
        &self,
        dispatch_id: String,
        interrupt_and_send: bool,
    ) -> Result<TeamDispatch, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::CancelTeamDispatch {
                dispatch_id,
                interrupt_and_send,
            })
            .await?
        {
            ClientResponse::TeamDispatch(d) => Ok(*d),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_incompatible_entities(
        &self,
    ) -> Result<IncompatibleEntitiesReport, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListIncompatibleEntities).await? {
            ClientResponse::IncompatibleEntities(report) => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn set_incompatible_policy(
        &self,
        ignore_incompatible: bool,
    ) -> Result<IncompatibleEntitiesReport, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SetIncompatiblePolicy {
                ignore_incompatible,
            })
            .await?
        {
            ClientResponse::IncompatibleEntities(report) => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn cleanup_incompatible_runner(
        &self,
        session_id: SessionId,
    ) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::CleanupIncompatibleRunner { session_id })
            .await?
        {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn forget_incompatible_peer(&self, node_id: String) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ForgetIncompatiblePeer { node_id })
            .await?
        {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn shutdown_daemon(&self) -> Result<String, ClientError> {
        match self.send(ClientRequest::ShutdownDaemon).await? {
            ClientResponse::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Gracefully shut down the currently running local `tmated` (leaving detached
    /// `tmate-runner` sessions untouched) and immediately auto-spawn the latest binary.
    pub async fn restart_local_daemon(&self) -> Result<DaemonStatus, ClientError> {
        if self.ping().await.is_ok() {
            let _ = self.shutdown_daemon().await;
            for _ in 0..60 {
                if self.ping().await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        self.ensure_connected().await?;
        self.status().await
    }

    /// Stream live Mesh/daemon events (`tmate events --json` & desktop live view updates).
    pub async fn stream_events<F>(&self, since_seq: u64, mut on_event: F) -> Result<(), ClientError>
    where
        F: FnMut(DaemonEvent) -> bool,
    {
        self.ensure_connected().await?;
        let env = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::new_v4().simple().to_string(),
            idempotency_key: None,
            request: ClientRequest::SubscribeEvents { since_seq },
        };

        #[cfg(unix)]
        {
            let mut stream = tokio::net::UnixStream::connect(&self.options.ipc_endpoint).await?;
            write_frame(&mut stream, &env).await?;
            loop {
                match read_frame::<_, ClientResponse>(&mut stream).await {
                    Ok(ClientResponse::Event(ev)) => {
                        if !on_event(ev) {
                            break;
                        }
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            let mut stream = open_windows_named_pipe(&self.options.ipc_endpoint).await?;
            write_frame(&mut stream, &env).await?;
            loop {
                match read_frame::<_, ClientResponse>(&mut stream).await {
                    Ok(ClientResponse::Event(ev)) => {
                        if !on_event(ev) {
                            break;
                        }
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
async fn open_windows_named_pipe(
    endpoint: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions as PipeClientOptions;
    const ERROR_PIPE_BUSY: i32 = 231;

    for _ in 0..200 {
        match PipeClientOptions::new().open(endpoint) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Err(e) => return Err(e),
        }
    }
    PipeClientOptions::new().open(endpoint)
}

async fn send_ipc_frame(
    endpoint: &str,
    env: &ClientEnvelope,
) -> Result<ClientResponse, ClientError> {
    #[cfg(unix)]
    {
        let mut stream = tokio::net::UnixStream::connect(endpoint).await?;
        write_frame(&mut stream, env).await?;
        let resp: ClientResponse = read_frame(&mut stream).await?;
        Ok(resp)
    }
    #[cfg(windows)]
    {
        let mut stream = open_windows_named_pipe(endpoint).await?;
        write_frame(&mut stream, env).await?;
        let resp: ClientResponse = read_frame(&mut stream).await?;
        Ok(resp)
    }
}

fn spawn_detached_daemon(bin: &Path, options: &ClientOptions) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(bin);
    if let Some(dir) = &options.data_dir {
        cmd.arg("--data-dir").arg(dir);
    }
    cmd.arg("--ipc").arg(&options.ipc_endpoint);
    if options.sandbox_mode {
        cmd.arg("--sandbox");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc_setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    }

    cmd.spawn()?;
    Ok(())
}

#[cfg(unix)]
fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}
