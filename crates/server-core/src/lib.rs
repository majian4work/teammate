//! Core engine for `teammated`:
//! - Local IPC gateway (Linux UDS / Windows Named Pipe)
//! - Peer-to-peer Mesh listener & anti-entropy sync
//! - Read-only `~/.ssh/config` discovery + `servers.toml` custom servers
//! - Detached `teammate-runner` lifecycle & zero-loss re-attach across restarts/upgrades
//! - Multi-Repo Workspaces, Server-Local Path Aliases/Venvs, on-demand Handoff & Remote Verify
//! - Two-Zone Credentials metadata, Repo-grouped PRs, Bots, Approvals CAS, Self-Evolve, Event Bus

use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use teammate_agent_adapters::resolve_launch_command;
use teammate_automation::evaluate_bot_rule;
use teammate_credentials::detect_default_dynamic_credentials;
use teammate_domain::{
    ApprovalStatus, AuditEntry, CustomCredentialMetadata, LocalVenv, PathAlias, ServerRecord,
    ServerSource, ServerStatus, SessionRecord, SessionStatus, SshEndpoint, WorkspaceOwnership,
    new_id,
};
use teammate_forge::make_linked_pr;
use teammate_mesh_sync::MeshSyncEngine;
use teammate_mesh_transport::{NodeIdentity, bind_mesh_listener};
use teammate_protocol::{
    BootstrapPlanSummary, ClientEnvelope, ClientRequest, ClientResponse, CredentialCatalogView,
    DaemonEvent, DaemonStatus, HandoffReport, MeshFrame, PROTOCOL_VERSION, RepoDiffFile,
    RunnerRequest, RunnerResponse, SelfEvolvePlanView, TerminalChunk, WorkspaceFileContent,
    WorkspaceFileEntry, is_compatible_version, read_frame, write_frame,
};
use teammate_runner_core::{
    PtySessionHost, RunnerDescriptor, SpawnSpec, send_runner_request,
};
use teammate_self_evolve::build_self_evolve_plan;
use teammate_ssh_bootstrap::{
    CustomServerEntry, build_github_release_plan, discover_ssh_config_hosts, load_custom_servers,
    probe_local_capabilities, save_custom_servers,
};
use teammate_storage::Store;
use teammate_workspace_sync::{
    apply_workspace_delta, collect_workspace_diffs, list_workspace_dir, list_workspace_files,
    package_workspace_delta, project_server_local_environment, read_workspace_file_safe,
    scan_workspace,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, watch};

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] teammate_storage::StorageError),
    #[error("mesh transport error: {0}")]
    MeshTransport(#[from] teammate_mesh_transport::MeshTransportError),
    #[error("protocol error: {0}")]
    Protocol(#[from] teammate_protocol::ProtocolError),
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub ipc_endpoint: String,
    pub mesh_listen_addr: String,
    pub sandbox_mode: bool,
    pub runner_binary: Option<PathBuf>,
    pub repo_root_hint: Option<PathBuf>,
}

impl DaemonConfig {
    pub fn default_paths(sandbox_mode: bool) -> Self {
        let base_data = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(if sandbox_mode {
                "teammate-sandbox"
            } else {
                "teammate"
            });
        let base_cfg = dirs::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(if sandbox_mode {
                "teammate-sandbox"
            } else {
                "teammate"
            });

        let ipc_endpoint = default_ipc_endpoint(&base_data, sandbox_mode);
        let mesh_listen_addr = if sandbox_mode {
            "127.0.0.1:0".to_string()
        } else {
            "127.0.0.1:47200".to_string()
        };

        Self {
            data_dir: base_data,
            config_dir: base_cfg,
            ipc_endpoint,
            mesh_listen_addr,
            sandbox_mode,
            runner_binary: find_sibling_runner_binary(),
            repo_root_hint: std::env::current_dir().ok(),
        }
    }
}

pub fn default_ipc_endpoint(data_dir: &Path, sandbox_mode: bool) -> String {
    #[cfg(unix)]
    {
        let _ = sandbox_mode;
        data_dir.join("teammated.sock").to_string_lossy().to_string()
    }
    #[cfg(windows)]
    {
        if sandbox_mode {
            r"\\.\pipe\teammated-sandbox".to_string()
        } else {
            let _ = data_dir;
            r"\\.\pipe\teammated".to_string()
        }
    }
}

pub fn find_sibling_runner_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let name = if cfg!(windows) {
        "teammate-runner.exe"
    } else {
        "teammate-runner"
    };
    let candidate = dir.join(name);
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

pub struct TeammatedEngine {
    pub config: DaemonConfig,
    pub node_id: String,
    pub store: Store,
    pub mesh: MeshSyncEngine,
    pub started_at: DateTime<Utc>,
    events_tx: broadcast::Sender<DaemonEvent>,
    event_history: Arc<Mutex<Vec<DaemonEvent>>>,
    event_seq: AtomicU64,
    /// Fallback in-process PTY hosts used only when external `teammate-runner` binary is absent.
    inline_hosts: Arc<Mutex<BTreeMap<String, Arc<PtySessionHost>>>>,
    shutdown_tx: watch::Sender<bool>,
}

impl TeammatedEngine {
    pub async fn initialize(config: DaemonConfig) -> Result<Arc<Self>, ServerError> {
        std::fs::create_dir_all(&config.data_dir)?;
        std::fs::create_dir_all(&config.config_dir)?;
        std::fs::create_dir_all(config.data_dir.join("runners"))?;

        let identity = NodeIdentity::load_or_generate(&config.data_dir.join("identity"))?;
        let store = Store::open(config.data_dir.join("teammated.db"))?;
        store.set_meta("node_id", &identity.node_id)?;

        let caps = probe_local_capabilities();
        let display_name = caps.hostname.clone();
        let mesh = MeshSyncEngine::new(
            identity.node_id.clone(),
            display_name.clone(),
            DAEMON_VERSION.to_string(),
            store.clone(),
        );

        let (events_tx, _) = broadcast::channel(512);
        let (shutdown_tx, _) = watch::channel(false);

        let engine = Arc::new(Self {
            config,
            node_id: identity.node_id.clone(),
            store,
            mesh,
            started_at: Utc::now(),
            events_tx,
            event_history: Arc::new(Mutex::new(Vec::new())),
            event_seq: AtomicU64::new(0),
            inline_hosts: Arc::new(Mutex::new(BTreeMap::new())),
            shutdown_tx,
        });

        engine.seed_local_and_discovered_servers(caps)?;
        engine.seed_dynamic_credentials()?;
        engine.reattach_existing_runners().await;

        Ok(engine)
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    fn emit_event(&self, event_type: &str, entity_id: &str, summary: impl Into<String>, payload: serde_json::Value) {
        let seq = self.event_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ev = DaemonEvent {
            seq,
            timestamp: Utc::now(),
            event_type: event_type.to_string(),
            entity_id: entity_id.to_string(),
            summary: summary.into(),
            payload,
        };
        {
            let mut hist = self.event_history.lock().expect("event_history lock");
            hist.push(ev.clone());
            if hist.len() > 1000 {
                let overflow = hist.len() - 1000;
                hist.drain(0..overflow);
            }
        }
        let _ = self.events_tx.send(ev);
    }

    fn record_audit(&self, actor: &str, action: &str, target: &str, detail: &str) {
        let entry = AuditEntry {
            id: new_id("aud"),
            timestamp: Utc::now(),
            actor: actor.to_string(),
            action: action.to_string(),
            target: target.to_string(),
            detail: detail.to_string(),
        };
        let _ = self.store.append_audit(&entry);
    }

    fn seed_local_and_discovered_servers(
        &self,
        caps: teammate_domain::ServerCapabilities,
    ) -> Result<(), ServerError> {
        let existing_local = self.store.get_server("local")?;
        let local_server = ServerRecord {
            id: "local".to_string(),
            node_id: Some(self.node_id.clone()),
            display_name: format!("local ({})", caps.hostname),
            source: ServerSource::Local,
            status: ServerStatus::Online,
            ssh: None,
            mesh_addr: self.mesh.mesh_addr(),
            daemon_version: Some(DAEMON_VERSION.to_string()),
            default_workspace_root: existing_local
                .as_ref()
                .and_then(|s| s.default_workspace_root.clone())
                .or_else(|| dirs::home_dir().map(|h| h.join("workspaces").to_string_lossy().to_string())),
            capabilities: caps,
            path_aliases: existing_local
                .as_ref()
                .map(|s| s.path_aliases.clone())
                .unwrap_or_default(),
            local_venvs: existing_local
                .as_ref()
                .map(|s| s.local_venvs.clone())
                .unwrap_or_default(),
            last_seen_at: Some(Utc::now()),
        };
        self.store.upsert_server(&local_server)?;

        // Read-only discovery from ~/.ssh/config (never overwrites online Mesh peers).
        for ssh_srv in discover_ssh_config_hosts() {
            if self.store.get_server(&ssh_srv.id)?.is_none() {
                self.store.upsert_server(&ssh_srv)?;
            }
        }

        // Load Teammate-owned custom servers.toml
        let servers_toml = self.config.config_dir.join("servers.toml");
        if let Ok(custom) = load_custom_servers(&servers_toml) {
            for entry in custom.servers {
                let mut rec = entry.into_server_record();
                if let Some(prev) = self.store.get_server(&rec.id)? {
                    rec.status = prev.status;
                    rec.node_id = prev.node_id;
                    rec.capabilities = prev.capabilities;
                    rec.mesh_addr = prev.mesh_addr;
                    rec.last_seen_at = prev.last_seen_at;
                }
                self.store.upsert_server(&rec)?;
            }
        }
        Ok(())
    }

    fn seed_dynamic_credentials(&self) -> Result<(), ServerError> {
        let detected = detect_default_dynamic_credentials(&self.node_id);
        for mut dyn_cred in detected {
            if let Ok(existing_list) = self.store.list_dynamic_credentials()
                && let Some(prev) = existing_list.into_iter().find(|c| c.id == dyn_cred.id)
            {
                dyn_cred.enabled = prev.enabled;
                dyn_cred.policy = prev.policy;
            }
            self.store.upsert_dynamic_credential(&dyn_cred)?;
        }
        Ok(())
    }

    /// Re-attach every live detached `teammate-runner` discovered under `<data_dir>/runners/*.json`.
    /// This guarantees zero-loss online `teammated` restarts & upgrades!
    pub async fn reattach_existing_runners(&self) {
        let runners_dir = self.config.data_dir.join("runners");
        let Ok(entries) = std::fs::read_dir(&runners_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(desc) = serde_json::from_str::<RunnerDescriptor>(&raw) else {
                continue;
            };

            match send_runner_request(&desc.endpoint, &RunnerRequest::GetInfo).await {
                Ok(RunnerResponse::Info(info)) => {
                    tracing::info!(
                        runner_id = %desc.runner_id,
                        session_id = %desc.session_id,
                        running = info.running,
                        bytes = info.total_bytes_written,
                        "re-attached live teammate-runner after daemon startup/upgrade"
                    );
                    if let Ok(Some(mut session)) = self.store.get_session(&desc.session_id) {
                        session.status = if info.running {
                            SessionStatus::Running
                        } else if info.exit_code == Some(0) {
                            SessionStatus::Completed
                        } else {
                            SessionStatus::Failed
                        };
                        session.runner_id = Some(desc.runner_id.clone());
                        session.runner_socket = Some(desc.endpoint.clone());
                        session.updated_at = Utc::now();
                        let _ = self.store.upsert_session(&session);
                    }
                    self.emit_event(
                        "runner.reattached",
                        &desc.session_id,
                        format!("Re-attached live runner {} ({} bytes retained)", desc.runner_id, info.total_bytes_written),
                        serde_json::json!({ "runner_id": desc.runner_id, "bytes": info.total_bytes_written }),
                    );
                }
                Err(_) => {
                    // Stale descriptor from a dead process: clean up safely.
                    let _ = std::fs::remove_file(&path);
                    if let Ok(Some(mut session)) = self.store.get_session(&desc.session_id)
                        && session.status == SessionStatus::Running
                    {
                        session.status = SessionStatus::Completed;
                        session.updated_at = Utc::now();
                        let _ = self.store.upsert_session(&session);
                    }
                }
                Ok(_) => {}
            }
        }
    }

    pub async fn handle_request(&self, env: ClientEnvelope) -> ClientResponse {
        if !is_compatible_version(env.protocol_version) {
            return ClientResponse::Error {
                code: "protocol_mismatch".into(),
                message: format!(
                    "Client protocol {} incompatible with daemon protocol {}",
                    env.protocol_version, PROTOCOL_VERSION
                ),
            };
        }

        match env.request {
            ClientRequest::Ping => ClientResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: DAEMON_VERSION.to_string(),
            },
            ClientRequest::GetStatus => self.handle_get_status(),
            ClientRequest::ListServers => match self.store.list_servers() {
                Ok(servers) => ClientResponse::Servers(servers),
                Err(e) => err_resp("storage", e),
            },
            ClientRequest::AddCustomServer {
                id,
                display_name,
                hostname,
                user,
                port,
                identity_file,
                default_workspace_root,
            } => self.handle_add_custom_server(
                id,
                display_name,
                hostname,
                user,
                port,
                identity_file,
                default_workspace_root,
            ),
            ClientRequest::SetServerAliases {
                server_id,
                path_aliases,
                local_venvs,
            } => self.handle_set_server_aliases(server_id, path_aliases, local_venvs),
            ClientRequest::ProbeLocalServer => self.handle_probe_local(),
            ClientRequest::BuildBootstrapPlan {
                server_id,
                target_os,
                target_arch,
                release_tag,
            } => self.handle_build_bootstrap_plan(server_id, target_os, target_arch, release_tag),
            ClientRequest::ListWorkspaces => match self.store.list_workspaces() {
                Ok(ws) => ClientResponse::Workspaces(ws),
                Err(e) => err_resp("storage", e),
            },
            ClientRequest::ScanWorkspace {
                server_id,
                root_path,
                name,
            } => self.handle_scan_workspace(server_id, root_path, name),
            ClientRequest::SetWorkspaceAutoCheckpoint {
                workspace_id,
                enabled,
            } => self.handle_set_auto_checkpoint(workspace_id, enabled),
            ClientRequest::ListWorkspaceFiles {
                working_dir,
                subpath,
                max_entries,
            } => {
                let cap = max_entries.unwrap_or(400);
                let result = match subpath.as_deref() {
                    Some(sub) => list_workspace_dir(Path::new(&working_dir), sub, cap),
                    None => list_workspace_files(Path::new(&working_dir), cap),
                };
                match result {
                    Ok(entries) => ClientResponse::WorkspaceFiles(
                        entries
                            .into_iter()
                            .map(|e| WorkspaceFileEntry {
                                relative_path: e.relative_path,
                                is_dir: e.is_dir,
                                size_bytes: e.size_bytes,
                            })
                            .collect(),
                    ),
                    Err(e) => err_resp("workspace_files", e),
                }
            }
            ClientRequest::ReadWorkspaceFile {
                working_dir,
                relative_path,
            } => match read_workspace_file_safe(Path::new(&working_dir), &relative_path) {
                Ok(f) => ClientResponse::WorkspaceFileContent(WorkspaceFileContent {
                    relative_path: f.relative_path,
                    content: f.content,
                    truncated: f.truncated,
                    size_bytes: f.size_bytes,
                }),
                Err(e) => err_resp("workspace_read", e),
            },
            ClientRequest::GetWorkspaceDiff { working_dir } => {
                match collect_workspace_diffs(Path::new(&working_dir)) {
                    Ok(diffs) => ClientResponse::WorkspaceDiff(
                        diffs
                            .into_iter()
                            .map(|d| RepoDiffFile {
                                repo: d.repo,
                                relative_path: d.relative_path,
                                status: d.status,
                                diff_text: d.diff_text,
                            })
                            .collect(),
                    ),
                    Err(e) => err_resp("workspace_diff", e),
                }
            }
            ClientRequest::ListSessions => match self.store.list_sessions() {
                Ok(sessions) => ClientResponse::Sessions(sessions),
                Err(e) => err_resp("storage", e),
            },
            ClientRequest::CreateSession {
                server_id,
                working_dir,
                workspace_name,
                title,
                runtime,
                use_devcontainer,
                aliases,
                venv,
                extra_args,
            } => {
                self.handle_create_session(
                    server_id,
                    working_dir,
                    workspace_name,
                    title,
                    runtime,
                    use_devcontainer,
                    aliases,
                    venv,
                    extra_args,
                )
                .await
            }
            ClientRequest::StopSession { session_id } => self.handle_stop_session(session_id).await,
            ClientRequest::ReadTerminal {
                session_id,
                since_offset,
            } => self.handle_read_terminal(session_id, since_offset).await,
            ClientRequest::WriteTerminal { session_id, data } => {
                self.handle_write_terminal(session_id, data).await
            }
            ClientRequest::ResizeTerminal {
                session_id,
                cols,
                rows,
            } => self.handle_resize_terminal(session_id, cols, rows).await,
            ClientRequest::ListPrs => match self.store.list_prs() {
                Ok(prs) => ClientResponse::Prs(prs),
                Err(e) => err_resp("storage", e),
            },
            ClientRequest::LinkPr {
                repo,
                number,
                title,
                branch,
                workspace_id,
                session_id,
            } => self.handle_link_pr(repo, number, title, branch, workspace_id, session_id),
            ClientRequest::ListCredentials => match (
                self.store.list_dynamic_credentials(),
                self.store.list_custom_credentials(),
            ) {
                (Ok(dynamic), Ok(custom)) => {
                    ClientResponse::Credentials(CredentialCatalogView { dynamic, custom })
                }
                (Err(e), _) | (_, Err(e)) => err_resp("storage", e),
            },
            ClientRequest::ToggleDynamicCredential {
                kind,
                enabled,
                policy,
            } => self.handle_toggle_dynamic_cred(kind, enabled, policy),
            ClientRequest::UpsertCustomCredential {
                name,
                enabled,
                mode,
                domain_allowlist,
                header_name,
                header_prefix,
            } => self.handle_upsert_custom_cred(
                name,
                enabled,
                mode,
                domain_allowlist,
                header_name,
                header_prefix,
            ),
            ClientRequest::DeleteCustomCredential { name } => {
                match self.store.delete_custom_credential(&name) {
                    Ok(removed) => {
                        self.record_audit("client", "credential.delete", &name, "Deleted custom credential metadata");
                        self.emit_event("credential.deleted", &name, format!("Removed custom credential {name}"), serde_json::json!({ "removed": removed }));
                        ClientResponse::Ok {
                            message: if removed {
                                format!("Deleted custom credential {name}")
                            } else {
                                format!("Credential {name} did not exist")
                            },
                        }
                    }
                    Err(e) => err_resp("storage", e),
                }
            }
            ClientRequest::ListBots => match (self.store.list_bot_rules(), self.store.list_bot_runs(50)) {
                (Ok(rules), Ok(runs)) => ClientResponse::Bots { rules, runs },
                (Err(e), _) | (_, Err(e)) => err_resp("storage", e),
            },
            ClientRequest::UpsertBotRule { rule } => match self.store.upsert_bot_rule(&rule) {
                Ok(()) => {
                    let _ = self.store.append_local_causal_event(
                        &self.node_id,
                        "bot_rule",
                        &rule.id,
                        &serde_json::to_string(&rule).unwrap_or_default(),
                    );
                    self.emit_event("bot.updated", &rule.id, format!("Saved bot rule '{}'", rule.name), serde_json::json!({ "enabled": rule.enabled }));
                    ClientResponse::Ok {
                        message: format!("Saved bot rule {}", rule.id),
                    }
                }
                Err(e) => err_resp("storage", e),
            },
            ClientRequest::TriggerBotNow { rule_id } => self.handle_trigger_bot_now(rule_id),
            ClientRequest::ListApprovals => match self.store.list_approvals() {
                Ok(items) => ClientResponse::Approvals(items),
                Err(e) => err_resp("storage", e),
            },
            ClientRequest::ResolveApproval {
                approval_id,
                approved,
                expected_version,
            } => match self
                .store
                .resolve_approval_cas(&approval_id, approved, expected_version)
            {
                Ok(item) => {
                    self.record_audit("client", "approval.resolve", &approval_id, if approved { "approved" } else { "rejected" });
                    self.emit_event("approval.resolved", &approval_id, format!("Approval {approval_id} resolved"), serde_json::json!({ "approved": approved }));
                    ClientResponse::Approval(item)
                }
                Err(e) => err_resp("conflict", e),
            },
            ClientRequest::HandoffWorkspace {
                workspace_id,
                target_server_id,
                target_root_path,
            } => self.handle_handoff_workspace(workspace_id, target_server_id, target_root_path),
            ClientRequest::RemoteVerify {
                workspace_id,
                target_server_id,
                command,
            } => self.handle_remote_verify(workspace_id, target_server_id, command),
            ClientRequest::PlanSelfEvolve {
                idea,
                agent: _,
                target_server_id: _,
            } => self.handle_plan_self_evolve(idea),
            ClientRequest::ListAuditLog { limit } => match self.store.list_audit(limit) {
                Ok(entries) => ClientResponse::AuditLog(entries),
                Err(e) => err_resp("storage", e),
            },
            ClientRequest::CreateJoinToken => {
                let token = self.mesh.create_join_token();
                let mesh_addr = self
                    .mesh
                    .mesh_addr()
                    .unwrap_or_else(|| self.config.mesh_listen_addr.clone());
                self.record_audit("client", "mesh.join_token", &self.node_id, "Generated short-lived join token");
                ClientResponse::JoinToken { token, mesh_addr }
            }
            ClientRequest::JoinPeer { peer_addr, token } => {
                let caps = self
                    .store
                    .get_server("local")
                    .ok()
                    .flatten()
                    .map(|s| s.capabilities)
                    .unwrap_or_else(probe_local_capabilities);
                match self.mesh.join_peer(&peer_addr, &token, caps).await {
                    Ok(merged) => {
                        self.emit_event("mesh.peer_joined", &peer_addr, format!("Joined mesh peer {peer_addr} ({merged} peers synced)"), serde_json::json!({ "merged": merged }));
                        ClientResponse::Ok {
                            message: format!("Joined Mesh peer {peer_addr} (synced {merged} peer record(s))"),
                        }
                    }
                    Err(e) => err_resp("mesh_join", e),
                }
            }
            ClientRequest::SubscribeEvents { .. } => ClientResponse::Error {
                code: "streaming_handled_by_transport".into(),
                message: "SubscribeEvents must be handled at the stream loop".into(),
            },
            ClientRequest::ShutdownDaemon => {
                let _ = self.shutdown_tx.send(true);
                ClientResponse::Ok {
                    message: "teammated shutting down cleanly (detached runners remain alive)".into(),
                }
            }
        }
    }

    fn handle_get_status(&self) -> ClientResponse {
        let servers = self.store.list_servers().unwrap_or_default();
        let online_servers = servers
            .iter()
            .filter(|s| s.status == ServerStatus::Online)
            .count();
        let sessions = self.store.list_sessions().unwrap_or_default();
        let active_sessions = sessions
            .iter()
            .filter(|s| {
                matches!(
                    s.status,
                    SessionStatus::Running | SessionStatus::Starting | SessionStatus::NeedsApproval
                )
            })
            .count();
        let pending_approvals = self
            .store
            .list_approvals()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.status == ApprovalStatus::Pending)
            .count();

        ClientResponse::Status(DaemonStatus {
            node_id: self.node_id.clone(),
            daemon_version: DAEMON_VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION,
            pid: std::process::id(),
            sandbox_mode: self.config.sandbox_mode,
            ipc_endpoint: self.config.ipc_endpoint.clone(),
            mesh_listen_addr: self.mesh.mesh_addr(),
            online_servers,
            total_servers: servers.len(),
            active_sessions,
            pending_approvals,
            started_at: self.started_at,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_add_custom_server(
        &self,
        id: String,
        display_name: String,
        hostname: String,
        user: Option<String>,
        port: Option<u16>,
        identity_file: Option<String>,
        default_workspace_root: Option<String>,
    ) -> ClientResponse {
        let clean_id = id.trim().to_string();
        if clean_id.is_empty() {
            return ClientResponse::Error {
                code: "invalid_arg".into(),
                message: "server id must not be empty".into(),
            };
        }

        let servers_toml = self.config.config_dir.join("servers.toml");
        let mut file = load_custom_servers(&servers_toml).unwrap_or_default();
        file.servers.retain(|s| s.id != clean_id);
        let entry = CustomServerEntry {
            id: clean_id.clone(),
            display_name: if display_name.trim().is_empty() {
                clean_id.clone()
            } else {
                display_name
            },
            hostname: hostname.clone(),
            user: user.clone(),
            port,
            identity_file: identity_file.clone(),
            default_workspace_root: default_workspace_root.clone(),
            path_aliases: Vec::new(),
            local_venvs: Vec::new(),
        };
        file.servers.push(entry.clone());
        if let Err(e) = save_custom_servers(&servers_toml, &file) {
            return err_resp("config_write", e);
        }

        let rec = ServerRecord {
            id: entry.id.clone(),
            node_id: None,
            display_name: entry.display_name,
            source: ServerSource::Custom,
            status: ServerStatus::NotInitialized,
            ssh: Some(SshEndpoint {
                host_alias: entry.id.clone(),
                hostname,
                user,
                port,
                identity_file,
                proxy_jump: None,
            }),
            mesh_addr: None,
            daemon_version: None,
            default_workspace_root,
            capabilities: Default::default(),
            path_aliases: Vec::new(),
            local_venvs: Vec::new(),
            last_seen_at: None,
        };
        if let Err(e) = self.store.upsert_server(&rec) {
            return err_resp("storage", e);
        }
        self.record_audit("client", "server.add_custom", &rec.id, "Saved custom server to Teammate servers.toml");
        self.emit_event("server.added", &rec.id, format!("Added custom server {}", rec.id), serde_json::json!({ "source": "custom" }));
        ClientResponse::Server(Box::new(rec))
    }

    fn handle_set_server_aliases(
        &self,
        server_id: String,
        path_aliases: Vec<PathAlias>,
        local_venvs: Vec<LocalVenv>,
    ) -> ClientResponse {
        let Ok(Some(mut srv)) = self.store.get_server(&server_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("server {server_id} not found"),
            };
        };
        srv.path_aliases = path_aliases.clone();
        srv.local_venvs = local_venvs.clone();
        if let Err(e) = self.store.upsert_server(&srv) {
            return err_resp("storage", e);
        }
        // Mirror aliases into Teammate servers.toml if custom
        let servers_toml = self.config.config_dir.join("servers.toml");
        if let Ok(mut file) = load_custom_servers(&servers_toml)
            && let Some(entry) = file.servers.iter_mut().find(|s| s.id == server_id)
        {
            entry.path_aliases = path_aliases;
            entry.local_venvs = local_venvs;
            let _ = save_custom_servers(&servers_toml, &file);
        }
        self.emit_event("server.aliases_updated", &server_id, format!("Updated server-local path aliases/venvs for {server_id}"), serde_json::json!({}));
        ClientResponse::Server(Box::new(srv))
    }

    fn handle_probe_local(&self) -> ClientResponse {
        let caps = probe_local_capabilities();
        let Ok(Some(mut local)) = self.store.get_server("local") else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: "local server record missing".into(),
            };
        };
        local.capabilities = caps;
        local.last_seen_at = Some(Utc::now());
        if let Err(e) = self.store.upsert_server(&local) {
            return err_resp("storage", e);
        }
        self.emit_event("server.probed", "local", "Re-probed local server capabilities", serde_json::json!({}));
        ClientResponse::Server(Box::new(local))
    }

    fn handle_build_bootstrap_plan(
        &self,
        server_id: String,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
    ) -> ClientResponse {
        let srv = self.store.get_server(&server_id).ok().flatten();
        let ssh = srv.as_ref().and_then(|s| s.ssh.as_ref());
        let token = self.mesh.create_join_token();
        let peer_addr = self
            .mesh
            .mesh_addr()
            .unwrap_or_else(|| self.config.mesh_listen_addr.clone());
        let tag = release_tag.unwrap_or_else(|| "latest".to_string());
        let plan = build_github_release_plan(
            &server_id,
            ssh,
            &target_os,
            &target_arch,
            &tag,
            &peer_addr,
            &token,
        );
        ClientResponse::BootstrapPlan(BootstrapPlanSummary {
            server_id: plan.server_id,
            target_os: plan.target_os,
            target_arch: plan.target_arch,
            release_tag: plan.release_tag,
            archive_url: plan.archive_url,
            checksums_url: plan.checksums_url,
            auto_ssh_command: plan.auto_ssh_command,
            manual_desktop_scp_commands: plan.manual_desktop_scp_commands,
            manual_direct_commands: plan.manual_direct_commands,
        })
    }

    fn handle_scan_workspace(
        &self,
        server_id: String,
        root_path: String,
        name: Option<String>,
    ) -> ClientResponse {
        match scan_workspace(&server_id, &root_path, name) {
            Ok(ws) => {
                if let Err(e) = self.store.upsert_workspace(&ws) {
                    return err_resp("storage", e);
                }
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "workspace",
                    &ws.id,
                    &serde_json::to_string(&ws).unwrap_or_default(),
                );
                self.emit_event("workspace.scanned", &ws.id, format!("Scanned workspace '{}' ({} repos)", ws.name, ws.repos.len()), serde_json::json!({ "repos": ws.repos.len() }));
                ClientResponse::Workspace(ws)
            }
            Err(e) => err_resp("workspace_scan", e),
        }
    }

    fn handle_set_auto_checkpoint(&self, workspace_id: String, enabled: bool) -> ClientResponse {
        let Ok(Some(mut ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        ws.auto_checkpoint_enabled = enabled;
        ws.updated_at = Utc::now();
        if let Err(e) = self.store.upsert_workspace(&ws) {
            return err_resp("storage", e);
        }
        self.emit_event(
            "workspace.checkpoint_policy",
            &ws.id,
            format!("Auto-checkpoint set to {enabled} for '{}'", ws.name),
            serde_json::json!({ "enabled": enabled }),
        );
        ClientResponse::Workspace(ws)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_create_session(
        &self,
        server_id: String,
        working_dir: String,
        workspace_name: Option<String>,
        title: Option<String>,
        runtime: teammate_domain::RuntimeKind,
        use_devcontainer: bool,
        aliases: Vec<String>,
        venv: Option<String>,
        extra_args: Vec<String>,
    ) -> ClientResponse {
        let Ok(Some(srv)) = self.store.get_server(&server_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("server {server_id} not found"),
            };
        };
        if srv.status != ServerStatus::Online {
            return ClientResponse::Error {
                code: "server_not_online".into(),
                message: format!("server {server_id} is {:?}; initialize/connect it first", srv.status),
            };
        }

        let work_path = PathBuf::from(&working_dir);
        if !work_path.exists()
            && let Err(e) = std::fs::create_dir_all(&work_path)
        {
            return err_resp("io", e);
        }

        let selected_aliases: Vec<PathAlias> = srv
            .path_aliases
            .iter()
            .filter(|a| aliases.is_empty() || aliases.contains(&a.name))
            .cloned()
            .collect();
        let selected_venv: Option<LocalVenv> = venv
            .as_deref()
            .and_then(|vname| srv.local_venvs.iter().find(|v| v.name == vname).cloned());

        let session_id = new_id("sess");
        let runner_id = new_id("run");

        let launch = match resolve_launch_command(
            &session_id,
            runtime,
            use_devcontainer,
            &work_path,
            &selected_aliases,
            &srv.capabilities,
            &extra_args,
        ) {
            Ok(cmd) => cmd,
            Err(e) => return err_resp("runtime_unavailable", e),
        };

        let projection = match project_server_local_environment(
            &work_path,
            &selected_aliases,
            selected_venv.as_ref(),
        ) {
            Ok(p) => p,
            Err(e) => return err_resp("alias_projection", e),
        };

        let mut env_vars = projection.env_vars;
        env_vars.extend(launch.env);

        let runner_endpoint = runner_ipc_endpoint(&self.config.data_dir, &runner_id);
        let descriptor_path = self
            .config
            .data_dir
            .join("runners")
            .join(format!("{runner_id}.json"));

        // Prefer spawning a detached `teammate-runner` binary so live PTYs survive `teammated` online upgrades!
        let spawned_external = if let Some(runner_bin) = &self.config.runner_binary {
            match spawn_detached_runner(
                runner_bin,
                &runner_id,
                &session_id,
                &runner_endpoint,
                &descriptor_path,
                &work_path,
                &launch.program,
                &launch.args,
                &env_vars,
            ) {
                Ok(()) => {
                    wait_for_runner_ready(&runner_endpoint).await
                }
                Err(e) => {
                    tracing::warn!("failed to spawn detached teammate-runner ({e}); falling back to inline host");
                    false
                }
            }
        } else {
            false
        };

        if !spawned_external {
            let host = match PtySessionHost::spawn(SpawnSpec {
                runner_id: runner_id.clone(),
                session_id: session_id.clone(),
                program: launch.program.clone(),
                args: launch.args.clone(),
                working_dir: work_path.clone(),
                env: env_vars,
                cols: 120,
                rows: 32,
            }) {
                Ok(h) => Arc::new(h),
                Err(e) => return err_resp("pty_spawn", e),
            };
            self.inline_hosts
                .lock()
                .expect("inline_hosts lock")
                .insert(session_id.clone(), host);
        }

        let ws_name = workspace_name.unwrap_or_else(|| {
            work_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "workspace".to_string())
        });
        let session_title = title.unwrap_or_else(|| format!("{} · {}", launch.agent_label, ws_name));
        let now = Utc::now();
        let session = SessionRecord {
            id: session_id.clone(),
            title: session_title,
            workspace_id: None,
            workspace_name: ws_name,
            server_id,
            working_dir,
            task_folder_path: None,
            runtime,
            agent_label: launch.agent_label,
            use_devcontainer,
            status: SessionStatus::Running,
            runner_id: Some(runner_id),
            runner_socket: if spawned_external {
                Some(runner_endpoint)
            } else {
                None
            },
            attached_aliases: selected_aliases.into_iter().map(|a| a.name).collect(),
            selected_venv: selected_venv.map(|v| v.name),
            created_at: now,
            updated_at: now,
            version: 1,
        };

        if let Err(e) = self.store.upsert_session(&session) {
            return err_resp("storage", e);
        }
        self.emit_event(
            "session.created",
            &session.id,
            format!("Started {} on {}", session.title, session.server_id),
            serde_json::json!({ "detached_runner": spawned_external }),
        );
        ClientResponse::Session(session)
    }

    async fn handle_stop_session(&self, session_id: String) -> ClientResponse {
        let Ok(Some(mut sess)) = self.store.get_session(&session_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("session {session_id} not found"),
            };
        };
        if let Some(endpoint) = sess.runner_socket.as_deref() {
            let _ = send_runner_request(endpoint, &RunnerRequest::Terminate).await;
        }
        if let Some(inline) = self
            .inline_hosts
            .lock()
            .expect("inline_hosts lock")
            .remove(&session_id)
        {
            inline.terminate();
        }
        sess.status = SessionStatus::Completed;
        sess.updated_at = Utc::now();
        sess.version += 1;
        let _ = self.store.upsert_session(&sess);
        self.emit_event("session.stopped", &session_id, format!("Stopped session {session_id}"), serde_json::json!({}));
        ClientResponse::Session(sess)
    }

    async fn handle_read_terminal(&self, session_id: String, since_offset: u64) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_session(&session_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("session {session_id} not found"),
            };
        };

        if let Some(endpoint) = sess.runner_socket.as_deref() {
            return match send_runner_request(
                endpoint,
                &RunnerRequest::ReadOutput { since_offset },
            )
            .await
            {
                Ok(RunnerResponse::Output {
                    next_offset,
                    data,
                    exited,
                    exit_code,
                }) => ClientResponse::Terminal(TerminalChunk {
                    session_id,
                    next_offset,
                    data,
                    exited,
                    exit_code,
                }),
                Ok(RunnerResponse::Error { message }) => ClientResponse::Error {
                    code: "runner_error".into(),
                    message,
                },
                Err(e) => err_resp("runner_unreachable", e),
                _ => ClientResponse::Error {
                    code: "runner_protocol".into(),
                    message: "unexpected runner response".into(),
                },
            };
        }

        let host = self
            .inline_hosts
            .lock()
            .expect("inline_hosts lock")
            .get(&session_id)
            .cloned();
        let Some(host) = host else {
            return ClientResponse::Error {
                code: "session_inactive".into(),
                message: format!("session {session_id} has no live runner"),
            };
        };
        match host.read_output(since_offset) {
            RunnerResponse::Output {
                next_offset,
                data,
                exited,
                exit_code,
            } => ClientResponse::Terminal(TerminalChunk {
                session_id,
                next_offset,
                data,
                exited,
                exit_code,
            }),
            _ => ClientResponse::Error {
                code: "runner_protocol".into(),
                message: "unexpected inline response".into(),
            },
        }
    }

    async fn handle_write_terminal(&self, session_id: String, data: Vec<u8>) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_session(&session_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("session {session_id} not found"),
            };
        };
        if let Some(endpoint) = sess.runner_socket.as_deref() {
            return match send_runner_request(endpoint, &RunnerRequest::WriteInput { data }).await {
                Ok(RunnerResponse::Ok) => ClientResponse::Ok {
                    message: "written".into(),
                },
                Ok(RunnerResponse::Error { message }) => ClientResponse::Error {
                    code: "runner_error".into(),
                    message,
                },
                Err(e) => err_resp("runner_unreachable", e),
                _ => ClientResponse::Ok {
                    message: "written".into(),
                },
            };
        }
        let host = self
            .inline_hosts
            .lock()
            .expect("inline_hosts lock")
            .get(&session_id)
            .cloned();
        match host {
            Some(h) => match h.write_input(&data) {
                Ok(()) => ClientResponse::Ok {
                    message: "written".into(),
                },
                Err(e) => err_resp("pty_write", e),
            },
            None => ClientResponse::Error {
                code: "session_inactive".into(),
                message: format!("session {session_id} has no live runner"),
            },
        }
    }

    async fn handle_resize_terminal(
        &self,
        session_id: String,
        cols: u16,
        rows: u16,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_session(&session_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("session {session_id} not found"),
            };
        };
        if let Some(endpoint) = sess.runner_socket.as_deref() {
            return match send_runner_request(endpoint, &RunnerRequest::Resize { cols, rows }).await
            {
                Ok(_) => ClientResponse::Ok {
                    message: "resized".into(),
                },
                Err(e) => err_resp("runner_unreachable", e),
            };
        }
        let host = self
            .inline_hosts
            .lock()
            .expect("inline_hosts lock")
            .get(&session_id)
            .cloned();
        match host {
            Some(h) => match h.resize(cols, rows) {
                Ok(()) => ClientResponse::Ok {
                    message: "resized".into(),
                },
                Err(e) => err_resp("pty_resize", e),
            },
            None => ClientResponse::Error {
                code: "session_inactive".into(),
                message: format!("session {session_id} has no live runner"),
            },
        }
    }

    fn handle_link_pr(
        &self,
        repo: String,
        number: u64,
        title: String,
        branch: String,
        workspace_id: Option<String>,
        session_id: Option<String>,
    ) -> ClientResponse {
        let ws_name = workspace_id
            .as_deref()
            .and_then(|id| self.store.get_workspace(id).ok().flatten())
            .map(|w| w.name);
        let pr = make_linked_pr(
            repo,
            number,
            title,
            branch,
            workspace_id,
            ws_name,
            session_id,
            Some("local".to_string()),
        );
        if let Err(e) = self.store.upsert_pr(&pr) {
            return err_resp("storage", e);
        }
        let _ = self.store.append_local_causal_event(
            &self.node_id,
            "pr",
            &pr.id,
            &serde_json::to_string(&pr).unwrap_or_default(),
        );
        self.emit_event("pr.linked", &pr.id, format!("Linked PR {}", pr.id), serde_json::json!({ "repo": pr.repo, "number": pr.number }));
        ClientResponse::Pr(pr)
    }

    fn handle_toggle_dynamic_cred(
        &self,
        kind: teammate_domain::DynamicCredentialKind,
        enabled: bool,
        policy: Option<teammate_domain::ConfirmationPolicy>,
    ) -> ClientResponse {
        let Ok(mut list) = self.store.list_dynamic_credentials() else {
            return ClientResponse::Error {
                code: "storage".into(),
                message: "failed to list dynamic credentials".into(),
            };
        };
        let Some(cred) = list.iter_mut().find(|c| c.kind == kind) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: "dynamic credential not found".into(),
            };
        };
        cred.enabled = enabled;
        if let Some(p) = policy {
            cred.policy = p;
        }
        if let Err(e) = self.store.upsert_dynamic_credential(cred) {
            return err_resp("storage", e);
        }
        self.record_audit("client", "credential.toggle_dynamic", &cred.id, &format!("enabled={enabled}"));
        self.emit_event("credential.toggled", &cred.id, format!("Toggled {} -> {}", cred.display_name, enabled), serde_json::json!({ "enabled": enabled }));
        let custom = self.store.list_custom_credentials().unwrap_or_default();
        ClientResponse::Credentials(CredentialCatalogView {
            dynamic: list,
            custom,
        })
    }

    fn handle_upsert_custom_cred(
        &self,
        name: String,
        enabled: bool,
        mode: teammate_domain::ForwardingMode,
        domain_allowlist: Vec<String>,
        header_name: String,
        header_prefix: String,
    ) -> ClientResponse {
        let cred = CustomCredentialMetadata {
            id: format!("custom-{}", name.to_ascii_lowercase()),
            name: name.clone(),
            enabled,
            mode,
            domain_allowlist,
            header_name,
            header_prefix,
            provider_clients: vec![self.node_id.clone()],
            updated_at: Utc::now(),
        };
        if let Err(e) = self.store.upsert_custom_credential(&cred) {
            return err_resp("storage", e);
        }
        let _ = self.store.append_local_causal_event(
            &self.node_id,
            "custom_credential",
            &cred.name,
            &serde_json::to_string(&cred).unwrap_or_default(),
        );
        self.record_audit("client", "credential.upsert_custom", &cred.name, "Synced custom credential metadata (no plaintext stored on server)");
        self.emit_event("credential.updated", &cred.name, format!("Updated custom credential {}", cred.name), serde_json::json!({ "enabled": cred.enabled }));
        let dynamic = self.store.list_dynamic_credentials().unwrap_or_default();
        let custom = self.store.list_custom_credentials().unwrap_or_default();
        ClientResponse::Credentials(CredentialCatalogView { dynamic, custom })
    }

    fn handle_trigger_bot_now(&self, rule_id: String) -> ClientResponse {
        let Ok(rules) = self.store.list_bot_rules() else {
            return ClientResponse::Error {
                code: "storage".into(),
                message: "failed to list bot rules".into(),
            };
        };
        let Some(rule) = rules.into_iter().find(|r| r.id == rule_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("bot rule {rule_id} not found"),
            };
        };
        let work_dir = rule
            .workspace_id
            .as_deref()
            .and_then(|id| self.store.get_workspace(id).ok().flatten())
            .map(|w| PathBuf::from(w.root_path))
            .unwrap_or_else(std::env::temp_dir);
        let slot = format!("manual-{}", Utc::now().timestamp_millis());
        match evaluate_bot_rule(&rule, &self.node_id, &slot, &work_dir, true) {
            Ok(run) => {
                let _ = self.store.insert_bot_run_once(&run);
                self.emit_event("bot.run", &run.id, run.summary.clone(), serde_json::json!({ "rule_id": rule.id, "status": run.status }));
                ClientResponse::BotRun(run)
            }
            Err(e) => err_resp("bot_eval", e),
        }
    }

    fn handle_handoff_workspace(
        &self,
        workspace_id: String,
        target_server_id: String,
        target_root_path: Option<String>,
    ) -> ClientResponse {
        let Ok(Some(mut ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        let delta = match package_workspace_delta(&ws) {
            Ok(d) => d,
            Err(e) => return err_resp("delta_package", e),
        };
        let delta_bytes = serde_json::to_vec(&delta).map(|v| v.len()).unwrap_or(0);
        let target_dir = target_root_path.map(PathBuf::from).unwrap_or_else(|| {
            self.config
                .data_dir
                .join("handoff-targets")
                .join(&target_server_id)
                .join(&ws.name)
        });
        let patches = match apply_workspace_delta(&delta, &target_dir) {
            Ok(n) => n,
            Err(e) => return err_resp("delta_apply", e),
        };
        let from_server_id = ws.primary_server_id.clone();
        ws.ownership = WorkspaceOwnership::HandedOffReadOnly;
        ws.updated_at = Utc::now();
        let _ = self.store.upsert_workspace(&ws);

        // Register the new active single-writer copy on the target server.
        if let Ok(new_ws) = scan_workspace(&target_server_id, &target_dir, Some(ws.name.clone())) {
            let _ = self.store.upsert_workspace(&new_ws);
        }

        let report = HandoffReport {
            workspace_id: ws.id.clone(),
            from_server_id,
            to_server_id: target_server_id.clone(),
            target_path: target_dir.to_string_lossy().to_string(),
            repos_packaged: delta.repos.len(),
            patches_packaged: patches,
            delta_bytes,
            source_marked_read_only: true,
        };
        self.emit_event(
            "workspace.handed_off",
            &ws.id,
            format!("Handed off '{}' to {} ({} patches, {} bytes)", ws.name, target_server_id, patches, delta_bytes),
            serde_json::json!({ "target_server": target_server_id, "patches": patches }),
        );
        ClientResponse::Handoff(report)
    }

    fn handle_remote_verify(
        &self,
        workspace_id: String,
        target_server_id: String,
        command: String,
    ) -> ClientResponse {
        let Ok(Some(ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        let delta = match package_workspace_delta(&ws) {
            Ok(d) => d,
            Err(e) => return err_resp("delta_package", e),
        };
        let delta_bytes = serde_json::to_vec(&delta).map(|v| v.len()).unwrap_or(0);
        let slot_dir = self
            .config
            .data_dir
            .join("remote-verify-slots")
            .join(&target_server_id)
            .join(format!("{}--ro", ws.name));
        let patches = match apply_workspace_delta(&delta, &slot_dir) {
            Ok(n) => n,
            Err(e) => return err_resp("delta_apply", e),
        };

        self.emit_event(
            "workspace.remote_verify",
            &ws.id,
            format!("Prepared read-only Remote Verify slot on {} for `{command}`", target_server_id),
            serde_json::json!({ "target_server": target_server_id, "command": command }),
        );
        ClientResponse::Handoff(HandoffReport {
            workspace_id: ws.id,
            from_server_id: ws.primary_server_id,
            to_server_id: target_server_id,
            target_path: slot_dir.to_string_lossy().to_string(),
            repos_packaged: delta.repos.len(),
            patches_packaged: patches,
            delta_bytes,
            source_marked_read_only: false,
        })
    }

    fn handle_plan_self_evolve(&self, idea: String) -> ClientResponse {
        let repo_root = self
            .config
            .repo_root_hint
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let worktrees_root = self.config.data_dir.join("self-evolve-worktrees");
        let plan = build_self_evolve_plan(&repo_root, &idea, &worktrees_root);
        self.emit_event(
            "self_evolve.planned",
            &plan.slug,
            format!("Planned Self-Evolve branch {} ({})", plan.branch, plan.trial_mode.as_label()),
            serde_json::json!({ "branch": plan.branch, "trial_mode": plan.trial_mode.as_label() }),
        );
        ClientResponse::SelfEvolvePlan(SelfEvolvePlanView {
            slug: plan.slug,
            branch: plan.branch,
            worktree_path: plan.worktree_path.to_string_lossy().to_string(),
            trial_mode: plan.trial_mode.as_label().to_string(),
            bootstrap_prompt: plan.bootstrap_prompt,
        })
    }
}

fn err_resp(code: &str, err: impl std::fmt::Display) -> ClientResponse {
    ClientResponse::Error {
        code: code.to_string(),
        message: err.to_string(),
    }
}

fn runner_ipc_endpoint(data_dir: &Path, runner_id: &str) -> String {
    #[cfg(unix)]
    {
        data_dir
            .join("runners")
            .join(format!("{runner_id}.sock"))
            .to_string_lossy()
            .to_string()
    }
    #[cfg(windows)]
    {
        let _ = data_dir;
        format!(r"\\.\pipe\teammate-runner-{runner_id}")
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_detached_runner(
    runner_bin: &Path,
    runner_id: &str,
    session_id: &str,
    endpoint: &str,
    descriptor_path: &Path,
    working_dir: &Path,
    program: &str,
    args: &[String],
    env_vars: &BTreeMap<String, String>,
) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(runner_bin);
    cmd.arg("--runner-id")
        .arg(runner_id)
        .arg("--session-id")
        .arg(session_id)
        .arg("--endpoint")
        .arg(endpoint)
        .arg("--descriptor")
        .arg(descriptor_path)
        .arg("--cwd")
        .arg(working_dir)
        .arg("--program")
        .arg(program);
    for a in args {
        cmd.arg(format!("--arg={a}"));
    }
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach into its own session so `teammated` stop/upgrade never sends SIGHUP/SIGTERM to runners.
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
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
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

async fn wait_for_runner_ready(endpoint: &str) -> bool {
    for _ in 0..40 {
        if send_runner_request(
            endpoint,
            &RunnerRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .await
        .is_ok()
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// Serve one Client <-> `teammated` local IPC connection (supports request/response + event streaming).
pub async fn serve_client_stream<S>(engine: Arc<TeammatedEngine>, mut stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let env = match read_frame::<_, ClientEnvelope>(&mut stream).await {
            Ok(env) => env,
            Err(_) => break,
        };

        if let ClientRequest::SubscribeEvents { since_seq } = env.request {
            let mut rx = engine.events_tx.subscribe();
            let replay: Vec<DaemonEvent> = {
                let hist = engine.event_history.lock().expect("event_history lock");
                hist.iter()
                    .filter(|e| e.seq > since_seq)
                    .cloned()
                    .collect()
            };
            for ev in replay {
                if write_frame(&mut stream, &ClientResponse::Event(ev))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if write_frame(&mut stream, &ClientResponse::Event(ev))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }

        let resp = engine.handle_request(env).await;
        if write_frame(&mut stream, &resp).await.is_err() {
            break;
        }
    }
}

/// Run both the Local IPC server and the Peer-to-Peer Mesh TCP listener until shutdown.
pub async fn run_daemon(engine: Arc<TeammatedEngine>) -> Result<(), ServerError> {
    // 1. Start Peer Mesh listener (non-fatal fallback to ephemeral port if default port is busy).
    let mesh_bind = match bind_mesh_listener(&engine.config.mesh_listen_addr).await {
        Ok(ok) => Some(ok),
        Err(e) => {
            tracing::warn!(
                "mesh port {} busy ({e}); binding ephemeral port",
                engine.config.mesh_listen_addr
            );
            bind_mesh_listener("127.0.0.1:0").await.ok()
        }
    };

    if let Some((mesh_listener, actual_addr)) = mesh_bind {
        engine.mesh.set_mesh_addr(actual_addr.to_string());
        if let Ok(Some(mut local)) = engine.store.get_server("local") {
            local.mesh_addr = Some(actual_addr.to_string());
            let _ = engine.store.upsert_server(&local);
        }
        let mesh_engine = engine.mesh.clone();
        let mut mesh_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = mesh_listener.accept() => {
                        if let Ok((mut sock, _)) = res {
                            let me = mesh_engine.clone();
                            tokio::spawn(async move {
                                if let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await
                                    && let Ok(reply) = me.handle_incoming(frame)
                                {
                                    let _ = write_frame(&mut sock, &reply).await;
                                }
                            });
                        }
                    }
                    _ = mesh_shutdown.changed() => {
                        if *mesh_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 2. Run Local IPC listener (Unix Domain Socket on Unix / Named Pipe on Windows).
    run_local_ipc_server(engine).await
}

#[cfg(unix)]
async fn run_local_ipc_server(engine: Arc<TeammatedEngine>) -> Result<(), ServerError> {
    let sock_path = PathBuf::from(&engine.config.ipc_endpoint);
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = tokio::net::UnixListener::bind(&sock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    }

    tracing::info!(
        node_id = %engine.node_id,
        ipc = %engine.config.ipc_endpoint,
        mesh = ?engine.mesh.mesh_addr(),
        "teammated listening"
    );

    let mut shutdown_rx = engine.subscribe_shutdown();
    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            serve_client_stream(eng, stream).await;
                        });
                    }
                    Err(e) => tracing::warn!("local ipc accept error: {e}"),
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    let _ = std::fs::remove_file(&sock_path);
    Ok(())
}

#[cfg(windows)]
async fn run_local_ipc_server(engine: Arc<TeammatedEngine>) -> Result<(), ServerError> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let endpoint = engine.config.ipc_endpoint.clone();
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&endpoint)?;

    tracing::info!(
        node_id = %engine.node_id,
        ipc = %endpoint,
        mesh = ?engine.mesh.mesh_addr(),
        "teammated listening on Windows Named Pipe"
    );

    let mut shutdown_rx = engine.subscribe_shutdown();
    loop {
        tokio::select! {
            conn = server.connect() => {
                conn?;
                let connected = server;
                server = ServerOptions::new().create(&endpoint)?;
                let eng = Arc::clone(&engine);
                tokio::spawn(async move {
                    serve_client_stream(eng, connected).await;
                });
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    Ok(())
}
