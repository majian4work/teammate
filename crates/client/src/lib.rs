//! Shared Client Control Crate (`tmate-client`).
//!
//! Reused by BOTH `apps/desktop` (GPUI) and `apps/tmate` (CLI) to talk strictly to the local
//! `tmated` over Local IPC (Linux UDS / Windows Named Pipe), including automatic detached
//! daemon spawning and protocol version handshake.

pub mod epoch2;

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
    ApprovalId, ApprovalItem, AuditEntry, BotRule, BotRuleId, BotRun, Dispatch, DispatchMode,
    DispatchOrigin, DispatchStatus, DynamicCredentialKind, LocalVenv, MentionTarget, PaneId,
    PaneRecord, PathAlias, RuntimeKind, ServerId, ServerRecord, Team, TeamId, TeamMember,
    TeamMessage, TeamMessageAuthor, TeamPostIntent, TeamReportDelivery, TodoItem, WorkspaceId,
    WorkspaceRecord,
};
use tmate_protocol::{
    BootstrapPlanSummary, ClientEnvelope, ClientRequest, ClientResponse, CredentialCatalogView,
    DaemonEvent, DaemonStatus, DataDirKind, DevContainerInfoView, EPOCH,
    IncompatibleEntitiesReport, IncompatiblePeerInfo, IncompatibleRunnerInfo, L0_SUPPORTED,
    L0Envelope, L0Request, L0Response, MIN_COMPAT_PROTOCOL_VERSION, MeshSyncReport,
    NodeUpgradeOutcome, PROTOCOL_VERSION, RemoteBootstrapOutcome, RemoteSshProbeResult,
    RepoDiffFile, SelfEvolveLaunchView, SelfEvolvePlanView, TerminalChunk, TerminalHistoryLine,
    TerminalHistoryMatch, UpdateCheckReport, UpdateSource, WorkspaceFileContent,
    WorkspaceFileEntry, default_control_capabilities, is_compatible_version, negotiate_l0_version,
    read_frame, write_frame,
};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlHelloInfo {
    pub epoch: u32,
    pub negotiated_l0: Option<u32>,
    pub l0_supported: [u32; 2],
    pub app_version: String,
    pub protocol_version: u32,
    pub min_supported_protocol: u32,
    pub control_capabilities: Vec<String>,
    pub pid: u32,
    pub data_dir_kind: DataDirKind,
}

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
    #[error(
        "{}",
        format_protocol_mismatch_error(
            daemon_version,
            *protocol_version,
            *foreign,
            *pid
        )
    )]
    ProtocolMismatch {
        daemon_version: String,
        protocol_version: u32,
        min_compat_version: u32,
        l0_overlap: bool,
        foreign: bool,
        pid: u32,
    },
    #[error("unexpected response from tmated")]
    UnexpectedResponse,
}

fn format_protocol_mismatch_error(
    daemon_version: &str,
    protocol_version: u32,
    foreign: bool,
    pid: u32,
) -> String {
    let pid_part = if pid > 0 {
        format!(" (pid {pid})")
    } else {
        String::new()
    };
    if foreign {
        format!(
            "protocol mismatch with local tmated: unrecognized / foreign tmated{pid_part} is running (expected epoch {EPOCH}, client={} protocol v{PROTOCOL_VERSION}) — run 'tmate daemon restart' or reinstall",
            tmate_domain::FULL_VERSION
        )
    } else {
        format!(
            "protocol mismatch with local tmated (daemon={daemon_version} protocol v{protocol_version}{pid_part}, client={} protocol v{PROTOCOL_VERSION})",
            tmate_domain::FULL_VERSION
        )
    }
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
            daemon_binary: None,
        }
    }
}

pub fn default_client_ipc_endpoint(data_dir: &Path, sandbox_mode: bool) -> String {
    tmate_protocol::ssh_contract::ipc_endpoint_name(
        tmate_protocol::ssh_contract::ContractOs::current(),
        &data_dir.to_string_lossy(),
        sandbox_mode,
    )
}

/// Locates the `tmated` to auto-spawn: the standard install directory first (unless
/// `sandbox_mode`), so a client started from a build directory never launches a build-directory
/// daemon over the installed one. See [`tmate_protocol::platform::BinarySearch`].
pub fn find_daemon_binary(sandbox_mode: bool) -> Option<PathBuf> {
    daemon_binary_search(sandbox_mode).resolve(
        tmate_protocol::platform::ServiceBinary::Daemon,
        Path::is_file,
    )
}

fn daemon_binary_search(sandbox_mode: bool) -> tmate_protocol::platform::BinarySearch {
    daemon_binary_search_for(
        sandbox_mode,
        tmate_protocol::platform::current_exe_is_teammate_product(),
    )
}

/// Only a non-sandbox `tmate` / `tmate-desktop` may reach the standard install directory; a test
/// harness embedding this crate resolves like `--sandbox`.
fn daemon_binary_search_for(
    sandbox_mode: bool,
    product_process: bool,
) -> tmate_protocol::platform::BinarySearch {
    let exe_dirs = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .into_iter()
        .collect();
    tmate_protocol::platform::BinarySearch::from_env(
        tmate_protocol::platform::ServiceBinary::Daemon,
        sandbox_mode || !product_process,
        exe_dirs,
    )
}

#[derive(Debug, Clone)]
pub struct TmateClient {
    options: ClientOptions,
    upgrade_wait_budget: Duration,
}

impl TmateClient {
    pub fn new(options: ClientOptions) -> Self {
        Self {
            options,
            upgrade_wait_budget: Duration::from_secs(25),
        }
    }

    /// Return a cloned client that waits at most `budget` when `upgrade-in-progress.json` is
    /// active instead of auto-spawning. Pass `Duration::ZERO` on latency-sensitive UI startup
    /// paths so they fail fast and let background tasks reconnect.
    pub fn with_upgrade_wait_budget(&self, budget: Duration) -> Self {
        Self {
            options: self.options.clone(),
            upgrade_wait_budget: budget,
        }
    }

    pub fn connect_default() -> Self {
        Self::new(ClientOptions::default())
    }

    pub fn ipc_endpoint(&self) -> &str {
        &self.options.ipc_endpoint
    }

    /// Probe the daemon via L0 `ControlHello` and classify transport failure vs. protocol mismatch.
    async fn probe_l0_hello(&self) -> Result<ControlHelloInfo, ClientError> {
        let info = match self.control_hello().await {
            Ok(info) => info,
            Err(ClientError::Protocol(tmate_protocol::ProtocolError::Serde(_)))
            | Err(ClientError::Protocol(tmate_protocol::ProtocolError::Eof))
            | Err(ClientError::UnexpectedResponse)
            | Err(ClientError::Remote { .. }) => {
                // Connected to a foreign daemon that cannot speak Epoch 1 L0 ControlHello.
                let pid = self.probe_local_ipc_server_pid().await.unwrap_or(0);
                return Err(ClientError::ProtocolMismatch {
                    daemon_version: "unrecognized".to_string(),
                    protocol_version: 0,
                    min_compat_version: 0,
                    l0_overlap: false,
                    foreign: true,
                    pid,
                });
            }
            Err(other) => return Err(other),
        };

        if info.epoch != EPOCH {
            return Err(ClientError::ProtocolMismatch {
                daemon_version: if info.app_version.is_empty() {
                    "unrecognized".to_string()
                } else {
                    info.app_version
                },
                protocol_version: info.protocol_version,
                min_compat_version: info.min_supported_protocol,
                l0_overlap: false,
                foreign: true,
                pid: info.pid,
            });
        }

        let l0_overlap = info.negotiated_l0.is_some();
        let business_compat = is_compatible_version(info.protocol_version)
            && (info.min_supported_protocol == 0
                || info.min_supported_protocol <= PROTOCOL_VERSION);

        if !l0_overlap || !business_compat {
            return Err(ClientError::ProtocolMismatch {
                daemon_version: info.app_version,
                protocol_version: info.protocol_version,
                min_compat_version: info.min_supported_protocol,
                l0_overlap,
                foreign: false,
                pid: info.pid,
            });
        }

        Ok(info)
    }

    /// Best-effort OS query for the PID owning the local IPC endpoint (Windows Named Pipe
    /// `GetNamedPipeServerProcessId`, Unix `SO_PEERCRED` / `LOCAL_PEERPID`).
    pub async fn probe_local_ipc_server_pid(&self) -> Option<u32> {
        probe_ipc_server_pid(&self.options.ipc_endpoint, self.options.data_dir.as_deref()).await
    }

    /// Stop the local `tmated` via L0 `ControlShutdown`, falling back to OS PID termination
    /// if the daemon does not exit cleanly.
    pub async fn stop_local_daemon(&self) -> Result<String, ClientError> {
        let old_pid = match self.control_hello().await {
            Ok(info) => Some(info.pid),
            Err(e) if Self::is_transport_unavailable(&e) => {
                return Ok("tmated is not running".to_string());
            }
            Err(_) => self.probe_local_ipc_server_pid().await,
        };

        // 1. Try L0 ControlShutdown first (exits the daemon cleanly if it speaks Epoch 1 L0).
        let graceful_sent = self.shutdown_daemon().await.is_ok();

        // 2. If a graceful shutdown was accepted, wait up to 3s for the old daemon's IPC endpoint to close.
        if graceful_sent {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                match self.control_hello().await {
                    Err(e) if Self::is_transport_unavailable(&e) => {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        return Ok("tmated stopped".to_string());
                    }
                    Ok(info) if old_pid.is_some_and(|p| info.pid != p) => {
                        return Ok("tmated stopped".to_string());
                    }
                    _ => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        } else if let Err(e) = self.control_hello().await
            && Self::is_transport_unavailable(&e)
        {
            return Ok("tmated stopped".to_string());
        }

        // 4. Fallback: terminate the process owning the IPC endpoint directly (forced stop).
        if let Some(pid) = old_pid.filter(|&p| p > 0 && p != std::process::id())
            && terminate_process_by_pid(pid)
        {
            let kill_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < kill_deadline {
                if let Err(e) = self.control_hello().await
                    && Self::is_transport_unavailable(&e)
                {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    return Ok(format!("tmated (pid {pid}) terminated"));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        Err(ClientError::DaemonUnavailable {
            endpoint: self.options.ipc_endpoint.clone(),
            reason: "timed out waiting for existing tmated to stop".to_string(),
        })
    }

    /// Stop any running local `tmated` (including pre-L0 legacy daemons) and spawn a fresh
    /// `tmated` binary, verifying L0 `ControlHello` with a new PID.
    pub async fn restart_local_daemon(&self) -> Result<ControlHelloInfo, ClientError> {
        let old_pid = match self.control_hello().await {
            Ok(info) => Some(info.pid),
            Err(e) if Self::is_transport_unavailable(&e) => None,
            Err(_) => self.probe_local_ipc_server_pid().await,
        };

        if old_pid.is_some() {
            self.stop_local_daemon().await?;
        }

        let Some(bin) = self
            .options
            .daemon_binary
            .clone()
            .or_else(|| find_daemon_binary(self.options.sandbox_mode))
        else {
            return Err(ClientError::DaemonUnavailable {
                endpoint: self.options.ipc_endpoint.clone(),
                reason: "tmated binary not found in the install directory, alongside the executable, or in PATH".into(),
            });
        };

        spawn_detached_daemon(&bin, &self.options).map_err(|e| ClientError::DaemonUnavailable {
            endpoint: self.options.ipc_endpoint.clone(),
            reason: e.to_string(),
        })?;

        for _ in 0..150 {
            match self.probe_l0_hello().await {
                Ok(info) if old_pid.is_none_or(|p| info.pid != p) => return Ok(info),
                Ok(_) => {}
                Err(e) if !Self::is_transport_unavailable(&e) => return Err(e),
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        Err(ClientError::DaemonUnavailable {
            endpoint: self.options.ipc_endpoint.clone(),
            reason: "timed out waiting for restarted tmated to accept IPC".into(),
        })
    }

    fn is_transport_unavailable(err: &ClientError) -> bool {
        matches!(
            err,
            ClientError::Io(_) | ClientError::Protocol(tmate_protocol::ProtocolError::Io(_))
        )
    }

    fn effective_data_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.options.data_dir {
            return Some(dir.clone());
        }
        #[cfg(unix)]
        {
            Path::new(&self.options.ipc_endpoint)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Ensure the local `tmated` is reachable and protocol-compatible, auto-spawning it detached
    /// ONLY on transport failure (pipe/socket not present / connect refused).
    ///
    /// While `<data_dir>/upgrade-in-progress.json` is active (unexpired and `helper_pid` alive),
    /// this method NEVER auto-spawns a competing `tmated` — it waits and reconnects with bounded
    /// backoff so the detached upgrade/rollback helper owns the lifecycle transition cleanly.
    pub async fn ensure_connected(&self) -> Result<(), ClientError> {
        match self.probe_l0_hello().await {
            Ok(_) => return Ok(()),
            Err(e) if !Self::is_transport_unavailable(&e) => return Err(e),
            Err(_) => {}
        }
        if !self.options.auto_spawn {
            return Err(ClientError::DaemonUnavailable {
                endpoint: self.options.ipc_endpoint.clone(),
                reason: "auto_spawn disabled and daemon is not running".into(),
            });
        }

        if let Some(data_dir) = self.effective_data_dir()
            && is_upgrade_in_progress_active(&data_dir)
        {
            // Wait outside `spawn_lock` so a long-waiting background caller never blocks a
            // zero-budget UI first-paint caller.
            if self.upgrade_wait_budget.is_zero() {
                return Err(ClientError::DaemonUnavailable {
                    endpoint: self.options.ipc_endpoint.clone(),
                    reason: "daemon upgrade in progress; skipping auto-spawn".into(),
                });
            }
            let started = std::time::Instant::now();
            let mut backoff = Duration::from_millis(100);
            while started.elapsed() < self.upgrade_wait_budget {
                let remaining = self.upgrade_wait_budget.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    break;
                }
                tokio::time::sleep(backoff.min(remaining)).await;
                match self.probe_l0_hello().await {
                    Ok(_) => return Ok(()),
                    Err(e) if !Self::is_transport_unavailable(&e) => return Err(e),
                    Err(_) => {}
                }
                if !is_upgrade_in_progress_active(&data_dir) {
                    break;
                }
                backoff = (backoff + Duration::from_millis(100)).min(Duration::from_millis(500));
            }
            if is_upgrade_in_progress_active(&data_dir) {
                return Err(ClientError::DaemonUnavailable {
                    endpoint: self.options.ipc_endpoint.clone(),
                    reason: "daemon upgrade in progress; timed out waiting for reconnect".into(),
                });
            }
            match self.probe_l0_hello().await {
                Ok(_) => return Ok(()),
                Err(e) if !Self::is_transport_unavailable(&e) => return Err(e),
                Err(_) => {}
            }
        }

        // Serialize concurrent startup callers (e.g. desktop initial refresh + event stream)
        // so only one `tmated` process is ever spawned.
        let _guard = spawn_lock().lock().await;
        match self.probe_l0_hello().await {
            Ok(_) => return Ok(()),
            Err(e) if !Self::is_transport_unavailable(&e) => return Err(e),
            Err(_) => {}
        }
        if let Some(data_dir) = self.effective_data_dir()
            && is_upgrade_in_progress_active(&data_dir)
        {
            return Err(ClientError::DaemonUnavailable {
                endpoint: self.options.ipc_endpoint.clone(),
                reason: "daemon upgrade in progress; skipping auto-spawn".into(),
            });
        }

        let Some(bin) = self
            .options
            .daemon_binary
            .clone()
            .or_else(|| find_daemon_binary(self.options.sandbox_mode))
        else {
            return Err(ClientError::DaemonUnavailable {
                endpoint: self.options.ipc_endpoint.clone(),
                reason: "tmated binary not found in the install directory, alongside the executable, or in PATH".into(),
            });
        };

        spawn_detached_daemon(&bin, &self.options).map_err(|e| ClientError::DaemonUnavailable {
            endpoint: self.options.ipc_endpoint.clone(),
            reason: e.to_string(),
        })?;

        for _ in 0..120 {
            match self.probe_l0_hello().await {
                Ok(_) => return Ok(()),
                Err(e) if !Self::is_transport_unavailable(&e) => return Err(e),
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Err(ClientError::DaemonUnavailable {
            endpoint: self.options.ipc_endpoint.clone(),
            reason: "timed out waiting for auto-spawned tmated to accept IPC".into(),
        })
    }

    /// Send an L0 Bootstrap / Upgrade Plane request (works even when L1/L2 `PROTOCOL_VERSION` mismatches).
    pub async fn send_l0(&self, request: L0Request) -> Result<L0Response, ClientError> {
        let env = L0Envelope::new(Uuid::new_v4().simple().to_string(), request);
        let resp = send_l0_ipc_frame(&self.options.ipc_endpoint, &env).await?;
        match resp {
            L0Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Ok(other),
        }
    }

    /// Execute an L0 `ControlHello` handshake without rejecting business protocol mismatches.
    pub async fn control_hello(&self) -> Result<ControlHelloInfo, ClientError> {
        let data_dir_kind = if self.options.sandbox_mode {
            DataDirKind::Sandbox
        } else {
            DataDirKind::Prod
        };
        let resp = self
            .send_l0(L0Request::ControlHello {
                l0_supported: L0_SUPPORTED,
                app_version: tmate_domain::FULL_VERSION.to_string(),
                protocol_version: PROTOCOL_VERSION,
                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                control_capabilities: default_control_capabilities(),
                pid: std::process::id(),
                data_dir_kind,
            })
            .await?;
        match resp {
            L0Response::ControlHelloAck {
                epoch,
                l0_supported,
                app_version,
                protocol_version,
                min_supported_protocol,
                control_capabilities,
                pid,
                data_dir_kind,
                ..
            } => Ok(ControlHelloInfo {
                epoch,
                negotiated_l0: negotiate_l0_version(L0_SUPPORTED, l0_supported),
                l0_supported,
                app_version,
                protocol_version,
                min_supported_protocol,
                control_capabilities,
                pid,
                data_dir_kind,
            }),
            _ => Err(ClientError::UnexpectedResponse),
        }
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
        let info = self.control_hello().await?;
        Ok((info.protocol_version, info.app_version))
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
        self.add_custom_server_with_verify(
            id,
            display_name,
            hostname,
            user,
            port,
            identity_file,
            default_workspace_root,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_custom_server_with_verify(
        &self,
        id: String,
        display_name: String,
        hostname: String,
        user: Option<String>,
        port: Option<u16>,
        identity_file: Option<String>,
        default_workspace_root: Option<String>,
        verify_ssh: bool,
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
                verify_ssh,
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
                target_host: None,
                target_user: None,
                target_port: None,
                delegated: false,
                initiator_mesh_addr: None,
                initiator_join_token: None,
                expected_node_id: None,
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
        match self
            .control_upgrade(
                Some(server_id.clone()),
                source,
                local_bin_dir,
                release_tag,
                false,
            )
            .await?
        {
            L0Response::UpgradeResult {
                target,
                upgraded,
                strategy,
                previous_version,
                new_version,
                message,
                ..
            } => Ok(NodeUpgradeOutcome {
                server_id: if target.is_empty() { server_id } else { target },
                succeeded: upgraded,
                method: strategy,
                previous_version,
                new_version,
                restarted_daemon: upgraded,
                desktop_updated: false,
                desktop_bin_path: None,
                error_code: if !upgraded && message.contains("install_dir_not_writable:") {
                    Some("install_dir_not_writable".to_string())
                } else {
                    None
                },
                message,
            }),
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

    pub async fn watch_workspace_files(
        &self,
        workspace_id: WorkspaceId,
        working_dir: String,
        server_id: Option<ServerId>,
        rel_dir: String,
        viewer_id: String,
        lease_secs: Option<u64>,
    ) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::WatchWorkspaceFiles {
                workspace_id,
                working_dir,
                server_id,
                rel_dir,
                viewer_id,
                viewer_node_id: None,
                lease_secs,
            })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn unwatch_workspace_files(
        &self,
        workspace_id: WorkspaceId,
        server_id: Option<ServerId>,
        rel_dir: String,
        viewer_id: String,
    ) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::UnwatchWorkspaceFiles {
                workspace_id,
                server_id,
                rel_dir,
                viewer_id,
                viewer_node_id: None,
            })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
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

    pub async fn list_panes(&self) -> Result<Vec<PaneRecord>, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ListPanes).await? {
            ClientResponse::Panes(s) => Ok(s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_pane(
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
    ) -> Result<PaneRecord, ClientError> {
        self.create_pane_in_workspace(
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
    pub async fn create_pane_in_workspace(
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
    ) -> Result<PaneRecord, ClientError> {
        self.create_pane_with_size(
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
    pub async fn create_pane_with_size(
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
    ) -> Result<PaneRecord, ClientError> {
        self.create_pane_with_options(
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
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_pane_with_options(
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
        new_workspace: bool,
    ) -> Result<PaneRecord, ClientError> {
        self.create_pane_request(ClientRequest::CreatePane {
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
            new_workspace,
            spawn: None,
        })
        .await
    }

    /// Send a fully built `ClientRequest::CreatePane` (e.g. with a delegation `spawn`).
    pub async fn create_pane_request(
        &self,
        request: ClientRequest,
    ) -> Result<PaneRecord, ClientError> {
        if !matches!(request, ClientRequest::CreatePane { .. }) {
            return Err(ClientError::UnexpectedResponse);
        }
        self.ensure_connected().await?;
        match self.send(request).await? {
            ClientResponse::Pane(s) => Ok(*s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn stop_pane(&self, pane_id: PaneId) -> Result<PaneRecord, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::StopPane { pane_id }).await? {
            ClientResponse::Pane(s) => Ok(*s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn read_terminal(
        &self,
        pane_id: PaneId,
        since_offset: u64,
    ) -> Result<TerminalChunk, ClientError> {
        self.read_terminal_wait(pane_id, since_offset, None).await
    }

    pub async fn read_terminal_wait(
        &self,
        pane_id: PaneId,
        since_offset: u64,
        wait_ms: Option<u64>,
    ) -> Result<TerminalChunk, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ReadTerminal {
                pane_id,
                since_offset,
                wait_ms,
            })
            .await?
        {
            ClientResponse::Terminal(t) => Ok(t),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn read_terminal_history(
        &self,
        pane_id: PaneId,
        before_seq: Option<u64>,
        limit: u32,
        generation: Option<u64>,
    ) -> Result<(Vec<TerminalHistoryLine>, u64, u64, u64, bool), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ReadTerminalHistory {
                pane_id,
                before_seq,
                limit,
                generation,
            })
            .await?
        {
            ClientResponse::TerminalHistoryPage {
                lines,
                total_history_lines,
                oldest_seq,
                history_generation,
                has_more,
                ..
            } => Ok((
                lines,
                total_history_lines,
                oldest_seq,
                history_generation,
                has_more,
            )),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn search_terminal_history(
        &self,
        pane_id: PaneId,
        query: String,
        case_sensitive: bool,
        max_matches: Option<u32>,
    ) -> Result<(Vec<TerminalHistoryMatch>, u64, u64, u64, bool), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SearchTerminalHistory {
                pane_id,
                query,
                case_sensitive,
                max_matches,
            })
            .await?
        {
            ClientResponse::TerminalHistorySearchMatches {
                matches,
                total_history_lines,
                oldest_seq,
                history_generation,
                truncated,
                ..
            } => Ok((
                matches,
                total_history_lines,
                oldest_seq,
                history_generation,
                truncated,
            )),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn set_terminal_scrollback_lines(
        &self,
        lines: u32,
    ) -> Result<DaemonStatus, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SetTerminalScrollbackLines { lines })
            .await?
        {
            ClientResponse::Status(s) => Ok(s),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn write_terminal(&self, pane_id: PaneId, data: Vec<u8>) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::WriteTerminal { pane_id, data })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn resize_terminal(
        &self,
        pane_id: PaneId,
        cols: u16,
        rows: u16,
    ) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ResizeTerminal {
                pane_id,
                cols,
                rows,
            })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn enqueue_pane_context(
        &self,
        pane_id: PaneId,
        context: String,
        source: Option<String>,
    ) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::EnqueuePaneContext {
                pane_id,
                context,
                source,
            })
            .await?
        {
            ClientResponse::Ok { .. } => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn mark_pane_read(&self, pane_id: PaneId) -> Result<(), ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::MarkPaneRead { pane_id }).await? {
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

    pub async fn delete_self_evolve_worktree(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::DeleteSelfEvolveWorktree { workspace_id })
            .await?
        {
            ClientResponse::Ok { message } => Ok(message),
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

    pub async fn get_shared_user_settings(
        &self,
    ) -> Result<tmate_domain::SharedUserSettingsView, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::GetSharedUserSettings).await? {
            ClientResponse::SharedUserSettings(view) => Ok(*view),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn update_shared_user_settings(
        &self,
        patch: tmate_domain::SharedUserSettingsPatch,
    ) -> Result<tmate_domain::SharedUserSettingsView, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::UpdateSharedUserSettings { patch })
            .await?
        {
            ClientResponse::SharedUserSettings(view) => Ok(*view),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn import_local_settings_backup(
        &self,
    ) -> Result<tmate_domain::SharedUserSettingsView, ClientError> {
        self.ensure_connected().await?;
        match self.send(ClientRequest::ImportLocalSettingsBackup).await? {
            ClientResponse::SharedUserSettings(view) => Ok(*view),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn split_pane(
        &self,
        target_pane_id: String,
        direction: tmate_domain::SplitDirection,
        runtime: Option<tmate_domain::RuntimeKind>,
        title: Option<String>,
        extra_args: Vec<String>,
    ) -> Result<PaneRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SplitPane {
                target_pane_id,
                direction,
                runtime,
                title,
                extra_args,
            })
            .await?
        {
            ClientResponse::Pane(pane) => Ok(*pane),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn update_tab_layout(
        &self,
        workspace_id: String,
        tab_num: u32,
        root: tmate_domain::LayoutNode,
        expected_revision: Option<u64>,
    ) -> Result<WorkspaceRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::UpdateTabLayout {
                workspace_id,
                tab_num,
                root,
                expected_revision,
            })
            .await?
        {
            ClientResponse::Workspace(ws) => Ok(ws),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn rename_workspace(
        &self,
        workspace_id: String,
        name: Option<String>,
    ) -> Result<WorkspaceRecord, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::RenameWorkspace { workspace_id, name })
            .await?
        {
            ClientResponse::Workspace(ws) => Ok(ws),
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

    pub async fn list_todos(
        &self,
        team_id: Option<TeamId>,
        workspace_id: Option<WorkspaceId>,
        assignee: Option<String>,
        include_done: bool,
    ) -> Result<Vec<TodoItem>, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ListTodos {
                team_id,
                workspace_id,
                assignee,
                include_done,
            })
            .await?
        {
            ClientResponse::Todos(todos) => Ok(todos),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Send a `CreateTodo` / `UpdateTodo` / `DeleteTodo` request and return the resulting item
    /// (a deleted item comes back as its tombstone).
    pub async fn mutate_todo(&self, request: ClientRequest) -> Result<TodoItem, ClientError> {
        if !matches!(
            request,
            ClientRequest::CreateTodo { .. }
                | ClientRequest::UpdateTodo { .. }
                | ClientRequest::DeleteTodo { .. }
        ) {
            return Err(ClientError::UnexpectedResponse);
        }
        self.ensure_connected().await?;
        match self.send(request).await? {
            ClientResponse::Todo(todo) => Ok(*todo),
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
        active_group_id: Option<String>,
        require_chain_approval: Option<bool>,
    ) -> Result<Team, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::UpdateTeam {
                team_id,
                name,
                description,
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
        pane_id: Option<PaneId>,
    ) -> Result<Team, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::RemoveTeamMember {
                team_id,
                workspace_id,
                pane_id,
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
                intent: None,
                reply_to_dispatch_id: None,
            })
            .await?
        {
            ClientResponse::TeamMessage(msg) => Ok(*msg),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicit member task dispatch: `@mentions` create dispatches under the hop limit and
    /// Chain approval policy. Without `intent`, a member post is treated as a report.
    pub async fn dispatch_team_message(
        &self,
        team_id: TeamId,
        body: String,
        author: TeamMessageAuthor,
        reply_to_message_id: Option<String>,
        hop_depth: u32,
    ) -> Result<TeamMessage, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::SendTeamMessage {
                team_id,
                body,
                mentions: Vec::new(),
                author: Some(author),
                reply_to_message_id,
                hop_depth,
                intent: Some(TeamPostIntent::Dispatch),
                reply_to_dispatch_id: None,
            })
            .await?
        {
            ClientResponse::TeamMessage(msg) => Ok(*msg),
            ClientResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Post a member report: never typed into any terminal. Recipients come from body
    /// `@mentions` or a daemon-verified reply correlation; otherwise it stays chat-only.
    ///
    /// `hop_depth` is raised to the legacy hop guard limit so a pre-report `tmated`, which
    /// ignores `intent`, still refuses to create any terminal dispatch for this post.
    #[allow(clippy::too_many_arguments)]
    pub async fn post_team_report(
        &self,
        team_id: TeamId,
        body: String,
        author: TeamMessageAuthor,
        reply_to_message_id: Option<String>,
        reply_to_dispatch_id: Option<String>,
        hop_depth: u32,
        intent: TeamPostIntent,
    ) -> Result<TeamMessage, ClientError> {
        self.ensure_connected().await?;
        if !intent.is_report() {
            return Err(ClientError::Remote {
                code: "invalid_intent".into(),
                message: "use dispatch_team_message for explicit dispatch".into(),
            });
        }
        match self
            .send(ClientRequest::SendTeamMessage {
                team_id,
                body,
                mentions: Vec::new(),
                author: Some(author),
                reply_to_message_id,
                // COMPAT(sunset: v0.6.0, scope: l1, reason: pre-report tmated ignores `intent`; the hop guard keeps the post out of every terminal)
                hop_depth: hop_depth.max(tmate_domain::MAX_TEAM_HOP_DEPTH),
                intent: Some(intent),
                reply_to_dispatch_id,
            })
            .await?
        {
            ClientResponse::TeamMessage(msg) => Ok(*msg),
            ClientResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn take_team_reports(
        &self,
        pane_id: PaneId,
        wait_ms: Option<u64>,
    ) -> Result<Vec<TeamReportDelivery>, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::TakeTeamReports { pane_id, wait_ms })
            .await?
        {
            ClientResponse::TeamReports(reports) => Ok(reports),
            ClientResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_team_reports(
        &self,
        team_id: Option<TeamId>,
        pane_id: Option<PaneId>,
        include_delivered: bool,
    ) -> Result<Vec<TeamReportDelivery>, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ListTeamReports {
                team_id,
                pane_id,
                include_delivered,
            })
            .await?
        {
            ClientResponse::TeamReports(reports) => Ok(reports),
            ClientResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn create_dispatch(
        &self,
        target_pane_id: PaneId,
        payload: String,
        mode: DispatchMode,
        origin: DispatchOrigin,
        deadline_s: Option<u32>,
        parent_dispatch_id: Option<String>,
    ) -> Result<Dispatch, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::CreateDispatch {
                target_pane_id,
                payload,
                mode,
                origin,
                deadline_s,
                parent_dispatch_id,
                dispatch_id: None,
            })
            .await?
        {
            ClientResponse::Dispatch(d) => Ok(*d),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn await_dispatch(
        &self,
        dispatch_ids: Vec<String>,
        timeout_s: Option<u32>,
    ) -> Result<(Vec<Dispatch>, bool), ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::AwaitDispatch {
                dispatch_ids,
                timeout_s,
            })
            .await?
        {
            ClientResponse::AwaitDispatchResult {
                dispatches,
                timed_out,
            } => Ok((dispatches, timed_out)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_dispatches(
        &self,
        origin_pane_id: Option<PaneId>,
        status: Option<DispatchStatus>,
    ) -> Result<Vec<Dispatch>, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ListDispatches {
                origin_pane_id,
                status,
                dispatch_ids: Vec::new(),
            })
            .await?
        {
            ClientResponse::Dispatches(ds) => Ok(ds),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Exactly the given dispatches (missing ids are omitted), without the recent-list cap.
    /// An N-1 daemon ignores the ids and returns its recent list, so callers must still match
    /// by id.
    pub async fn get_dispatches(
        &self,
        dispatch_ids: Vec<String>,
    ) -> Result<Vec<Dispatch>, ClientError> {
        if dispatch_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::ListDispatches {
                origin_pane_id: None,
                status: None,
                dispatch_ids,
            })
            .await?
        {
            ClientResponse::Dispatches(ds) => Ok(ds),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn cancel_dispatch(
        &self,
        dispatch_id: String,
        interrupt_and_send: bool,
    ) -> Result<Dispatch, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::CancelDispatch {
                dispatch_id,
                interrupt_and_send,
            })
            .await?
        {
            ClientResponse::Dispatch(d) => Ok(*d),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn list_incompatible_entities(
        &self,
    ) -> Result<IncompatibleEntitiesReport, ClientError> {
        match self.send_l0(L0Request::ControlListIncompatible).await? {
            L0Response::IncompatibleList {
                items,
                runners,
                ignore_incompatible,
                local_protocol_version,
                min_supported_protocol,
                local_app_version,
            } => Ok(IncompatibleEntitiesReport {
                peers: items
                    .into_iter()
                    .map(|row| IncompatiblePeerInfo {
                        node_id: row.node_id,
                        server_id: row.server_slug.clone(),
                        display_name: row.server_slug,
                        mesh_addr: row.mesh_addr,
                        protocol_version: row.protocol_version,
                        min_supported_protocol: row.min_supported_protocol,
                        app_version: row.app_version,
                        reason: row.reason,
                        detected_at_ms: row.detected_at_ms,
                        foreign: row.foreign,
                    })
                    .collect(),
                runners: runners
                    .into_iter()
                    .map(|row| IncompatibleRunnerInfo {
                        runner_id: row.runner_id,
                        pane_id: row.pane_id,
                        pid: row.pid,
                        endpoint: row.endpoint,
                        protocol_version: row.protocol_version,
                        app_version: row.app_version,
                        reason: row.reason,
                        detected_at_ms: row.detected_at_ms,
                    })
                    .collect(),
                ignore_incompatible,
                local_protocol_version,
                min_supported_protocol,
                local_app_version,
            }),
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
        pane_id: PaneId,
    ) -> Result<String, ClientError> {
        self.ensure_connected().await?;
        match self
            .send(ClientRequest::CleanupIncompatibleRunner { pane_id })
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
        match self
            .send_l0(L0Request::ControlShutdown { server_id: None })
            .await?
        {
            L0Response::Ok { message } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn control_restart(&self) -> Result<String, ClientError> {
        match self
            .send_l0(L0Request::ControlRestart { server_id: None })
            .await?
        {
            L0Response::Ok { message } => Ok(message),
            L0Response::RestartResult { message, .. } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Restart a remote server's `tmated` via local daemon's L0 `ControlRestart`
    /// (tries Mesh L0 `ControlRestart` first, including `control_only` peers, then falls back
    /// to SSH restart when the remote daemon is unreachable).
    pub async fn control_restart_server(
        &self,
        server_id: String,
    ) -> Result<L0Response, ClientError> {
        self.send_l0(L0Request::ControlRestart {
            server_id: Some(server_id),
        })
        .await
    }

    pub async fn backup_database(
        &self,
        destination: impl AsRef<std::path::Path>,
    ) -> Result<PathBuf, ClientError> {
        let dest_str = destination.as_ref().to_string_lossy().to_string();
        match self
            .send(ClientRequest::BackupDatabase {
                destination: dest_str,
            })
            .await?
        {
            ClientResponse::DatabaseBackedUp { path } => Ok(PathBuf::from(path)),
            ClientResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn control_upgrade_status(
        &self,
        server_id: Option<String>,
    ) -> Result<L0Response, ClientError> {
        self.send_l0(L0Request::ControlUpgradeStatus { server_id })
            .await
    }

    /// Raw L0 `ControlUpgrade` (works across L1 mismatches). `dry_run` validates the plan
    /// without swapping binaries; `server_id` `None` / `"local"` targets the local node.
    pub async fn control_upgrade(
        &self,
        server_id: Option<String>,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
        dry_run: bool,
    ) -> Result<L0Response, ClientError> {
        let source = match source {
            UpdateSource::Auto => None,
            UpdateSource::GithubRelease => Some("github_release".to_string()),
            UpdateSource::LocalCopy => Some("local_copy".to_string()),
        };
        self.send_l0(L0Request::ControlUpgrade {
            server_id,
            target_version: release_tag,
            artifact_url: None,
            sha256: None,
            source,
            local_bin_dir,
            dry_run,
        })
        .await
    }

    pub async fn control_rollback(
        &self,
        server_id: Option<String>,
    ) -> Result<L0Response, ClientError> {
        self.send_l0(L0Request::ControlRollback { server_id }).await
    }

    pub async fn control_diagnostics(
        &self,
        server_id: Option<String>,
        tail_lines: Option<u32>,
    ) -> Result<L0Response, ClientError> {
        self.send_l0(L0Request::ControlDiagnostics {
            server_id,
            tail_lines,
        })
        .await
    }

    /// Open a full-duplex long-lived L1 push subscription stream to the local `tmated`.
    /// Works identically over Unix Domain Sockets and Windows Named Pipes.
    pub async fn subscribe(
        &self,
        since_revision: u64,
        expected_instance_id: Option<String>,
        visible_panes: Vec<String>,
    ) -> Result<L1Subscription, ClientError> {
        self.ensure_connected().await?;
        let env = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::new_v4().simple().to_string(),
            idempotency_key: None,
            request: ClientRequest::Subscribe {
                since_revision,
                expected_instance_id,
                visible_panes,
            },
        };

        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(&self.options.ipc_endpoint).await?;
            L1Subscription::start(stream, env).await
        }
        #[cfg(windows)]
        {
            let stream = open_windows_named_pipe(&self.options.ipc_endpoint).await?;
            L1Subscription::start(stream, env).await
        }
    }

    /// Stream live Mesh/daemon events (`tmate events --json`).
    pub async fn stream_events<F>(&self, since_seq: u64, mut on_event: F) -> Result<(), ClientError>
    where
        F: FnMut(DaemonEvent) -> bool,
    {
        let mut sub = self.subscribe(since_seq, None, Vec::new()).await?;
        while let Some(msg) = sub.next().await {
            match msg {
                SubscriptionMessage::Event(ev) => {
                    if !on_event(ev) {
                        break;
                    }
                }
                SubscriptionMessage::ProtocolMismatch { message, .. } => {
                    return Err(ClientError::Remote {
                        code: "protocol_mismatch".into(),
                        message,
                    });
                }
                SubscriptionMessage::Error { code, message } => {
                    return Err(ClientError::Remote { code, message });
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Returns true when a daemon `ClientResponse::Error` on `Subscribe` indicates an
/// incompatible L1 protocol (e.g., an older `tmated` rejecting `Subscribe` as an
/// unknown variant) rather than a transient transport error.
pub fn is_subscription_protocol_mismatch(code: &str, message: &str) -> bool {
    code == "protocol_mismatch"
        || message.contains("unknown variant")
        || message.contains("protocol_mismatch")
}

/// Pushed message delivered over an open L1 subscription stream.
#[derive(Debug, Clone)]
pub enum SubscriptionMessage {
    Event(DaemonEvent),
    Resync {
        current_revision: u64,
        instance_id: String,
        reason: String,
    },
    PaneOutput(TerminalChunk),
    PaneOutputAvailable {
        pane_id: String,
        next_offset: u64,
        exited: bool,
    },
    ProtocolMismatch {
        code: String,
        message: String,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Full-duplex handle for a long-lived L1 push subscription stream.
pub struct L1Subscription {
    rx: tokio::sync::mpsc::Receiver<SubscriptionMessage>,
    vis_tx: tokio::sync::mpsc::Sender<Vec<String>>,
    reader_handle: tokio::task::JoinHandle<()>,
    writer_handle: tokio::task::JoinHandle<()>,
}

impl Drop for L1Subscription {
    fn drop(&mut self) {
        self.reader_handle.abort();
        self.writer_handle.abort();
    }
}

impl L1Subscription {
    async fn start<S>(mut stream: S, initial_env: ClientEnvelope) -> Result<Self, ClientError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        write_frame(&mut stream, &initial_env).await?;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (msg_tx, msg_rx) = tokio::sync::mpsc::channel::<SubscriptionMessage>(256);
        let (vis_tx, mut vis_rx) = tokio::sync::mpsc::channel::<Vec<String>>(32);

        let reader_handle = tokio::spawn(async move {
            loop {
                match read_frame::<_, ClientResponse>(&mut reader).await {
                    Ok(ClientResponse::Event(ev)) => {
                        if msg_tx.send(SubscriptionMessage::Event(ev)).await.is_err() {
                            break;
                        }
                    }
                    Ok(ClientResponse::Resync {
                        current_revision,
                        instance_id,
                        reason,
                    }) => {
                        if msg_tx
                            .send(SubscriptionMessage::Resync {
                                current_revision,
                                instance_id,
                                reason,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(ClientResponse::PaneOutput(chunk)) => {
                        if msg_tx
                            .send(SubscriptionMessage::PaneOutput(chunk))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(ClientResponse::PaneOutputAvailable {
                        pane_id,
                        next_offset,
                        exited,
                    }) => {
                        if msg_tx
                            .send(SubscriptionMessage::PaneOutputAvailable {
                                pane_id,
                                next_offset,
                                exited,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(ClientResponse::Error { code, message }) => {
                        let msg = if is_subscription_protocol_mismatch(&code, &message) {
                            SubscriptionMessage::ProtocolMismatch { code, message }
                        } else {
                            SubscriptionMessage::Error { code, message }
                        };
                        let _ = msg_tx.send(msg).await;
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
        });

        let writer_handle = tokio::spawn(async move {
            while let Some(visible_panes) = vis_rx.recv().await {
                let env = ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: Uuid::new_v4().simple().to_string(),
                    idempotency_key: None,
                    request: ClientRequest::UpdateSubscription { visible_panes },
                };
                if write_frame(&mut writer, &env).await.is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            rx: msg_rx,
            vis_tx,
            reader_handle,
            writer_handle,
        })
    }

    /// Receive the next pushed frame, or `None` when the daemon connection closes.
    pub async fn next(&mut self) -> Option<SubscriptionMessage> {
        self.rx.recv().await
    }

    /// Dynamically update the visible pane set on this live subscription stream.
    pub async fn set_visible_panes(&self, visible_panes: Vec<String>) -> Result<(), ClientError> {
        self.vis_tx
            .send(visible_panes)
            .await
            .map_err(|_| ClientError::Remote {
                code: "subscription_closed".into(),
                message: "L1 subscription stream closed".into(),
            })
    }

    /// Non-blocking visibility update helper for UI-thread callers.
    pub fn try_set_visible_panes(&self, visible_panes: Vec<String>) -> bool {
        self.vis_tx.try_send(visible_panes).is_ok()
    }
}

#[cfg(windows)]
pub(crate) async fn open_windows_named_pipe(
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

async fn send_l0_ipc_frame(endpoint: &str, env: &L0Envelope) -> Result<L0Response, ClientError> {
    #[cfg(unix)]
    {
        let mut stream = tokio::net::UnixStream::connect(endpoint).await?;
        write_frame(&mut stream, env).await?;
        let resp: L0Response = read_frame(&mut stream).await?;
        Ok(resp)
    }
    #[cfg(windows)]
    {
        let mut stream = open_windows_named_pipe(endpoint).await?;
        write_frame(&mut stream, env).await?;
        let resp: L0Response = read_frame(&mut stream).await?;
        Ok(resp)
    }
}

fn open_daemon_log_stdio_for_options(options: &ClientOptions) -> (Stdio, Stdio) {
    let data_dir = options.data_dir.clone().unwrap_or_else(|| {
        let base = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("tmate");
        if options.sandbox_mode {
            base.join("sandbox")
        } else {
            base
        }
    });
    let _ = std::fs::create_dir_all(&data_dir);
    let log_path = data_dir.join(tmate_protocol::ssh_contract::LOG_FILENAME);
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        && let Ok(dup) = file.try_clone()
    {
        return (Stdio::from(file), Stdio::from(dup));
    }
    // Never fall back to `Stdio::inherit()`: on Windows that duplicates the caller's own
    // stdout/stderr pipe handles as inheritable into the detached daemon, bypassing
    // `clear_windows_std_handle_inheritance()` and hanging callers waiting for EOF.
    (Stdio::null(), Stdio::null())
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
    let (log_out, log_err) = open_daemon_log_stdio_for_options(options);
    cmd.stdin(Stdio::null()).stdout(log_out).stderr(log_err);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Double-fork inside `pre_exec` so the daemon is immediately reparented to PID 1 /
        // subreaper and can never become a `<defunct>` zombie child of a long-lived caller
        // (such as `tmate-desktop`) when `tmated` later exits or restarts.
        unsafe {
            cmd.pre_exec(|| {
                if libc_setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                match libc_fork() {
                    -1 => Err(std::io::Error::last_os_error()),
                    0 => Ok(()),
                    _ => libc_exit_immediate(0),
                }
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        tmate_protocol::platform::clear_windows_std_handle_inheritance();
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
        match cmd.spawn() {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                // Restricted Windows Job Objects without JOB_OBJECT_LIMIT_BREAKAWAY_OK reject
                // CREATE_BREAKAWAY_FROM_JOB with ERROR_ACCESS_DENIED (os error 5); retry without it.
                cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
                cmd.spawn()?;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(not(windows))]
    {
        let mut child = cmd.spawn()?;
        // Reap the short-lived intermediate process immediately.
        let _ = child.wait();
        Ok(())
    }
}

/// Return `true` if `<data_dir>/upgrade-in-progress.json` exists, has not passed its deadline,
/// and references a live `helper_pid`. Stale (expired or dead-helper) markers are removed
/// automatically so normal auto-spawn recovery resumes immediately.
pub fn is_upgrade_in_progress_active(data_dir: &Path) -> bool {
    let marker_path = data_dir.join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);
    let Ok(bytes) = std::fs::read(&marker_path) else {
        return false;
    };
    let clean = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(clean) else {
        let _ = std::fs::remove_file(&marker_path);
        return false;
    };
    let deadline = val
        .get("deadline_epoch_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if deadline == 0 || now >= deadline {
        let _ = std::fs::remove_file(&marker_path);
        return false;
    }
    let helper_pid = val
        .get("helper_pid")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    if helper_pid > 0 && !tmate_protocol::platform::is_process_alive(helper_pid) {
        let _ = std::fs::remove_file(&marker_path);
        return false;
    }
    true
}

#[cfg(unix)]
fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}

#[cfg(unix)]
fn libc_fork() -> i32 {
    unsafe extern "C" {
        fn fork() -> i32;
    }
    unsafe { fork() }
}

#[cfg(unix)]
fn libc_exit_immediate(code: i32) -> ! {
    unsafe extern "C" {
        fn _exit(status: i32) -> !;
    }
    unsafe { _exit(code) }
}

async fn probe_ipc_server_pid(endpoint: &str, data_dir: Option<&Path>) -> Option<u32> {
    #[cfg(windows)]
    {
        let _ = data_dir;
        use std::os::windows::io::AsRawHandle;
        unsafe extern "system" {
            fn GetNamedPipeServerProcessId(
                pipe: *mut std::ffi::c_void,
                server_process_id: *mut u32,
            ) -> i32;
        }
        let stream = open_windows_named_pipe(endpoint).await.ok()?;
        let mut pid: u32 = 0;
        let ok = unsafe { GetNamedPipeServerProcessId(stream.as_raw_handle(), &mut pid) };
        if ok != 0 && pid > 0 {
            return Some(pid);
        }
        None
    }
    #[cfg(unix)]
    {
        if let Ok(stream) = tokio::net::UnixStream::connect(endpoint).await
            && let Ok(cred) = stream.peer_cred()
            && let Some(pid) = cred.pid()
            && pid > 0
        {
            return Some(pid as u32);
        }
        if let Some(dir) = data_dir
            && let Ok(text) = std::fs::read_to_string(dir.join("tmated.pid"))
            && let Ok(pid) = text.trim().parse::<u32>()
            && pid > 0
        {
            return Some(pid);
        }
        None
    }
}

fn terminate_process_by_pid(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn OpenProcess(
                desired_access: u32,
                inherit_handle: i32,
                process_id: u32,
            ) -> *mut std::ffi::c_void;
            fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
            fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
        }
        const PROCESS_TERMINATE: u32 = 0x0001;
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if handle.is_null() {
                return false;
            }
            let ok = TerminateProcess(handle, 1) != 0;
            CloseHandle(handle);
            ok
        }
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        unsafe { kill(pid as i32, 15) == 0 || kill(pid as i32, 9) == 0 }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn auto_spawn_resolves_tmated_standard_first_except_in_sandbox() {
        assert!(ClientOptions::default().daemon_binary.is_none());
        let normal = daemon_binary_search_for(false, true);
        assert!(!normal.isolated);
        for (sandbox, product) in [(true, true), (false, false), (true, false)] {
            let isolated = daemon_binary_search_for(sandbox, product);
            assert!(isolated.isolated, "sandbox={sandbox} product={product}");
            assert_eq!(normal.exe_dirs, isolated.exe_dirs);
        }
        // This test harness is not a Teammate binary, so even a non-sandbox lookup is isolated.
        assert!(daemon_binary_search(false).isolated);
    }
    use super::*;

    /// Generates a short IPC endpoint path (under macOS's 104-byte `SUN_LEN` limit on Unix)
    /// and cleans up the Unix socket file on drop.
    struct TestIpcEndpoint {
        endpoint: String,
    }

    impl TestIpcEndpoint {
        fn new(tag: &str) -> Self {
            let unique = Uuid::new_v4().simple().to_string();
            let short = &unique[..8];
            #[cfg(windows)]
            let endpoint = format!(r"\\.\pipe\tmt-{tag}-{short}");
            #[cfg(unix)]
            let endpoint = {
                let _ = tag;
                format!("/tmp/tmt-{short}.sock")
            };
            Self { endpoint }
        }

        fn endpoint(&self) -> String {
            self.endpoint.clone()
        }
    }

    impl Drop for TestIpcEndpoint {
        fn drop(&mut self) {
            #[cfg(unix)]
            let _ = std::fs::remove_file(&self.endpoint);
        }
    }

    #[tokio::test]
    async fn ensure_connected_returns_protocol_mismatch_immediately_without_spawn_loop() {
        let ep_guard = TestIpcEndpoint::new("mismatch");
        let endpoint = ep_guard.endpoint();

        let server_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&server_ep);
            tokio::net::UnixListener::bind(&server_ep).expect("bind mock unix socket")
        };
        let server_task = tokio::spawn(async move {
            let reply = L0Response::ControlHelloAck {
                epoch: EPOCH,
                l0_version: 1,
                l0_supported: L0_SUPPORTED,
                app_version: "0.9.0".to_string(),
                protocol_version: PROTOCOL_VERSION + 5,
                min_supported_protocol: PROTOCOL_VERSION + 4,
                control_capabilities: default_control_capabilities(),
                pid: 4242,
                data_dir_kind: DataDirKind::Sandbox,
            };

            #[cfg(windows)]
            {
                use tokio::net::windows::named_pipe::ServerOptions;
                let mut pipe = ServerOptions::new()
                    .first_pipe_instance(true)
                    .create(&server_ep)
                    .expect("create mock named pipe");
                pipe.connect().await.expect("accept mock client");
                let _req: L0Envelope = read_frame(&mut pipe).await.expect("read ControlHello");
                write_frame(&mut pipe, &reply)
                    .await
                    .expect("write ControlHelloAck");
            }
            #[cfg(unix)]
            {
                let _ = &server_ep;
                let (mut stream, _) = unix_listener.accept().await.expect("accept mock client");
                let _req: L0Envelope = read_frame(&mut stream).await.expect("read ControlHello");
                write_frame(&mut stream, &reply)
                    .await
                    .expect("write ControlHelloAck");
            }
        });

        // Give the mock server a moment to bind.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let client = TmateClient::new(ClientOptions {
            ipc_endpoint: endpoint,
            data_dir: None,
            sandbox_mode: true,
            auto_spawn: true,
            daemon_binary: None,
        });

        let started = std::time::Instant::now();
        let err = client
            .ensure_connected()
            .await
            .expect_err("must fail with ProtocolMismatch");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(500),
            "ProtocolMismatch must return in <500ms without auto-spawn loop, took {elapsed:?}"
        );
        match err {
            ClientError::ProtocolMismatch {
                daemon_version,
                protocol_version,
                min_compat_version,
                l0_overlap,
                foreign,
                pid,
            } => {
                assert_eq!(daemon_version, "0.9.0");
                assert_eq!(protocol_version, PROTOCOL_VERSION + 5);
                assert_eq!(min_compat_version, PROTOCOL_VERSION + 4);
                assert!(l0_overlap);
                assert!(!foreign);
                assert_eq!(pid, 4242);
            }
            other => panic!("expected ClientError::ProtocolMismatch, got {other:?}"),
        }

        server_task.await.expect("mock server task");
    }

    #[tokio::test]
    async fn p0_3_foreign_local_daemon_missing_or_wrong_epoch_is_classified_foreign() {
        for (label, peer_epoch) in [("missing-epoch", 0u32), ("wrong-epoch", 2u32)] {
            let ep_guard = TestIpcEndpoint::new(label);
            let endpoint = ep_guard.endpoint();
            let server_ep = endpoint.clone();
            #[cfg(unix)]
            let unix_listener = {
                let _ = std::fs::remove_file(&server_ep);
                tokio::net::UnixListener::bind(&server_ep).expect("bind unix")
            };

            let server_task = tokio::spawn(async move {
                let reply = L0Response::ControlHelloAck {
                    epoch: peer_epoch,
                    l0_version: 1,
                    l0_supported: L0_SUPPORTED,
                    app_version: "0.3.9".to_string(),
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    control_capabilities: default_control_capabilities(),
                    pid: 5151,
                    data_dir_kind: DataDirKind::Sandbox,
                };
                #[cfg(windows)]
                {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let mut pipe = ServerOptions::new()
                        .first_pipe_instance(true)
                        .create(&server_ep)
                        .expect("create mock named pipe");
                    pipe.connect().await.expect("accept mock client");
                    let _req: L0Envelope = read_frame(&mut pipe).await.expect("read ControlHello");
                    write_frame(&mut pipe, &reply)
                        .await
                        .expect("write ControlHelloAck");
                }
                #[cfg(unix)]
                {
                    let _ = &server_ep;
                    let (mut stream, _) = unix_listener.accept().await.expect("accept mock client");
                    let _req: L0Envelope =
                        read_frame(&mut stream).await.expect("read ControlHello");
                    write_frame(&mut stream, &reply)
                        .await
                        .expect("write ControlHelloAck");
                }
            });

            tokio::time::sleep(Duration::from_millis(30)).await;
            let client = TmateClient::new(ClientOptions {
                ipc_endpoint: endpoint,
                auto_spawn: true,
                sandbox_mode: true,
                data_dir: None,
                daemon_binary: None,
            });
            let err = client
                .ensure_connected()
                .await
                .expect_err("foreign epoch daemon must return ProtocolMismatch");
            let msg = err.to_string();
            assert!(msg.contains("unrecognized / foreign"), "err={msg}");
            match err {
                ClientError::ProtocolMismatch {
                    foreign,
                    l0_overlap,
                    ..
                } => {
                    assert!(foreign, "{label}: must be classified as foreign");
                    assert!(
                        !l0_overlap,
                        "{label}: foreign peer must not report L0 overlap"
                    );
                }
                other => panic!("{label}: expected ProtocolMismatch, got {other:?}"),
            }
            server_task.await.expect("mock foreign server task");
        }
    }

    #[tokio::test]
    async fn p0_2_r2_subscription_protocol_mismatch_classified_and_stream_events_errors() {
        assert!(is_subscription_protocol_mismatch(
            "protocol_mismatch",
            "any"
        ));
        assert!(is_subscription_protocol_mismatch(
            "bad_request",
            "unknown variant `subscribe`, expected one of ..."
        ));
        assert!(!is_subscription_protocol_mismatch(
            "internal_error",
            "database locked"
        ));

        let ep_guard = TestIpcEndpoint::new("r2-sub-mismatch");
        let endpoint = ep_guard.endpoint();
        let server_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&server_ep);
            tokio::net::UnixListener::bind(&server_ep).expect("bind unix")
        };

        // Mock an incompatible daemon whose L0 handshake succeeds but whose L1 handler
        // rejects `Subscribe` with an unknown-variant error (served twice: once for
        // client.subscribe(), once for client.stream_events()).
        let server_task = tokio::spawn(async move {
            #[cfg(unix)]
            let _ = &server_ep;
            for _ in 0..2 {
                // 1. Answer L0 ControlHello from `ensure_connected()`.
                {
                    #[cfg(windows)]
                    let mut stream = {
                        use tokio::net::windows::named_pipe::ServerOptions;
                        let srv = ServerOptions::new()
                            .create(&server_ep)
                            .expect("create named pipe (l0)");
                        srv.connect().await.expect("accept client (l0)");
                        srv
                    };
                    #[cfg(unix)]
                    let mut stream = {
                        let (s, _) = unix_listener.accept().await.expect("accept unix (l0)");
                        s
                    };
                    let _hello: L0Envelope = read_frame(&mut stream).await.expect("read L0 hello");
                    let ack = L0Response::ControlHelloAck {
                        epoch: EPOCH,
                        l0_version: tmate_protocol::L0_VERSION,
                        l0_supported: tmate_protocol::L0_SUPPORTED,
                        protocol_version: PROTOCOL_VERSION,
                        min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                        app_version: "0.4.0-old".into(),
                        control_capabilities: tmate_protocol::default_control_capabilities(),
                        pid: 1234,
                        data_dir_kind: tmate_protocol::DataDirKind::Sandbox,
                    };
                    write_frame(&mut stream, &ack)
                        .await
                        .expect("write L0 hello ack");
                }
                // 2. Reject L1 Subscribe with unknown variant error frame.
                {
                    #[cfg(windows)]
                    let mut stream = {
                        use tokio::net::windows::named_pipe::ServerOptions;
                        let srv = ServerOptions::new()
                            .create(&server_ep)
                            .expect("create named pipe (l1)");
                        srv.connect().await.expect("accept client (l1)");
                        srv
                    };
                    #[cfg(unix)]
                    let mut stream = {
                        let (s, _) = unix_listener.accept().await.expect("accept unix (l1)");
                        s
                    };
                    let _req: ClientEnvelope =
                        read_frame(&mut stream).await.expect("read subscribe");
                    let err_resp = ClientResponse::Error {
                        code: "bad_request".into(),
                        message: "unknown variant `subscribe`, expected one of `status`".into(),
                    };
                    write_frame(&mut stream, &err_resp)
                        .await
                        .expect("write error frame");
                }
            }
        });

        tokio::time::sleep(Duration::from_millis(50)).await;

        let client = TmateClient::new(ClientOptions {
            ipc_endpoint: endpoint,
            auto_spawn: false,
            sandbox_mode: true,
            data_dir: None,
            daemon_binary: None,
        });

        // 1. Direct L1Subscription classifies the frame as ProtocolMismatch.
        let mut sub = client
            .subscribe(0, None, vec![])
            .await
            .expect("open mock subscription");
        match sub.next().await {
            Some(SubscriptionMessage::ProtocolMismatch { code, message }) => {
                assert_eq!(code, "bad_request");
                assert!(message.contains("unknown variant `subscribe`"));
            }
            other => panic!("expected SubscriptionMessage::ProtocolMismatch, got {other:?}"),
        }
        drop(sub);

        // 2. stream_events (used by CLI `tmate events`) returns Err instead of silent Ok(()).
        let err = client
            .stream_events(0, |_| true)
            .await
            .expect_err("stream_events must fail on protocol mismatch error frame");
        match err {
            ClientError::Remote { code, message } => {
                assert_eq!(code, "protocol_mismatch");
                assert!(message.contains("unknown variant `subscribe`"));
            }
            other => panic!("expected ClientError::Remote, got {other:?}"),
        }

        server_task.await.expect("mock mismatch server");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_detached_daemon_leaves_zero_defunct_zombies_on_linux() {
        let opts = ClientOptions {
            ipc_endpoint: "/tmp/tm-zombie-test.sock".into(),
            data_dir: None,
            auto_spawn: false,
            sandbox_mode: false,
            daemon_binary: None,
        };
        let true_bin = Path::new("/bin/true");
        let bin = if true_bin.exists() {
            true_bin
        } else {
            Path::new("/usr/bin/true")
        };
        for _ in 0..5 {
            spawn_detached_daemon(bin, &opts).expect("spawn detached short-lived binary");
        }
        std::thread::sleep(std::time::Duration::from_millis(120));

        let my_pid = std::process::id();
        let mut zombies = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(pid_str) = name.to_str() else {
                    continue;
                };
                if !pid_str.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                    continue;
                };
                // Format: `<pid> (<comm>) <state> <ppid> ...`
                let Some(rparen) = stat.rfind(')') else {
                    continue;
                };
                let rest: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
                if rest.len() >= 2 && rest[0] == "Z" && rest[1].parse::<u32>().ok() == Some(my_pid)
                {
                    zombies.push(stat);
                }
            }
        }
        assert!(
            zombies.is_empty(),
            "spawn_detached_daemon must not leave <defunct> zombie children: {zombies:?}"
        );
    }

    #[test]
    fn upgrade_in_progress_marker_detects_active_and_cleans_stale_entries() {
        let tmp = std::env::temp_dir().join(format!(
            "tm-fu104-marker-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).expect("create tmp dir");
        let marker = tmp.join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // 1. Active marker (live helper_pid + future deadline) => true.
        std::fs::write(
            &marker,
            serde_json::json!({
                "helper_pid": std::process::id(),
                "old_pid": 0,
                "target_version": "0.4.0+test",
                "deadline_epoch_secs": now + 60,
            })
            .to_string(),
        )
        .unwrap();
        assert!(is_upgrade_in_progress_active(&tmp));
        assert!(marker.exists());

        // 2. Expired deadline => false and cleaned up.
        std::fs::write(
            &marker,
            serde_json::json!({
                "helper_pid": std::process::id(),
                "old_pid": 0,
                "target_version": "0.4.0+test",
                "deadline_epoch_secs": now.saturating_sub(5),
            })
            .to_string(),
        )
        .unwrap();
        assert!(!is_upgrade_in_progress_active(&tmp));
        assert!(!marker.exists(), "expired marker should be removed");

        // 3. Dead helper_pid => false and cleaned up.
        std::fs::write(
            &marker,
            serde_json::json!({
                "helper_pid": 4_000_000_u32,
                "old_pid": 0,
                "target_version": "0.4.0+test",
                "deadline_epoch_secs": now + 60,
            })
            .to_string(),
        )
        .unwrap();
        assert!(!is_upgrade_in_progress_active(&tmp));
        assert!(!marker.exists(), "dead-helper marker should be removed");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_connected_waits_without_auto_spawning_during_active_upgrade() {
        let tmp = PathBuf::from("/tmp").join(format!(
            "tm-f104-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&tmp).expect("create tmp dir");
        let sock_path = tmp.join("tm.sock");
        let spawn_sentinel = tmp.join("must-not-spawn.flag");
        let fake_bin = tmp.join("fake-tmated.sh");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &fake_bin,
                format!("#!/bin/sh\ntouch '{}'\n", spawn_sentinel.display()),
            )
            .unwrap();
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let marker = tmp.join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);
        std::fs::write(
            &marker,
            serde_json::json!({
                "helper_pid": std::process::id(),
                "old_pid": 0,
                "target_version": "0.4.0+new",
                "deadline_epoch_secs": now + 60,
            })
            .to_string(),
        )
        .unwrap();

        let sock_for_srv = sock_path.clone();
        let server_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let listener = tokio::net::UnixListener::bind(&sock_for_srv).expect("bind mock sock");
            let (mut stream, _) = listener.accept().await.expect("accept client");
            let _env: L0Envelope = tmate_protocol::read_frame(&mut stream)
                .await
                .expect("read L0 hello");
            let ack = L0Response::ControlHelloAck {
                epoch: tmate_protocol::EPOCH,
                l0_version: tmate_protocol::L0_VERSION,
                l0_supported: L0_SUPPORTED,
                app_version: "0.4.0+new".to_string(),
                protocol_version: PROTOCOL_VERSION,
                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                control_capabilities: default_control_capabilities(),
                pid: std::process::id(),
                data_dir_kind: DataDirKind::Sandbox,
            };
            tmate_protocol::write_frame(&mut stream, &ack)
                .await
                .expect("write L0 ack");
        });

        let client = TmateClient::new(ClientOptions {
            ipc_endpoint: sock_path.to_string_lossy().to_string(),
            data_dir: Some(tmp.clone()),
            sandbox_mode: true,
            auto_spawn: true,
            daemon_binary: Some(fake_bin),
        });

        client
            .ensure_connected()
            .await
            .expect("client should reconnect once upgraded daemon comes up");
        server_task.await.expect("mock server task");
        assert!(
            !spawn_sentinel.exists(),
            "ensure_connected must NOT auto-spawn tmated while upgrade-in-progress marker is active"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_connected_with_zero_upgrade_budget_fails_fast_without_spawning() {
        let tmp = PathBuf::from("/tmp").join(format!(
            "tm-f104z-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&tmp).expect("create tmp dir");
        let sock_path = tmp.join("tm.sock");
        let spawn_sentinel = tmp.join("must-not-spawn.flag");
        let fake_bin = tmp.join("fake-tmated.sh");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &fake_bin,
                format!("#!/bin/sh\ntouch '{}'\n", spawn_sentinel.display()),
            )
            .unwrap();
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let marker = tmp.join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);
        std::fs::write(
            &marker,
            serde_json::json!({
                "helper_pid": std::process::id(),
                "old_pid": 0,
                "target_version": "0.4.0+new",
                "deadline_epoch_secs": now + 60,
            })
            .to_string(),
        )
        .unwrap();

        let base_client = TmateClient::new(ClientOptions {
            ipc_endpoint: sock_path.to_string_lossy().to_string(),
            data_dir: Some(tmp.clone()),
            sandbox_mode: true,
            auto_spawn: true,
            daemon_binary: Some(fake_bin),
        });

        // Start a concurrent long-waiting background caller to ensure it does not block the
        // zero-budget UI first-paint caller via spawn_lock.
        let bg_client = base_client.clone();
        let bg_task = tokio::spawn(async move { bg_client.ensure_connected().await });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let started = std::time::Instant::now();
        let fast_client = base_client.with_upgrade_wait_budget(Duration::ZERO);
        let res = fast_client.ensure_connected().await;
        let elapsed = started.elapsed();

        bg_task.abort();
        assert!(
            matches!(res, Err(ClientError::DaemonUnavailable { .. })),
            "expected fast DaemonUnavailable error, got: {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "zero-budget ensure_connected must fail fast without waiting 25s (elapsed={elapsed:?})"
        );
        assert!(
            !spawn_sentinel.exists(),
            "zero-budget ensure_connected must NOT auto-spawn tmated during active upgrade"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
