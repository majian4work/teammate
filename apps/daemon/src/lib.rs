//! Core engine for `tmated`:
//! - Local IPC gateway (Linux UDS / Windows Named Pipe)
//! - Peer-to-peer Mesh listener & anti-entropy sync
//! - Read-only `~/.ssh/config` discovery + `servers.toml` custom servers
//! - Detached `tmate-runner` lifecycle & zero-loss re-attach across restarts/upgrades
//! - Multi-Repo Workspaces and Server-Local Path Aliases/Venvs
//! - Two-Zone Credentials metadata, Repo-grouped PRs, Bots, Approvals CAS, Self-Evolve, Event Bus

pub mod agent_control;
mod agent_osc;
mod artifacts;
pub mod boot_guard;
mod client_stream;
pub(crate) mod delegation;
pub(crate) mod dispatch;
pub mod epoch2;
pub(crate) mod file_watcher;
mod handlers;
mod idle_wakeup;
use handlers::panes::PaneUpdate;
pub mod logging;
mod platform;
mod release;
pub(crate) mod ssh_relay;
pub(crate) use artifacts::*;
pub(crate) use release::*;
pub use release::{UpgradeResultRecord, check_storage_schema_downgrade};
pub mod team;
mod team_reports;
pub use platform::{
    ShellEnvHookPaths, ensure_shell_env_hooks, join_windows_cmdline_args, quote_windows_cmdline_arg,
};
#[cfg(windows)]
pub(crate) use platform::{
    detect_live_agent_windows, hidden_command, rebuild_windows_registry_path,
};
pub(crate) use platform::{
    dotenv_gen_file_path, spawn_detached_runner_pending, write_dotenv_gen_file,
};

pub(crate) use chrono::{DateTime, Utc};
pub(crate) use sha2::{Digest, Sha256};
pub(crate) use std::collections::BTreeMap;
pub(crate) use std::path::{Path, PathBuf};
pub(crate) use std::process::Stdio;
pub(crate) use std::sync::atomic::{AtomicU64, Ordering};
pub(crate) use std::sync::{Arc, Mutex, RwLock};
pub(crate) use thiserror::Error;
pub(crate) use tmate_agent_adapters::resolve_launch_command;
pub(crate) use tmate_automation::{
    build_approval_for_bot_run, cron_slot_for_time, evaluate_bot_rule,
};
pub(crate) use tmate_credentials::{
    CredentialForwardingProxy, CredentialProxyStore, detect_default_dynamic_credentials,
};
pub(crate) use tmate_devcontainer::inspect_workspace_devcontainer;
pub(crate) use tmate_domain::{
    ApprovalStatus, AuditEntry, BotRule, BotRun, BotRunStatus, BotTrigger, LocalVenv, PaneRecord,
    PaneStatus, PathAlias, ServerRecord, ServerSource, ServerStatus, SshEndpoint, new_id,
};
pub(crate) use tmate_mesh_sync::MeshSyncEngine;
pub(crate) use tmate_mesh_transport::{NodeIdentity, bind_tls_mesh_listener};
pub(crate) use tmate_protocol::{
    BootstrapPlanSummary, CAP_SCROLLBACK_PAGING, ClientEnvelope, ClientRequest, ClientResponse,
    CredentialCatalogView, DEFAULT_SCROLLBACK_LINES, DaemonEvent, DaemonStatus, DataDirKind,
    DevContainerInfoView, EPOCH, IncompatibleControlRow, IncompatibleEntitiesReport,
    IncompatibleRunnerInfo, IncompatibleRunnerRow, L0_PLANE_TAG, L0_STRATEGY_DRY_RUN,
    L0_STRATEGY_IN_PLACE_RELEASE, L0_STRATEGY_REJECTED, L0_STRATEGY_RESTART_UNAVAILABLE,
    L0_STRATEGY_SELF_RESTART, L0_STRATEGY_UPGRADE_FAILED, L0_SUPPORTED, L0_VERSION, L0Envelope,
    L0Request, L0Response, MIN_COMPAT_PROTOCOL_VERSION, MIN_COMPAT_VERSION, MeshFrame,
    MeshSyncReport, NodeUpgradeOutcome, PROTOCOL_VERSION, RemoteBootstrapOutcome,
    RemoteSshProbeResult, RepoDiffFile, RunnerDescriptor, RunnerRequest, RunnerResponse,
    SelfEvolveLaunchView, SelfEvolvePlanView, StagedBinaryDigest, TerminalChunk, UpdateSource,
    WorkspaceFileContent, WorkspaceFileEntry, clamp_scrollback_lines, default_control_capabilities,
    is_compatible_version, is_version_newer, negotiate_l0_version, read_frame, read_raw_frame,
    send_runner_request, write_frame,
};
pub(crate) use tmate_self_evolve::{
    WorktreeRemoval, build_self_evolve_plan, materialize_worktree, remove_worktree_and_branch,
    validate_self_evolve_branch, validate_self_evolve_worktree_path,
};
pub(crate) use tmate_ssh_bootstrap::{
    CustomServerEntry, build_github_release_plan, discover_ssh_config_hosts,
    execute_remote_existing_join, execute_remote_github_bootstrap,
    execute_remote_local_binary_bootstrap, load_custom_servers, probe_local_capabilities,
    probe_remote_ssh_host, quick_local_capabilities, save_custom_servers,
};
pub(crate) use tmate_storage::Store;
pub(crate) use tmate_workspace_sync::{
    collect_workspace_diffs, list_workspace_dir, list_workspace_files,
    project_server_local_environment, read_workspace_file_safe, scan_workspace,
};
pub(crate) use tokio::io::{AsyncRead, AsyncWrite};
pub(crate) use tokio::sync::{broadcast, watch};

pub const DAEMON_VERSION: &str = tmate_domain::BUILD_VERSION;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] tmate_storage::StorageError),
    #[error("mesh transport error: {0}")]
    MeshTransport(#[from] tmate_mesh_transport::MeshTransportError),
    #[error("mesh sync error: {0}")]
    MeshSync(#[from] tmate_mesh_sync::MeshSyncError),
    #[error("protocol error: {0}")]
    Protocol(#[from] tmate_protocol::ProtocolError),
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub ipc_endpoint: String,
    pub mesh_listen_addr: String,
    pub sandbox_mode: bool,
    pub node_name: Option<String>,
    pub runner_binary: Option<PathBuf>,
    pub repo_root_hint: Option<PathBuf>,
}

impl DaemonConfig {
    pub fn default_paths(sandbox_mode: bool) -> Self {
        let base_data = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(if sandbox_mode {
                "tmate-sandbox"
            } else {
                "tmate"
            });
        let base_cfg =
            dirs::config_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(if sandbox_mode {
                    "tmate-sandbox"
                } else {
                    "tmate"
                });

        let ipc_endpoint = default_ipc_endpoint(&base_data, sandbox_mode);
        let mesh_listen_addr = if sandbox_mode {
            tmate_protocol::ssh_contract::SANDBOX_MESH_LISTEN_ADDR.to_string()
        } else {
            tmate_protocol::ssh_contract::DEFAULT_MESH_LISTEN_ADDR.to_string()
        };

        Self {
            data_dir: base_data,
            config_dir: base_cfg,
            ipc_endpoint,
            mesh_listen_addr,
            sandbox_mode,
            node_name: None,
            runner_binary: find_runner_binary(sandbox_mode),
            repo_root_hint: std::env::current_dir().ok(),
        }
    }
}

/// When any proxy environment variable (`HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`, either case)
/// is active in `env_vars` or `inherited_env`, merge `localhost,127.0.0.1,::1` into both
/// `NO_PROXY` and `no_proxy` (preserving existing entries without duplicates) so agent MCP
/// and hook HTTP clients never route runner loopback traffic through a corporate proxy.
pub fn merge_loopback_no_proxy(
    env_vars: &mut BTreeMap<String, String>,
    inherited_env: &BTreeMap<String, String>,
) {
    const PROXY_KEYS: [&str; 6] = [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    let has_proxy = PROXY_KEYS.iter().any(|k| {
        env_vars
            .get(*k)
            .or_else(|| inherited_env.get(*k))
            .is_some_and(|v| !v.trim().is_empty())
    });
    if !has_proxy {
        return;
    }

    let mut merged: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push_list = |raw: &str| {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if seen.insert(key) {
                merged.push(trimmed.to_string());
            }
        }
    };

    for key in ["NO_PROXY", "no_proxy"] {
        if let Some(v) = inherited_env.get(key) {
            push_list(v);
        }
        if let Some(v) = env_vars.get(key) {
            push_list(v);
        }
    }
    for required in ["localhost", "127.0.0.1", "::1"] {
        push_list(required);
    }

    let value = merged.join(",");
    env_vars.insert("NO_PROXY".to_string(), value.clone());
    env_vars.insert("no_proxy".to_string(), value);
}

pub fn default_ipc_endpoint(data_dir: &Path, sandbox_mode: bool) -> String {
    tmate_protocol::ssh_contract::ipc_endpoint_name(
        tmate_protocol::ssh_contract::ContractOs::current(),
        &data_dir.to_string_lossy(),
        sandbox_mode,
    )
}

/// Locates the `tmate-runner` this `tmated` launches panes with, by the shared install-path rule
/// (`tmate_protocol::platform::BinarySearch`): a real, non-sandbox `tmated` prefers the standard
/// install directory; a `--sandbox` daemon or a test harness stays on its own build directory.
pub fn find_runner_binary(sandbox_mode: bool) -> Option<PathBuf> {
    runner_search(sandbox_mode, release::is_real_daemon_process()).resolve(
        tmate_protocol::platform::ServiceBinary::Runner,
        Path::is_file,
    )
}

fn runner_search(sandbox_mode: bool, real_daemon: bool) -> tmate_protocol::platform::BinarySearch {
    tmate_protocol::platform::BinarySearch::from_env(
        tmate_protocol::platform::ServiceBinary::Runner,
        sandbox_mode || !real_daemon,
        own_runner_dirs(),
    )
}

/// `current_exe()`'s directory plus up to 4 ancestors, so Cargo test executables
/// (`target/<profile>/deps/` or `target/<profile>/build/<pkg>/<hash>/out/`) find
/// `target/<profile>/tmate-runner`.
fn own_runner_dirs() -> Vec<PathBuf> {
    std::env::current_exe()
        .map(|exe| {
            exe.ancestors()
                .skip(1)
                .take(5)
                .map(Path::to_path_buf)
                .collect()
        })
        .unwrap_or_default()
}

/// The `tmate-runner` built next to this executable (tests and explicit builds only).
pub fn find_sibling_runner_binary() -> Option<PathBuf> {
    let name = tmate_protocol::platform::ServiceBinary::Runner.file_name();
    own_runner_dirs()
        .into_iter()
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

pub(crate) fn detect_primary_lan_ipv4() -> Option<std::net::IpAddr> {
    for target in ["10.255.255.255:80", "8.8.8.8:80"] {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
            && sock.connect(target).is_ok()
            && let Ok(local) = sock.local_addr()
            && !local.ip().is_loopback()
            && !local.ip().is_unspecified()
        {
            return Some(local.ip());
        }
    }
    None
}

pub(crate) fn extract_mesh_host(mesh_addr: &str) -> Option<String> {
    let trimmed = mesh_addr.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(sock) = trimmed.parse::<std::net::SocketAddr>() {
        return Some(sock.ip().to_string());
    }
    trimmed
        .rsplit_once(':')
        .map(|(host, _)| host.trim_matches(['[', ']']).to_string())
        .filter(|h| !h.is_empty())
}

pub(crate) fn ssh_host_matches_peer(
    ep: &tmate_domain::SshEndpoint,
    peer_host: Option<&str>,
    peer_hostname: &str,
) -> bool {
    let ssh_host = ep.hostname.trim();
    if ssh_host.is_empty() {
        return false;
    }
    if let Some(ph) = peer_host
        && ssh_host.eq_ignore_ascii_case(ph)
    {
        return true;
    }
    if !peer_hostname.is_empty() {
        if ssh_host.eq_ignore_ascii_case(peer_hostname) {
            return true;
        }
        let ssh_short = ssh_host.split('.').next().unwrap_or(ssh_host);
        let peer_short = peer_hostname.split('.').next().unwrap_or(peer_hostname);
        if !ssh_short.is_empty() && ssh_short.eq_ignore_ascii_case(peer_short) {
            return true;
        }
    }
    false
}

#[cfg(test)]
pub(crate) fn ssh_matches_peer(
    ep: &tmate_domain::SshEndpoint,
    peer_host: Option<&str>,
    peer_hostname: &str,
    peer_ssh_port: Option<u16>,
) -> bool {
    if !ssh_host_matches_peer(ep, peer_host, peer_hostname) {
        return false;
    }
    let candidate_port = ep.port.unwrap_or(22);
    let expected_port = peer_ssh_port.unwrap_or(22);
    candidate_port == expected_port
}

/// Match `SshConfig` candidates to a `MeshPeer`.
///
/// Only filter by SSH port when it can disambiguate:
/// - the peer already has a known `peer_ssh_port`, OR
/// - multiple `SshConfig` aliases share the same host on different ports (prefer default 22).
///
/// Otherwise, a single `~/.ssh/config` alias with a custom `Port` (e.g. `Port 2222`) still
/// links cleanly to its `MeshPeer` before `srv.ssh` is populated.
fn match_ssh_aliases_for_peer<'a>(
    candidates: &'a [(String, ServerSource, tmate_domain::SshEndpoint)],
    peer_host: Option<&str>,
    peer_hostname: &str,
    peer_ssh_port: Option<u16>,
) -> Vec<&'a (String, ServerSource, tmate_domain::SshEndpoint)> {
    let host_matched: Vec<&(String, ServerSource, tmate_domain::SshEndpoint)> = candidates
        .iter()
        .filter(|(_, _, ep)| ssh_host_matches_peer(ep, peer_host, peer_hostname))
        .collect();
    if host_matched.is_empty() {
        return host_matched;
    }
    if let Some(expected_port) = peer_ssh_port {
        return host_matched
            .into_iter()
            .filter(|(_, _, ep)| ep.port.unwrap_or(22) == expected_port)
            .collect();
    }
    let first_port = host_matched[0].2.port.unwrap_or(22);
    let has_distinct_ports = host_matched
        .iter()
        .any(|(_, _, ep)| ep.port.unwrap_or(22) != first_port);
    if has_distinct_ports {
        host_matched
            .into_iter()
            .filter(|(_, _, ep)| ep.port.unwrap_or(22) == 22)
            .collect()
    } else {
        host_matched
    }
}

/// Link paired `MeshPeer` records with matching `~/.ssh/config` entries:
/// - Prefer the SSH alias (e.g. `aifw02`) as `display_name` when an alias exists.
/// - Match both host and SSH port (default 22) so hosts sharing an IP on different ports
///   (e.g. containers / port-forwarded targets) are never conflated.
/// - Never hide or delete user-added `ServerSource::Custom` (`servers.toml`) records.
pub(crate) fn link_mesh_peer_aliases(mut servers: Vec<ServerRecord>) -> Vec<ServerRecord> {
    let candidates: Vec<(String, ServerSource, tmate_domain::SshEndpoint)> = servers
        .iter()
        .filter(|s| s.source == ServerSource::SshConfig && s.status != ServerStatus::Online)
        .filter_map(|s| s.ssh.clone().map(|ep| (s.id.clone(), s.source, ep)))
        .collect();

    if candidates.is_empty() {
        return servers;
    }

    let mut hidden_ids = std::collections::HashSet::new();

    for srv in &mut servers {
        if srv.source != ServerSource::MeshPeer {
            continue;
        }
        let peer_host = srv.mesh_addr.as_deref().and_then(extract_mesh_host);
        let peer_ssh_port = srv.ssh.as_ref().and_then(|s| s.port);
        let peer_hostname = if !srv.capabilities.hostname.trim().is_empty() {
            srv.capabilities.hostname.trim().to_string()
        } else {
            srv.id.clone()
        };

        let mut matched = match_ssh_aliases_for_peer(
            &candidates,
            peer_host.as_deref(),
            &peer_hostname,
            peer_ssh_port,
        );

        if matched.is_empty() {
            continue;
        }

        matched.sort_by(|a, b| a.0.cmp(&b.0));

        for (id, _, _) in &matched {
            hidden_ids.insert(id.clone());
        }

        let (_, _, best_ep) = matched[0];
        if !best_ep.host_alias.trim().is_empty() {
            srv.display_name = best_ep.host_alias.clone();
        } else {
            srv.display_name = peer_hostname;
        }
        if srv.ssh.is_none() {
            srv.ssh = Some(best_ep.clone());
        }
    }

    if !hidden_ids.is_empty() {
        servers.retain(|s| {
            !(s.source == ServerSource::SshConfig
                && s.status != ServerStatus::Online
                && hidden_ids.contains(&s.id))
        });
    }

    servers
}

/// `(server id, NodeId)` of a remote peer binding.
type PeerBindingKey = (String, Option<String>);

/// Exit-tail catch-up wait after a wrapped restart replay: first read window, window after
/// each further read, and the hard total so successive reads can never extend it unbounded.
const EXIT_TAIL_CATCHUP_FIRST_READ: std::time::Duration = std::time::Duration::from_secs(5);
const EXIT_TAIL_CATCHUP_NEXT_READ: std::time::Duration = std::time::Duration::from_millis(300);
const EXIT_TAIL_CATCHUP_TOTAL: std::time::Duration = std::time::Duration::from_secs(6);
pub struct TmatedEngine {
    pub config: DaemonConfig,
    pub node_id: String,
    pub store: Store,
    pub mesh: MeshSyncEngine,
    pub cred_proxy_state: Arc<RwLock<CredentialProxyStore>>,
    pub cred_proxy: Option<CredentialForwardingProxy>,
    /// Mesh-wide shared user settings runtime state (memory-only on non-editing nodes).
    pub user_settings: Arc<RwLock<crate::handlers::env::SharedUserSettingsState>>,
    /// Ephemeral dynamic credential vars (e.g. `GH_TOKEN` from `gh auth token`) forwarded
    /// strictly in memory to remote Mesh peers. Never written to SQLite/disk or logged.
    forwarded_dynamic_vars: Arc<RwLock<BTreeMap<String, String>>>,
    /// Last synced remote env generation per online peer `server_id` (cleared when offline).
    peer_env_sync_gen: Arc<Mutex<std::collections::HashMap<String, u64>>>,
    /// Online peer `server_id`s whose pane/workspace mirrors have been reconciled since coming online.
    /// Peers whose mirrors were reconciled since they came online, keyed by
    /// `(server id, NodeId)` so a rebound id reconciles again.
    peer_mirror_reconciled: Arc<Mutex<std::collections::HashSet<PeerBindingKey>>>,
    /// Monotonic generation bumped on `.env` save or forwarded dynamic credential change.
    remote_env_generation: AtomicU64,
    pub started_at: DateTime<Utc>,
    /// Ephemeral random ID generated per `tmated` process start for L1 Subscribe restart detection.
    pub instance_id: String,
    events_tx: broadcast::Sender<DaemonEvent>,
    event_history: Arc<Mutex<Vec<DaemonEvent>>>,
    event_history_capacity: std::sync::atomic::AtomicUsize,
    event_seq: AtomicU64,
    /// Shared PTY output fanout for active L1 subscribers (visible panes get bytes, hidden get dirty flags).
    pane_output_tx: broadcast::Sender<TerminalChunk>,
    active_l1_subscribers: Arc<std::sync::atomic::AtomicUsize>,
    next_l1_subscriber_id: AtomicU64,
    l1_subscriber_visible:
        Arc<Mutex<std::collections::HashMap<u64, std::collections::HashSet<String>>>>,
    pane_output_pumps: Arc<Mutex<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>>,
    /// Serializes owner-local pane read-modify-write so concurrent paths never overwrite a newer
    /// record with a stale snapshot. Held only synchronously, never across `.await`.
    pane_write_lock: Mutex<()>,
    /// Workspace id -> in-flight `CreatePane` calls; guarded together with `pane_write_lock`.
    pending_pane_creates:
        Mutex<std::collections::HashMap<String, handlers::lifecycle::PendingPaneCreates>>,
    /// Normalized worktree paths a Self-Evolve deletion is removing: no pane may be created and
    /// no workspace scanned inside them meanwhile. Guarded together with `pane_write_lock`.
    self_evolve_deleting_paths: Mutex<Vec<String>>,
    /// Pane id -> (ring start, wakeup) of an exited pane whose restart tail replay began past
    /// offset 0: a viewer that held less than the ring start sees a gap and catches up with
    /// an L1 `ReadTerminal`, so the retirement waits (bounded) for that read.
    exit_tail_catchups: Mutex<std::collections::HashMap<String, (u64, Arc<tokio::sync::Notify>)>>,
    /// Pane id -> runner endpoint on which the runner scan last positively saw an agent. A scan
    /// reporting "no agent" counts as a confirmed agent exit only on that same runner; otherwise
    /// it is unknown (unrecognized agent, replaced runner, daemon restart). Lock order:
    /// `pane_write_lock` first.
    agent_scan_seen: Mutex<std::collections::HashMap<String, String>>,
    /// Active interactive approval waiters.
    pending_approval_waiters: Arc<Mutex<BTreeMap<String, tokio::sync::oneshot::Sender<bool>>>>,
    /// Approval IDs created by this process whose creating path still waits on them. Restart
    /// recovery (including a delayed rescan) skips them: their own path expires or answers them.
    live_approvals: Mutex<std::collections::HashSet<String>>,
    /// Per-pane FIFO Team Chat dispatch runtime.
    pub(crate) dispatch_runtime: Arc<Mutex<dispatch::DispatchRuntime>>,
    /// Delegation tree runtime (child-limit reservations, `await_children` dedup, wakeups).
    pub(crate) delegation: delegation::DelegationRuntime,
    /// Layer 1/2 Agent Control runtime (pending `additionalContext` queue & turn completion bus).
    pub(crate) agent_control: agent_control::AgentControlRuntime,
    /// Active L2 Agent Bridge tasks keyed by `runner_id` (MCP HTTP forwarding + hook queue drain).
    runner_agent_bridges:
        Arc<Mutex<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>>,
    /// Cached L2 `control_capabilities` advertised by live runners, keyed by runner IPC endpoint.
    runner_control_caps: Arc<Mutex<std::collections::HashMap<String, Vec<String>>>>,
    /// Locally detected incompatible `tmate-runner` processes isolated from normal views.
    incompatible_runners: Arc<Mutex<Vec<IncompatibleRunnerInfo>>>,
    /// Whether the user chose "Ignore Incompatible & Continue" for this daemon lifetime.
    ignore_incompatible_policy: Arc<std::sync::atomic::AtomicBool>,
    /// Per-peer cooldown timestamps for rolling auto-upgrade attempts (prevents upgrade loops).
    auto_upgrade_last_attempt: Arc<Mutex<std::collections::HashMap<String, std::time::Instant>>>,
    /// Per-session auto-restore timestamps (60s sliding window) to prevent crash-loops.
    session_restore_history: Arc<Mutex<std::collections::HashMap<String, Vec<std::time::Instant>>>>,
    /// Sessions currently being restored so concurrent probes never spawn duplicate runners.
    restoring_sessions: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Cached GitHub Releases latest version check (10-minute TTL, includes 403/429 backoff).
    cached_release_check: Arc<Mutex<ReleaseCheckCache>>,
    /// Recently successful delegate peers (`target_server_id -> peer_slug`, plus `"*" -> last peer`).
    pub(crate) preferred_delegate_peers: Arc<Mutex<std::collections::HashMap<String, String>>>,
    /// Delegate peers that recently timed out (`peer_slug -> demotion expires at`), ranked last
    /// for 10 minutes so retries do not keep hitting the same stalled peer first.
    pub(crate) demoted_delegate_peers:
        Arc<Mutex<std::collections::HashMap<String, std::time::Instant>>>,
    file_watcher: std::sync::OnceLock<Arc<file_watcher::WorkspaceFileWatcher>>,
    self_weak: std::sync::OnceLock<std::sync::Weak<Self>>,
    /// Epoch 2 L1 delta stream (§9); idle until an Epoch 2 client takes a snapshot.
    pub(crate) epoch2: epoch2::publisher::Epoch2Publisher,
    pub(crate) team_reports: team_reports::TeamReportRuntime,
    pub(crate) idle_wakeup: Arc<idle_wakeup::IdleWakeupRuntime>,
    pub(crate) ssh_relay: ssh_relay::SshRelayRuntime,
    shutdown_tx: watch::Sender<bool>,
}

pub(crate) struct SpawnedRunner {
    runner_id: String,
    runner_endpoint: String,
    agent_label: String,
}

impl TmatedEngine {
    pub async fn initialize(config: DaemonConfig) -> Result<Arc<Self>, ServerError> {
        std::fs::create_dir_all(&config.data_dir)?;
        std::fs::create_dir_all(&config.config_dir)?;
        std::fs::create_dir_all(config.data_dir.join("runners"))?;

        let identity = NodeIdentity::load_or_generate(&config.data_dir.join("identity"))?;
        let store = Store::open(config.data_dir.join("tmated.db"))?;
        store.set_meta("node_id", &identity.node_id)?;

        let caps = quick_local_capabilities();
        let persisted_local = store.get_server("local").ok().flatten();
        let (initial_slug, initial_claimed) = if let Some(ref loc) = persisted_local
            && loc.server_slug_claimed
            && let Some(ref slug) = loc.server_slug
            && !slug.trim().is_empty()
        {
            (slug.clone(), true)
        } else if let Some(ref node_name) = config.node_name
            && !node_name.trim().is_empty()
        {
            (tmate_domain::default_local_server_slug(node_name), true)
        } else {
            (
                tmate_domain::default_local_server_slug(&caps.hostname),
                false,
            )
        };
        let mesh = MeshSyncEngine::new(
            identity.clone(),
            initial_slug.clone(),
            DAEMON_VERSION.to_string(),
            store.clone(),
        )?;
        if initial_claimed {
            mesh.set_local_server_slug(initial_slug, true);
        }

        // Loopback HTTP server for live Login Shell `.env` hook refresh (`GET /_tmate/env.sh`).
        let initial_user_settings = crate::handlers::env::SharedUserSettingsState::load_initial(
            &store,
            &identity.node_id,
            &mesh.local_server_slug(),
        );
        let (initial_local_enabled, initial_local_vars) = initial_user_settings
            .doc
            .materialize_env_for_node(&identity.node_id);
        let initial_gen = initial_user_settings.doc.revision;
        let mut initial_proxy_store = CredentialProxyStore {
            dotenv_enabled: initial_local_enabled,
            ..CredentialProxyStore::default()
        };
        if initial_proxy_store.dotenv_enabled {
            initial_proxy_store.set_dotenv_vars(initial_local_vars, initial_gen);
        }
        // Shells still on a relay endpoint from before this restart are restored even if the
        // relay stays off.
        let (relay_sock, relay_prefix) = ssh_relay::managed_relay_marker(&config.data_dir);
        initial_proxy_store.mark_ssh_agent_managed(relay_sock, relay_prefix);
        let _ = write_dotenv_gen_file(&config.data_dir, initial_gen);
        let _ = ensure_shell_env_hooks(&config.data_dir);
        let cred_proxy_state = Arc::new(RwLock::new(initial_proxy_store));
        let cred_proxy = match CredentialForwardingProxy::start(Arc::clone(&cred_proxy_state)).await
        {
            Ok(proxy) => {
                tracing::info!("dotenv hook server listening at {}", proxy.proxy_url());
                Some(proxy)
            }
            Err(e) => {
                tracing::warn!("dotenv hook server unavailable: {e}");
                None
            }
        };

        let (events_tx, _) = broadcast::channel(512);
        let (pane_output_tx, _) = broadcast::channel(512);
        let (shutdown_tx, _) = watch::channel(false);
        // Eagerly capture the original executable path before any in-place upgrade renames it.
        let _ = initial_current_exe();

        let instance_id = new_id("inst");
        let engine = Arc::new(Self {
            config,
            node_id: identity.node_id.clone(),
            store,
            mesh,
            cred_proxy_state,
            cred_proxy,
            user_settings: Arc::new(RwLock::new(initial_user_settings)),
            forwarded_dynamic_vars: Arc::new(RwLock::new(BTreeMap::new())),
            peer_env_sync_gen: Arc::new(Mutex::new(std::collections::HashMap::new())),
            peer_mirror_reconciled: Arc::new(Mutex::new(std::collections::HashSet::new())),
            remote_env_generation: AtomicU64::new(initial_gen.max(1)),
            started_at: Utc::now(),
            epoch2: epoch2::publisher::Epoch2Publisher::new(&instance_id),
            instance_id,
            events_tx,
            event_history: Arc::new(Mutex::new(Vec::new())),
            event_history_capacity: std::sync::atomic::AtomicUsize::new(1000),
            event_seq: AtomicU64::new(0),
            pane_output_tx,
            active_l1_subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            next_l1_subscriber_id: AtomicU64::new(1),
            l1_subscriber_visible: Arc::new(Mutex::new(std::collections::HashMap::new())),
            pane_output_pumps: Arc::new(Mutex::new(std::collections::HashMap::new())),
            pane_write_lock: Mutex::new(()),
            pending_pane_creates: Mutex::new(std::collections::HashMap::new()),
            self_evolve_deleting_paths: Mutex::new(Vec::new()),
            exit_tail_catchups: Mutex::new(std::collections::HashMap::new()),
            agent_scan_seen: Mutex::new(std::collections::HashMap::new()),
            pending_approval_waiters: Arc::new(Mutex::new(BTreeMap::new())),
            live_approvals: Mutex::new(std::collections::HashSet::new()),
            dispatch_runtime: Arc::new(Mutex::new(dispatch::DispatchRuntime::default())),
            delegation: delegation::DelegationRuntime::default(),
            agent_control: agent_control::AgentControlRuntime::default(),
            runner_agent_bridges: Arc::new(Mutex::new(std::collections::HashMap::new())),
            runner_control_caps: Arc::new(Mutex::new(std::collections::HashMap::new())),
            incompatible_runners: Arc::new(Mutex::new(Vec::new())),
            ignore_incompatible_policy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            auto_upgrade_last_attempt: Arc::new(Mutex::new(std::collections::HashMap::new())),
            session_restore_history: Arc::new(Mutex::new(std::collections::HashMap::new())),
            restoring_sessions: Arc::new(Mutex::new(std::collections::HashSet::new())),
            cached_release_check: Arc::new(Mutex::new(ReleaseCheckCache::default())),
            preferred_delegate_peers: Arc::new(Mutex::new(std::collections::HashMap::new())),
            demoted_delegate_peers: Arc::new(Mutex::new(std::collections::HashMap::new())),
            file_watcher: std::sync::OnceLock::new(),
            self_weak: std::sync::OnceLock::new(),
            team_reports: team_reports::TeamReportRuntime::default(),
            idle_wakeup: Arc::default(),
            ssh_relay: ssh_relay::SshRelayRuntime::default(),
            shutdown_tx,
        });
        let _ = engine.self_weak.set(Arc::downgrade(&engine));
        if let Err(e) = engine.epoch2.attach(&engine.store) {
            tracing::warn!("epoch2 publisher could not observe commits: {e}");
        }
        let fw_weak = Arc::downgrade(&engine);
        let _ = engine
            .file_watcher
            .set(file_watcher::WorkspaceFileWatcher::new(Arc::new(
                move |inv| {
                    if let Some(eng) = fw_weak.upgrade() {
                        eng.dispatch_workspace_files_invalidation(inv);
                    }
                },
            )));

        engine.seed_local_and_discovered_servers(caps)?;
        engine.seed_dynamic_credentials()?;
        engine.mesh.reconcile_tombstoned_mirrors();
        engine.reattach_existing_runners().await;
        engine.ensure_pane_output_pumps();
        engine.recover_inflight_dispatches();
        let corrected = engine.mesh.replay_stored_approval_events();
        if corrected > 0 {
            tracing::info!(corrected, "replayed journaled approval events");
        }
        engine.recover_owned_approvals();
        engine.spawn_delegation_reconcile(Vec::new());
        engine.spawn_remote_todo_events();
        if let Ok(initial_servers) = engine.store.list_servers()
            && initial_servers.iter().any(|s| {
                !engine.is_local_server_id(&s.id)
                    && s.status == ServerStatus::Online
                    && s.mesh_addr.is_some()
            })
        {
            let eng = Arc::clone(&engine);
            tokio::spawn(async move {
                eng.reconcile_peer_mirrors_for_servers(initial_servers)
                    .await;
            });
        }

        Ok(engine)
    }

    /// Attach a long-lived L2 Agent Bridge task to a live `tmate-runner` so its loopback
    /// `/hook` queue drains into `tmated` and `/mcp` HTTP requests forward transparently.
    pub fn attach_runner_agent_bridge(&self, runner_id: String, pane_id: String, endpoint: String) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let bridges = Arc::clone(&self.runner_agent_bridges);
        let rid_for_task = runner_id.clone();
        let handle = tokio::spawn(async move {
            agent_control::run_runner_agent_bridge(engine, rid_for_task.clone(), pane_id, endpoint)
                .await;
            if let Ok(mut map) = bridges.lock() {
                map.remove(&rid_for_task);
            }
        });
        let mut map = self
            .runner_agent_bridges
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = map.insert(runner_id, handle) {
            prev.abort();
        }
    }

    /// Abort all active L2 runner agent bridge tasks (e.g. during daemon shutdown/restart).
    pub fn shutdown_runner_bridges(&self) {
        let mut map = self
            .runner_agent_bridges
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, handle) in map.drain() {
            handle.abort();
        }
        self.shutdown_subscription_pumps();
    }

    /// Abort all active L1 subscription PTY output pumps.
    pub fn shutdown_subscription_pumps(&self) {
        let mut pumps = self
            .pane_output_pumps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, handle) in pumps.drain() {
            handle.abort();
        }
    }

    pub fn current_revision(&self) -> u64 {
        self.event_seq.load(Ordering::SeqCst)
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    #[cfg(test)]
    pub fn set_event_history_capacity_for_test(&self, capacity: usize) {
        self.event_history_capacity
            .store(capacity.max(1), Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn broadcast_pane_output_for_test(&self, chunk: TerminalChunk) {
        let _ = self.pane_output_tx.send(chunk);
    }

    fn is_pane_viewed_by_any_subscriber(&self, pane_id: &str) -> bool {
        let map = self
            .l1_subscriber_visible
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values().any(|set| set.contains(pane_id))
    }

    /// Ensure event-driven L2 PTY/metadata pumps are running for every live local pane
    /// (always, regardless of `active_l1_subscribers`) and for visible remote panes while
    /// at least one L1 subscriber is connected.
    pub fn ensure_pane_output_pumps(&self) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let Ok(panes) = self.store.list_panes() else {
            return;
        };
        let has_subscribers = self.active_l1_subscribers.load(Ordering::SeqCst) > 0;
        for pane in panes {
            if !pane.status.is_live() {
                continue;
            }
            let is_local =
                pane.runner_socket.is_some() && self.peer_mesh_addr(&pane.server_id).is_none();
            let is_visible_remote = !is_local
                && has_subscribers
                && self.peer_mesh_addr(&pane.server_id).is_some()
                && self.is_pane_viewed_by_any_subscriber(&pane.id);
            if is_local || is_visible_remote {
                engine.spawn_pane_output_pump(pane.id);
            }
        }
    }

    /// A live remote pane on an Online peer that some L1 subscriber is viewing: exactly the
    /// condition under which `ensure_pane_output_pumps` would (re)start its pump.
    fn remote_pump_should_run(&self, pane_id: &str) -> bool {
        let Ok(Some(pane)) = self.store.get_pane(pane_id) else {
            return false;
        };
        pane.status.is_live()
            && self.peer_mesh_addr(&pane.server_id).is_some()
            && self.active_l1_subscribers.load(Ordering::SeqCst) > 0
            && self.is_pane_viewed_by_any_subscriber(pane_id)
    }

    /// One pump read, routed once per round: to the Online owner resolved by the caller, or
    /// locally (never re-resolving a peer). An error from the owner route is therefore the
    /// owner's own answer, never local routing that degraded because the peer went Offline.
    async fn pump_read_terminal(
        &self,
        pane_id: &str,
        owner_addr: Option<&str>,
        since_offset: u64,
        wait_ms: u64,
    ) -> ClientResponse {
        let Some(addr) = owner_addr else {
            return self
                .handle_read_terminal(pane_id.to_string(), since_offset, Some(wait_ms), true)
                .await;
        };
        #[cfg(test)]
        pump_tests::owner_read_issued(pane_id);
        #[cfg(test)]
        if let Some(reply) = pump_tests::owner_reply_override(pane_id) {
            return reply;
        }
        self.forward_request_to_peer(
            addr,
            ClientRequest::ReadTerminal {
                pane_id: pane_id.to_string(),
                since_offset,
                wait_ms: Some(wait_ms),
            },
        )
        .await
    }

    fn spawn_pane_output_pump(self: &Arc<Self>, pane_id: String) {
        const OWNER_INACTIVE_ROUNDS_BEFORE_STOP: u32 = 5;
        let mut pumps = self
            .pane_output_pumps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = pumps.get(&pane_id) {
            if !existing.is_finished() {
                return;
            }
            pumps.remove(&pane_id);
        }
        let engine = Arc::clone(self);
        let pid_key = pane_id.clone();
        let handle = tokio::spawn(async move {
            let mut shutdown_rx = engine.subscribe_shutdown();
            let mut cursor: u64 = 0;
            // Seed initial cursor to the runner's current ring end so attaching a pump
            // does not flood subscribers with historical scrollback (initial viewport replay
            // is handled by Desktop's one-shot ReadTerminal once viewport dimensions are known).
            if let Ok(Some(sess)) = engine.store.get_pane(&pane_id) {
                let owner_addr = engine.peer_mesh_addr(&sess.server_id);
                let is_remote = owner_addr.is_some();
                if !is_remote
                    && let Some(endpoint) = sess.runner_socket.as_deref()
                    && let Ok(RunnerResponse::Info(info)) =
                        send_runner_request(endpoint, &RunnerRequest::GetInfo).await
                {
                    cursor = info.total_bytes_written;
                    if !info.running {
                        // The runner exited while no pump watched it (a daemon restart or a
                        // rebuilt pump): bytes it wrote meanwhile were never delivered, and its
                        // record is retired right after this drain. Replay from the ring's
                        // earliest retained offset (viewers trim what they already hold) once a
                        // viewer is attached, so the tail is never skipped.
                        cursor = info.ring_start_offset.min(info.total_bytes_written);
                        engine.wait_for_exit_tail_viewer(&mut shutdown_rx).await;
                        if *shutdown_rx.borrow() {
                            engine
                                .pane_output_pumps
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&pane_id);
                            return;
                        }
                        // A runner without the reader drain can still append its last bytes
                        // after reporting the exit: deliver them before retiring.
                        let catchup = (cursor > 0)
                            .then(|| engine.register_exit_tail_catchup(&pane_id, cursor));
                        engine.drain_exited_pane_tail(&pane_id, cursor).await;
                        if let Some(notify) = catchup
                            && engine
                                .wait_for_exit_tail_catchups(&pane_id, &notify, &mut shutdown_rx)
                                .await
                        {
                            // Shutting down: leave the record for the next start to retire.
                            engine
                                .pane_output_pumps
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&pane_id);
                            return;
                        }
                        engine.apply_runner_output_metadata_from(
                            &pane_id,
                            Some(endpoint),
                            (!info.working_dir.is_empty()).then_some(info.working_dir),
                            info.detected_agent,
                            true,
                            true,
                            info.exit_code,
                        );
                        engine
                            .pane_output_pumps
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&pane_id);
                        engine.finish_exit_retire_after_pump(&pane_id);
                        return;
                    }
                } else if is_remote
                    && let ClientResponse::Terminal(chunk) = engine
                        .pump_read_terminal(&pane_id, owner_addr.as_deref(), 0, 0)
                        .await
                {
                    cursor = chunk.next_offset;
                    // Remote pumps only run while the pane is viewed, so bytes written while it
                    // was hidden were never announced. Publish the seeded end offset (no data)
                    // so viewers detect the gap and run their lossless catch-up read, and
                    // hidden subscribers get the usual "output available" mark, even when the
                    // remote pane never prints again. An end behind a viewer's cached screen
                    // tells it the stream restarted, so it re-reads from 0 instead of keeping
                    // the old screen. An end of 0 (a new runner with no output yet) is never
                    // announced: 0.4.0 Desktops would blank their cached screen without reading;
                    // the runner's first bytes (from 0) restart viewers instead.
                    if cursor > 0 && engine.active_l1_subscribers.load(Ordering::SeqCst) > 0 {
                        let _ = engine.pane_output_tx.send(TerminalChunk {
                            pane_id: pane_id.clone(),
                            next_offset: cursor,
                            data: Vec::new(),
                            exited: false,
                            exit_code: None,
                            last_command_exit_code: None,
                            total_history_lines: None,
                            history_oldest_seq: None,
                            history_generation: None,
                        });
                    }
                }
            }

            let mut backoff_ms: u64 = 100;
            let mut deregistered = false;
            let mut consecutive_unreachable: u32 = 0;
            let mut owner_inactive_rounds: u32 = 0;
            let mut osc = agent_osc::Osc7501Scanner::default();
            let mut osc_socket: Option<String> = None;
            // A rebuilt pump may have missed state changes: hooks decide until the next OSC.
            engine.agent_control.clear_osc_turn(&pane_id);
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                let Ok(Some(sess)) = engine.store.get_pane(&pane_id) else {
                    break;
                };
                if !sess.status.is_live() {
                    // Another reader (ListPanes, a client ReadTerminal) observed the exit first:
                    // still deliver the tail this pump has not broadcast yet.
                    if sess.runner_socket.is_some()
                        && engine.peer_mesh_addr(&sess.server_id).is_none()
                    {
                        engine.drain_exited_pane_tail(&pane_id, cursor).await;
                    }
                    break;
                }
                let owner_addr = engine.peer_mesh_addr(&sess.server_id);
                let is_remote = owner_addr.is_some();
                let has_subscribers = engine.active_l1_subscribers.load(Ordering::SeqCst) > 0;
                // Stop remote Mesh pumps immediately once no subscriber is viewing the pane.
                if is_remote
                    && (!has_subscribers || !engine.is_pane_viewed_by_any_subscriber(&pane_id))
                {
                    // Re-check under the pump-map lock: a viewer that re-shows the pane right
                    // now publishes its visible set before `spawn_pane_output_pump` takes this
                    // lock, so either we keep running or it finds no pump and starts a new one.
                    let mut map = engine
                        .pane_output_pumps
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if engine.active_l1_subscribers.load(Ordering::SeqCst) > 0
                        && engine.is_pane_viewed_by_any_subscriber(&pane_id)
                    {
                        continue;
                    }
                    map.remove(&pane_id);
                    deregistered = true;
                    break;
                }
                // Local panes without any L1 subscriber use a 30s idle long-poll so there is
                // no 1Hz wake loop while still receiving instant exit / CWD / agent updates.
                let wait_ms = if is_remote || has_subscribers {
                    1000
                } else {
                    30_000
                };
                let observed_socket = sess.runner_socket.clone();

                let read_fut =
                    engine.pump_read_terminal(&pane_id, owner_addr.as_deref(), cursor, wait_ms);
                let resp = tokio::select! {
                    r = read_fut => r,
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                };

                if is_remote
                    && matches!(&resp, ClientResponse::Error { code, .. } if code == "pane_inactive")
                {
                    owner_inactive_rounds += 1;
                } else {
                    owner_inactive_rounds = 0;
                }
                match resp {
                    ClientResponse::Terminal(chunk) => {
                        backoff_ms = 100;
                        consecutive_unreachable = 0;
                        let progressed = !chunk.data.is_empty()
                            || chunk.next_offset != cursor
                            || chunk.exited
                            || chunk.total_history_lines.is_some()
                            || chunk.history_oldest_seq.is_some()
                            || chunk.history_generation.is_some();
                        if !is_remote {
                            // Only the owner interprets its own live stream. On a gap (evicted
                            // ring) or a replacement runner, drop the partial sequence and the
                            // cached OSC authority so hooks decide until the next OSC.
                            let start = chunk.next_offset.saturating_sub(chunk.data.len() as u64);
                            if start != cursor || osc_socket != observed_socket {
                                osc.reset();
                                engine.agent_control.clear_osc_turn(&pane_id);
                                osc_socket.clone_from(&observed_socket);
                            }
                            if let Some(state) = osc.feed(&chunk.data) {
                                engine.apply_copilot_osc_state(&pane_id, state);
                            }
                        }
                        cursor = chunk.next_offset;
                        let exited = chunk.exited;
                        let mut chunk = chunk;
                        if exited && !is_remote {
                            // The exit is announced by the drain after the last tail bytes.
                            chunk.exited = false;
                            chunk.exit_code = None;
                        }
                        // Only broadcast raw terminal chunks when at least one L1 subscriber is
                        // connected; otherwise drop the bytes after metadata has been applied.
                        if progressed && engine.active_l1_subscribers.load(Ordering::SeqCst) > 0 {
                            let _ = engine.pane_output_tx.send(chunk);
                        }
                        if exited {
                            // The exited chunk may be capped or precede late reader bytes.
                            if !is_remote {
                                engine.drain_exited_pane_tail(&pane_id, cursor).await;
                            }
                            break;
                        }
                    }
                    ClientResponse::Error { code, .. }
                        if is_remote
                            && (code == "not_found"
                                || owner_inactive_rounds >= OWNER_INACTIVE_ROUNDS_BEFORE_STOP) =>
                    {
                        // The Online owner itself says the pane is gone (or has had no runner
                        // for several rounds): stop instead of probing a stale mirror forever. A
                        // later replication of the pane (or a re-show) rebuilds the pump through
                        // `ensure_pane_output_pumps`. A single `pane_inactive` only means no
                        // runner right now (a restore in progress, or a late reply racing a
                        // reconnect), so it backs off below and never stops a pump that a
                        // reconnect or re-show just deduplicated against.
                        let mut map = engine
                            .pane_output_pumps
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        map.remove(&pane_id);
                        deregistered = true;
                        break;
                    }
                    ClientResponse::Error { code, .. }
                        if code == "not_found" || code == "pane_inactive" =>
                    {
                        #[cfg(test)]
                        pump_tests::rejudge_gate(&pane_id).await;
                        // Routed locally because the peer is Offline, or the Online owner has no
                        // runner for the pane yet. Reconnect reconciliation (or a re-show) may
                        // already have run `spawn_pane_output_pump`, seen this pump still
                        // registered and skipped; so decide under the pump-map lock (which that
                        // spawn also takes) whether the pane is routable and viewed, and keep
                        // running if so.
                        let mut map = engine
                            .pane_output_pumps
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if !engine.remote_pump_should_run(&pane_id) {
                            map.remove(&pane_id);
                            deregistered = true;
                            break;
                        }
                        drop(map);
                        let sleep_ms = backoff_ms;
                        backoff_ms = (backoff_ms * 2).min(2000);
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)) => {}
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                    ClientResponse::Error { code, .. }
                        if !is_remote && code == "runner_unreachable" =>
                    {
                        // Do not mark the pane failed while `restore_orphaned_pane` is
                        // concurrently spawning a replacement runner for it.
                        let restoring = engine
                            .restoring_sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .contains(&pane_id);
                        if restoring {
                            consecutive_unreachable = 0;
                            backoff_ms = 100;
                            tokio::select! {
                                _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
                                _ = shutdown_rx.changed() => {
                                    if *shutdown_rx.borrow() {
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                        consecutive_unreachable += 1;
                        if consecutive_unreachable >= 3 {
                            if let Ok(Some(cur)) = engine.store.get_pane(&pane_id)
                                && cur.status.is_live()
                            {
                                if cur.runner_socket != observed_socket
                                    && let Some(new_ep) = cur.runner_socket.as_deref()
                                {
                                    // A replacement runner was concurrently bound while we were
                                    // failing on the old socket; seamlessly take over watching it
                                    // instead of exiting and leaving the pane unwatched.
                                    consecutive_unreachable = 0;
                                    backoff_ms = 100;
                                    cursor =
                                        match send_runner_request(new_ep, &RunnerRequest::GetInfo)
                                            .await
                                        {
                                            Ok(RunnerResponse::Info(info)) => {
                                                info.total_bytes_written
                                            }
                                            _ => 0,
                                        };
                                    continue;
                                }
                                let still_restoring = engine
                                    .restoring_sessions
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .contains(&pane_id);
                                if still_restoring {
                                    consecutive_unreachable = 0;
                                    continue;
                                }
                                if cur.runner_socket == observed_socket {
                                    if *shutdown_rx.borrow() {
                                        break;
                                    }
                                    if engine.config.runner_binary.is_some()
                                        && !engine.is_pane_isolated(&cur)
                                    {
                                        // Unexpected runner crash (OOM/SIGKILL/vanished socket) is
                                        // distinct from normal shell exit (which reports
                                        // exited=true on ReadOutput). Auto-restore with built-in
                                        // rate limiting; only transition to Failed + pane.exited
                                        // when restore fails or hits the crash-loop cap.
                                        let restored =
                                            engine.restore_orphaned_pane(cur, "runner_crash").await;
                                        if restored {
                                            consecutive_unreachable = 0;
                                            backoff_ms = 100;
                                            cursor = match engine
                                                .store
                                                .get_pane(&pane_id)
                                                .ok()
                                                .flatten()
                                                .and_then(|p| p.runner_socket)
                                            {
                                                Some(new_ep) => match send_runner_request(
                                                    &new_ep,
                                                    &RunnerRequest::GetInfo,
                                                )
                                                .await
                                                {
                                                    Ok(RunnerResponse::Info(info)) => {
                                                        info.total_bytes_written
                                                    }
                                                    _ => 0,
                                                },
                                                None => 0,
                                            };
                                            continue;
                                        }
                                        // `restore_orphaned_pane` returns false either because a
                                        // concurrent caller already holds the restore lock (keep
                                        // watching) or because restore gave up and already marked
                                        // the pane Failed/Completed + emitted `pane.exited`.
                                        let in_flight = engine
                                            .restoring_sessions
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .contains(&pane_id);
                                        if in_flight {
                                            consecutive_unreachable = 0;
                                            backoff_ms = 100;
                                            continue;
                                        }
                                        if let Ok(Some(after)) = engine.store.get_pane(&pane_id)
                                            && after.status.is_live()
                                            && after.runner_socket != observed_socket
                                            && let Some(new_ep) = after.runner_socket.as_deref()
                                        {
                                            consecutive_unreachable = 0;
                                            backoff_ms = 100;
                                            cursor = match send_runner_request(
                                                new_ep,
                                                &RunnerRequest::GetInfo,
                                            )
                                            .await
                                            {
                                                Ok(RunnerResponse::Info(info)) => {
                                                    info.total_bytes_written
                                                }
                                                _ => 0,
                                            };
                                            continue;
                                        }
                                    } else {
                                        engine.apply_runner_output_metadata_from(
                                            &pane_id,
                                            observed_socket.as_deref(),
                                            None,
                                            None,
                                            false,
                                            true,
                                            None,
                                        );
                                    }
                                }
                            }
                            break;
                        }
                        let sleep_ms = backoff_ms;
                        backoff_ms = (backoff_ms * 2).min(500);
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)) => {}
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                    _ => {
                        // Keep retrying transient runner/Mesh errors with capped exponential
                        // backoff while the pane remains live and (for remote panes) viewed.
                        let sleep_ms = backoff_ms;
                        backoff_ms = (backoff_ms * 2).min(2000);
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)) => {}
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if !deregistered {
                let mut map = engine
                    .pane_output_pumps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                map.remove(&pane_id);
            }
            engine.finish_exit_retire_after_pump(&pane_id);
        });
        pumps.insert(pid_key, handle);
    }

    /// Before replaying an unwatched exited pane's tail (its record is retired right after),
    /// wait — bounded — for an L1 viewer, e.g. a Desktop reconnecting after a daemon restart.
    /// A viewer that only just attached gets a short grace for its own catch-up read.
    async fn wait_for_exit_tail_viewer(&self, shutdown_rx: &mut watch::Receiver<bool>) {
        const VIEWER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
        const VIEWER_GRACE: std::time::Duration = std::time::Duration::from_millis(500);
        if self.active_l1_subscribers.load(Ordering::SeqCst) > 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + VIEWER_WAIT;
        while self.active_l1_subscribers.load(Ordering::SeqCst) == 0 {
            if *shutdown_rx.borrow() || tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                _ = shutdown_rx.changed() => {}
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(VIEWER_GRACE) => {}
            _ = shutdown_rx.changed() => {}
        }
    }

    fn register_exit_tail_catchup(
        &self,
        pane_id: &str,
        ring_start: u64,
    ) -> Arc<tokio::sync::Notify> {
        let notify = Arc::new(tokio::sync::Notify::new());
        self.exit_tail_catchups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pane_id.to_string(), (ring_start, Arc::clone(&notify)));
        notify
    }

    /// Called after an L1 `ReadTerminal` was served: wakes a retirement waiting for viewers
    /// whose offset was behind the replayed ring start.
    fn note_exit_tail_catchup_read(&self, pane_id: &str, since_offset: u64) {
        let catchups = self
            .exit_tail_catchups
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((ring_start, notify)) = catchups.get(pane_id)
            && since_offset < *ring_start
        {
            notify.notify_one();
        }
    }

    /// After a restart tail replay that began at a wrapped ring start, keep the exited record
    /// readable until gapped viewers caught up: wait for a first catch-up read, then briefly
    /// for further viewers, never past a hard total deadline. Skipped without viewers.
    /// Returns `true` when woken by daemon shutdown: the caller must then not retire.
    async fn wait_for_exit_tail_catchups(
        &self,
        pane_id: &str,
        notify: &tokio::sync::Notify,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        self.wait_for_exit_tail_catchups_within(
            pane_id,
            notify,
            shutdown_rx,
            EXIT_TAIL_CATCHUP_FIRST_READ,
            EXIT_TAIL_CATCHUP_NEXT_READ,
            EXIT_TAIL_CATCHUP_TOTAL,
        )
        .await
    }

    async fn wait_for_exit_tail_catchups_within(
        &self,
        pane_id: &str,
        notify: &tokio::sync::Notify,
        shutdown_rx: &mut watch::Receiver<bool>,
        first_read: std::time::Duration,
        next_read: std::time::Duration,
        total: std::time::Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + total;
        let mut window = first_read;
        let mut shutdown = *shutdown_rx.borrow();
        while !shutdown && self.active_l1_subscribers.load(Ordering::SeqCst) > 0 {
            let until = (tokio::time::Instant::now() + window).min(deadline);
            tokio::select! {
                _ = notify.notified() => window = next_read,
                _ = tokio::time::sleep_until(until) => break,
                changed = shutdown_rx.changed() => {
                    // A dropped sender is a shutdown too (never spin on it).
                    shutdown = changed.is_err() || *shutdown_rx.borrow();
                }
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
        }
        self.exit_tail_catchups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pane_id);
        shutdown
    }

    /// Read and broadcast every byte an exited local pane's runner holds past `cursor`, so
    /// the pump retires only after the tail was delivered. A first empty read is retried once
    /// after a short settle for runners whose reader still appends after reporting the exit.
    /// Tail chunks go out as not-exited; one final empty exited chunk follows them, so
    /// subscribers never see the exit before the last bytes. Returns the final offset.
    pub(crate) async fn drain_exited_pane_tail(&self, pane_id: &str, mut cursor: u64) -> u64 {
        const MAX_READS: usize = 64;
        let mut settled = false;
        let mut exit_code = None;
        for _ in 0..MAX_READS {
            let ClientResponse::Terminal(mut chunk) = self
                .handle_read_terminal(pane_id.to_string(), cursor, None, false)
                .await
            else {
                break;
            };
            if chunk.exited {
                exit_code = chunk.exit_code.or(exit_code);
            }
            if chunk.data.is_empty() && chunk.next_offset == cursor {
                if settled {
                    break;
                }
                settled = true;
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
            cursor = chunk.next_offset;
            if self.active_l1_subscribers.load(Ordering::SeqCst) > 0 {
                chunk.exited = false;
                chunk.exit_code = None;
                let _ = self.pane_output_tx.send(chunk);
            }
        }
        if self.active_l1_subscribers.load(Ordering::SeqCst) > 0 {
            let _ = self.pane_output_tx.send(tmate_protocol::TerminalChunk {
                pane_id: pane_id.to_string(),
                next_offset: cursor,
                data: Vec::new(),
                exited: true,
                exit_code,
                last_command_exit_code: None,
                total_history_lines: None,
                history_oldest_seq: None,
                history_generation: None,
            });
        }
        cursor
    }

    #[cfg(test)]
    fn apply_runner_output_metadata(
        &self,
        pane_id: &str,
        working_dir: Option<String>,
        detected_agent: Option<String>,
        detected_agent_checked: bool,
        exited: bool,
        exit_code: Option<i32>,
    ) {
        let socket = self
            .store
            .get_pane(pane_id)
            .ok()
            .flatten()
            .and_then(|p| p.runner_socket);
        self.apply_runner_output_metadata_from(
            pane_id,
            socket.as_deref(),
            working_dir,
            detected_agent,
            detected_agent_checked,
            exited,
            exit_code,
        );
    }

    /// Apply live metadata piggybacked on an L2 `RunnerResponse::Output` frame (CWD, child
    /// agent, exit status) observed on runner `observed_socket`, and emit `pane.updated` /
    /// `pane.exited` directly without polling. Facts from a runner the pane is no longer bound
    /// to are dropped.
    #[allow(clippy::too_many_arguments)]
    fn apply_runner_output_metadata_from(
        &self,
        pane_id: &str,
        observed_socket: Option<&str>,
        working_dir: Option<String>,
        detected_agent: Option<String>,
        detected_agent_checked: bool,
        exited: bool,
        exit_code: Option<i32>,
    ) {
        let delta = handlers::panes::RunnerProbeDelta {
            working_dir: working_dir.unwrap_or_default(),
            detected_agent: detected_agent_checked.then_some(detected_agent),
            exited_status: exited.then_some(if exit_code == Some(0) {
                PaneStatus::Completed
            } else {
                PaneStatus::Failed
            }),
            observed_socket: observed_socket.map(ToOwned::to_owned),
        };
        let mut outcome = handlers::panes::RunnerProbeOutcome::default();
        let sess = match self.update_local_pane(pane_id, |cur| {
            outcome = self.apply_runner_probe(cur, &delta);
            outcome.changed
        }) {
            PaneUpdate::Updated(sess) => sess,
            PaneUpdate::Failed(err) => {
                tracing::warn!(pane_id, error = %err, "failed to persist runner output metadata");
                return;
            }
            _ => return,
        };
        let cwd_changed = outcome.cwd_changed;
        let exited_now = outcome.exited;
        self.emit_event(
            if exited_now {
                "pane.exited"
            } else {
                "pane.updated"
            },
            &sess.id,
            format!("Pane {} updated", sess.title),
            serde_json::json!({
                "working_dir": sess.working_dir,
                "detected_agent": sess.detected_agent,
                "status": sess.status,
                "exit_code": exit_code,
            }),
        );
        if exited_now {
            self.prune_closed_pane_from_teams(&sess.id);
        }
        if (cwd_changed || exited_now) && !sess.workspace_id.is_empty() {
            self.sync_workspace_auto_name_on_owner(
                &sess.workspace_id,
                if exited_now {
                    "lead_exited"
                } else {
                    "cwd_changed"
                },
            );
        }
        // The pump (started here if missing) retires the pane only after the tail output was
        // delivered (`finish_exit_retire_after_pump`).
        if exited_now {
            self.retire_exited_after_tail_drain(&sess);
        }
    }

    pub fn has_active_runner_bridge(&self) -> bool {
        !self
            .runner_agent_bridges
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub fn mark_hook_seen(&self, runner_id: &str, seq: u64) -> bool {
        self.agent_control.mark_hook_seen(runner_id, seq)
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn subscribe_internal_events(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }
}

impl Drop for TmatedEngine {
    fn drop(&mut self) {
        self.shutdown_runner_bridges();
    }
}

impl TmatedEngine {
    fn emit_event(
        &self,
        event_type: &str,
        entity_id: &str,
        summary: impl Into<String>,
        payload: serde_json::Value,
    ) {
        // Hold `event_history` across seq allocation, history append, and non-blocking broadcast
        // so concurrent callers never observe or deliver out-of-order revisions.
        let cap = self.event_history_capacity.load(Ordering::SeqCst).max(1);
        let mut hist = self.event_history.lock().expect("event_history lock");
        let seq = self.event_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ev = DaemonEvent {
            seq,
            timestamp: Utc::now(),
            event_type: event_type.to_string(),
            entity_id: entity_id.to_string(),
            summary: summary.into(),
            payload,
        };
        hist.push(ev.clone());
        if hist.len() > cap {
            let overflow = hist.len() - cap;
            hist.drain(0..overflow);
        }
        self.epoch2.touch(event_type, entity_id, &ev.payload);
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
        caps: tmate_domain::ServerCapabilities,
    ) -> Result<(), ServerError> {
        let existing_local = self.store.get_server("local")?;
        let effective_caps = match existing_local.as_ref() {
            Some(prev) if prev.capabilities.probed_at.is_some() && caps.probed_at.is_none() => {
                let mut merged = prev.capabilities.clone();
                if !caps.hostname.is_empty() {
                    merged.hostname = caps.hostname.clone();
                }
                merged
            }
            _ => caps,
        };
        let (local_slug, local_claimed, name_updated_at_ms) = if let Some(ref loc) = existing_local
            && loc.server_slug_claimed
            && let Some(ref slug) = loc.server_slug
            && !slug.trim().is_empty()
        {
            (slug.clone(), true, loc.name_updated_at_ms)
        } else if let Some(ref node_name) = self.config.node_name
            && !node_name.trim().is_empty()
        {
            (
                tmate_domain::default_local_server_slug(node_name),
                true,
                existing_local
                    .as_ref()
                    .map(|s| s.name_updated_at_ms)
                    .unwrap_or(0),
            )
        } else {
            (
                tmate_domain::default_local_server_slug(&effective_caps.hostname),
                false,
                existing_local
                    .as_ref()
                    .map(|s| s.name_updated_at_ms)
                    .unwrap_or(0),
            )
        };
        self.mesh
            .set_local_server_slug(local_slug.clone(), local_claimed);
        let local_server = ServerRecord {
            id: "local".to_string(),
            node_id: Some(self.node_id.clone()),
            server_slug: Some(local_slug.clone()),
            server_slug_claimed: local_claimed,
            name_updated_at_ms,
            display_name: local_slug,
            source: ServerSource::Local,
            status: ServerStatus::Online,
            ssh: None,
            mesh_addr: self.mesh.advertised_mesh_addr(),
            daemon_version: Some(DAEMON_VERSION.to_string()),
            default_workspace_root: existing_local
                .as_ref()
                .and_then(|s| s.default_workspace_root.clone())
                .or_else(|| {
                    dirs::home_dir().map(|h| h.join("workspaces").to_string_lossy().to_string())
                }),
            capabilities: effective_caps,
            path_aliases: existing_local
                .as_ref()
                .map(|s| s.path_aliases.clone())
                .unwrap_or_default(),
            local_venvs: existing_local
                .as_ref()
                .map(|s| s.local_venvs.clone())
                .unwrap_or_default(),
            last_seen_at: Some(Utc::now()),
            is_local_alias: false,
            superseded: false,
            extra: existing_local
                .as_ref()
                .map(|s| s.extra.clone())
                .unwrap_or_default(),
        };
        self.store.upsert_server(&local_server)?;
        if let Ok((ws_migrated, sess_migrated)) = self.store.migrate_local_server_id(&self.node_id)
            && (ws_migrated > 0 || sess_migrated > 0)
        {
            tracing::info!(
                node_id = %self.node_id,
                ws_migrated,
                sess_migrated,
                "migrated legacy 'local' server_id records to canonical node_id"
            );
        }
        self.backfill_local_workspace_auto_names();
        self.backfill_team_member_aliases_on_owner();

        // Read-only discovery from ~/.ssh/config (never overwrites online Mesh peers).
        self.sync_ssh_config_servers()?;

        // Load Teammate-owned custom servers.toml
        let servers_toml = self.config.config_dir.join("servers.toml");
        if let Ok(custom) = load_custom_servers(&servers_toml) {
            let _bindings = self.store.lock_server_bindings();
            for entry in custom.servers {
                let mut rec = entry.into_server_record();
                if let Some(prev) = self.store.get_server(&rec.id)? {
                    rec.status = prev.status;
                    rec.node_id = prev.node_id;
                    rec.capabilities = prev.capabilities;
                    rec.mesh_addr = prev.mesh_addr;
                    rec.daemon_version = prev.daemon_version;
                    rec.last_seen_at = prev.last_seen_at;
                    if let (Some(next_ssh), Some(prev_ssh)) = (&mut rec.ssh, prev.ssh) {
                        next_ssh.extra = prev_ssh.extra;
                    }
                    rec.extra = prev.extra;
                }
                self.store.upsert_server(&rec)?;
            }
        }
        Ok(())
    }

    /// Re-sync read-only `~/.ssh/config` hosts into SQLite without touching Online, Local,
    /// MeshPeer, or Custom server records. Newly added hosts are inserted, modified SSH
    /// endpoints are refreshed, and removed non-online `SshConfig` entries are pruned.
    fn sync_ssh_config_servers(&self) -> Result<(), ServerError> {
        let discovered = discover_ssh_config_hosts();
        let _bindings = self.store.lock_server_bindings();
        self.reconcile_ssh_config_servers(discovered)?;
        self.reconcile_server_ids_and_mesh_aliases()?;
        Ok(())
    }

    /// Persist canonical lowercase `server_id`s and merge any `MeshPeer` (e.g. `jf-aifw2`)
    /// that matches an `~/.ssh/config` or Custom SSH alias (e.g. `dvt02`) into that canonical
    /// alias `server_id` in SQLite (migrating workspaces, sessions, and `wX` counters).
    fn reconcile_server_ids_and_mesh_aliases(&self) -> Result<(), ServerError> {
        let servers = self.store.list_servers()?;

        // 1. Ensure every existing server_id is canonical lowercase.
        for mut srv in servers {
            let canonical = tmate_domain::normalize_server_id(&srv.id);
            if !canonical.is_empty() && canonical != srv.id {
                let old_id = srv.id.clone();
                srv.id = canonical.clone();
                match self.store.rename_server_id(&old_id, &canonical, &srv) {
                    Ok(()) => {}
                    Err(tmate_storage::StorageError::Conflict(reason)) => {
                        tracing::warn!(%old_id, %canonical, %reason, "kept separate server key");
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }

        // 2. Merge MeshPeer entries into matching SshConfig/Custom aliases so their canonical
        //    `server_id` is the SSH alias (lowercase) and `display_name` preserves original case.
        let servers = self.store.list_servers()?;
        let candidates: Vec<(String, ServerSource, tmate_domain::SshEndpoint)> = servers
            .iter()
            .filter(|s| s.source == ServerSource::SshConfig && s.status != ServerStatus::Online)
            .filter_map(|s| s.ssh.clone().map(|ep| (s.id.clone(), s.source, ep)))
            .collect();

        if candidates.is_empty() {
            return Ok(());
        }

        for mut srv in servers {
            if srv.source != ServerSource::MeshPeer || srv.mesh_addr.is_none() {
                continue;
            }
            let peer_host = srv
                .mesh_addr
                .as_deref()
                .and_then(extract_mesh_host)
                .filter(|h| {
                    !matches!(
                        h.trim().to_ascii_lowercase().as_str(),
                        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
                    )
                });
            if peer_host.is_none() {
                continue;
            }
            let peer_ssh_port = srv.ssh.as_ref().and_then(|s| s.port);
            let peer_hostname = if !srv.capabilities.hostname.trim().is_empty() {
                srv.capabilities.hostname.trim().to_string()
            } else {
                srv.id.clone()
            };

            let mut matched = match_ssh_aliases_for_peer(
                &candidates,
                peer_host.as_deref(),
                &peer_hostname,
                peer_ssh_port,
            );
            if matched.is_empty() {
                continue;
            }

            matched.sort_by(|a, b| a.0.cmp(&b.0));

            let (_, _, best_ep) = matched[0];
            if best_ep.host_alias.trim().is_empty() {
                continue;
            }

            let canonical_id = tmate_domain::normalize_server_id(&best_ep.host_alias);
            if canonical_id.is_empty() || canonical_id == "local" {
                continue;
            }
            // Never overwrite or delete a user-added Custom (`servers.toml`) record, and never
            // fold a second node into an alias another NodeId already holds (two nodes on the
            // same SSH host keep separate keys).
            if self
                .store
                .get_server(&canonical_id)?
                .is_some_and(|existing| {
                    existing.source == ServerSource::Custom
                        || (existing.id != srv.id
                            && existing.node_id.as_deref().is_some_and(|n| {
                                !n.is_empty() && srv.node_id.as_deref() != Some(n)
                            }))
                })
            {
                continue;
            }

            let old_id = srv.id.clone();
            srv.id = canonical_id.clone();
            if let Some(canonical) = srv
                .server_slug
                .as_deref()
                .filter(|s| !s.trim().is_empty() && !s.starts_with("node-"))
            {
                srv.display_name = canonical.to_string();
            } else {
                srv.display_name = best_ep.host_alias.clone();
            }
            if srv.ssh.is_none() {
                srv.ssh = Some(best_ep.clone());
            }
            if old_id != canonical_id {
                match self.store.rename_server_id(&old_id, &canonical_id, &srv) {
                    Ok(()) => {}
                    Err(tmate_storage::StorageError::Conflict(reason)) => {
                        tracing::warn!(%old_id, %canonical_id, %reason, "kept separate server key");
                    }
                    Err(e) => return Err(e.into()),
                }
            } else {
                self.store.upsert_server(&srv)?;
            }
        }
        Ok(())
    }

    fn reconcile_ssh_config_servers(
        &self,
        discovered: Vec<ServerRecord>,
    ) -> Result<(), ServerError> {
        let mut live_ids = std::collections::HashSet::with_capacity(discovered.len());
        for mut ssh_srv in discovered {
            live_ids.insert(ssh_srv.id.clone());
            match self.store.get_server(&ssh_srv.id)? {
                None => {
                    self.store.upsert_server(&ssh_srv)?;
                }
                Some(prev)
                    if prev.source == ServerSource::SshConfig
                        && prev.status != ServerStatus::Online =>
                {
                    ssh_srv.node_id = prev.node_id;
                    ssh_srv.mesh_addr = prev.mesh_addr;
                    ssh_srv.daemon_version = prev.daemon_version;
                    if let Some(canonical) = prev
                        .server_slug
                        .as_deref()
                        .filter(|s| !s.trim().is_empty() && !s.starts_with("node-"))
                    {
                        ssh_srv.display_name = canonical.to_string();
                    }
                    ssh_srv.server_slug = prev.server_slug;
                    ssh_srv.server_slug_claimed = prev.server_slug_claimed;
                    ssh_srv.name_updated_at_ms = prev.name_updated_at_ms;
                    ssh_srv.default_workspace_root = prev.default_workspace_root;
                    ssh_srv.path_aliases = prev.path_aliases;
                    ssh_srv.local_venvs = prev.local_venvs;
                    ssh_srv.capabilities = prev.capabilities;
                    ssh_srv.last_seen_at = prev.last_seen_at;
                    ssh_srv.status = prev.status;
                    if let (Some(next_ssh), Some(prev_ssh)) = (&mut ssh_srv.ssh, prev.ssh) {
                        next_ssh.extra = prev_ssh.extra;
                    }
                    ssh_srv.extra = prev.extra;
                    self.store.upsert_server(&ssh_srv)?;
                }
                Some(_) => {}
            }
        }

        for existing in self.store.list_servers()? {
            if existing.source == ServerSource::SshConfig
                && existing.status != ServerStatus::Online
                && !live_ids.contains(&existing.id)
            {
                let _ = self.store.remove_server(&existing.id);
            }
        }
        Ok(())
    }

    fn seed_dynamic_credentials(&self) -> Result<(), ServerError> {
        let existing_list = self.store.list_dynamic_credentials().unwrap_or_default();
        let detected = detect_default_dynamic_credentials(&self.node_id);
        for mut dyn_cred in detected {
            if let Some(prev) = existing_list.iter().find(|c| c.id == dyn_cred.id) {
                // Preserve an explicit user toggle; only auto-enable when transitioning from
                // not-detected -> detected (e.g. user just ran `gh auth login`).
                if prev.detected_locally || !dyn_cred.detected_locally {
                    dyn_cred.enabled = prev.enabled;
                }
            }
            self.store.upsert_dynamic_credential(&dyn_cred)?;
        }
        Ok(())
    }

    /// Re-attach every live detached `tmate-runner` discovered under `<data_dir>/runners/*.json`
    /// and reconcile any orphaned local `Running` sessions that no longer have a live runner.
    /// This guarantees zero-loss online `tmated` restarts & upgrades without leaving blank
    /// zombie tabs behind!
    pub async fn reattach_existing_runners(&self) {
        self.backfill_legacy_self_evolve_markers();
        let deferred_exits = self.resume_pending_retirements().await;
        let mut live_pane_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let runners_dir = self.config.data_dir.join("runners");
        if let Ok(entries) = std::fs::read_dir(&runners_dir) {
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

                // L0 long-compat gate before re-attaching a live runner.
                match send_runner_request(
                    &desc.endpoint,
                    &RunnerRequest::Hello {
                        epoch: EPOCH,
                        l0_supported: L0_SUPPORTED,
                        protocol_version: PROTOCOL_VERSION,
                        min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                        app_version: DAEMON_VERSION.to_string(),
                        control_capabilities: default_control_capabilities(),
                    },
                )
                .await
                {
                    Ok(RunnerResponse::HelloAck {
                        epoch,
                        l0_supported,
                        protocol_version,
                        app_version,
                        control_capabilities,
                        ..
                    }) => {
                        if epoch != EPOCH
                            || negotiate_l0_version(L0_SUPPORTED, l0_supported).is_none()
                        {
                            let reason = if epoch != EPOCH {
                                format!(
                                    "foreign runner epoch (runner={epoch}, daemon={EPOCH}; reinstall required)"
                                )
                            } else {
                                format!(
                                    "incompatible runner L0 version (runner={l0_supported:?}, daemon={L0_SUPPORTED:?}; upgrade to {MIN_COMPAT_VERSION} required)"
                                )
                            };
                            tracing::warn!(
                                runner_id = %desc.runner_id,
                                pane_id = %desc.pane_id,
                                %reason,
                                "isolating incompatible tmate-runner instead of re-attaching"
                            );
                            self.record_incompatible_runner(IncompatibleRunnerInfo {
                                runner_id: desc.runner_id.clone(),
                                pane_id: desc.pane_id.clone(),
                                pid: desc.pid,
                                endpoint: desc.endpoint.clone(),
                                protocol_version,
                                app_version,
                                reason,
                                detected_at_ms: Utc::now().timestamp_millis(),
                            });
                            continue;
                        }
                        self.record_runner_control_caps(&desc.endpoint, control_capabilities);
                    }
                    Ok(RunnerResponse::Error { message }) => {
                        tracing::warn!(
                            runner_id = %desc.runner_id,
                            pane_id = %desc.pane_id,
                            reason = %message,
                            "isolating incompatible/foreign tmate-runner rejected during Hello"
                        );
                        self.record_incompatible_runner(IncompatibleRunnerInfo {
                            runner_id: desc.runner_id.clone(),
                            pane_id: desc.pane_id.clone(),
                            pid: desc.pid,
                            endpoint: desc.endpoint.clone(),
                            protocol_version: 0,
                            app_version: String::new(),
                            reason: message,
                            detected_at_ms: Utc::now().timestamp_millis(),
                        });
                        continue;
                    }
                    Err(_) => {
                        // Stale descriptor from a dead process (e.g. OS reboot or runner crash):
                        // remove the stale file and let the orphan-restore pass below respawn the
                        // session in place so non-user-closed Workspaces/Tabs/Panes auto-recover.
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    Ok(other) => {
                        let reason = format!("unexpected runner Hello response: {other:?}");
                        tracing::warn!(
                            runner_id = %desc.runner_id,
                            pane_id = %desc.pane_id,
                            %reason,
                            "isolating tmate-runner with unexpected Hello response"
                        );
                        self.record_incompatible_runner(IncompatibleRunnerInfo {
                            runner_id: desc.runner_id.clone(),
                            pane_id: desc.pane_id.clone(),
                            pid: desc.pid,
                            endpoint: desc.endpoint.clone(),
                            protocol_version: 0,
                            app_version: String::new(),
                            reason,
                            detected_at_ms: Utc::now().timestamp_millis(),
                        });
                        continue;
                    }
                }

                match send_runner_request(&desc.endpoint, &RunnerRequest::GetInfo).await {
                    Ok(RunnerResponse::Info(info)) => {
                        tracing::info!(
                            runner_id = %desc.runner_id,
                            pane_id = %desc.pane_id,
                            running = info.running,
                            bytes = info.total_bytes_written,
                            "re-attached live tmate-runner after daemon startup/upgrade"
                        );
                        // Only a still-live pane is re-bound: a pane the user closed (or that
                        // already exited) is final and must not be revived by a leftover runner.
                        // A runner with a durable terminate intent that is not the record's
                        // current binding (an uncommitted restore/create generation, or a retired
                        // runner) is never adopted: it is reclaimed below like any orphan.
                        let mut intent: Option<handlers::lifecycle::TerminateMarker> = None;
                        let reattached = self.update_local_pane(&desc.pane_id, |cur| {
                            if !cur.status.is_live() {
                                return false;
                            }
                            intent = self
                                .terminate_marker(&desc.pane_id)
                                .filter(|m| m.endpoint == desc.endpoint);
                            if intent.is_some()
                                && cur.runner_socket.as_deref() != Some(desc.endpoint.as_str())
                            {
                                return false;
                            }
                            if !info.running {
                                cur.status = if info.exit_code == Some(0) {
                                    PaneStatus::Completed
                                } else {
                                    PaneStatus::Failed
                                };
                                if cur.status == PaneStatus::Completed {
                                    self.mark_exit_retire_pending(cur, Some(&desc.endpoint));
                                }
                            } else if cur.status == PaneStatus::Starting {
                                cur.status = PaneStatus::Running;
                            }
                            cur.runner_id = Some(desc.runner_id.clone());
                            cur.runner_socket = Some(desc.endpoint.clone());
                            true
                        });
                        let reattached = match reattached {
                            PaneUpdate::Updated(sess) => {
                                // The live record already owned this runner (a committed
                                // create/restore stopped before dropping its spawn intent).
                                if intent.is_some() {
                                    self.clear_terminated_runner_markers(
                                        &desc.pane_id,
                                        &desc.endpoint,
                                    );
                                }
                                Some(sess)
                            }
                            PaneUpdate::Failed(err) => {
                                tracing::warn!(pane_id = %desc.pane_id, error = %err, "failed to persist runner re-attach");
                                None
                            }
                            PaneUpdate::Unchanged(closed) => {
                                // A runner whose termination was durably requested (a closed
                                // Self-Evolve pane, or a close interrupted by a daemon stop)
                                // is finished, not a conflict.
                                if self
                                    .terminate_marker(&desc.pane_id)
                                    .is_some_and(|m| m.endpoint == desc.endpoint)
                                {
                                    self.terminate_retired_runner(&desc.pane_id, &desc.endpoint)
                                        .await;
                                    continue;
                                }
                                // The record is final but the runner is still alive. A non-live
                                // record alone is not evidence of an explicit close (a pane can be
                                // misjudged as exited while its shell keeps running), so the
                                // process is never terminated here (zero-disruption upgrades,
                                // AGENTS.md §1) and the record is never revived: keep both and
                                // surface the conflict.
                                if info.running && !closed.status.is_live() {
                                    let socket_matches = closed.runner_socket.as_deref()
                                        == Some(desc.endpoint.as_str());
                                    tracing::warn!(
                                        runner_id = %desc.runner_id,
                                        pane_id = %desc.pane_id,
                                        record_status = ?closed.status,
                                        socket_matches,
                                        "live runner found for a closed pane; leaving it running"
                                    );
                                    self.emit_event(
                                        "runner.conflict",
                                        &desc.pane_id,
                                        format!(
                                            "Runner {} is still running but pane is {:?}; left untouched",
                                            desc.runner_id, closed.status
                                        ),
                                        serde_json::json!({
                                            "runner_id": desc.runner_id,
                                            "record_status": closed.status,
                                            "runner_socket_matches": socket_matches,
                                        }),
                                    );
                                    continue;
                                }
                                None
                            }
                            PaneUpdate::Missing => {
                                // A spawn that never committed its record (or a retirement
                                // whose terminate was not confirmed) left a durable intent.
                                if self
                                    .terminate_marker(&desc.pane_id)
                                    .is_some_and(|m| m.endpoint == desc.endpoint)
                                {
                                    self.terminate_retired_runner(&desc.pane_id, &desc.endpoint)
                                        .await;
                                    continue;
                                }
                                // The owner already retired this pane (close or normal exit)
                                // but the daemon stopped before its runner was terminated.
                                if self
                                    .store
                                    .has_tombstone_from(
                                        "pane_deleted",
                                        &desc.pane_id,
                                        Some(self.node_id.as_str()),
                                    )
                                    .unwrap_or(false)
                                {
                                    let _ = send_runner_request(
                                        &desc.endpoint,
                                        &RunnerRequest::Terminate,
                                    )
                                    .await;
                                    continue;
                                }
                                None
                            }
                        };
                        if let Some(sess) = &reattached {
                            if info.running {
                                live_pane_ids.insert(desc.pane_id.clone());
                                self.attach_runner_agent_bridge(
                                    desc.runner_id.clone(),
                                    desc.pane_id.clone(),
                                    desc.endpoint.clone(),
                                );
                            } else if !sess.status.is_live() {
                                self.prune_closed_pane_from_teams(&desc.pane_id);
                                if !sess.workspace_id.is_empty() {
                                    self.sync_workspace_auto_name_on_owner(
                                        &sess.workspace_id,
                                        "lead_exited",
                                    );
                                }
                                if self.retire_exited_after_tail_drain(sess) {
                                    continue;
                                }
                            }
                        }
                        self.emit_event(
                            "runner.reattached",
                            &desc.pane_id,
                            format!(
                                "Re-attached live runner {} ({} bytes retained)",
                                desc.runner_id, info.total_bytes_written
                            ),
                            serde_json::json!({ "runner_id": desc.runner_id, "bytes": info.total_bytes_written }),
                        );
                    }
                    Err(_) => {
                        // Stale descriptor from a dead process: remove it so orphan-restore
                        // respawns the session below.
                        let _ = std::fs::remove_file(&path);
                    }
                    Ok(_) => {}
                }
            }
        }

        // Persisted normal exits interrupted before their retirement: drain the tail through
        // the L2 pump first, which then retires them.
        for pane_id in deferred_exits {
            if let Ok(Some(pane)) = self.store.get_pane(&pane_id)
                && pane.status == PaneStatus::Completed
            {
                self.prune_closed_pane_from_teams(&pane_id);
                self.retire_exited_after_tail_drain(&pane);
            }
        }

        // Automatically restore all orphaned local panes that were still live (`PaneStatus::is_live`)
        // (i.e. NOT explicitly closed by the user or exited normally with `exit`) after an OS
        // reboot, power loss, or runner crash. Restores run concurrently so startup stays fast.
        if let Ok(sessions) = self.store.list_panes() {
            let isolated = self.load_isolated_server_ids();
            let orphaned: Vec<PaneRecord> = sessions
                .into_iter()
                .filter(|sess| {
                    self.is_local_server_id(&sess.server_id)
                        && sess.status.is_live()
                        && !live_pane_ids.contains(&sess.id)
                        && !self.is_pane_isolated_in(&isolated, sess)
                })
                .collect();

            if !orphaned.is_empty() {
                if let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) {
                    let mut restore_set = tokio::task::JoinSet::new();
                    for sess in orphaned {
                        let eng = engine.clone();
                        restore_set.spawn(async move {
                            eng.restore_orphaned_pane(sess, "daemon_startup").await;
                        });
                    }
                    while restore_set.join_next().await.is_some() {}
                } else {
                    for sess in orphaned {
                        self.restore_orphaned_pane(sess, "daemon_startup").await;
                    }
                }
            }
        }
    }

    fn finalize_failed_restore(
        &self,
        sess: &mut PaneRecord,
        expected_socket: &Option<String>,
        status: PaneStatus,
        reason: &str,
        summary: String,
    ) {
        // Re-verify (atomically with the write) that the pane wasn't already closed by the user
        // or restored by another task.
        let current = match self.update_local_pane(&sess.id, |cur| {
            if !cur.status.is_live() || &cur.runner_socket != expected_socket {
                return false;
            }
            cur.status = status;
            cur.runner_socket = None;
            true
        }) {
            PaneUpdate::Updated(current) => current,
            PaneUpdate::Failed(err) => {
                tracing::warn!(pane_id = %sess.id, error = %err, "failed to persist restore failure");
                return;
            }
            PaneUpdate::Unchanged(_) | PaneUpdate::Missing => return,
        };
        *sess = current;
        self.prune_closed_pane_from_teams(&sess.id);
        self.emit_event(
            "pane.exited",
            &sess.id,
            summary,
            serde_json::json!({
                "pane_id": sess.id,
                "status": status,
                "reason": reason,
            }),
        );
    }

    /// Automatically respawn a detached `tmate-runner` for an unexpectedly terminated local
    /// session (OS reboot, crash, OOM/SIGKILL) while preserving its exact `session.id`,
    /// `workspace_id`, `wX/tY/pZ` address, title, runtime, aliases, and venv.
    ///
    /// Sessions explicitly closed by the user (`StopSession`) or exited normally (`exit` /
    /// `Ctrl-D`) already have `status = Completed/Failed` and are never passed here.
    pub async fn restore_orphaned_pane(&self, mut sess: PaneRecord, reason: &str) -> bool {
        let expected_socket = sess.runner_socket.clone();
        // Deduplicate concurrent restore attempts for the same session.
        {
            let mut in_flight = self
                .restoring_sessions
                .lock()
                .expect("restoring_sessions lock");
            if !in_flight.insert(sess.id.clone()) {
                return false;
            }
        }
        struct RestoreGuard<'a> {
            set: &'a Mutex<std::collections::HashSet<String>>,
            id: String,
        }
        impl Drop for RestoreGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.set.lock() {
                    guard.remove(&self.id);
                }
            }
        }
        let _guard = RestoreGuard {
            set: &self.restoring_sessions,
            id: sess.id.clone(),
        };

        // Re-read the authoritative store record after acquiring the per-pane restore lock so a
        // stale caller snapshot (e.g. concurrent `ListPanes` + L2 pump, or concurrent `StopPane`)
        // cannot double-restore, leak a runner, or overwrite a user-closed pane.
        let Ok(Some(current)) = self.store.get_pane(&sess.id) else {
            return false;
        };
        if !current.status.is_live() || current.runner_socket != expected_socket {
            return false;
        }
        sess = current;

        // Guard against infinite crash-loops (max 3 automatic respawns within 60 seconds).
        const MAX_RESTORES_PER_WINDOW: usize = 3;
        const RESTORE_WINDOW_SECS: u64 = 60;
        let now_instant = std::time::Instant::now();
        let rate_limited = {
            let mut hist = self
                .session_restore_history
                .lock()
                .expect("session_restore_history lock");
            let entry = hist.entry(sess.id.clone()).or_default();
            entry.retain(|t| now_instant.duration_since(*t).as_secs() < RESTORE_WINDOW_SECS);
            if entry.len() >= MAX_RESTORES_PER_WINDOW {
                true
            } else {
                entry.push(now_instant);
                false
            }
        };
        if rate_limited {
            tracing::warn!(
                pane_id = %sess.id,
                reason,
                "skipping auto-restore after repeated runner crashes within 60s"
            );
            let title = sess.title.clone();
            self.finalize_failed_restore(
                &mut sess,
                &expected_socket,
                PaneStatus::Failed,
                "restore_rate_limited",
                format!("Pane {title} failed after repeated runner crashes"),
            );
            return false;
        }

        // Headless unit tests without a built `tmate-runner` binary fall back cleanly to Completed.
        if self.config.runner_binary.is_none() {
            tracing::info!(
                pane_id = %sess.id,
                reason,
                "no runner binary configured; marking orphaned local pane completed"
            );
            let title = sess.title.clone();
            self.finalize_failed_restore(
                &mut sess,
                &expected_socket,
                PaneStatus::Completed,
                "no_runner_binary",
                format!("Pane {title} exited (no runner binary configured)"),
            );
            return false;
        }

        // Verify the working directory still exists (never resurrect deleted worktrees/folders);
        // if the tab's cwd vanished, fall back to its parent workspace root when still present.
        let mut work_path = PathBuf::from(&sess.working_dir);
        if !work_path.is_dir() {
            let fallback = self
                .store
                .get_workspace(&sess.workspace_id)
                .ok()
                .flatten()
                .map(|ws| PathBuf::from(ws.root_path))
                .filter(|p| p.is_dir());
            if let Some(ws_root) = fallback {
                sess.working_dir = ws_root.to_string_lossy().to_string();
                work_path = ws_root;
            } else {
                tracing::info!(
                    pane_id = %sess.id,
                    working_dir = %sess.working_dir,
                    "orphaned pane directory no longer exists; marking completed"
                );
                let title = sess.title.clone();
                self.finalize_failed_restore(
                    &mut sess,
                    &expected_socket,
                    PaneStatus::Completed,
                    "working_dir_missing",
                    format!("Pane {title} exited (working directory removed)"),
                );
                return false;
            }
        }

        let srv = self
            .store
            .get_server(&sess.server_id)
            .ok()
            .flatten()
            .or_else(|| self.store.get_server("local").ok().flatten());
        let Some(srv) = srv else {
            let title = sess.title.clone();
            self.finalize_failed_restore(
                &mut sess,
                &expected_socket,
                PaneStatus::Failed,
                "server_missing",
                format!("Pane {title} failed to restore (server record missing)"),
            );
            return false;
        };

        let selected_aliases: Vec<PathAlias> = srv
            .path_aliases
            .iter()
            .filter(|a| sess.attached_aliases.contains(&a.name))
            .cloned()
            .collect();
        let selected_venv: Option<LocalVenv> = sess
            .selected_venv
            .as_deref()
            .and_then(|vname| srv.local_venvs.iter().find(|v| v.name == vname).cloned());

        let display_server = self.display_server_slug(&sess.server_id);
        let tmate_addr = format!(
            "{}/w{}/t{}/p{}",
            display_server, sess.workspace_num, sess.tab_num, sess.pane_num
        );

        let spawned = match self
            .spawn_runner_for_pane(
                &sess.id,
                &sess.server_id,
                &sess.workspace_id,
                &sess.workspace_name,
                &tmate_addr,
                &work_path,
                sess.runtime,
                sess.use_devcontainer,
                &srv.capabilities,
                &selected_aliases,
                selected_venv.as_ref(),
                &[],
                120,
                32,
            )
            .await
        {
            Ok(s) => s,
            Err((code, msg)) => {
                tracing::warn!(
                    pane_id = %sess.id,
                    reason,
                    code,
                    error = %msg,
                    "failed to auto-restore orphaned pane"
                );
                let title = sess.title.clone();
                self.finalize_failed_restore(
                    &mut sess,
                    &expected_socket,
                    PaneStatus::Failed,
                    "restore_spawn_failed",
                    format!("Pane {title} failed to auto-restore ({code})"),
                );
                return false;
            }
        };

        // Guard against race: if the user explicitly closed this pane, another task already
        // replaced the runner socket, or the daemon is shutting down while we were respawning,
        // terminate the freshly spawned runner cleanly.
        // The validity check and the write happen atomically on the latest record, so fields
        // updated while we were respawning (title, `extra`, version) are preserved.
        let committed = if *self.shutdown_tx.borrow() {
            None
        } else {
            match self.update_local_pane(&sess.id, |cur| {
                if !cur.status.is_live() || cur.runner_socket != expected_socket {
                    return false;
                }
                cur.status = PaneStatus::Running;
                cur.runner_id = Some(spawned.runner_id.clone());
                cur.runner_socket = Some(spawned.runner_endpoint.clone());
                cur.detected_agent = None;
                cur.active_tool = None;
                // The respawned runner starts a fresh process; no turn can be in flight.
                cur.agent_turn_active = false;
                true
            }) {
                PaneUpdate::Updated(committed) => Some(committed),
                PaneUpdate::Failed(err) => {
                    tracing::warn!(pane_id = %sess.id, error = %err, "failed to persist restored runner binding");
                    None
                }
                PaneUpdate::Unchanged(_) | PaneUpdate::Missing => None,
            }
        };
        let Some(committed) = committed else {
            self.terminate_retired_runner(&sess.id, &spawned.runner_endpoint)
                .await;
            return false;
        };
        self.clear_terminated_runner_markers(&sess.id, &spawned.runner_endpoint);
        sess = committed;

        tracing::info!(
            pane_id = %sess.id,
            addr = %tmate_addr,
            runner_id = %spawned.runner_id,
            reason,
            "auto-restored orphaned local pane"
        );
        self.emit_event(
            "pane.restored",
            &sess.id,
            format!(
                "Restored {} ({}) on {} after {}",
                sess.title, tmate_addr, display_server, reason
            ),
            serde_json::json!({
                "runner_id": spawned.runner_id,
                "addr": tmate_addr,
                "reason": reason,
            }),
        );
        self.ensure_pane_output_pumps();
        true
    }

    /// Collapse `ServerRecord`s that all refer to this same physical machine into a tidy
    /// presentation for `ListServers`.
    /// - **Ghost self-records**: a Mesh peer whose `node_id` equals this daemon's own identity
    ///   (i.e. this node joined its own Mesh). This is the only fully unambiguous signal — it
    ///   carries no information beyond what `local` already shows, so it is dropped entirely.
    ///   (Hostname alone is deliberately NOT used to detect ghosts: multiple distinct `tmated`
    ///   instances — e.g. two dev/test peers on the same box — can legitimately share an OS
    ///   hostname while still being different machines/identities worth keeping visible, even
    ///   while Offline. Use `RemoveServer` to explicitly forget a genuinely stale record.)
    /// - **Loopback aliases**: a `~/.ssh/config`/Custom entry whose configured host is literally
    ///   `localhost`/`127.0.0.1`/`::1`, or whose probed hostname already matches this machine's —
    ///   these keep the user's friendly id/config but are merged with `local`'s live
    ///   status/capabilities and flagged `is_local_alias` so the UI can label it "(local)".
    ///
    /// An alias that merely *used* to point at this machine (e.g. a stale LAN IP that no longer
    /// resolves here) is left untouched — there is no reliable way to confirm identity for an
    /// unreachable/never-probed target, so it must not be auto-merged.
    ///
    /// Purely a presentation transform: the underlying stored records are left untouched.
    pub(crate) fn dedupe_local_servers(&self, servers: Vec<ServerRecord>) -> Vec<ServerRecord> {
        let local_srv = servers.iter().find(|s| s.source == ServerSource::Local);
        let local_hostname = local_srv
            .map(|s| s.capabilities.hostname.clone())
            .unwrap_or_default();
        let local_slug = local_srv
            .filter(|s| s.server_slug_claimed)
            .and_then(|s| s.server_slug.clone())
            .unwrap_or_default();

        let is_self_ghost = |srv: &ServerRecord| -> bool {
            if srv.source == ServerSource::Local {
                return false;
            }
            if srv.node_id.as_deref() == Some(self.node_id.as_str()) {
                return true;
            }
            if srv.source != ServerSource::MeshPeer
                || local_slug.is_empty()
                || local_slug == "local"
            {
                return false;
            }
            let slug_matches = srv.id.eq_ignore_ascii_case(&local_slug)
                || srv
                    .server_slug
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&local_slug));
            if !slug_matches {
                return false;
            }
            // Never hide an Online or currently connected distinct peer — only hide an
            // Offline/Foreign/nameless ghost with the same claimed canonical slug.
            match srv.node_id.as_deref() {
                None => srv.status != ServerStatus::Online,
                Some(nid) => {
                    let inactive =
                        matches!(srv.status, ServerStatus::Offline | ServerStatus::Foreign);
                    inactive && !self.mesh.is_peer_business_allowed(nid)
                }
            }
        };

        let is_loopback_alias = |srv: &ServerRecord| -> bool {
            if !matches!(srv.source, ServerSource::SshConfig | ServerSource::Custom) {
                return false;
            }
            if !local_hostname.is_empty()
                && srv
                    .capabilities
                    .hostname
                    .eq_ignore_ascii_case(&local_hostname)
            {
                return true;
            }
            if let Some(ep) = &srv.ssh {
                let h = ep.hostname.trim().to_ascii_lowercase();
                if h == "localhost" || h == "127.0.0.1" || h == "::1" {
                    return true;
                }
                if !local_hostname.is_empty() && h == local_hostname.to_ascii_lowercase() {
                    return true;
                }
            }
            false
        };

        let mut alias_dups: Vec<ServerRecord> = Vec::new();
        let mut rest: Vec<ServerRecord> = Vec::new();
        for srv in servers {
            if is_self_ghost(&srv) {
                continue; // pure noise — `local` already represents this machine faithfully
            }
            if is_loopback_alias(&srv) {
                alias_dups.push(srv);
            } else {
                rest.push(srv);
            }
        }

        if alias_dups.is_empty() {
            return link_mesh_peer_aliases(rest);
        }

        // Deterministic pick when multiple aliases all resolve to this machine.
        alias_dups.sort_by(|a, b| a.id.cmp(&b.id));
        let mut survivor = alias_dups.remove(0);

        if let Some(canon) = rest.iter().find(|s| s.source == ServerSource::Local) {
            survivor.status = canon.status;
            survivor.capabilities = canon.capabilities.clone();
            survivor.daemon_version = canon
                .daemon_version
                .clone()
                .or(survivor.daemon_version.clone());
            survivor.last_seen_at = canon.last_seen_at.or(survivor.last_seen_at);
        }
        survivor.is_local_alias = true;

        // Drop the canonical `local` row and any remaining alias duplicates — the surviving row
        // now represents this physical machine.
        rest.retain(|s| s.source != ServerSource::Local);
        rest.push(survivor);
        link_mesh_peer_aliases(rest)
    }

    /// Returns true if `server_id` refers to this daemon (`""`, `"local"`, or `self.node_id`).
    pub(crate) fn is_local_server_id(&self, server_id: &str) -> bool {
        let trimmed = server_id.trim();
        trimmed.is_empty() || trimmed == "local" || trimmed == self.node_id
    }

    /// Canonicalize `"local"` (or empty) to this daemon's `node_id` for persisted records.
    pub(crate) fn canonical_server_id(&self, server_id: &str) -> String {
        if self.is_local_server_id(server_id) {
            self.node_id.clone()
        } else {
            server_id.to_string()
        }
    }

    /// Look up a `ServerRecord` by stored `id` (SSH / `servers.toml` alias), canonical peer
    /// `server_slug`, or internal `node_id`.
    pub(crate) fn resolve_server(&self, server_ref: &str) -> Option<ServerRecord> {
        if self.is_local_server_id(server_ref) {
            return self.store.get_server("local").ok().flatten();
        }
        if let Some(exact) = self.store.get_server(server_ref).ok().flatten() {
            return Some(exact);
        }
        let norm = tmate_domain::normalize_server_id(server_ref);
        self.store.list_servers().ok()?.into_iter().find(|s| {
            tmate_domain::normalize_server_id(&s.id) == norm
                || s.server_slug
                    .as_deref()
                    .is_some_and(|slug| tmate_domain::normalize_server_id(slug) == norm)
                || s.node_id
                    .as_deref()
                    .is_some_and(|nid| tmate_domain::normalize_server_id(nid) == norm)
        })
    }

    /// Resolve an online remote Mesh peer's TCP address when `server_id` refers to another node.
    pub(crate) fn peer_mesh_addr(&self, server_id: &str) -> Option<String> {
        if self.is_local_server_id(server_id) {
            return None;
        }
        let srv = self.resolve_server(server_id)?;
        if srv.node_id.as_deref() == Some(self.node_id.as_str()) {
            return None;
        }
        if srv.status != ServerStatus::Online {
            return None;
        }
        srv.mesh_addr.filter(|a| !a.is_empty())
    }

    pub(crate) async fn forward_request_to_peer(
        &self,
        peer_addr: &str,
        request: ClientRequest,
    ) -> ClientResponse {
        let frame = MeshFrame::ForwardRequest {
            origin_node_id: self.node_id.clone(),
            request: Box::new(request),
        };
        forward_reply_to_response(self.mesh.send_frame(peer_addr, &frame).await)
    }

    /// [`Self::forward_request_to_peer`] for requests meant for one node (e.g. carrying
    /// credentials): sent only over a connection whose mTLS handshake proved `node_id`.
    async fn forward_request_to_node(
        &self,
        peer_addr: &str,
        node_id: &str,
        request: ClientRequest,
    ) -> ClientResponse {
        let frame = MeshFrame::ForwardRequest {
            origin_node_id: self.node_id.clone(),
            request: Box::new(request),
        };
        forward_reply_to_response(
            self.mesh
                .send_frame_to_node(peer_addr, Some(node_id), &frame)
                .await,
        )
    }

    /// Handle an L0 Bootstrap / Upgrade Plane request.
    /// MUST always answer regardless of the caller's L1/L2 `PROTOCOL_VERSION`.
    pub async fn handle_l0_request(&self, env: L0Envelope) -> L0Response {
        if env.epoch != EPOCH {
            return L0Response::Unsupported {
                message: format!(
                    "foreign protocol epoch {} (expected {EPOCH}); reinstall required",
                    env.epoch
                ),
            };
        }
        match env.request {
            L0Request::ControlHello { l0_supported, .. } => {
                let negotiated =
                    negotiate_l0_version(L0_SUPPORTED, l0_supported).unwrap_or(L0_VERSION);
                L0Response::ControlHelloAck {
                    epoch: EPOCH,
                    l0_version: negotiated,
                    l0_supported: L0_SUPPORTED,
                    app_version: DAEMON_VERSION.to_string(),
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    control_capabilities: default_control_capabilities(),
                    pid: std::process::id(),
                    data_dir_kind: if self.config.sandbox_mode {
                        DataDirKind::Sandbox
                    } else {
                        DataDirKind::Prod
                    },
                }
            }
            L0Request::ControlRestart { server_id } => {
                let target = server_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
                if let Some(remote_target) = target {
                    return self.handle_remote_control_restart(remote_target).await;
                }
                // R3: True self-restart via detached helper (not just exit).
                if let Ok(bin) = self.resolve_self_daemon_binary() {
                    self.schedule_detached_self_restart(bin);
                    L0Response::RestartResult {
                        target: "local".to_string(),
                        restarted: true,
                        method: "local".to_string(),
                        mode: "graceful".to_string(),
                        pid: Some(std::process::id()),
                        app_version: Some(DAEMON_VERSION.to_string()),
                        message: "tmated restarting cleanly (detached runners remain alive)".into(),
                    }
                } else {
                    // Fallback for in-process test harnesses where `current_exe()` is not `tmated`.
                    if let Some(proxy) = &self.cred_proxy {
                        proxy.shutdown();
                    }
                    self.shutdown_runner_bridges();
                    let _ = self.shutdown_tx.send(true);
                    L0Response::Ok {
                        message: "tmated restarting cleanly (detached runners remain alive)".into(),
                    }
                }
            }
            L0Request::ControlShutdown { server_id } => {
                let target = server_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
                if let Some(remote_target) = target {
                    return L0Response::Error {
                        code: "unsupported_remote_shutdown".to_string(),
                        message: format!(
                            "remote shutdown for '{remote_target}' is disabled; use ControlRestart instead"
                        ),
                    };
                }
                if let Some(proxy) = &self.cred_proxy {
                    proxy.shutdown();
                }
                self.shutdown_runner_bridges();
                let _ = self.shutdown_tx.send(true);
                L0Response::Ok {
                    message: "tmated shutting down cleanly (detached runners remain alive)".into(),
                }
            }
            L0Request::ControlUpgrade {
                server_id,
                target_version,
                artifact_url,
                sha256,
                source,
                local_bin_dir,
                dry_run,
            } => {
                let target = server_id.unwrap_or_else(|| "local".to_string());
                let parsed_source = match source.as_deref() {
                    Some("github_release") => UpdateSource::GithubRelease,
                    Some("local_copy") | Some("local_build") => UpdateSource::LocalCopy,
                    _ => UpdateSource::Auto,
                };
                if dry_run {
                    return self
                        .handle_l0_upgrade_dry_run(
                            target,
                            parsed_source,
                            local_bin_dir,
                            target_version,
                            artifact_url
                                .as_deref()
                                .is_some_and(|s| !s.trim().is_empty()),
                        )
                        .await;
                }
                // C5: For remote peers with a Mesh address (including incompatible peers in
                // L0 control-only sessions), try L0 `MeshFrame::ControlUpgrade` first so the
                // target's own `tmated` downloads its native OS/arch artifact. The frame is
                // pinned to the target record's `NodeId`: a different node answering at that
                // address is an error, never a fallback.
                // NodeId the Mesh attempt bound `target` to; every fallback below must reach the
                // same machine.
                let mut bound_node_id: Option<String> = None;
                if target != "local"
                    && target != self.node_id
                    && matches!(
                        parsed_source,
                        UpdateSource::Auto | UpdateSource::GithubRelease
                    )
                {
                    // Foreign peers do not speak Epoch 1 L0; skip Mesh ControlUpgrade and go
                    // straight to SSH reinstall via `handle_upgrade_node`.
                    if let Some(route) =
                        self.resolve_peer_mesh_route(&target).filter(|r| !r.foreign)
                    {
                        bound_node_id = Some(route.node_id.clone());
                        let frame = MeshFrame::ControlUpgrade {
                            target_version: target_version.clone(),
                            artifact_url: artifact_url.clone(),
                            sha256: sha256.clone(),
                            dry_run: false,
                        };
                        match self
                            .mesh
                            .send_frame_to_node(&route.mesh_addr, Some(&route.node_id), &frame)
                            .await
                        {
                            Ok(MeshFrame::ControlUpgradeAck {
                                accepted: true,
                                strategy,
                                message,
                            }) => {
                                return L0Response::UpgradeResult {
                                    target,
                                    upgraded: true,
                                    strategy,
                                    previous_version: route.previous_version,
                                    new_version: target_version,
                                    dry_run: false,
                                    message,
                                };
                            }
                            Err(e) if e.is_peer_identity_mismatch() => {
                                return crate::handlers::peer_route_error(&route, &e);
                            }
                            _ => {}
                        }
                    }
                }
                // R1: Local L0 release upgrades are owned directly by `tmated` (in-place swap
                // in install dir with `*.prev` + DB WAL backup + detached restart/rollback helper).
                if (target == "local" || target == self.node_id)
                    && (parsed_source == UpdateSource::GithubRelease
                        || artifact_url
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty()))
                {
                    let outcome = self
                        .handle_local_release_upgrade(target_version, artifact_url, sha256)
                        .await;
                    return L0Response::UpgradeResult {
                        target: outcome.server_id,
                        upgraded: outcome.succeeded,
                        strategy: if outcome.succeeded {
                            L0_STRATEGY_IN_PLACE_RELEASE.to_string()
                        } else {
                            L0_STRATEGY_UPGRADE_FAILED.to_string()
                        },
                        previous_version: outcome.previous_version,
                        new_version: outcome.new_version,
                        dry_run: false,
                        message: outcome.message,
                    };
                }
                match self
                    .handle_upgrade_node_pinned(
                        target,
                        parsed_source,
                        local_bin_dir,
                        target_version,
                        bound_node_id,
                    )
                    .await
                {
                    Ok(outcome) => L0Response::UpgradeResult {
                        target: outcome.server_id,
                        upgraded: outcome.succeeded,
                        strategy: outcome.method,
                        previous_version: outcome.previous_version,
                        new_version: outcome.new_version,
                        dry_run: false,
                        message: outcome.message,
                    },
                    Err((code, message)) => L0Response::Error { code, message },
                }
            }
            L0Request::ControlListIncompatible => {
                let report = self.incompatible_report();
                let items = report
                    .peers
                    .into_iter()
                    .map(|p| IncompatibleControlRow {
                        server_slug: if !p.display_name.is_empty() {
                            p.display_name
                        } else {
                            p.server_id
                        },
                        node_id: p.node_id,
                        app_version: p.app_version,
                        protocol_version: p.protocol_version,
                        min_supported_protocol: p.min_supported_protocol,
                        l0_supported: [0, 0],
                        mesh_addr: p.mesh_addr,
                        reason: p.reason,
                        detected_at_ms: p.detected_at_ms,
                        foreign: p.foreign,
                    })
                    .collect();
                let runners = report
                    .runners
                    .into_iter()
                    .map(|r| IncompatibleRunnerRow {
                        runner_id: r.runner_id,
                        pane_id: r.pane_id,
                        pid: r.pid,
                        endpoint: r.endpoint,
                        app_version: r.app_version,
                        protocol_version: r.protocol_version,
                        reason: r.reason,
                        detected_at_ms: r.detected_at_ms,
                    })
                    .collect();
                L0Response::IncompatibleList {
                    items,
                    runners,
                    ignore_incompatible: report.ignore_incompatible,
                    local_protocol_version: report.local_protocol_version,
                    min_supported_protocol: report.min_supported_protocol,
                    local_app_version: report.local_app_version,
                }
            }
            L0Request::ControlUpgradeStatus { server_id } => {
                self.handle_l0_upgrade_status(server_id.as_deref()).await
            }
            L0Request::ControlRollback { server_id } => {
                self.handle_l0_rollback(server_id.as_deref()).await
            }
            L0Request::ControlDiagnostics {
                server_id,
                tail_lines,
            } => {
                self.handle_l0_diagnostics(server_id.as_deref(), tail_lines)
                    .await
            }
            L0Request::Unknown => L0Response::Unsupported {
                message: "unsupported L0 control request".into(),
            },
        }
    }

    pub async fn handle_request(&self, env: ClientEnvelope) -> ClientResponse {
        self.handle_request_inner(env, None).await
    }

    fn handle_request_inner<'a>(
        &'a self,
        env: ClientEnvelope,
        forwarded_peer_node_id: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ClientResponse> + Send + 'a>> {
        let is_forwarded = forwarded_peer_node_id.is_some();
        Box::pin(async move {
            if !is_compatible_version(env.protocol_version) {
                return ClientResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!(
                        "Client protocol {} incompatible with daemon protocol {} (peer needs upgrade to {})",
                        env.protocol_version, PROTOCOL_VERSION, MIN_COMPAT_VERSION
                    ),
                };
            }

            match env.request {
                ClientRequest::GetStatus => self.handle_get_status(),
                ClientRequest::ListServers => self.handle_list_servers(),
                ClientRequest::RemoveServer { server_id } => {
                    self.handle_remove_server(server_id).await
                }
                ClientRequest::TeardownNode => self.handle_teardown_node().await,
                ClientRequest::AddCustomServer {
                    id,
                    display_name,
                    hostname,
                    user,
                    port,
                    identity_file,
                    default_workspace_root,
                    verify_ssh,
                } => {
                    self.handle_add_custom_server(
                        id,
                        display_name,
                        hostname,
                        user,
                        port,
                        identity_file,
                        default_workspace_root,
                        verify_ssh,
                    )
                    .await
                }
                ClientRequest::SetServerAliases {
                    server_id,
                    path_aliases,
                    local_venvs,
                } => self.handle_set_server_aliases(server_id, path_aliases, local_venvs),
                ClientRequest::ProbeLocalServer => self.handle_probe_local(),
                ClientRequest::ProbeRemoteSsh { server_id } => {
                    self.handle_probe_remote_ssh(server_id).await
                }
                ClientRequest::BuildBootstrapPlan {
                    server_id,
                    target_os,
                    target_arch,
                    release_tag,
                } => {
                    self.handle_build_bootstrap_plan(server_id, target_os, target_arch, release_tag)
                }
                ClientRequest::ExecuteRemoteBootstrap {
                    server_id,
                    target_os,
                    target_arch,
                    release_tag,
                    target_host,
                    target_user,
                    target_port,
                    delegated,
                    initiator_mesh_addr,
                    initiator_join_token,
                    expected_node_id,
                } => {
                    self.handle_execute_remote_bootstrap(
                        crate::handlers::servers::ExecuteRemoteBootstrapArgs {
                            server_id,
                            target_os,
                            target_arch,
                            release_tag,
                            target_host,
                            target_user,
                            target_port,
                            delegated,
                            initiator_mesh_addr,
                            initiator_join_token,
                            expected_node_id,
                        },
                    )
                    .await
                }
                ClientRequest::PushLocalBootstrap { server_id } => {
                    self.handle_push_local_bootstrap(server_id).await
                }
                ClientRequest::CheckUpdates { force_refresh } => {
                    self.handle_check_updates(force_refresh).await
                }
                ClientRequest::ListWorkspaces => match self.store.list_workspaces() {
                    Ok(ws) => {
                        let isolated = self.load_isolated_server_ids();
                        let filtered = ws
                            .into_iter()
                            .filter(|w| {
                                !self.is_server_isolated_in(&isolated, &w.primary_server_id, None)
                            })
                            .collect();
                        ClientResponse::Workspaces(filtered)
                    }
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::ScanWorkspace {
                    server_id,
                    root_path,
                    name,
                } => {
                    if !is_forwarded && let Some(pin) = self.forward_target(&server_id) {
                        let resp = self
                            .forward_request_pinned(
                                &pin,
                                ClientRequest::ScanWorkspace {
                                    server_id: "local".into(),
                                    root_path,
                                    name,
                                },
                            )
                            .await;
                        if let ClientResponse::Workspace(mut ws) = resp {
                            ws.primary_server_id = server_id;
                            self.persist_forwarded_workspace_mirror(&pin, &mut ws);
                            return ClientResponse::Workspace(ws);
                        }
                        return resp;
                    }
                    self.handle_scan_workspace(server_id, root_path, name)
                }
                ClientRequest::SetWorkspaceAutoCheckpoint {
                    workspace_id,
                    enabled,
                } => {
                    self.handle_set_auto_checkpoint(workspace_id, enabled, is_forwarded)
                        .await
                }
                ClientRequest::ListWorkspaceFiles {
                    working_dir,
                    server_id,
                    subpath,
                    max_entries,
                } => {
                    self.handle_list_workspace_files(
                        working_dir,
                        server_id,
                        subpath,
                        max_entries,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::WatchWorkspaceFiles {
                    workspace_id,
                    working_dir,
                    server_id,
                    rel_dir,
                    viewer_id,
                    viewer_node_id,
                    lease_secs,
                } => {
                    self.handle_watch_workspace_files(
                        workspace_id,
                        working_dir,
                        server_id,
                        rel_dir,
                        viewer_id,
                        viewer_node_id,
                        lease_secs,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::UnwatchWorkspaceFiles {
                    workspace_id,
                    server_id,
                    rel_dir,
                    viewer_id,
                    viewer_node_id,
                } => {
                    self.handle_unwatch_workspace_files(
                        workspace_id,
                        server_id,
                        rel_dir,
                        viewer_id,
                        viewer_node_id,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::ReadWorkspaceFile {
                    working_dir,
                    server_id,
                    relative_path,
                } => {
                    self.handle_read_workspace_file(
                        working_dir,
                        server_id,
                        relative_path,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::GetWorkspaceDiff {
                    working_dir,
                    server_id,
                } => {
                    self.handle_get_workspace_diff(working_dir, server_id, is_forwarded)
                        .await
                }
                ClientRequest::InspectDevContainer {
                    working_dir,
                    server_id,
                } => {
                    self.handle_inspect_devcontainer(working_dir, server_id, is_forwarded)
                        .await
                }
                ClientRequest::ListPanes => self.handle_list_panes().await,
                ClientRequest::CreatePane {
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
                    spawn,
                } => {
                    let args = crate::delegation::CreatePaneArgs {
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
                    };
                    match spawn {
                        Some(spawn) => {
                            self.handle_delegated_create_pane(args, spawn, forwarded_peer_node_id)
                                .await
                        }
                        None => self.handle_create_pane_args(args, is_forwarded).await,
                    }
                }
                ClientRequest::StopPane { pane_id } => {
                    self.handle_stop_pane(pane_id, is_forwarded).await
                }
                ClientRequest::ReadTerminal {
                    pane_id,
                    since_offset,
                    wait_ms,
                } => {
                    let resp = self
                        .handle_read_terminal(pane_id.clone(), since_offset, wait_ms, is_forwarded)
                        .await;
                    self.note_exit_tail_catchup_read(&pane_id, since_offset);
                    resp
                }
                ClientRequest::ReadTerminalHistory {
                    pane_id,
                    before_seq,
                    limit,
                    generation,
                } => {
                    self.handle_read_terminal_history(
                        pane_id,
                        before_seq,
                        limit,
                        generation,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::SearchTerminalHistory {
                    pane_id,
                    query,
                    case_sensitive,
                    max_matches,
                } => {
                    self.handle_search_terminal_history(
                        pane_id,
                        query,
                        case_sensitive,
                        max_matches,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::SetTerminalScrollbackLines { lines } => {
                    self.handle_set_terminal_scrollback_lines(lines).await
                }
                ClientRequest::WriteTerminal { pane_id, data } => {
                    self.handle_write_terminal(pane_id, data, is_forwarded, false)
                        .await
                }
                ClientRequest::ResizeTerminal {
                    pane_id,
                    cols,
                    rows,
                } => {
                    self.handle_resize_terminal(pane_id, cols, rows, is_forwarded)
                        .await
                }
                ClientRequest::ListCredentials => match self.credential_catalog_view() {
                    Ok(view) => {
                        // Settings opened: re-read `~/.ssh/config` / agent keys lazily.
                        self.invalidate_ssh_host_keys_cache();
                        self.refresh_dynamic_gh_token_and_sync(false).await;
                        ClientResponse::Credentials(view)
                    }
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::ToggleDynamicCredential { kind, enabled } => {
                    self.handle_toggle_dynamic_cred(kind, enabled).await
                }
                ClientRequest::RequestDynamicCredentialUse {
                    kind,
                    reason,
                    target_host,
                    timeout_secs,
                } => {
                    self.handle_request_dynamic_cred_use(
                        kind,
                        reason,
                        target_host,
                        timeout_secs.unwrap_or(60),
                    )
                    .await
                }
                ClientRequest::ListBots => {
                    match (self.store.list_bot_rules(), self.store.list_bot_runs(50)) {
                        (Ok(rules), Ok(runs)) => ClientResponse::Bots { rules, runs },
                        (Err(e), _) | (_, Err(e)) => err_resp("storage", e),
                    }
                }
                ClientRequest::UpsertBotRule { rule } => self.handle_upsert_bot_rule(rule),
                ClientRequest::DeleteBotRule { rule_id } => self.handle_delete_bot_rule(rule_id),
                ClientRequest::TriggerBotNow { rule_id } => self.handle_trigger_bot_now(rule_id),
                ClientRequest::ListApprovals => match self.store.list_approvals() {
                    Ok(items) => ClientResponse::Approvals(items),
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::ResolveApproval {
                    approval_id,
                    approved,
                    expected_version,
                } => {
                    self.handle_resolve_approval_routed(
                        approval_id,
                        approved,
                        expected_version,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::PlanSelfEvolve {
                    idea,
                    agent: _,
                    target_server_id: _,
                } => self.handle_plan_self_evolve(idea),
                ClientRequest::LaunchSelfEvolve {
                    idea,
                    agent,
                    target_server_id,
                    agent_profile,
                } => {
                    self.handle_launch_self_evolve(idea, agent, target_server_id, agent_profile)
                        .await
                }
                ClientRequest::DeleteSelfEvolveWorktree { workspace_id } => {
                    self.handle_delete_self_evolve_worktree(workspace_id).await
                }
                ClientRequest::GetDotenvConfig => self.handle_get_dotenv_config(),
                ClientRequest::SaveDotenvConfig { config } => {
                    self.handle_save_dotenv_config(config).await
                }
                ClientRequest::GetSharedUserSettings => self.handle_get_shared_user_settings(),
                ClientRequest::UpdateSharedUserSettings { patch } => {
                    self.handle_update_shared_user_settings(patch).await
                }
                ClientRequest::ImportLocalSettingsBackup => {
                    self.handle_import_local_settings_backup().await
                }
                ClientRequest::SplitPane {
                    target_pane_id,
                    direction,
                    runtime,
                    title,
                    extra_args,
                } => {
                    self.handle_split_pane(
                        target_pane_id,
                        direction,
                        runtime,
                        title,
                        extra_args,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::UpdateTabLayout {
                    workspace_id,
                    tab_num,
                    root,
                    expected_revision,
                } => {
                    self.handle_update_tab_layout(
                        workspace_id,
                        tab_num,
                        root,
                        expected_revision,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::RenameWorkspace { workspace_id, name } => {
                    self.handle_rename_workspace(workspace_id, name, is_forwarded)
                        .await
                }
                ClientRequest::SyncRemoteDotenv {
                    enabled,
                    vars,
                    generation,
                } => self.handle_sync_remote_dotenv(enabled, vars, generation),
                ClientRequest::ListAuditLog { limit } => match self.store.list_audit(limit) {
                    Ok(entries) => ClientResponse::AuditLog(entries),
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::CreateJoinToken => {
                    let token = self.mesh.create_join_token();
                    let mesh_addr = self.advertise_mesh_addr();
                    self.record_audit(
                        "client",
                        "mesh.join_token",
                        &self.node_id,
                        "Generated short-lived join token",
                    );
                    ClientResponse::JoinToken { token, mesh_addr }
                }
                ClientRequest::JoinPeer { peer_addr, token } => {
                    self.handle_join_peer(peer_addr, token).await
                }
                ClientRequest::SyncMeshNow => match self.sync_mesh_and_refresh_caches().await {
                    Ok(report) => ClientResponse::MeshSync(report),
                    Err(e) => err_resp("mesh_sync", e),
                },
                ClientRequest::RenameServer {
                    server_id,
                    display_name,
                } => self.handle_rename_server(server_id, display_name),
                request @ (ClientRequest::ListTodos { .. }
                | ClientRequest::CreateTodo { .. }
                | ClientRequest::UpdateTodo { .. }
                | ClientRequest::DeleteTodo { .. }) => self.handle_todo_request(request, None),
                ClientRequest::ListTeams => self.handle_list_teams(),
                ClientRequest::CreateTeam {
                    name,
                    description,
                    members,
                } => self.handle_create_team(name, description, members),
                ClientRequest::UpdateTeam {
                    team_id,
                    name,
                    description,
                    active_group_id,
                    require_chain_approval,
                } => self.handle_update_team(
                    team_id,
                    name,
                    description,
                    active_group_id,
                    require_chain_approval,
                ),
                ClientRequest::DeleteTeam { team_id } => self.handle_delete_team(team_id),
                ClientRequest::AddTeamMember { team_id, member } => {
                    self.handle_add_team_member(team_id, member)
                }
                ClientRequest::RemoveTeamMember {
                    team_id,
                    workspace_id,
                    pane_id,
                } => self.handle_remove_team_member(team_id, workspace_id, pane_id),
                ClientRequest::ListTeamMessages {
                    team_id,
                    limit,
                    before_ms,
                } => self.handle_list_team_messages(team_id, limit, before_ms),
                ClientRequest::SendTeamMessage {
                    team_id,
                    body,
                    mentions,
                    author,
                    reply_to_message_id,
                    hop_depth,
                    intent,
                    reply_to_dispatch_id,
                } => match intent
                    // COMPAT(sunset: v0.6.0, scope: l1, reason: pre-report CLI/MCP member posts omit `intent`; never let them reach a PTY)
                    .or_else(|| {
                        matches!(author, Some(tmate_domain::TeamMessageAuthor::Member { .. }))
                            .then_some(tmate_domain::TeamPostIntent::Report)
                    })
                    .filter(|i| i.is_report())
                {
                    Some(intent) => {
                        self.handle_send_team_report(
                            team_id,
                            body,
                            author,
                            team_reports::ReportCorrelation {
                                reply_to_message_id,
                                reply_to_dispatch_id,
                            },
                            hop_depth,
                            intent,
                            forwarded_peer_node_id,
                        )
                        .await
                    }
                    None => {
                        self.handle_send_team_message(
                            team_id,
                            body,
                            mentions,
                            author,
                            reply_to_message_id,
                            hop_depth,
                        )
                        .await
                    }
                },
                ClientRequest::TakeTeamReports { pane_id, wait_ms } => {
                    self.handle_take_team_reports(pane_id, wait_ms, forwarded_peer_node_id)
                        .await
                }
                ClientRequest::ListTeamReports {
                    team_id,
                    pane_id,
                    include_delivered,
                } => self.handle_list_team_reports(team_id, pane_id, include_delivered),
                ClientRequest::CreateDispatch {
                    target_pane_id,
                    payload,
                    mode,
                    origin,
                    deadline_s,
                    parent_dispatch_id,
                    dispatch_id,
                } => {
                    self.handle_create_dispatch(
                        crate::dispatch::CreateDispatchParams {
                            target_pane_id,
                            payload,
                            mode,
                            origin,
                            deadline_s,
                            parent_dispatch_id,
                            dispatch_id,
                        },
                        forwarded_peer_node_id,
                    )
                    .await
                }
                ClientRequest::AwaitDispatch {
                    dispatch_ids,
                    timeout_s,
                } => self.handle_await_dispatch(dispatch_ids, timeout_s).await,
                ClientRequest::ListDispatches {
                    origin_pane_id,
                    status,
                    dispatch_ids,
                } => self.handle_list_dispatches(origin_pane_id, status, dispatch_ids),
                ClientRequest::CancelDispatch {
                    dispatch_id,
                    interrupt_and_send,
                } => {
                    self.handle_cancel_dispatch(
                        dispatch_id,
                        interrupt_and_send,
                        forwarded_peer_node_id,
                    )
                    .await
                }
                ClientRequest::SetIncompatiblePolicy {
                    ignore_incompatible,
                } => {
                    self.ignore_incompatible_policy
                        .store(ignore_incompatible, Ordering::Relaxed);
                    ClientResponse::IncompatibleEntities(self.incompatible_report())
                }
                ClientRequest::CleanupIncompatibleRunner { pane_id } => {
                    self.handle_cleanup_incompatible_runner(pane_id).await
                }
                ClientRequest::ForgetIncompatiblePeer { node_id } => {
                    self.handle_forget_incompatible_peer(node_id)
                }
                ClientRequest::EnqueuePaneContext {
                    pane_id,
                    context,
                    source,
                } => {
                    self.handle_enqueue_pane_context(pane_id, context, source, is_forwarded)
                        .await
                }
                ClientRequest::MarkPaneRead { pane_id } => {
                    self.handle_mark_pane_read(pane_id, is_forwarded).await
                }
                ClientRequest::GetAgentDiagnostics => {
                    let isolated = self.load_isolated_server_ids();
                    let local_sessions: Vec<PaneRecord> = self
                        .store
                        .list_panes()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|s| {
                            self.is_local_server_id(&s.server_id)
                                && !self.is_pane_isolated_in(&isolated, s)
                        })
                        .collect();
                    let endpoint_active = self.has_active_runner_bridge();
                    ClientResponse::AgentDiagnostics(
                        self.agent_control
                            .snapshot_diagnostics(&local_sessions, endpoint_active),
                    )
                }
                ClientRequest::BackupDatabase { destination } => {
                    let dest_path = PathBuf::from(&destination);
                    match self.store.checkpoint_and_backup(&dest_path) {
                        Ok(written) => ClientResponse::DatabaseBackedUp {
                            path: written.to_string_lossy().to_string(),
                        },
                        Err(e) => ClientResponse::Error {
                            code: "backup_failed".into(),
                            message: format!(
                                "failed to checkpoint & back up database to {}: {e}",
                                dest_path.display()
                            ),
                        },
                    }
                }
                ClientRequest::Subscribe { .. } | ClientRequest::UpdateSubscription { .. } => {
                    ClientResponse::Error {
                        code: "streaming_handled_by_transport".into(),
                        message: "Subscribe must be handled at the stream loop".into(),
                    }
                }
            }
        })
    }
}

pub(crate) fn forward_reply_to_response(
    sent: Result<MeshFrame, tmate_mesh_sync::MeshSyncError>,
) -> ClientResponse {
    match sent {
        Ok(MeshFrame::ForwardResponse { response }) => *response,
        Ok(MeshFrame::Reject { reason }) => ClientResponse::Error {
            code: "mesh_rejected".into(),
            message: reason,
        },
        Ok(other) => ClientResponse::Error {
            code: "mesh_protocol".into(),
            message: format!("unexpected peer response frame: {other:?}"),
        },
        Err(e) => err_resp("mesh_forward", e),
    }
}

pub(crate) fn err_resp(code: &str, err: impl std::fmt::Display) -> ClientResponse {
    ClientResponse::Error {
        code: code.to_string(),
        message: err.to_string(),
    }
}

pub(crate) fn runner_ipc_endpoint(data_dir: &Path, runner_id: &str) -> String {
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
        format!(r"\\.\pipe\tmate-runner-{runner_id}")
    }
}

pub(crate) async fn wait_for_runner_ready(endpoint: &str) -> Option<Vec<String>> {
    for _ in 0..40 {
        if let Ok(RunnerResponse::HelloAck {
            control_capabilities,
            ..
        }) = send_runner_request(
            endpoint,
            &RunnerRequest::Hello {
                epoch: EPOCH,
                l0_supported: L0_SUPPORTED,
                protocol_version: PROTOCOL_VERSION,
                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                app_version: DAEMON_VERSION.to_string(),
                control_capabilities: default_control_capabilities(),
            },
        )
        .await
        {
            return Some(control_capabilities);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    None
}

/// Serve one Client <-> `tmated` local IPC connection (supports L0 control plane,
/// L1/L2 request/response, and full-duplex long-lived L1 push subscription streams).
pub async fn serve_client_stream<S>(engine: Arc<TmatedEngine>, stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut stream = client_stream::PrefixedStream::new(stream);
    #[derive(serde::Deserialize)]
    struct PlanePeek {
        #[serde(default)]
        plane: Option<String>,
    }

    loop {
        let raw = match read_raw_frame(&mut stream).await {
            Ok(raw) => raw,
            Err(_) => break,
        };

        // Route L0 Bootstrap / Upgrade plane frames BEFORE touching L1/L2 business types.
        if let Ok(peek) = serde_json::from_slice::<PlanePeek>(&raw)
            && peek.plane.as_deref() == Some(L0_PLANE_TAG)
        {
            let resp = match serde_json::from_slice::<L0Envelope>(&raw) {
                Ok(l0_env) => engine.handle_l0_request(l0_env).await,
                Err(e) => L0Response::Unsupported {
                    message: format!("invalid L0 control frame: {e}"),
                },
            };
            if write_frame(&mut stream, &resp).await.is_err() {
                break;
            }
            continue;
        }

        let env = match serde_json::from_slice::<ClientEnvelope>(&raw) {
            Ok(env) => env,
            Err(e) => {
                let resp = ClientResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!("failed to decode L1/L2 request frame: {e}"),
                };
                let _ = write_frame(&mut stream, &resp).await;
                break;
            }
        };

        if let ClientRequest::Subscribe {
            since_revision,
            expected_instance_id,
            visible_panes,
        } = env.request
        {
            serve_l1_subscription_stream(
                engine,
                stream,
                since_revision,
                expected_instance_id,
                visible_panes,
            )
            .await;
            return;
        }

        if let ClientRequest::TakeTeamReports { pane_id, wait_ms } = &env.request
            && is_compatible_version(env.protocol_version)
        {
            // Reports are marked delivered only once the response frame was written; a
            // client that gave up (Ctrl+C, timeout) leaves them pending via the dropped lease.
            // A client that disconnects while waiting cancels the take at once, withdrawing
            // its native wakeup channel; frames it pipelines meanwhile are kept.
            let take = engine.take_team_reports_leased(pane_id.clone(), *wait_ms, None);
            let (resp, lease) = tokio::select! {
                taken = take => taken,
                () = stream.watch_disconnect() => break,
            };
            if write_frame(&mut stream, &resp).await.is_err() {
                break;
            }
            if let Some(lease) = lease {
                lease.confirm();
            }
            continue;
        }

        let resp = engine.handle_request(env).await;
        if write_frame(&mut stream, &resp).await.is_err() {
            break;
        }
    }
}

struct L1SubscriberGuard {
    sub_id: u64,
    counter: Arc<std::sync::atomic::AtomicUsize>,
    visible_map: Arc<Mutex<std::collections::HashMap<u64, std::collections::HashSet<String>>>>,
    file_watcher: Option<Arc<file_watcher::WorkspaceFileWatcher>>,
}

impl Drop for L1SubscriberGuard {
    fn drop(&mut self) {
        self.visible_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.sub_id);
        let prev = self.counter.fetch_sub(1, Ordering::SeqCst);
        if prev == 1
            && let Some(fw) = &self.file_watcher
        {
            fw.unwatch_all_local();
        }
    }
}

async fn serve_l1_subscription_stream<S>(
    engine: Arc<TmatedEngine>,
    stream: S,
    since_revision: u64,
    expected_instance_id: Option<String>,
    initial_visible_panes: Vec<String>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // Register broadcast receivers BEFORE snapshotting history so zero events can be missed
    // between replay and live delivery.
    let mut events_rx = engine.events_tx.subscribe();
    let mut pane_output_rx = engine.pane_output_tx.subscribe();
    let mut shutdown_rx = engine.subscribe_shutdown();

    let sub_id = engine.next_l1_subscriber_id.fetch_add(1, Ordering::SeqCst);
    let mut visible_set: std::collections::HashSet<String> =
        initial_visible_panes.into_iter().collect();
    engine
        .l1_subscriber_visible
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(sub_id, visible_set.clone());
    engine.active_l1_subscribers.fetch_add(1, Ordering::SeqCst);
    let _guard = L1SubscriberGuard {
        sub_id,
        counter: Arc::clone(&engine.active_l1_subscribers),
        visible_map: Arc::clone(&engine.l1_subscriber_visible),
        file_watcher: engine.file_watcher.get().cloned(),
    };

    let mut dirty_notified: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Decide initial replay vs. explicit Resync atomically under the history lock.
    let (resync_reason, replay, current_rev): (Option<&'static str>, Vec<DaemonEvent>, u64) = {
        let hist = engine.event_history.lock().expect("event_history lock");
        let cur = engine.current_revision();
        let instance_mismatch = expected_instance_id
            .as_deref()
            .is_some_and(|exp| !exp.is_empty() && exp != engine.instance_id);
        if instance_mismatch {
            (Some("daemon_restarted"), Vec::new(), cur)
        } else if since_revision > cur {
            (Some("revision_ahead_of_daemon"), Vec::new(), cur)
        } else if since_revision < cur
            && hist
                .first()
                .map(|first| first.seq > since_revision + 1)
                .unwrap_or(true)
        {
            (Some("revision_evicted_from_buffer"), Vec::new(), cur)
        } else {
            let items = hist
                .iter()
                .filter(|e| e.seq > since_revision)
                .cloned()
                .collect();
            (None, items, cur)
        }
    };

    let (mut reader, mut writer) = tokio::io::split(stream);

    // Dedicated cancel-safe reader task for dynamic `UpdateSubscription` frames & EOF detection.
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<Vec<String>>(16);
    let reader_task = tokio::spawn(async move {
        while let Ok(raw) = read_raw_frame(&mut reader).await {
            if let Ok(env) = serde_json::from_slice::<ClientEnvelope>(&raw)
                && let ClientRequest::UpdateSubscription { visible_panes } = env.request
                && cmd_tx.send(visible_panes).await.is_err()
            {
                break;
            }
        }
    });
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _reader_abort = AbortOnDrop(reader_task);

    let mut last_sent_rev: u64 = since_revision;
    if let Some(reason) = resync_reason {
        let frame = ClientResponse::Resync {
            current_revision: current_rev,
            instance_id: engine.instance_id.clone(),
            reason: reason.to_string(),
        };
        if write_frame(&mut writer, &frame).await.is_err() {
            return;
        }
        last_sent_rev = current_rev;
    } else {
        for ev in replay {
            last_sent_rev = ev.seq;
            if write_frame(&mut writer, &ClientResponse::Event(ev))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    engine.ensure_pane_output_pumps();

    loop {
        tokio::select! {
            ev_res = events_rx.recv() => {
                match ev_res {
                    Ok(ev) => {
                        if ev.seq <= last_sent_rev {
                            continue;
                        }
                        if ev.seq > last_sent_rev + 1 {
                            let frame = ClientResponse::Resync {
                                current_revision: ev.seq,
                                instance_id: engine.instance_id.clone(),
                                reason: "revision_gap_detected".to_string(),
                            };
                            last_sent_rev = ev.seq;
                            if write_frame(&mut writer, &frame).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        last_sent_rev = ev.seq;
                        if write_frame(&mut writer, &ClientResponse::Event(ev)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let cur = engine.current_revision();
                        last_sent_rev = cur;
                        let frame = ClientResponse::Resync {
                            current_revision: cur,
                            instance_id: engine.instance_id.clone(),
                            reason: "event_stream_lagged".to_string(),
                        };
                        if write_frame(&mut writer, &frame).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            out_res = pane_output_rx.recv() => {
                match out_res {
                    Ok(chunk) => {
                        if visible_set.contains(&chunk.pane_id) {
                            dirty_notified.remove(&chunk.pane_id);
                            if write_frame(&mut writer, &ClientResponse::PaneOutput(chunk))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        } else if chunk.exited || dirty_notified.insert(chunk.pane_id.clone()) {
                            let dirty = ClientResponse::PaneOutputAvailable {
                                pane_id: chunk.pane_id,
                                next_offset: chunk.next_offset,
                                exited: chunk.exited,
                            };
                            if write_frame(&mut writer, &dirty).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Notify the client to perform a lossless catch-up read for every
                        // visible pane rather than silently skipping dropped PTY bytes.
                        let mut write_failed = false;
                        for pid in &visible_set {
                            let dirty = ClientResponse::PaneOutputAvailable {
                                pane_id: pid.clone(),
                                next_offset: 0,
                                exited: false,
                            };
                            if write_frame(&mut writer, &dirty).await.is_err() {
                                write_failed = true;
                                break;
                            }
                        }
                        if write_failed {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(new_visible) => {
                        visible_set = new_visible.into_iter().collect();
                        engine
                            .l1_subscriber_visible
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(sub_id, visible_set.clone());
                        for pid in &visible_set {
                            dirty_notified.remove(pid);
                        }
                        engine.ensure_pane_output_pumps();
                    }
                    // Client closed its write side / disconnected.
                    None => break,
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

/// Run both the Local IPC server and the Mutual-TLS Peer-to-Peer Mesh listener until shutdown.
pub async fn run_daemon(engine: Arc<TmatedEngine>) -> Result<(), ServerError> {
    // 1. Start mTLS Peer Mesh listener (non-fatal fallback to ephemeral port if default port is busy).
    let mesh_bind =
        match bind_tls_mesh_listener(&engine.config.mesh_listen_addr, engine.mesh.identity()).await
        {
            Ok(ok) => Some(ok),
            Err(e) => {
                tracing::warn!(
                    "mesh port {} busy ({e}); binding ephemeral port",
                    engine.config.mesh_listen_addr
                );
                bind_tls_mesh_listener("127.0.0.1:0", engine.mesh.identity())
                    .await
                    .ok()
            }
        };

    if let Some((mesh_listener, actual_addr)) = mesh_bind {
        engine.mesh.set_mesh_addr(actual_addr.to_string());
        if let Ok(Some(mut local)) = engine.store.get_server("local") {
            local.mesh_addr = Some(actual_addr.to_string());
            let _ = engine.store.upsert_server(&local);
        }
        let mesh_daemon = Arc::clone(&engine);
        let mut mesh_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = mesh_listener.accept() => {
                        match res {
                            Ok((mut sock, peer_node_id)) => {
                                let eng = Arc::clone(&mesh_daemon);
                                let mut conn_shutdown = eng.subscribe_shutdown();
                                tokio::spawn(async move {
                                    let mut control_only = false;
                                    loop {
                                        let frame = tokio::select! {
                                            res = read_frame::<_, MeshFrame>(&mut sock) => {
                                                match res {
                                                    Ok(f) => f,
                                                    Err(_) => break,
                                                }
                                            }
                                            _ = conn_shutdown.changed() => {
                                                if *conn_shutdown.borrow() {
                                                    break;
                                                }
                                                continue;
                                            }
                                        };
                                        let reply = if control_only && !frame.is_l0_control_frame() {
                                            MeshFrame::Unsupported {
                                                message: "session is in L0 control-only mode due to protocol mismatch; upgrade required".into(),
                                            }
                                        } else {
                                            let r = eng
                                                .handle_mesh_frame(frame, Some(&peer_node_id))
                                                .await;
                                            if let MeshFrame::HelloAck { control_only: co, .. } = &r {
                                                control_only = *co;
                                            }
                                            r
                                        };
                                        if write_frame(&mut sock, &reply).await.is_err() {
                                            break;
                                        }
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::warn!("rejected unauthenticated/invalid Mesh mTLS peer: {e}");
                            }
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

    // 1b. Probe full local tool/GPU capabilities asynchronously so IPC is immediately ready on startup.
    {
        let probe_engine = Arc::clone(&engine);
        tokio::spawn(async move {
            if let Ok(caps) = tokio::task::spawn_blocking(probe_local_capabilities).await
                && let Ok(Some(mut local)) = probe_engine.store.get_server("local")
            {
                local.display_name = format!("local ({})", caps.hostname);
                local.capabilities = caps;
                local.last_seen_at = Some(Utc::now());
                if probe_engine.store.upsert_server(&local).is_ok() {
                    probe_engine.emit_event(
                        "server.probed",
                        "local",
                        "Completed background local capability probe",
                        serde_json::json!({}),
                    );
                    let _ = probe_engine.sync_mesh_background().await;
                }
            }
        });
    }

    // Materialize replicated Team reports (including ones stored by an older build) and prune.
    engine.init_team_reports();
    // Nudge idle agents with pending Team reports once nobody is typing (event driven).
    engine.spawn_idle_wakeup();
    // Bound Team Chat history now and every few hours (see `team::spawn_team_message_pruner`).
    team::spawn_team_message_pruner(Arc::clone(&engine));

    // 2. Start background Mesh anti-entropy & heartbeat liveness loop (every 15s, reusing
    //    pooled persistent mTLS keep-alive streams with offline backoff & bounded gossip fan-out).
    {
        let sync_engine = Arc::clone(&engine);
        let mut sync_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(15));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let _ = sync_engine.mesh.retry_dirty_mirror_deletes();
                        let _ = sync_engine.sync_mesh_background().await;
                    }
                    _ = sync_shutdown.changed() => {
                        if *sync_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 3. Start lightweight background Bot scheduler (evaluates enabled scheduled rules with
    //    deterministic minute-slot deduplication and zero-token Precheck gates).
    {
        let gh_engine = Arc::clone(&engine);
        let mut gh_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            // Initial startup sync (wait briefly for Mesh peers to connect). Afterwards, stat
            // `gh` CLI's `hosts.yml` mtime every 30s (zero subprocess overhead) and only invoke
            // `gh` when `hosts.yml` changes or on a 10-minute full-check fallback (covers
            // background keyring/expiring-token rotations that do not touch `hosts.yml`).
            const GH_STAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
            const GH_FULL_FALLBACK_INTERVAL: std::time::Duration =
                std::time::Duration::from_secs(600);

            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {
                    gh_engine.refresh_dynamic_gh_token_and_sync(false).await;
                    gh_engine.reconcile_ssh_relay().await;
                }
                _ = gh_shutdown.changed() => {
                    if *gh_shutdown.borrow() {
                        return;
                    }
                }
            }
            let mut last_hosts_mtime = tmate_credentials::stat_gh_hosts_mtime();
            let mut last_full_check = std::time::Instant::now();
            let mut ticker = tokio::time::interval(GH_STAT_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let cur_mtime = tmate_credentials::stat_gh_hosts_mtime();
                        if tmate_credentials::should_refresh_gh_token(
                            last_hosts_mtime,
                            cur_mtime,
                            last_full_check.elapsed(),
                            GH_FULL_FALLBACK_INTERVAL,
                        ) {
                            last_hosts_mtime = cur_mtime;
                            last_full_check = std::time::Instant::now();
                            let _ = gh_engine.seed_dynamic_credentials();
                            gh_engine.refresh_dynamic_gh_token_and_sync(false).await;
                        }
                    }
                    _ = gh_shutdown.changed() => {
                        if *gh_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    {
        let sched_engine = Arc::clone(&engine);
        let mut sched_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let eng = Arc::clone(&sched_engine);
                        let _ = tokio::task::spawn_blocking(move || {
                            eng.run_scheduled_bots_tick(Utc::now())
                        })
                        .await;
                    }
                    _ = sched_shutdown.changed() => {
                        if *sched_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 3b. Clear any armed post-upgrade boot-loop guard once the daemon stays healthy past
    //     the stability window (`stable_uptime_secs`).
    {
        let bg_data_dir = engine.config.data_dir.clone();
        let mut bg_shutdown = engine.subscribe_shutdown();
        let boot_cfg = boot_guard::BootGuardConfig::from_env();
        let pid = std::process::id();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(boot_cfg.stable_secs)) => {
                    boot_guard::clear_pending_if_stable(&bg_data_dir, pid, &boot_cfg);
                }
                _ = bg_shutdown.changed() => {}
            }
        });
    }

    // 4. Run Local IPC listener (Unix Domain Socket on Unix / Named Pipe on Windows).
    let bg_data_dir = engine.config.data_dir.clone();
    let res = run_local_ipc_server(engine).await;
    if res.is_ok() {
        boot_guard::mark_clean_shutdown(&bg_data_dir, std::process::id());
    }
    res
}

#[cfg(unix)]
async fn run_local_ipc_server(engine: Arc<TmatedEngine>) -> Result<(), ServerError> {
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

    engine.write_daemon_ready_marker();
    tracing::info!(
        node_id = %engine.node_id,
        ipc = %engine.config.ipc_endpoint,
        mesh = ?engine.mesh.mesh_addr(),
        "tmated listening"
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
async fn run_local_ipc_server(engine: Arc<TmatedEngine>) -> Result<(), ServerError> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let endpoint = engine.config.ipc_endpoint.clone();
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&endpoint)?;

    engine.write_daemon_ready_marker();
    tracing::info!(
        node_id = %engine.node_id,
        ipc = %endpoint,
        mesh = ?engine.mesh.mesh_addr(),
        "tmated listening on Windows Named Pipe"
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

/// Verify that a Self-Evolve workspace and all of its panes are owned by this local daemon.
/// Prevents `DeleteSelfEvolveWorktree` from ever stopping remote panes, deleting a colliding
/// local git branch, or dropping Mesh-synced peer records.
pub(crate) fn validate_local_self_evolve_ownership(
    local_node_id: &str,
    ws: &tmate_domain::WorkspaceRecord,
    panes_in_ws: &[PaneRecord],
) -> Result<(), String> {
    let is_local = |server_id: &str| {
        let trimmed = server_id.trim();
        trimmed.is_empty() || trimmed == "local" || trimmed == local_node_id
    };
    if !is_local(&ws.primary_server_id) {
        return Err(format!(
            "refusing to delete remote Self-Evolve workspace '{}' owned by server '{}'",
            ws.name, ws.primary_server_id
        ));
    }
    if let Some(remote_pane) = panes_in_ws.iter().find(|p| !is_local(&p.server_id)) {
        return Err(format!(
            "refusing to delete Self-Evolve workspace '{}' containing remote pane '{}' on server '{}'",
            ws.name, remote_pane.id, remote_pane.server_id
        ));
    }
    Ok(())
}

#[cfg(test)]
mod pump_tests;

#[cfg(test)]
pub(crate) mod env_sync_tests {
    use super::*;
    use crate::platform::merge_and_expand_windows_path;

    #[test]
    fn merge_and_expand_windows_path_expands_vars_and_deduplicates_preserving_order() {
        let lookup = |k: &str| match k.to_ascii_uppercase().as_str() {
            "SYSTEMROOT" => Some(r"C:\Windows".to_string()),
            "USERPROFILE" => Some(r"C:\Users\majian".to_string()),
            _ => None,
        };
        let hklm = r"%SystemRoot%\system32;C:\Program Files\GitHub CLI\";
        let hkcu = r"%USERPROFILE%\.cargo\bin;c:\program files\github cli";
        let current = r"C:\Windows\System32;C:\custom\venv\bin";

        let merged = merge_and_expand_windows_path(hklm, hkcu, current, lookup);
        assert_eq!(
            merged,
            r"C:\Windows\system32;C:\Program Files\GitHub CLI\;C:\Users\majian\.cargo\bin;C:\custom\venv\bin"
        );
    }

    #[test]
    fn ensure_shell_env_hooks_writes_zsh_bash_and_pwsh_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let hooks = ensure_shell_env_hooks(tmp.path()).unwrap();
        assert!(hooks.zsh_dir.join(".zshrc").is_file());
        assert!(hooks.bash_init.is_file());
        assert!(hooks.pwsh_init.is_file());
        let ps = std::fs::read_to_string(&hooks.pwsh_init).unwrap();
        assert!(ps.contains("__tmate_env_sync"));
        assert!(ps.contains("TMATE_ENV_GEN_FILE"));
        assert!(ps.contains("$req.Proxy = $null"));
        assert!(ps.contains("function global:prompt"));
    }

    #[test]
    fn v2_windows_cmdline_quoting_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_cmdline_arg("--data-dir"), "--data-dir");
        assert_eq!(quote_windows_cmdline_arg(""), "\"\"");
        assert_eq!(
            quote_windows_cmdline_arg(r"C:\Users\John Doe\AppData\Local\tmate"),
            r#""C:\Users\John Doe\AppData\Local\tmate""#
        );
        // Trailing backslash before closing quote must be doubled.
        assert_eq!(
            quote_windows_cmdline_arg(r"C:\Users\John Doe\dir\"),
            r#""C:\Users\John Doe\dir\\""#
        );
        assert_eq!(
            quote_windows_cmdline_arg(r"C:\Users\John Doe\dir\\"),
            r#""C:\Users\John Doe\dir\\\\""#
        );
        // Embedded quotes and backslashes preceding quotes.
        assert_eq!(quote_windows_cmdline_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_windows_cmdline_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(
            quote_windows_cmdline_arg("https://example.com/dl?a=1&b=hello world"),
            r#""https://example.com/dl?a=1&b=hello world""#
        );

        let args: Vec<std::ffi::OsString> = vec![
            "--data-dir".into(),
            r"C:\Users\John Doe\tmate data\".into(),
            "--name".into(),
            r#"box "alpha""#.into(),
            "--sandbox".into(),
        ];
        assert_eq!(
            join_windows_cmdline_args(&args),
            r#"--data-dir "C:\Users\John Doe\tmate data\\" --name "box \"alpha\"" --sandbox"#
        );
    }

    #[test]
    fn parse_binary_version_output_matches_daemon_version_and_legacy_forms() {
        // Current `tmated --version` format with profile + UTC date suffix must equal DAEMON_VERSION.
        let full = format!("tmated {}\n", tmate_domain::FULL_VERSION);
        assert_eq!(
            parse_binary_version_output(&full).as_deref(),
            Some(DAEMON_VERSION)
        );
        assert_eq!(
            parse_binary_version_output("tmated 0.4.0+16c942f (debug, 2026-12-28 15:46Z)")
                .as_deref(),
            Some("0.4.0+16c942f (2026-12-28 15:46Z)")
        );
        assert_eq!(
            parse_binary_version_output("tmated.exe 0.4.0+16c942f (release, 2026-12-28 15:46Z)")
                .as_deref(),
            Some("0.4.0+16c942f (2026-12-28 15:46Z)")
        );
        // Without profile in parens
        assert_eq!(
            parse_binary_version_output("tmated 0.4.0+16c942f (2026-12-28 15:46Z)").as_deref(),
            Some("0.4.0+16c942f (2026-12-28 15:46Z)")
        );
        // Legacy forms without date suffix
        assert_eq!(
            parse_binary_version_output("tmated 0.3.1\r\n").as_deref(),
            Some("0.3.1")
        );
        assert_eq!(
            parse_binary_version_output("tmated.exe v0.2.4+7d9f023").as_deref(),
            Some("0.2.4+7d9f023")
        );
        assert_eq!(
            parse_binary_version_output("0.4.0").as_deref(),
            Some("0.4.0")
        );
        assert_eq!(parse_binary_version_output("   \n  "), None);
    }

    #[test]
    fn parse_github_release_redirect_url_handles_normal_trailing_encoded_and_missing() {
        let (tag, url) = parse_github_release_redirect_url(
            "https://github.com/majian4work/teammate/releases/tag/v0.4.0",
        )
        .expect("normal redirect URL");
        assert_eq!(tag, "v0.4.0");
        assert_eq!(
            url,
            "https://github.com/majian4work/teammate/releases/tag/v0.4.0"
        );

        let (tag, url) = parse_github_release_redirect_url(
            "Location: https://github.com/majian4work/teammate/releases/tag/v0.4.1/\r\n",
        )
        .expect("trailing slash with Location header");
        assert_eq!(tag, "v0.4.1");
        assert_eq!(
            url,
            "https://github.com/majian4work/teammate/releases/tag/v0.4.1"
        );

        let (tag, url) = parse_github_release_redirect_url(
            "https://github.com/majian4work/teammate/releases/tag/v0.4.0%2Bbuild.1?ref=latest",
        )
        .expect("url-encoded tag");
        assert_eq!(tag, "v0.4.0+build.1");
        assert_eq!(
            url,
            "https://github.com/majian4work/teammate/releases/tag/v0.4.0%2Bbuild.1"
        );

        assert!(
            parse_github_release_redirect_url("https://github.com/majian4work/teammate/releases")
                .is_err()
        );
        assert!(
            parse_github_release_redirect_url(
                "https://github.com/majian4work/teammate/releases/tag/"
            )
            .is_err()
        );
        assert!(parse_github_release_redirect_url("").is_err());
    }

    #[test]
    fn release_fetch_provider_order_respects_redirect_gh_and_rest_fallbacks() {
        let calls = std::cell::RefCell::new(Vec::new());
        let res = fetch_latest_github_release_with_providers(
            true,
            || {
                calls.borrow_mut().push("redirect");
                Ok(("v0.4.0".into(), Some("https://example.com/v0.4.0".into())))
            },
            || {
                calls.borrow_mut().push("gh");
                Ok(("v0.3.9".into(), None))
            },
            || {
                calls.borrow_mut().push("rest");
                Ok(("v0.3.8".into(), None))
            },
        );
        assert_eq!(res.expect("redirect wins").0, "v0.4.0");
        assert_eq!(*calls.borrow(), vec!["redirect"]);

        let calls = std::cell::RefCell::new(Vec::new());
        let res = fetch_latest_github_release_with_providers(
            true,
            || {
                calls.borrow_mut().push("redirect");
                Err("redirect failed".into())
            },
            || {
                calls.borrow_mut().push("gh");
                Ok(("v0.4.1".into(), Some("https://example.com/v0.4.1".into())))
            },
            || {
                calls.borrow_mut().push("rest");
                Ok(("v0.3.8".into(), None))
            },
        );
        assert_eq!(res.expect("gh fallback wins").0, "v0.4.1");
        assert_eq!(*calls.borrow(), vec!["redirect", "gh"]);

        let calls = std::cell::RefCell::new(Vec::new());
        let res = fetch_latest_github_release_with_providers(
            false,
            || {
                calls.borrow_mut().push("redirect");
                Err("redirect failed".into())
            },
            || {
                calls.borrow_mut().push("gh");
                Ok(("v0.4.1".into(), None))
            },
            || {
                calls.borrow_mut().push("rest");
                Ok(("v0.4.2".into(), None))
            },
        );
        assert_eq!(res.expect("rest fallback when gh disabled").0, "v0.4.2");
        assert_eq!(*calls.borrow(), vec!["redirect", "rest"]);

        let calls = std::cell::RefCell::new(Vec::new());
        let res = fetch_latest_github_release_with_providers(
            true,
            || {
                calls.borrow_mut().push("redirect");
                Err("redirect failed".into())
            },
            || {
                calls.borrow_mut().push("gh");
                Err("gh failed".into())
            },
            || {
                calls.borrow_mut().push("rest");
                Ok(("v0.4.3".into(), None))
            },
        );
        assert_eq!(res.expect("rest fallback after gh fails").0, "v0.4.3");
        assert_eq!(*calls.borrow(), vec!["redirect", "gh", "rest"]);

        let (tag, url) = parse_gh_release_jq_output(
            "v0.4.0\nhttps://github.com/majian4work/teammate/releases/tag/v0.4.0\n",
        )
        .expect("parse gh jq output");
        assert_eq!(tag, "v0.4.0");
        assert_eq!(
            url.as_deref(),
            Some("https://github.com/majian4work/teammate/releases/tag/v0.4.0")
        );
        assert!(parse_gh_release_jq_output("null\n").is_err());
    }

    #[test]
    fn release_check_cache_backs_off_on_rate_limit_and_preserves_last_ok_report() {
        let mut cache = ReleaseCheckCache::default();
        let t0 = std::time::Instant::now();
        let utc = Utc::now();

        let ok_rep = cache.record_fetch_result(
            t0,
            utc,
            Ok((
                "v0.4.0".into(),
                Some("https://github.com/majian4work/teammate/releases/tag/v0.4.0".into()),
            )),
        );
        assert_eq!(ok_rep.latest_release_tag.as_deref(), Some("v0.4.0"));
        assert!(ok_rep.error.is_none());

        // Within TTL, non-forced call uses cache; forced call bypasses cache.
        assert_eq!(
            cache
                .cached_response(t0 + std::time::Duration::from_secs(30), false)
                .and_then(|r| r.latest_release_tag)
                .as_deref(),
            Some("v0.4.0")
        );
        assert!(
            cache
                .cached_response(t0 + std::time::Duration::from_secs(30), true)
                .is_none()
        );

        // Rate-limit failure preserves last_ok tag/url and sets rate-limit error.
        let t1 = t0 + std::time::Duration::from_secs(60);
        let limited =
            cache.record_fetch_result(t1, utc, Err("HTTP 403 API rate limit exceeded".into()));
        assert_eq!(limited.latest_release_tag.as_deref(), Some("v0.4.0"));
        assert!(
            limited
                .error
                .as_deref()
                .is_some_and(is_release_check_rate_limited)
        );

        // During cooldown, even force_refresh=true returns the cached report without hitting network.
        let during_backoff = cache
            .cached_response(t1 + std::time::Duration::from_secs(120), true)
            .expect("rate-limit backoff must short-circuit force_refresh");
        assert_eq!(during_backoff.latest_release_tag.as_deref(), Some("v0.4.0"));
        assert!(
            during_backoff
                .error
                .as_deref()
                .is_some_and(is_release_check_rate_limited)
        );

        // Once 600s TTL expires, network fetch is allowed again.
        assert!(
            cache
                .cached_response(
                    t1 + std::time::Duration::from_secs(RELEASE_CACHE_TTL_SECS),
                    true
                )
                .is_none()
        );
    }

    #[test]
    fn delete_self_evolve_ownership_rejects_remote_workspace_and_remote_panes() {
        let local_node = "local-node-1";
        let local_ws = tmate_domain::WorkspaceRecord {
            id: "ws-local".into(),
            name: "self-evolve-fix-ui".into(),
            primary_server_id: local_node.into(),
            root_path: "/tmp/self-evolve-worktrees/tmate--fix-ui".into(),
            ..Default::default()
        };
        let remote_ws = tmate_domain::WorkspaceRecord {
            id: "ws-remote".into(),
            name: "self-evolve-fix-ui".into(),
            primary_server_id: "peer-node-2".into(),
            root_path: "/home/peer/self-evolve-worktrees/tmate--fix-ui".into(),
            ..Default::default()
        };
        let local_pane = PaneRecord {
            id: "p-local".into(),
            workspace_id: "ws-local".into(),
            server_id: local_node.into(),
            ..Default::default()
        };
        let remote_pane = PaneRecord {
            id: "p-remote".into(),
            workspace_id: "ws-local".into(),
            server_id: "peer-node-2".into(),
            ..Default::default()
        };

        assert!(
            validate_local_self_evolve_ownership(
                local_node,
                &local_ws,
                std::slice::from_ref(&local_pane),
            )
            .is_ok()
        );

        // Mesh-synced peer workspace must be rejected before any side effect.
        let err = validate_local_self_evolve_ownership(local_node, &remote_ws, &[]).unwrap_err();
        assert!(err.contains("peer-node-2"));

        // Workspace containing any remote pane must also be rejected.
        let err =
            validate_local_self_evolve_ownership(local_node, &local_ws, &[local_pane, remote_pane])
                .unwrap_err();
        assert!(err.contains("p-remote"));
    }

    async fn test_daemon_engine(tag: &str) -> (Arc<TmatedEngine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("cfg"),
            ipc_endpoint: {
                #[cfg(windows)]
                {
                    format!(r"\\.\pipe\tmate-p0-2-{tag}-{}", new_id("pipe"))
                }
                #[cfg(unix)]
                {
                    dir.path()
                        .join(format!("tmate-p0-2-{tag}.sock"))
                        .to_string_lossy()
                        .to_string()
                }
            },
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some(format!("test-{tag}")),
            runner_binary: None,
            repo_root_hint: None,
        };
        let eng = TmatedEngine::initialize(cfg).await.expect("init daemon");
        (eng, dir)
    }

    #[tokio::test]
    async fn p0_2_l1_subscription_monotonic_push_and_reconnect_resume() {
        let (engine, _dir) = test_daemon_engine("resume").await;
        let inst_id = engine.instance_id().to_string();

        // Emit initial event before subscribing.
        engine.emit_event(
            "workspace.created",
            "ws-1",
            "Created ws-1",
            serde_json::json!({}),
        );
        let rev1 = engine.current_revision();

        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(serve_client_stream(Arc::clone(&engine), server_io));

        let sub_env = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "sub-1".into(),
            idempotency_key: None,
            request: ClientRequest::Subscribe {
                since_revision: 0,
                expected_instance_id: Some(inst_id.clone()),
                visible_panes: vec![],
            },
        };
        write_frame(&mut client_io, &sub_env).await.unwrap();

        // Receive replayed rev1.
        let f1: ClientResponse = read_frame(&mut client_io).await.unwrap();
        match f1 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.seq, rev1);
                assert_eq!(ev.event_type, "workspace.created");
            }
            other => panic!("expected Event, got {other:?}"),
        }

        // Emit live events (credentials + update status) and assert monotonic push.
        engine.emit_event(
            "credentials.updated",
            "gh",
            "gh changed",
            serde_json::json!({}),
        );
        engine.emit_event("update.checked", "local", "checked", serde_json::json!({}));

        let f2: ClientResponse = read_frame(&mut client_io).await.unwrap();
        let f3: ClientResponse = read_frame(&mut client_io).await.unwrap();
        let rev2 = match f2 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "credentials.updated");
                ev.seq
            }
            other => panic!("expected credentials.updated, got {other:?}"),
        };
        let rev3 = match f3 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "update.checked");
                ev.seq
            }
            other => panic!("expected update.checked, got {other:?}"),
        };
        assert_eq!(rev2, rev1 + 1);
        assert_eq!(rev3, rev2 + 1);

        // Disconnect at rev3.
        drop(client_io);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        // Emit 2 more events while disconnected.
        engine.emit_event(
            "update.progress",
            "local",
            "starting",
            serde_json::json!({}),
        );
        engine.emit_event("pane.updated", "p-1", "updated", serde_json::json!({}));

        // Reconnect from rev3 with same instance_id -> exact replay without Resync or duplicates.
        let (mut client_io2, server_io2) = tokio::io::duplex(64 * 1024);
        let server2 = tokio::spawn(serve_client_stream(Arc::clone(&engine), server_io2));
        let sub_env2 = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "sub-2".into(),
            idempotency_key: None,
            request: ClientRequest::Subscribe {
                since_revision: rev3,
                expected_instance_id: Some(inst_id),
                visible_panes: vec![],
            },
        };
        write_frame(&mut client_io2, &sub_env2).await.unwrap();

        let f4: ClientResponse = read_frame(&mut client_io2).await.unwrap();
        let f5: ClientResponse = read_frame(&mut client_io2).await.unwrap();
        match (f4, f5) {
            (ClientResponse::Event(e4), ClientResponse::Event(e5)) => {
                assert_eq!(e4.seq, rev3 + 1);
                assert_eq!(e4.event_type, "update.progress");
                assert_eq!(e5.seq, rev3 + 2);
                assert_eq!(e5.event_type, "pane.updated");
            }
            other => panic!("expected replayed events without Resync, got {other:?}"),
        }
        drop(client_io2);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server2).await;
    }

    #[tokio::test]
    async fn p0_2_l1_subscription_resync_on_restart_eviction_ahead_and_lag() {
        let (engine, _dir) = test_daemon_engine("resync").await;
        engine.set_event_history_capacity_for_test(3);
        for i in 0..6 {
            engine.emit_event(
                "pane.updated",
                &format!("p-{i}"),
                "upd",
                serde_json::json!({}),
            );
        }
        let cur = engine.current_revision();

        // 1. Daemon restarted (instance_id mismatch even though since_revision <= cur).
        {
            let (mut c, s) = tokio::io::duplex(16 * 1024);
            let h = tokio::spawn(serve_client_stream(Arc::clone(&engine), s));
            write_frame(
                &mut c,
                &ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r1".into(),
                    idempotency_key: None,
                    request: ClientRequest::Subscribe {
                        since_revision: cur,
                        expected_instance_id: Some("inst-old-daemon".into()),
                        visible_panes: vec![],
                    },
                },
            )
            .await
            .unwrap();
            let resp: ClientResponse = read_frame(&mut c).await.unwrap();
            match resp {
                ClientResponse::Resync {
                    current_revision,
                    instance_id,
                    reason,
                } => {
                    assert_eq!(current_revision, cur);
                    assert_eq!(instance_id, engine.instance_id());
                    assert_eq!(reason, "daemon_restarted");
                }
                other => panic!("expected Resync(daemon_restarted), got {other:?}"),
            }
            drop(c);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }

        // 2. Client revision ahead of daemon.
        {
            let (mut c, s) = tokio::io::duplex(16 * 1024);
            let h = tokio::spawn(serve_client_stream(Arc::clone(&engine), s));
            write_frame(
                &mut c,
                &ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r2".into(),
                    idempotency_key: None,
                    request: ClientRequest::Subscribe {
                        since_revision: cur + 50,
                        expected_instance_id: None,
                        visible_panes: vec![],
                    },
                },
            )
            .await
            .unwrap();
            let resp: ClientResponse = read_frame(&mut c).await.unwrap();
            match resp {
                ClientResponse::Resync { reason, .. } => {
                    assert_eq!(reason, "revision_ahead_of_daemon");
                }
                other => panic!("expected Resync(revision_ahead_of_daemon), got {other:?}"),
            }
            drop(c);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }

        // 3. Evicted from bounded ring buffer (cap=3, emitted 6, asking from rev 1).
        {
            let (mut c, s) = tokio::io::duplex(16 * 1024);
            let h = tokio::spawn(serve_client_stream(Arc::clone(&engine), s));
            write_frame(
                &mut c,
                &ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r3".into(),
                    idempotency_key: None,
                    request: ClientRequest::Subscribe {
                        since_revision: 1,
                        expected_instance_id: Some(engine.instance_id().to_string()),
                        visible_panes: vec![],
                    },
                },
            )
            .await
            .unwrap();
            let resp: ClientResponse = read_frame(&mut c).await.unwrap();
            match resp {
                ClientResponse::Resync { reason, .. } => {
                    assert_eq!(reason, "revision_evicted_from_buffer");
                }
                other => panic!("expected Resync(revision_evicted_from_buffer), got {other:?}"),
            }
            drop(c);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }

        // 4. Broadcast lag on slow live subscriber emits Resync instead of silently dropping.
        {
            let (mut c, s) = tokio::io::duplex(256);
            let h = tokio::spawn(serve_client_stream(Arc::clone(&engine), s));
            write_frame(
                &mut c,
                &ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r4".into(),
                    idempotency_key: None,
                    request: ClientRequest::Subscribe {
                        since_revision: cur,
                        expected_instance_id: Some(engine.instance_id().to_string()),
                        visible_panes: vec![],
                    },
                },
            )
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            // Flood >512 events so the slow subscriber's broadcast receiver overflows.
            for i in 0..700 {
                engine.emit_event(
                    "pane.updated",
                    &format!("lag-{i}"),
                    "flood",
                    serde_json::json!({}),
                );
            }
            let mut saw_lag_resync = false;
            for _ in 0..20 {
                let resp: ClientResponse =
                    tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut c))
                        .await
                        .expect("read timeout")
                        .unwrap();
                if let ClientResponse::Resync { reason, .. } = resp
                    && (reason == "event_stream_lagged" || reason == "revision_gap_detected")
                {
                    saw_lag_resync = true;
                    break;
                }
            }
            assert!(saw_lag_resync, "slow subscriber must receive Resync on lag");
            drop(c);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }
    }

    #[tokio::test]
    async fn p0_2_l1_subscription_visible_vs_hidden_and_concurrent_desktops() {
        let (engine, _dir) = test_daemon_engine("vis").await;
        let cur = engine.current_revision();

        let (mut sub_a, srv_a) = tokio::io::duplex(64 * 1024);
        let (mut sub_b, srv_b) = tokio::io::duplex(64 * 1024);
        let ha = tokio::spawn(serve_client_stream(Arc::clone(&engine), srv_a));
        let hb = tokio::spawn(serve_client_stream(Arc::clone(&engine), srv_b));

        // Desktop A watches p1; Desktop B watches p2.
        write_frame(
            &mut sub_a,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "a1".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: cur,
                    expected_instance_id: None,
                    visible_panes: vec!["p1".into()],
                },
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut sub_b,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "b1".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: cur,
                    expected_instance_id: None,
                    visible_panes: vec!["p2".into()],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // Broadcast two chunks on p1 and two chunks on p2.
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p1".into(),
            next_offset: 5,
            data: b"hello".to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        });
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p1".into(),
            next_offset: 10,
            data: b"world".to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        });
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p2".into(),
            next_offset: 3,
            data: b"foo".to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        });
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p2".into(),
            next_offset: 6,
            data: b"bar".to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        });

        // Desktop A should receive 2 full PaneOutput for p1 + 1 coalesced PaneOutputAvailable for p2.
        let a1: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        let a2: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        let a3: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        assert!(
            matches!(a1, ClientResponse::PaneOutput(ref c) if c.pane_id == "p1" && c.data == b"hello")
        );
        assert!(
            matches!(a2, ClientResponse::PaneOutput(ref c) if c.pane_id == "p1" && c.data == b"world")
        );
        assert!(
            matches!(a3, ClientResponse::PaneOutputAvailable { ref pane_id, .. } if pane_id == "p2")
        );

        // Desktop B should receive 1 coalesced PaneOutputAvailable for p1 + 2 full PaneOutput for p2.
        let b1: ClientResponse = read_frame(&mut sub_b).await.unwrap();
        let b2: ClientResponse = read_frame(&mut sub_b).await.unwrap();
        let b3: ClientResponse = read_frame(&mut sub_b).await.unwrap();
        assert!(
            matches!(b1, ClientResponse::PaneOutputAvailable { ref pane_id, .. } if pane_id == "p1")
        );
        assert!(
            matches!(b2, ClientResponse::PaneOutput(ref c) if c.pane_id == "p2" && c.data == b"foo")
        );
        assert!(
            matches!(b3, ClientResponse::PaneOutput(ref c) if c.pane_id == "p2" && c.data == b"bar")
        );

        // Now Desktop A dynamically switches visible pane from p1 -> p2 over the SAME stream!
        write_frame(
            &mut sub_a,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "a-vis".into(),
                idempotency_key: None,
                request: ClientRequest::UpdateSubscription {
                    visible_panes: vec!["p2".into()],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p1".into(),
            next_offset: 13,
            data: b"bye".to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        });
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p2".into(),
            next_offset: 9,
            data: b"baz".to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        });

        let a4: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        let a5: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        assert!(
            matches!(a4, ClientResponse::PaneOutputAvailable { ref pane_id, .. } if pane_id == "p1")
        );
        assert!(
            matches!(a5, ClientResponse::PaneOutput(ref c) if c.pane_id == "p2" && c.data == b"baz")
        );

        drop(sub_a);
        drop(sub_b);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ha).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), hb).await;
    }

    #[tokio::test]
    async fn p0_2_l1_subscription_real_os_ipc_full_duplex_and_daemon_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ipc_endpoint = {
            #[cfg(windows)]
            {
                format!(r"\\.\pipe\tmate-p0-2-osipc-{}", new_id("pipe"))
            }
            #[cfg(unix)]
            {
                dir.path()
                    .join("tmate-p0-2-osipc.sock")
                    .to_string_lossy()
                    .to_string()
            }
        };

        let make_cfg = || DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("cfg"),
            ipc_endpoint: ipc_endpoint.clone(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("test-osipc".into()),
            runner_binary: None,
            repo_root_hint: None,
        };

        let engine1 = TmatedEngine::initialize(make_cfg()).await.unwrap();
        let inst1 = engine1.instance_id().to_string();
        let srv1_handle = tokio::spawn(run_daemon(Arc::clone(&engine1)));
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        let client = tmate_client::TmateClient::new(tmate_client::ClientOptions {
            ipc_endpoint: ipc_endpoint.clone(),
            auto_spawn: false,
            ..Default::default()
        });

        let mut sub = client
            .subscribe(0, Some(inst1.clone()), vec![])
            .await
            .expect("subscribe over OS IPC");

        // Dynamically switch visible panes over the real OS IPC full-duplex stream.
        sub.set_visible_panes(vec!["p-os".into()])
            .await
            .expect("set_visible_panes");

        // Neither `Subscribe` nor `UpdateSubscription` is acked, and a chunk broadcast before
        // the daemon applies them is dropped or downgraded to `PaneOutputAvailable`. Wait until
        // the serving task has published `p-os` as visible (it updates its local set first).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !engine1.is_pane_viewed_by_any_subscriber("p-os") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "daemon never applied set_visible_panes(p-os)"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        engine1.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p-os".into(),
            next_offset: 4,
            data: b"ping".to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        });
        // Background frames (e.g. `server.probed`) may interleave; skip them.
        let mut seen = Vec::new();
        loop {
            let msg = tokio::time::timeout_at(deadline, sub.next())
                .await
                .unwrap_or_else(|_| panic!("timeout waiting for PaneOutput; saw {seen:?}"))
                .unwrap_or_else(|| panic!("stream closed early; saw {seen:?}"));
            match msg {
                tmate_client::SubscriptionMessage::PaneOutput(ref c)
                    if c.pane_id == "p-os" && c.data == b"ping" =>
                {
                    break;
                }
                tmate_client::SubscriptionMessage::PaneOutput(_)
                | tmate_client::SubscriptionMessage::PaneOutputAvailable { .. } => {
                    panic!("unexpected pane frame {msg:?}; saw {seen:?}")
                }
                other => seen.push(other),
            }
        }

        // Emit one event and record its revision.
        engine1.emit_event(
            "workspace.created",
            "ws-os",
            "created",
            serde_json::json!({}),
        );
        let mut seen = Vec::new();
        let last_rev = loop {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(5), sub.next())
                .await
                .unwrap_or_else(|_| panic!("timeout waiting for Event; saw {seen:?}"))
                .unwrap_or_else(|| panic!("stream closed early; saw {seen:?}"));
            match msg {
                tmate_client::SubscriptionMessage::Event(ref ev)
                    if ev.event_type == "workspace.created" && ev.entity_id == "ws-os" =>
                {
                    break ev.seq;
                }
                other => seen.push(other),
            }
        };

        // Simulate tmated restart: shut down engine1 -> subscriber must see EOF promptly
        // (frames already in flight may be drained first).
        let _ = engine1.shutdown_tx.send(true);
        let eof_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut seen = Vec::new();
        while let Some(msg) = tokio::time::timeout_at(eof_deadline, sub.next())
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for EOF on daemon shutdown; saw {seen:?}"))
        {
            seen.push(msg);
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), srv1_handle).await;
        drop(engine1);

        // Start fresh engine2 on the same OS IPC endpoint.
        let engine2 = TmatedEngine::initialize(make_cfg()).await.unwrap();
        let inst2 = engine2.instance_id().to_string();
        assert_ne!(inst1, inst2);
        let srv2_handle = tokio::spawn(run_daemon(Arc::clone(&engine2)));
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        // Reconnect with old (last_rev, inst1) -> must receive explicit Resync(daemon_restarted)!
        let mut sub2 = client
            .subscribe(last_rev, Some(inst1), vec!["p-os".into()])
            .await
            .expect("reconnect over OS IPC");
        let resync = tokio::time::timeout(std::time::Duration::from_secs(3), sub2.next())
            .await
            .expect("timeout waiting for Resync")
            .expect("stream closed early");
        match resync {
            tmate_client::SubscriptionMessage::Resync {
                instance_id,
                reason,
                ..
            } => {
                assert_eq!(instance_id, inst2);
                assert_eq!(reason, "daemon_restarted");
            }
            other => panic!("expected Resync after daemon restart, got {other:?}"),
        }

        let _ = engine2.shutdown_tx.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), srv2_handle).await;
    }

    /// Regression guard: concurrent `emit_event` calls from multiple tasks must preserve
    /// strict monotonic ordering across `event_seq`, `event_history`, and `events_tx`
    /// without spurious `Resync("revision_gap_detected")` or dropped events.
    #[tokio::test]
    async fn p0_2_concurrent_emit_event_never_reorders_or_false_resyncs() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-concurrent".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let base_rev = engine.current_revision();

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let srv_engine = Arc::clone(&engine);
        let srv = tokio::spawn(async move {
            serve_client_stream(srv_engine, server).await;
        });

        write_frame(
            &mut client,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "sub-concurrent".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: base_rev,
                    expected_instance_id: Some(engine.instance_id().to_string()),
                    visible_panes: vec![],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let mut handles = Vec::new();
        for t in 0..8usize {
            let eng = Arc::clone(&engine);
            handles.push(tokio::spawn(async move {
                for i in 0..10usize {
                    eng.emit_event(
                        "pane.updated",
                        &format!("p-{t}-{i}"),
                        "concurrent",
                        serde_json::json!({}),
                    );
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let mut prev = base_rev;
        for _ in 0..80 {
            let resp: ClientResponse =
                tokio::time::timeout(std::time::Duration::from_secs(3), read_frame(&mut client))
                    .await
                    .expect("timeout waiting for concurrent event")
                    .unwrap();
            match resp {
                ClientResponse::Event(ev) => {
                    assert_eq!(
                        ev.seq,
                        prev + 1,
                        "expected strictly monotonic seq {}, got {}",
                        prev + 1,
                        ev.seq
                    );
                    prev = ev.seq;
                }
                other => panic!("unexpected non-Event frame (false Resync?): {other:?}"),
            }
        }

        drop(client);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn p0_2_r1_inbound_mesh_sync_batch_and_gossip_pushes_to_l1_subscriber() {
        use tmate_domain::{
            CausalEvent, HlcTimestamp, RuntimeKind, ServerCapabilities, ServerRecord, ServerSource,
            ServerStatus,
        };
        use tmate_protocol::MeshFrame;

        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("peer-b".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let base_rev = engine.current_revision();

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let srv_engine = Arc::clone(&engine);
        let srv = tokio::spawn(async move {
            serve_client_stream(srv_engine, server).await;
        });

        write_frame(
            &mut client,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "sub-r1".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: base_rev,
                    expected_instance_id: Some(engine.instance_id().to_string()),
                    visible_panes: vec![],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // 1. Peer A pushes a SyncBatch with a new remote Pane snapshot to Peer B.
        let remote_pane = PaneRecord {
            id: "pane-remote-r1".into(),
            title: "remote-shell".into(),
            workspace_id: "ws-remote-r1".into(),
            workspace_name: "remote-ws".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "peer-a".into(),
            working_dir: "/tmp/remote".into(),
            runtime: RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            ..Default::default()
        };
        let sync_batch = MeshFrame::SyncBatch {
            events: vec![CausalEvent {
                origin_node_id: "node-peer-a".into(),
                origin_seq: 1,
                hlc: HlcTimestamp {
                    wall_ms: Utc::now().timestamp_millis(),
                    logical: 0,
                    node_id: "node-peer-a".into(),
                },
                entity_type: "pane".into(),
                entity_id: remote_pane.id.clone(),
                payload_json: serde_json::to_string(&remote_pane).unwrap(),
                extra: Default::default(),
            }],
        };

        let ack = engine.handle_mesh_frame(sync_batch.clone(), None).await;
        assert!(matches!(ack, MeshFrame::Heartbeat { .. }));

        // Peer B's L1 subscriber must immediately receive `mesh.synced`.
        let resp: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for inbound SyncBatch L1 push")
                .unwrap();
        match resp {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "mesh.synced");
                assert_eq!(ev.payload["applied"].as_u64(), Some(1));
            }
            other => panic!("expected mesh.synced Event, got {other:?}"),
        }

        // 2. Re-sending the exact same SyncBatch applies 0 events -> must NOT emit a duplicate push.
        let ack2 = engine.handle_mesh_frame(sync_batch, None).await;
        assert!(matches!(ack2, MeshFrame::Heartbeat { .. }));
        let no_dup = tokio::time::timeout(
            std::time::Duration::from_millis(120),
            read_frame::<_, ClientResponse>(&mut client),
        )
        .await;
        assert!(
            no_dup.is_err(),
            "duplicate SyncBatch with applied==0 must not emit spurious L1 events"
        );

        // 3. Peer A pushes GossipPeers with a newly discovered peer -> must emit `mesh.synced`.
        let gossip = MeshFrame::GossipPeers {
            peers: vec![ServerRecord {
                id: "peer-c".into(),
                node_id: Some("node-peer-c".into()),
                server_slug: Some("peer-c".into()),
                server_slug_claimed: true,
                name_updated_at_ms: 0,
                display_name: "peer-c".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ssh: None,
                mesh_addr: Some("10.0.0.3:7443".into()),
                daemon_version: Some(DAEMON_VERSION.into()),
                default_workspace_root: None,
                capabilities: ServerCapabilities::default(),
                path_aliases: vec![],
                local_venvs: vec![],
                last_seen_at: Some(Utc::now()),
                is_local_alias: false,
                superseded: false,
                extra: Default::default(),
            }],
        };
        let ack3 = engine.handle_mesh_frame(gossip, None).await;
        assert!(matches!(ack3, MeshFrame::GossipPeers { .. }));

        let resp3: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for inbound GossipPeers L1 push")
                .unwrap();
        match resp3 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "mesh.synced");
                assert_eq!(ev.payload["applied"].as_u64(), Some(1));
            }
            other => panic!("expected mesh.synced Event for gossip, got {other:?}"),
        }

        drop(client);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn p0_2_r3_runner_output_metadata_updates_pane_and_emits_l1_events() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-r3".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        let ws_root = dir.path().join("ws-r3");
        std::fs::create_dir_all(&ws_root).unwrap();
        let ws = tmate_domain::WorkspaceRecord {
            id: "ws-r3".into(),
            primary_server_id: "local".into(),
            workspace_num: 1,
            name: "ws-r3".into(),
            root_path: ws_root.to_string_lossy().to_string(),
            ..Default::default()
        };
        engine.store.upsert_workspace(&ws).unwrap();

        let pane = PaneRecord {
            id: "pane-r3".into(),
            title: "shell".into(),
            workspace_id: "ws-r3".into(),
            workspace_name: "ws-r3".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: ws.root_path.clone(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();

        let base_rev = engine.current_revision();
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let srv_engine = Arc::clone(&engine);
        let srv = tokio::spawn(async move {
            serve_client_stream(srv_engine, server).await;
        });

        write_frame(
            &mut client,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "sub-r3".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: base_rev,
                    expected_instance_id: Some(engine.instance_id().to_string()),
                    visible_panes: vec![],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // 1. Runner reports updated CWD + detected_agent="copilot" via L2 Output piggyback.
        let next_dir = ws_root.join("sub");
        std::fs::create_dir_all(&next_dir).unwrap();
        let next_dir_str = next_dir.to_string_lossy().to_string();
        engine.apply_runner_output_metadata(
            "pane-r3",
            Some(next_dir_str.clone()),
            Some("copilot".to_string()),
            true,
            false,
            None,
        );

        let ev1: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for pane.updated")
                .unwrap();
        match ev1 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "pane.updated");
                assert_eq!(ev.entity_id, "pane-r3");
            }
            other => panic!("expected pane.updated, got {other:?}"),
        }
        let stored = engine.store.get_pane("pane-r3").unwrap().unwrap();
        assert_eq!(stored.working_dir, next_dir_str);
        assert_eq!(stored.detected_agent.as_deref(), Some("copilot"));

        // Lead pane CWD change also updates WorkspaceRecord.root_path / auto-name and emits
        // workspace.updated over L1 immediately.
        let ev1_ws: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for workspace.updated")
                .unwrap();
        match ev1_ws {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "workspace.updated");
                assert_eq!(ev.entity_id, ws.id);
            }
            other => panic!("expected workspace.updated, got {other:?}"),
        }
        let stored_ws = engine.store.get_workspace(&ws.id).unwrap().unwrap();
        assert_eq!(stored_ws.name, "sub");
        assert_eq!(stored_ws.root_path, next_dir_str);

        // 2. Runner reports detected_agent cleared (checked=true, agent=None).
        engine.apply_runner_output_metadata("pane-r3", None, None, true, false, None);
        let ev2: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for pane.updated (agent cleared)")
                .unwrap();
        match ev2 {
            ClientResponse::Event(ev) => assert_eq!(ev.event_type, "pane.updated"),
            other => panic!("expected pane.updated, got {other:?}"),
        }
        let stored2 = engine.store.get_pane("pane-r3").unwrap().unwrap();
        assert_eq!(stored2.detected_agent, None);

        // 3. Runner reports exited=true, exit_code=Some(0) -> pane.exited emitted immediately.
        engine.apply_runner_output_metadata("pane-r3", None, None, false, true, Some(0));
        let ev3: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for pane.exited")
                .unwrap();
        match ev3 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "pane.exited");
                assert_eq!(ev.entity_id, "pane-r3");
                assert_eq!(ev.payload["exit_code"].as_i64(), Some(0));
            }
            other => panic!("expected pane.exited, got {other:?}"),
        }
        assert!(
            engine.store.get_pane("pane-r3").unwrap().is_none(),
            "a code-0 exit retires the record"
        );

        drop(client);
        let _ = srv.await;
    }

    pub(crate) fn test_runner_ipc_endpoint(dir: &Path, label: &str) -> String {
        #[cfg(windows)]
        {
            let _ = dir;
            format!(
                r"\\.\pipe\tmate-test-{}-{}",
                label,
                tmate_domain::new_id("p")
            )
        }
        #[cfg(unix)]
        {
            dir.join(format!("{label}.sock")).display().to_string()
        }
    }

    pub(crate) fn test_mock_runner_info(
        runner_id: &str,
        pane_id: &str,
        pid: u32,
    ) -> tmate_protocol::RunnerInfo {
        tmate_protocol::RunnerInfo {
            runner_id: runner_id.into(),
            pane_id: pane_id.into(),
            pid,
            command: "sh".into(),
            working_dir: String::new(),
            running: true,
            exit_code: None,
            total_bytes_written: 0,
            ring_start_offset: 0,
            detected_agent: None,
            runner_version: Some(env!("CARGO_PKG_VERSION").into()),
            executable_path: None,
            build_mtime: None,
            started_at: None,
            vt_snapshot_supported: false,
            agent_http_addr: None,
            agent_token: None,
            total_history_lines: 0,
            history_oldest_seq: 0,
            history_generation: 0,
            scrollback_limit: DEFAULT_SCROLLBACK_LINES,
            human_input: None,
        }
    }

    #[tokio::test]
    async fn p0_2_r5_headless_local_pane_tracks_cwd_exit_mesh_without_broadcasting_output() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "r5-headless-exit");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&srv_ep);
            tokio::net::UnixListener::bind(&srv_ep).expect("bind mock runner unix sock")
        };

        let next_cwd = dir.path().join("next-cwd");
        std::fs::create_dir_all(&next_cwd).unwrap();
        let next_cwd_str = next_cwd.to_string_lossy().to_string();
        let next_cwd_for_srv = next_cwd_str.clone();
        let observed_waits = Arc::new(Mutex::new(Vec::<Option<u64>>::new()));
        let observed_waits_srv = Arc::clone(&observed_waits);

        let mock_runner = tokio::spawn(async move {
            #[cfg(unix)]
            let _ = &srv_ep;
            let mut read_count = 0u32;
            // A real runner outlives its child until `Terminate`: it keeps answering the
            // tail-settle probes after reporting the exit.
            for _ in 0..16 {
                #[cfg(windows)]
                let mut stream = {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let srv = ServerOptions::new()
                        .create(&srv_ep)
                        .expect("create mock runner pipe");
                    srv.connect().await.expect("accept mock runner pipe");
                    srv
                };
                #[cfg(unix)]
                let mut stream = {
                    let (s, _) = unix_listener.accept().await.expect("accept unix");
                    s
                };
                let req: RunnerRequest = read_frame(&mut stream).await.expect("read runner req");
                let resp = match req {
                    RunnerRequest::GetInfo => RunnerResponse::Info(Box::new(
                        test_mock_runner_info("run-r5", "pane-r5", 12345),
                    )),
                    RunnerRequest::ReadOutput { wait_ms, .. } => {
                        // Settle probes after the reported exit are not long-polls.
                        if read_count < 2 {
                            observed_waits_srv.lock().unwrap().push(wait_ms);
                        }
                        read_count += 1;
                        if read_count == 1 {
                            RunnerResponse::Output {
                                next_offset: 7,
                                data: b"hello\r\n".to_vec(),
                                exited: false,
                                exit_code: None,
                                working_dir: Some(next_cwd_for_srv.clone()),
                                detected_agent: Some("copilot".into()),
                                detected_agent_checked: true,
                                last_command_exit_code: None,
                                total_history_lines: None,
                                history_oldest_seq: None,
                                history_generation: None,
                            }
                        } else {
                            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                            RunnerResponse::Output {
                                next_offset: 7,
                                data: Vec::new(),
                                exited: true,
                                exit_code: Some(0),
                                working_dir: Some(next_cwd_for_srv.clone()),
                                detected_agent: None,
                                detected_agent_checked: true,
                                last_command_exit_code: None,
                                total_history_lines: None,
                                history_oldest_seq: None,
                                history_generation: None,
                            }
                        }
                    }
                    RunnerRequest::Terminate => {
                        let _ = write_frame(&mut stream, &RunnerResponse::Ok).await;
                        break;
                    }
                    _ => RunnerResponse::Ok,
                };
                write_frame(&mut stream, &resp)
                    .await
                    .expect("write runner resp");
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-r5".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        assert_eq!(
            engine.active_l1_subscribers.load(Ordering::SeqCst),
            0,
            "test must run with zero L1 subscribers"
        );

        let pane = PaneRecord {
            id: "pane-r5".into(),
            title: "headless-shell".into(),
            workspace_id: "ws-r5".into(),
            workspace_name: "ws-r5".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: dir.path().to_string_lossy().to_string(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            runner_id: Some("run-r5".into()),
            runner_socket: Some(endpoint),
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();

        let mut events_rx = engine.events_tx.subscribe();
        let mut output_rx = engine.pane_output_tx.subscribe();

        // Start local pump without any L1 subscribers.
        engine.ensure_pane_output_pumps();

        let mut saw_updated = false;
        let mut saw_exited = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !(saw_updated && saw_exited) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for headless pane.updated/pane.exited (updated={saw_updated}, exited={saw_exited})"
            );
            if let Ok(Ok(ev)) = tokio::time::timeout(remaining, events_rx.recv()).await
                && ev.entity_id == "pane-r5"
            {
                if ev.event_type == "pane.updated" {
                    saw_updated = true;
                } else if ev.event_type == "pane.exited" {
                    saw_exited = true;
                }
            }
        }

        // Verify the replicated exit carried the CWD update, then the code-0 exit retired it.
        let causal = engine
            .store
            .events_missing_for(&tmate_domain::VersionVector::default())
            .unwrap();
        let last_state: PaneRecord = causal
            .iter()
            .rev()
            .find(|e| e.entity_type == "pane" && e.entity_id == "pane-r5")
            .map(|e| serde_json::from_str(&e.payload_json).unwrap())
            .expect("pane-r5 causal state");
        assert_eq!(last_state.working_dir, next_cwd_str);
        assert_eq!(last_state.status, PaneStatus::Completed);
        // The record is retired once the pump drained the tail (and terminated the runner).
        let retire_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while engine.store.get_pane("pane-r5").unwrap().is_some()
            && tokio::time::Instant::now() < retire_deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(engine.store.get_pane("pane-r5").unwrap().is_none());

        // Verify no raw PTY bytes were broadcast while active_l1_subscribers == 0.
        assert!(
            output_rx.try_recv().is_err(),
            "headless pump must not broadcast raw PTY output when there are no L1 subscribers"
        );

        // Verify wait_ms used ~30s long-poll without subscribers (remaining deadline may be 29999ms).
        let waits = observed_waits.lock().unwrap().clone();
        assert!(
            !waits.is_empty()
                && waits
                    .iter()
                    .all(|w| matches!(w, Some(ms) if (25_000..=30_000).contains(ms))),
            "expected ~30s long-poll wait_ms without subscribers, got {waits:?}"
        );

        // Verify Mesh causal log recorded the pane state update for replication.
        let causal = engine
            .store
            .events_missing_for(&tmate_domain::VersionVector::default())
            .unwrap();
        assert!(
            causal
                .iter()
                .any(|e| e.entity_type == "pane" && e.entity_id == "pane-r5"),
            "headless pane exit/cwd update must be appended to Mesh causal event log"
        );

        let _ = engine.shutdown_tx.send(true);
        mock_runner.abort();
        let _ = mock_runner.await;
    }

    #[tokio::test]
    async fn p0_2_r5_headless_idle_pane_uses_long_poll_not_1hz() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "r5-idle-longpoll");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&srv_ep);
            tokio::net::UnixListener::bind(&srv_ep).expect("bind mock idle runner unix sock")
        };

        let read_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read_requests_srv = Arc::clone(&read_requests);
        let first_wait_ms = Arc::new(Mutex::new(None::<Option<u64>>));
        let first_wait_ms_srv = Arc::clone(&first_wait_ms);
        let (release_tx, mut release_rx) = tokio::sync::watch::channel(false);

        let mock_runner = tokio::spawn(async move {
            #[cfg(unix)]
            let _ = &srv_ep;
            loop {
                #[cfg(windows)]
                let mut stream = {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let srv = ServerOptions::new()
                        .create(&srv_ep)
                        .expect("create mock idle pipe");
                    tokio::select! {
                        r = srv.connect() => {
                            if r.is_err() { break; }
                            srv
                        }
                        _ = release_rx.changed() => break,
                    }
                };
                #[cfg(unix)]
                let mut stream = {
                    tokio::select! {
                        r = unix_listener.accept() => {
                            match r {
                                Ok((s, _)) => s,
                                Err(_) => break,
                            }
                        }
                        _ = release_rx.changed() => break,
                    }
                };
                let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await else {
                    break;
                };
                match req {
                    RunnerRequest::GetInfo => {
                        let resp = RunnerResponse::Info(Box::new(test_mock_runner_info(
                            "run-idle",
                            "pane-idle",
                            22222,
                        )));
                        let _ = write_frame(&mut stream, &resp).await;
                    }
                    RunnerRequest::ReadOutput { wait_ms, .. } => {
                        let count = read_requests_srv.fetch_add(1, Ordering::SeqCst);
                        if count == 0 {
                            *first_wait_ms_srv.lock().unwrap() = Some(wait_ms);
                        }
                        // Simulate runner honoring long-poll wait_ms until released.
                        let dur =
                            std::time::Duration::from_millis(wait_ms.unwrap_or(0).min(30_000));
                        tokio::select! {
                            _ = tokio::time::sleep(dur) => {}
                            _ = release_rx.changed() => { break; }
                        }
                        let resp = RunnerResponse::Output {
                            next_offset: 0,
                            data: Vec::new(),
                            exited: false,
                            exit_code: None,
                            working_dir: None,
                            detected_agent: None,
                            detected_agent_checked: false,
                            last_command_exit_code: None,
                            total_history_lines: None,
                            history_oldest_seq: None,
                            history_generation: None,
                        };
                        let _ = write_frame(&mut stream, &resp).await;
                    }
                    _ => {
                        let _ = write_frame(&mut stream, &RunnerResponse::Ok).await;
                    }
                }
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-r5-idle".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let pane = PaneRecord {
            id: "pane-idle".into(),
            title: "idle-shell".into(),
            workspace_id: "ws-idle".into(),
            workspace_name: "ws-idle".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: dir.path().to_string_lossy().to_string(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            runner_id: Some("run-idle".into()),
            runner_socket: Some(endpoint),
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();
        engine.ensure_pane_output_pumps();

        // Wait 1.5s (> 1Hz interval): an idle pane must issue only a single 30s long-poll.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let count = read_requests.load(Ordering::SeqCst);
        assert_eq!(
            count, 1,
            "idle headless pane must not wake at 1Hz (expected 1 ReadOutput in 1.5s, got {count})"
        );
        let first_wait = *first_wait_ms.lock().unwrap();
        assert!(
            matches!(first_wait, Some(Some(ms)) if (25_000..=30_000).contains(&ms)),
            "expected ~30s long-poll wait_ms, got {first_wait:?}"
        );

        let _ = release_tx.send(true);
        let _ = engine.shutdown_tx.send(true);
        let _ = mock_runner.await;
    }

    #[tokio::test]
    async fn p0_2_r5_killed_runner_detected_and_marked_exited_without_subscribers() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "r5-killed-runner");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&srv_ep);
            tokio::net::UnixListener::bind(&srv_ep).expect("bind mock killed runner unix sock")
        };

        // Answer initial GetInfo, then drop the listener to simulate SIGKILL / vanished socket.
        let mock_runner = tokio::spawn(async move {
            #[cfg(unix)]
            let _ = &srv_ep;
            #[cfg(windows)]
            let mut stream = {
                use tokio::net::windows::named_pipe::ServerOptions;
                let srv = ServerOptions::new()
                    .create(&srv_ep)
                    .expect("create mock killed pipe");
                srv.connect().await.expect("accept mock killed pipe");
                srv
            };
            #[cfg(unix)]
            let mut stream = {
                let (s, _) = unix_listener.accept().await.expect("accept unix");
                s
            };
            let _req: RunnerRequest = read_frame(&mut stream).await.expect("read GetInfo");
            let resp = RunnerResponse::Info(Box::new(test_mock_runner_info(
                "run-killed",
                "pane-killed",
                33333,
            )));
            let _ = write_frame(&mut stream, &resp).await;
            #[cfg(unix)]
            let _ = std::fs::remove_file(&srv_ep);
        });

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-r5-killed".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let pane = PaneRecord {
            id: "pane-killed".into(),
            title: "killed-shell".into(),
            workspace_id: "ws-killed".into(),
            workspace_name: "ws-killed".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: dir.path().to_string_lossy().to_string(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            runner_id: Some("run-killed".into()),
            runner_socket: Some(endpoint),
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();

        let mut events_rx = engine.events_tx.subscribe();
        engine.ensure_pane_output_pumps();

        let mut saw_exited = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !saw_exited {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for pane.exited after runner disappeared"
            );
            if let Ok(Ok(ev)) = tokio::time::timeout(remaining, events_rx.recv()).await
                && ev.entity_id == "pane-killed"
                && ev.event_type == "pane.exited"
            {
                saw_exited = true;
            }
        }

        let stored = engine.store.get_pane("pane-killed").unwrap().unwrap();
        assert_eq!(stored.status, PaneStatus::Failed);

        let _ = engine.shutdown_tx.send(true);
        let _ = mock_runner.await;
    }

    #[tokio::test]
    async fn r4_list_servers_includes_foreign_while_isolating_workspaces_and_panes() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            ipc_endpoint: dir
                .path()
                .join("r4-foreign.sock")
                .to_string_lossy()
                .to_string(),
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("r4-foreign-test".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        // Seed a Foreign peer (simulating 0.2.4 bmg-dev) with an existing workspace & pane.
        let foreign_node = "node-foreign-bmg".to_string();
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "bmg-dev".into(),
                display_name: "bmg-dev".into(),
                node_id: Some(foreign_node.clone()),
                source: ServerSource::Custom,
                status: ServerStatus::Foreign,
                mesh_addr: Some("10.238.4.56:47200".into()),
                daemon_version: Some("0.2.4".into()),
                ..Default::default()
            })
            .unwrap();
        // Also verify reconcile_ssh_config_servers preserves Foreign daemon_version/mesh_addr/node_id.
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "dvt02".into(),
                display_name: "dvt02".into(),
                node_id: Some("node-foreign-dvt".into()),
                source: ServerSource::SshConfig,
                status: ServerStatus::Foreign,
                mesh_addr: Some("10.238.4.57:47200".into()),
                daemon_version: Some("0.2.4".into()),
                ..Default::default()
            })
            .unwrap();
        engine
            .reconcile_ssh_config_servers(vec![ServerRecord {
                id: "dvt02".into(),
                display_name: "dvt02".into(),
                source: ServerSource::SshConfig,
                status: ServerStatus::NotInitialized,
                ..Default::default()
            }])
            .unwrap();
        let dvt_after = engine.store.get_server("dvt02").unwrap().unwrap();
        assert_eq!(dvt_after.status, ServerStatus::Foreign);
        assert_eq!(dvt_after.daemon_version.as_deref(), Some("0.2.4"));
        assert_eq!(dvt_after.mesh_addr.as_deref(), Some("10.238.4.57:47200"));
        assert_eq!(dvt_after.node_id.as_deref(), Some("node-foreign-dvt"));
        engine
            .mesh
            .record_incompatible_peer(tmate_protocol::IncompatiblePeerInfo {
                node_id: foreign_node.clone(),
                server_id: "bmg-dev".into(),
                display_name: "bmg-dev".into(),
                mesh_addr: "10.238.4.56:47200".into(),
                app_version: "0.2.4".into(),
                protocol_version: 2,
                min_supported_protocol: 0,
                foreign: true,
                reason: "pre-Epoch-1".into(),
                detected_at_ms: 1,
            });
        engine
            .store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-bmg".into(),
                name: "bmg-ws".into(),
                primary_server_id: "bmg-dev".into(),
                root_path: "/home/majian/repo".into(),
                workspace_num: 1,
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-bmg".into(),
                title: "shell".into(),
                workspace_id: "ws-bmg".into(),
                workspace_name: "bmg-ws".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: "bmg-dev".into(),
                working_dir: "/home/majian/repo".into(),
                runtime: tmate_domain::RuntimeKind::LoginShell,
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();

        // 1. ListServers MUST return the Foreign server with status=Foreign & daemon_version.
        let mk_env = |request| ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "r4-test".into(),
            idempotency_key: None,
            request,
        };
        let resp = engine
            .handle_request(mk_env(ClientRequest::ListServers))
            .await;
        let ClientResponse::Servers(servers) = resp else {
            panic!("expected Servers response, got {resp:?}");
        };
        let bmg = servers
            .iter()
            .find(|s| s.id == "bmg-dev")
            .expect("ListServers must include Foreign server bmg-dev");
        assert_eq!(bmg.status, ServerStatus::Foreign);
        assert_eq!(bmg.daemon_version.as_deref(), Some("0.2.4"));

        // 2. Workspaces and panes belonging to the Foreign server MUST remain isolated.
        let ws_resp = engine
            .handle_request(mk_env(ClientRequest::ListWorkspaces))
            .await;
        let ClientResponse::Workspaces(workspaces) = ws_resp else {
            panic!("expected Workspaces response, got {ws_resp:?}");
        };
        assert!(
            !workspaces.iter().any(|w| w.primary_server_id == "bmg-dev"),
            "Foreign server workspaces must stay isolated"
        );

        let pane_resp = engine
            .handle_request(mk_env(ClientRequest::ListPanes))
            .await;
        let ClientResponse::Panes(panes) = pane_resp else {
            panic!("expected Panes response, got {pane_resp:?}");
        };
        assert!(
            !panes.iter().any(|p| p.server_id == "bmg-dev"),
            "Foreign server panes must stay isolated"
        );

        let _ = engine.shutdown_tx.send(true);
    }

    #[test]
    fn r4_bootstrap_pins_current_version_and_formats_missing_release_error() {
        assert_eq!(resolve_bootstrap_release_tag(None, "0.4.0"), "v0.4.0");
        assert_eq!(
            resolve_bootstrap_release_tag(Some("latest".into()), "0.4.0"),
            "v0.4.0"
        );
        assert_eq!(
            resolve_bootstrap_release_tag(Some("v0.4.1".into()), "0.4.0"),
            "v0.4.1"
        );

        let missing = format_bootstrap_download_failure(
            "v0.4.0",
            "linux",
            "x86_64",
            "curl: (22) The requested URL returned error: 404",
            "HTTP 404 Not Found",
        );
        assert_eq!(
            missing,
            "No v0.4.0 build for linux/x86_64 available — publish a v0.4.0 release or provide a local artifact."
        );

        let net_err = format_bootstrap_download_failure(
            "v0.4.0",
            "linux",
            "x86_64",
            "ssh connection refused",
            "dns lookup failed",
        );
        assert!(
            net_err.contains("ssh connection refused") && net_err.contains("dns lookup failed")
        );
    }

    #[tokio::test]
    async fn r5_foreign_isolation_survives_daemon_restart_and_backfills_compat_app_version() {
        let dir = tempfile::tempdir().unwrap();
        let make_cfg = |sock_name: &str| DaemonConfig {
            ipc_endpoint: dir.path().join(sock_name).to_string_lossy().to_string(),
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("r5-restart-test".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };

        // First daemon lifetime: persist a Foreign server with its workspace and pane.
        let engine1 = TmatedEngine::initialize(make_cfg("r5-run1.sock"))
            .await
            .unwrap();
        engine1
            .store
            .upsert_server(&ServerRecord {
                id: "dvt02".into(),
                display_name: "dvt02".into(),
                node_id: Some("node-foreign-dvt02".into()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Foreign,
                mesh_addr: Some("10.238.4.57:47200".into()),
                daemon_version: Some("v0.2.4+abc1234".into()),
                ..Default::default()
            })
            .unwrap();
        engine1
            .store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-dvt02".into(),
                name: "dvt02-ws".into(),
                primary_server_id: "dvt02".into(),
                root_path: "/home/majian/dvt02".into(),
                workspace_num: 1,
                ..Default::default()
            })
            .unwrap();
        engine1
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-dvt02".into(),
                title: "shell".into(),
                workspace_id: "ws-dvt02".into(),
                workspace_name: "dvt02-ws".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: "dvt02".into(),
                working_dir: "/home/majian/dvt02".into(),
                runtime: tmate_domain::RuntimeKind::LoginShell,
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
        let _ = engine1.shutdown_tx.send(true);
        drop(engine1);

        // Second daemon lifetime (simulates restart reading the same SQLite store,
        // with empty in-memory mesh.incompatible_peers and without running `tmate sync`).
        let engine2 = TmatedEngine::initialize(make_cfg("r5-run2.sock"))
            .await
            .unwrap();
        assert!(
            engine2.mesh.list_incompatible_peers().is_empty(),
            "in-memory incompatible_peers must start empty after restart"
        );

        let mk_env = |request| ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "r5-restart".into(),
            idempotency_key: None,
            request,
        };

        // ListWorkspaces and ListPanes MUST immediately isolate the persisted Foreign server.
        let ClientResponse::Workspaces(workspaces) = engine2
            .handle_request(mk_env(ClientRequest::ListWorkspaces))
            .await
        else {
            panic!("expected Workspaces response");
        };
        assert!(
            !workspaces.iter().any(|w| w.primary_server_id == "dvt02"),
            "persisted Foreign server workspaces must stay isolated immediately after restart"
        );

        let ClientResponse::Panes(panes) = engine2
            .handle_request(mk_env(ClientRequest::ListPanes))
            .await
        else {
            panic!("expected Panes response");
        };
        assert!(
            !panes.iter().any(|p| p.server_id == "dvt02"),
            "persisted Foreign server panes must stay isolated immediately after restart"
        );

        // ListServers still exposes the Foreign server so the user can reinstall it.
        let ClientResponse::Servers(servers) = engine2
            .handle_request(mk_env(ClientRequest::ListServers))
            .await
        else {
            panic!("expected Servers response");
        };
        assert!(
            servers
                .iter()
                .any(|s| s.id == "dvt02" && s.status == ServerStatus::Foreign),
            "ListServers must continue exposing persisted Foreign server after restart"
        );

        // `tmate compat ls` (incompatible_report) must include the persisted Foreign server
        // with its known daemon_version instead of empty/unknown.
        let report = engine2.incompatible_report();
        let dvt_peer = report
            .peers
            .iter()
            .find(|p| p.server_id == "dvt02")
            .expect("compat report must include persisted Foreign server");
        assert_eq!(dvt_peer.app_version, "v0.2.4+abc1234");
        assert!(dvt_peer.foreign);

        // Also verify in-memory incompatible peer with empty app_version gets backfilled from store.
        engine2
            .mesh
            .record_incompatible_peer(tmate_protocol::IncompatiblePeerInfo {
                node_id: "node-foreign-dvt02".into(),
                server_id: "dvt02".into(),
                display_name: "dvt02".into(),
                mesh_addr: "10.238.4.57:47200".into(),
                protocol_version: 0,
                min_supported_protocol: 0,
                app_version: String::new(),
                reason: "closed after mTLS Hello".into(),
                detected_at_ms: 1,
                foreign: true,
            });
        let report_after = engine2.incompatible_report();
        let dvt_backfilled = report_after
            .peers
            .iter()
            .find(|p| p.server_id == "dvt02")
            .expect("backfilled peer must exist");
        assert_eq!(dvt_backfilled.app_version, "v0.2.4+abc1234");

        let _ = engine2.shutdown_tx.send(true);
    }

    #[test]
    fn r5_release_preflight_classifies_http_404_and_gates_before_ssh() {
        assert_eq!(
            classify_http_head_status("200"),
            ReleaseAssetProbe::Available
        );
        assert_eq!(
            classify_http_head_status("206\n"),
            ReleaseAssetProbe::Available
        );
        assert_eq!(
            classify_http_head_status("404"),
            ReleaseAssetProbe::NotFound
        );
        assert_eq!(
            classify_http_head_status("000"),
            ReleaseAssetProbe::Unreachable
        );
        assert_eq!(
            classify_http_head_status("502"),
            ReleaseAssetProbe::Unreachable
        );

        // Cross-OS Foreign reinstall with known platform -> preflight BEFORE any SSH!
        assert!(should_preflight_release_before_ssh(
            "linux", "x86_64", "windows", "x86_64", true, false
        ));
        // Explicit version pin on cross-arch -> preflight BEFORE SSH.
        assert!(should_preflight_release_before_ssh(
            "linux", "aarch64", "linux", "x86_64", false, true
        ));
        // Same OS & arch -> local binary push path, do not preflight GitHub.
        assert!(!should_preflight_release_before_ssh(
            "linux", "x86_64", "linux", "x86_64", true, false
        ));
        // Unknown target OS/arch -> must probe over SSH first.
        assert!(!should_preflight_release_before_ssh(
            "unknown", "x86_64", "windows", "x86_64", true, false
        ));
        // Non-foreign normal reconnect without version pin -> may use existing_join.
        assert!(!should_preflight_release_before_ssh(
            "linux", "x86_64", "windows", "x86_64", false, false
        ));
    }

    #[tokio::test]
    async fn bootstrap_fast_fails_before_ssh_on_corrupted_local_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        let art_dir = data_dir
            .join("artifacts")
            .join(&version)
            .join("linux-aarch64");
        std::fs::create_dir_all(&art_dir).unwrap();
        for name in ["tmated", "tmate-runner", "tmate"] {
            std::fs::write(art_dir.join(name), format!("bin-{name}")).unwrap();
        }
        // Intentionally write a mismatched SHA-256 for tmated.
        std::fs::write(
            art_dir.join("SHA256SUMS"),
            format!(
                "{}  tmated\n{}  tmate-runner\n{}  tmate\n",
                "0".repeat(64),
                "1".repeat(64),
                "2".repeat(64),
            ),
        )
        .unwrap();

        let cfg = DaemonConfig {
            ipc_endpoint: dir
                .path()
                .join("corrupt-art.sock")
                .to_string_lossy()
                .to_string(),
            data_dir,
            config_dir: dir.path().join("config"),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("local-test".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: true,
        };
        let engine = TmatedEngine::initialize(cfg).await.expect("start engine");
        let resp = engine
            .handle_execute_remote_bootstrap(crate::handlers::servers::ExecuteRemoteBootstrapArgs {
                server_id: "nonexistent-host".into(),
                target_os: "linux".into(),
                target_arch: "aarch64".into(),
                release_tag: None,
                target_host: None,
                target_user: None,
                target_port: None,
                delegated: false,
                initiator_mesh_addr: None,
                initiator_join_token: None,
                expected_node_id: None,
            })
            .await;
        match resp {
            ClientResponse::BootstrapOutcome(out) => {
                assert!(!out.succeeded);
                assert!(
                    out.stderr.contains("failed SHA-256 verification"),
                    "expected SHA-256 error before SSH, got: {}",
                    out.stderr
                );
            }
            other => panic!("expected BootstrapOutcome, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn per_request_isolation_filters_foreign_and_preserves_non_foreign() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            ipc_endpoint: dir
                .path()
                .join("per-req-iso.sock")
                .to_string_lossy()
                .to_string(),
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("per-req-iso-test".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        engine
            .store
            .upsert_server(&ServerRecord {
                id: "foreign-srv".into(),
                display_name: "foreign-srv".into(),
                server_slug: Some("foreign-slug".into()),
                node_id: Some("node-foreign-1".into()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Foreign,
                mesh_addr: Some("10.0.0.2:47200".into()),
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "healthy-srv".into(),
                display_name: "healthy-srv".into(),
                server_slug: Some("healthy-slug".into()),
                node_id: Some("node-healthy-1".into()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some("10.0.0.3:47200".into()),
                ..Default::default()
            })
            .unwrap();

        for (ws_id, srv_id) in [
            ("ws-foreign-id", "foreign-srv"),
            ("ws-foreign-slug", "foreign-slug"),
            ("ws-healthy", "healthy-srv"),
        ] {
            engine
                .store
                .upsert_workspace(&tmate_domain::WorkspaceRecord {
                    id: ws_id.into(),
                    name: ws_id.into(),
                    primary_server_id: srv_id.into(),
                    root_path: format!("/tmp/{ws_id}"),
                    workspace_num: 1,
                    ..Default::default()
                })
                .unwrap();
        }

        for (pane_id, ws_id, srv_id) in [
            ("pane-foreign-id", "ws-foreign-id", "foreign-srv"),
            ("pane-foreign-node", "ws-foreign-slug", "node-foreign-1"),
            ("pane-healthy", "ws-healthy", "healthy-srv"),
        ] {
            engine
                .store
                .upsert_pane(&PaneRecord {
                    id: pane_id.into(),
                    title: "shell".into(),
                    workspace_id: ws_id.into(),
                    workspace_name: ws_id.into(),
                    workspace_num: 1,
                    tab_num: 1,
                    pane_num: 1,
                    server_id: srv_id.into(),
                    working_dir: format!("/tmp/{ws_id}"),
                    runtime: tmate_domain::RuntimeKind::LoginShell,
                    status: PaneStatus::Running,
                    ..Default::default()
                })
                .unwrap();
        }

        let mk_env = |request| tmate_protocol::ClientEnvelope {
            protocol_version: tmate_protocol::PROTOCOL_VERSION,
            request_id: "per-req-iso".into(),
            idempotency_key: None,
            request,
        };

        let ClientResponse::Workspaces(workspaces) = engine
            .handle_request(mk_env(ClientRequest::ListWorkspaces))
            .await
        else {
            panic!("expected Workspaces response");
        };
        assert!(!workspaces.iter().any(|w| w.id == "ws-foreign-id"));
        assert!(!workspaces.iter().any(|w| w.id == "ws-foreign-slug"));
        assert!(workspaces.iter().any(|w| w.id == "ws-healthy"));

        let ClientResponse::Panes(panes) = engine
            .handle_request(mk_env(ClientRequest::ListPanes))
            .await
        else {
            panic!("expected Panes response");
        };
        assert!(!panes.iter().any(|p| p.id == "pane-foreign-id"));
        assert!(!panes.iter().any(|p| p.id == "pane-foreign-node"));
        assert!(panes.iter().any(|p| p.id == "pane-healthy"));

        let _ = engine.shutdown_tx.send(true);
    }

    #[test]
    fn r5_windows_system_proxy_detection_and_preflight_strategy() {
        // Explicit HTTPS/ALL proxy env vars take precedence over system proxy fallback.
        assert!(has_explicit_proxy_env(
            |k| (k == "HTTPS_PROXY").then(|| "http://proxy.corp:912".to_string())
        ));
        assert!(has_explicit_proxy_env(
            |k| (k == "all_proxy").then(|| "socks5://127.0.0.1:1080".to_string())
        ));
        assert!(!has_explicit_proxy_env(
            |k| (k == "HTTPS_PROXY").then(|| "   ".to_string())
        ));
        assert!(!has_explicit_proxy_env(|_| None));

        // Windows WPAD PAC AutoConfigURL (even with ProxyEnable=0x0) must be detected.
        let wpad_reg = r#"
HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Internet Settings
    ProxyEnable    REG_DWORD    0x0
    AutoConfigURL    REG_SZ    http://wpad.intel.com/?ip=127.0.0.94
"#;
        assert!(parse_windows_inet_settings_has_proxy(wpad_reg));

        // Manual ProxyEnable=0x1 must be detected.
        let manual_reg = r#"
    ProxyEnable    REG_DWORD    0x1
    ProxyServer    REG_SZ    proxy.corp:912
"#;
        assert!(parse_windows_inet_settings_has_proxy(manual_reg));

        // Direct connection (ProxyEnable=0x0, no AutoConfigURL) returns false.
        let direct_reg = r#"
    ProxyEnable    REG_DWORD    0x0
    MigrateProxy    REG_DWORD    0x1
"#;
        assert!(!parse_windows_inet_settings_has_proxy(direct_reg));

        // Strategy 1: prefer_system_proxy=true skips curl completely (avoids 3s connect timeout).
        let mut curl_called = false;
        let mut sys_called = false;
        let res = probe_release_asset_with_strategy(
            true,
            || {
                curl_called = true;
                ReleaseAssetProbe::Unreachable
            },
            || {
                sys_called = true;
                ReleaseAssetProbe::NotFound
            },
        );
        assert_eq!(res, ReleaseAssetProbe::NotFound);
        assert!(
            !curl_called,
            "must skip curl when Windows system proxy is active"
        );
        assert!(sys_called);

        // Strategy 2: direct/env-proxy curl 404 returns immediately without spawning fallback.
        let mut fallback_called = false;
        let res = probe_release_asset_with_strategy(
            false,
            || ReleaseAssetProbe::NotFound,
            || {
                fallback_called = true;
                ReleaseAssetProbe::Available
            },
        );
        assert_eq!(res, ReleaseAssetProbe::NotFound);
        assert!(!fallback_called);

        // Strategy 3: curl Unreachable falls back to system proxy probe.
        let mut fallback_called = false;
        let res = probe_release_asset_with_strategy(
            false,
            || ReleaseAssetProbe::Unreachable,
            || {
                fallback_called = true;
                ReleaseAssetProbe::NotFound
            },
        );
        assert_eq!(res, ReleaseAssetProbe::NotFound);
        assert!(fallback_called);
    }

    #[test]
    fn ssh_peer_alias_matching_checks_port_and_preserves_custom_servers() {
        let ep_port_2224 = tmate_domain::SshEndpoint {
            host_alias: "foreign-024".to_string(),
            hostname: "10.238.4.56".to_string(),
            user: Some("tmtest".to_string()),
            port: Some(2224),
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        };
        let ep_default_port = tmate_domain::SshEndpoint {
            host_alias: "bmg-dev".to_string(),
            hostname: "10.238.4.56".to_string(),
            user: Some("majian".to_string()),
            port: None,
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        };

        // Different SSH ports on the same IP must NEVER match.
        assert!(!ssh_matches_peer(
            &ep_port_2224,
            Some("10.238.4.56"),
            "majian-desk",
            None
        ));
        assert!(!ssh_matches_peer(
            &ep_port_2224,
            Some("10.238.4.56"),
            "majian-desk",
            Some(22)
        ));
        // Same port (default 22 or explicit matching port) matches.
        assert!(ssh_matches_peer(
            &ep_default_port,
            Some("10.238.4.56"),
            "majian-desk",
            Some(22)
        ));
        assert!(ssh_matches_peer(
            &ep_port_2224,
            Some("10.238.4.56"),
            "foreign-024",
            Some(2224)
        ));

        // link_mesh_peer_aliases must preserve Custom servers (even on the same IP/port) and
        // never merge SshConfig entries on a different port.
        let now = Utc::now();
        let make_srv = |id: &str,
                        source: ServerSource,
                        status: ServerStatus,
                        mesh_addr: Option<&str>,
                        ssh: Option<tmate_domain::SshEndpoint>,
                        hostname: &str| ServerRecord {
            id: id.to_string(),
            display_name: id.to_string(),
            source,
            status,
            node_id: (source == ServerSource::MeshPeer).then(|| format!("node-{id}")),
            mesh_addr: mesh_addr.map(str::to_string),
            daemon_version: (source == ServerSource::MeshPeer).then(|| "0.4.0".to_string()),
            ssh,
            default_workspace_root: None,
            path_aliases: vec![],
            local_venvs: vec![],
            capabilities: tmate_domain::ServerCapabilities {
                hostname: hostname.to_string(),
                ..Default::default()
            },
            last_seen_at: Some(now),
            server_slug: None,
            server_slug_claimed: false,
            name_updated_at_ms: 0,
            is_local_alias: false,
            superseded: false,
            extra: Default::default(),
        };
        let mesh_peer = make_srv(
            "majian-desk",
            ServerSource::MeshPeer,
            ServerStatus::Online,
            Some("10.238.4.56:9876"),
            None,
            "majian-desk",
        );
        let custom_2224 = make_srv(
            "foreign-024",
            ServerSource::Custom,
            ServerStatus::NotInitialized,
            None,
            Some(ep_port_2224.clone()),
            "",
        );
        let custom_same_port = make_srv(
            "manual-bmg",
            ServerSource::Custom,
            ServerStatus::NotInitialized,
            None,
            Some(ep_default_port.clone()),
            "",
        );
        let ssh_cfg_same_port = make_srv(
            "bmg-dev",
            ServerSource::SshConfig,
            ServerStatus::NotInitialized,
            None,
            Some(ep_default_port),
            "",
        );
        let ssh_cfg_diff_port = make_srv(
            "bmg-container",
            ServerSource::SshConfig,
            ServerStatus::NotInitialized,
            None,
            Some(ep_port_2224),
            "",
        );

        let linked = link_mesh_peer_aliases(vec![
            mesh_peer,
            custom_2224,
            custom_same_port,
            ssh_cfg_same_port,
            ssh_cfg_diff_port,
        ]);
        let ids: Vec<&str> = linked.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"majian-desk"));
        assert!(
            ids.contains(&"foreign-024"),
            "custom 2224 server must survive"
        );
        assert!(
            ids.contains(&"manual-bmg"),
            "custom same-port server must never be hidden/deleted by alias linking"
        );
        assert!(
            ids.contains(&"bmg-container"),
            "ssh_config entry on port 2224 must not merge into port-22 peer"
        );
        assert!(
            !ids.contains(&"bmg-dev"),
            "ssh_config entry on same IP+port should still link as alias"
        );

        // Single `~/.ssh/config` alias with non-default Port 2222 must still link cleanly to its
        // MeshPeer when the peer has no SSH endpoint yet and no competing alias shares that host.
        let ep_port_2222 = tmate_domain::SshEndpoint {
            host_alias: "gpu-2222".to_string(),
            hostname: "10.238.4.77".to_string(),
            user: Some("ops".to_string()),
            port: Some(2222),
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        };
        let peer_2222 = make_srv(
            "gpu-box",
            ServerSource::MeshPeer,
            ServerStatus::Online,
            Some("10.238.4.77:9876"),
            None,
            "gpu-box",
        );
        let ssh_cfg_2222 = make_srv(
            "gpu-2222",
            ServerSource::SshConfig,
            ServerStatus::NotInitialized,
            None,
            Some(ep_port_2222),
            "",
        );
        let linked_2222 = link_mesh_peer_aliases(vec![peer_2222, ssh_cfg_2222]);
        assert_eq!(linked_2222.len(), 1);
        assert_eq!(linked_2222[0].id, "gpu-box");
        assert_eq!(linked_2222[0].display_name, "gpu-2222");
        assert_eq!(linked_2222[0].ssh.as_ref().and_then(|s| s.port), Some(2222));
    }

    #[test]
    fn bootstrap_error_chain_prefers_informative_stage_over_github_404() {
        let remote_start_stderr = "tmated socket did not become ready within 15s:\n\
            2026-12-29T15:33:00Z INFO tmated starting\n\
            \x1b[31mERROR\x1b[0m storage: incompatible pre-Epoch-1 database schema";
        let summary = crate::handlers::servers::extract_remote_start_failure_summary(
            "foreign-024",
            remote_start_stderr,
        )
        .expect("should extract remote start summary");
        assert_eq!(
            summary,
            "Updated binaries on foreign-024 but tmated failed to start: ERROR storage: incompatible pre-Epoch-1 database schema"
        );

        let gh_404 = "No v0.4.0 build available on GitHub Releases";

        // 1. Delegation installed binaries but remote tmated failed to start -> wins over L0 & GitHub 404.
        let err1 = crate::handlers::servers::select_primary_bootstrap_error(
            "foreign-024",
            &[("bmg-dev".into(), remote_start_stderr.into())],
            &[("bmg-dev".into(), "manifest version invalid".into())],
            gh_404,
        );
        assert!(err1.starts_with(
            "Updated binaries on foreign-024 but tmated failed to start: ERROR storage:"
        ));
        assert!(err1.contains("via bmg-dev"));
        assert!(!err1.contains("No v0.4.0 build"));

        // 2. Peer L0 fetch failed -> wins over GitHub 404.
        let err2 = crate::handlers::servers::select_primary_bootstrap_error(
            "foreign-024",
            &[("bmg-dev".into(), "SSH connection refused".into())],
            &[("bmg-dev".into(), "SHA-256 mismatch".into())],
            gh_404,
        );
        assert!(err2.starts_with("Fetching artifacts from bmg-dev failed: SHA-256 mismatch"));
        assert!(!err2.contains("No v0.4.0 build"));

        // 3. Only when earlier stages were not applicable does GitHub 404 surface as primary.
        let err3 = crate::handlers::servers::select_primary_bootstrap_error(
            "foreign-024",
            &[],
            &[],
            gh_404,
        );
        assert_eq!(err3, gh_404);
    }

    #[tokio::test]
    async fn find_same_platform_epoch1_peers_prioritizes_same_host_and_recent_delegate() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: tmp.path().join("data"),
            config_dir: tmp.path().join("cfg"),
            ipc_endpoint: tmp.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("majian-mobl".into()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let now = chrono::Utc::now();

        // Target Foreign server hosted on 10.238.4.56:2224.
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "foreign-024".into(),
                display_name: "foreign-024".into(),
                source: ServerSource::Custom,
                status: ServerStatus::Foreign,
                ssh: Some(tmate_domain::SshEndpoint {
                    host_alias: "foreign-024".into(),
                    hostname: "10.238.4.56".into(),
                    user: Some("tmtest".into()),
                    port: Some(2224),
                    identity_file: None,
                    proxy_jump: None,
                    extra: Default::default(),
                }),
                ..Default::default()
            })
            .unwrap();

        // dvt02 was seen MORE recently, but lives on a different host.
        let caps = tmate_domain::ServerCapabilities {
            os: "linux".into(),
            arch: "x86_64".into(),
            ..Default::default()
        };
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "dvt02".into(),
                node_id: Some("node-dvt02".into()),
                display_name: "dvt02".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some("10.238.4.99:9876".into()),
                capabilities: caps.clone(),
                last_seen_at: Some(now),
                ..Default::default()
            })
            .unwrap();
        // majian-desk shares the same host IP (10.238.4.56) as foreign-024's SSH endpoint.
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "majian-desk".into(),
                node_id: Some("node-desk".into()),
                display_name: "majian-desk".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some("10.238.4.56:9876".into()),
                capabilities: caps,
                last_seen_at: Some(now - chrono::Duration::seconds(30)),
                ..Default::default()
            })
            .unwrap();

        // Cold priority: same-host peer (`majian-desk`) beats more-recently-seen `dvt02`.
        let cold = engine.find_same_platform_epoch1_peers("foreign-024", "linux", "x86_64");
        assert_eq!(cold[0].0, "majian-desk");
        assert_eq!(cold[1].0, "dvt02");

        // Warm priority: recording a preferred delegate peer for the target puts it first.
        engine.record_preferred_delegate_peer("foreign-024", "dvt02");
        let warm = engine.find_same_platform_epoch1_peers("foreign-024", "linux", "x86_64");
        assert_eq!(warm[0].0, "dvt02");
        assert_eq!(warm[1].0, "majian-desk");

        // Demotion: a peer that times out is ranked last (even if previously preferred or same-host).
        engine.record_demoted_delegate_peer("dvt02");
        let after_demote_dvt =
            engine.find_same_platform_epoch1_peers("foreign-024", "linux", "x86_64");
        assert_eq!(after_demote_dvt[0].0, "majian-desk");
        assert_eq!(after_demote_dvt[1].0, "dvt02");

        // Clearing demotion via success restores normal priority, and demoting same-host puts it last.
        engine.record_preferred_delegate_peer("foreign-024", "dvt02");
        engine.record_demoted_delegate_peer("majian-desk");
        let after_demote_desk =
            engine.find_same_platform_epoch1_peers("foreign-024", "linux", "x86_64");
        assert_eq!(after_demote_desk[0].0, "dvt02");
        assert_eq!(after_demote_desk[1].0, "majian-desk");
    }

    #[test]
    fn delegated_bootstrap_never_takes_existing_join_shortcut() {
        use crate::handlers::servers::should_try_existing_join_shortcut;

        // Delegated requests MUST always push fresh binaries even when the executor has never
        // seen the target before (is_foreign_peer = false) and old binaries exist on the target.
        assert!(!should_try_existing_join_shortcut(true, false, false, true));
        // Foreign peers and explicit version pins also skip existing-join.
        assert!(!should_try_existing_join_shortcut(true, false, true, false));
        assert!(!should_try_existing_join_shortcut(true, true, false, false));
        // Non-delegated unpinned non-foreign host with binaries installed may take existing-join.
        assert!(should_try_existing_join_shortcut(true, false, false, false));
        assert!(!should_try_existing_join_shortcut(
            false, false, false, false
        ));
    }

    #[tokio::test]
    async fn delegated_bootstrap_times_out_promptly_on_stalled_peer() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: tmp.path().join("data"),
            config_dir: tmp.path().join("cfg"),
            ipc_endpoint: tmp.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("majian-mobl".into()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        // Bind a TCP listener that accepts connections and stalls forever (never sends TLS/reply).
        let stalled_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_addr = stalled_listener.local_addr().unwrap().to_string();
        let _hold = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = stalled_listener.accept().await {
                held.push(sock);
            }
        });

        let req = ClientRequest::ExecuteRemoteBootstrap {
            server_id: "foreign-024".into(),
            target_os: "linux".into(),
            target_arch: "x86_64".into(),
            release_tag: None,
            target_host: Some("10.238.4.56".into()),
            target_user: Some("tmtest".into()),
            target_port: Some(2224),
            delegated: true,
            initiator_mesh_addr: None,
            initiator_join_token: None,
            expected_node_id: None,
        };
        let started = std::time::Instant::now();
        let res = engine
            .try_delegate_bootstrap_to_peer_with_timeouts(
                "dvt02",
                &stalled_addr,
                None,
                None,
                req.clone(),
                std::time::Duration::from_millis(500),
                std::time::Duration::from_millis(250),
                std::time::Duration::from_secs(10),
            )
            .await;
        let elapsed = started.elapsed();
        let err = res.expect_err("stalled peer must time out during delivery");
        // Stalling during TLS/Hello handshake means the request was NEVER accepted by the peer,
        // so it MUST be Retryable (allowing fallback to the next peer / L0+SSH) and fast (~250ms,
        // not the 10s/180s response timeout).
        assert!(
            matches!(
                err,
                crate::handlers::servers::DelegateBootstrapError::Retryable(_)
            ),
            "peer stalled during handshake must return Retryable, got: {err:?}"
        );
        assert!(
            err.message().contains("timed out"),
            "stalled peer must fail with explicit timeout"
        );
        assert!(
            crate::handlers::servers::should_abort_fallback_after_delegation_error(
                "foreign-024",
                &err
            )
            .is_none(),
            "handshake/delivery timeout must allow fallback chain to continue"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "stalled handshake must use short deliver_timeout, not response_timeout: elapsed={elapsed:?}"
        );

        // Conversely, a peer unreachable at the TCP pre-probe stage never accepted the request
        // and MUST also remain Retryable.
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap().to_string();
        drop(closed_listener);
        let unreachable_err = engine
            .try_delegate_bootstrap_to_peer_with_timeouts(
                "dead-peer",
                &closed_addr,
                None,
                None,
                req,
                std::time::Duration::from_millis(500),
                std::time::Duration::from_millis(250),
                std::time::Duration::from_secs(10),
            )
            .await
            .expect_err("unreachable peer must fail pre-probe");
        assert!(
            matches!(
                unreachable_err,
                crate::handlers::servers::DelegateBootstrapError::Retryable(_)
            ),
            "TCP pre-probe failure must be Retryable, got: {unreachable_err:?}"
        );
        assert!(
            crate::handlers::servers::should_abort_fallback_after_delegation_error(
                "foreign-024",
                &unreachable_err
            )
            .is_none(),
            "unreachable peer pre-probe failure must allow fallback"
        );
    }

    /// Fake mTLS delegate advertising `control_capabilities` in every `HelloAck`; counts the
    /// `ForwardRequest`s it receives and answers them with an error.
    async fn spawn_capability_peer(
        control_capabilities: Vec<String>,
    ) -> (
        String,
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let peer_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
        let peer_node_id = peer_id.node_id.clone();
        let (listener, sock_addr) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &peer_id)
                .await
                .unwrap();
        let forwarded = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let forwarded_srv = std::sync::Arc::clone(&forwarded);
        let nid = peer_node_id.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    continue;
                };
                let nid = nid.clone();
                let caps = control_capabilities.clone();
                let forwarded = std::sync::Arc::clone(&forwarded_srv);
                tokio::spawn(async move {
                    while let Ok(frame) =
                        tmate_protocol::read_frame::<_, tmate_protocol::MeshFrame>(&mut stream)
                            .await
                    {
                        let reply = match frame {
                            tmate_protocol::MeshFrame::Hello { .. } => {
                                tmate_protocol::MeshFrame::HelloAck {
                                    epoch: tmate_protocol::EPOCH,
                                    l0_version: tmate_protocol::L0_VERSION,
                                    l0_supported: tmate_protocol::L0_SUPPORTED,
                                    protocol_version: tmate_protocol::PROTOCOL_VERSION,
                                    min_supported_protocol:
                                        tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                                    app_version: "0.4.0".into(),
                                    node_id: nid.clone(),
                                    control_capabilities: caps.clone(),
                                    assigned_server_slug: None,
                                    control_only: false,
                                    reason: None,
                                }
                            }
                            tmate_protocol::MeshFrame::ForwardRequest { .. } => {
                                forwarded.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                tmate_protocol::MeshFrame::ForwardResponse {
                                    response: Box::new(ClientResponse::Error {
                                        code: "test".into(),
                                        message: "fake delegate".into(),
                                    }),
                                }
                            }
                            _ => continue,
                        };
                        if tmate_protocol::write_frame(&mut stream, &reply)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        (sock_addr.to_string(), peer_node_id, forwarded)
    }

    #[tokio::test]
    async fn pinned_delegation_requires_live_capability_proof_from_pinned_node() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: tmp.path().join("data"),
            config_dir: tmp.path().join("cfg"),
            ipc_endpoint: tmp.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("majian-mobl".into()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let cap = Some(tmate_domain::MESH_CAP_PINNED_BOOTSTRAP);
        let req = crate::handlers::servers::delegated_bootstrap_request(
            "target",
            "linux",
            "x86_64",
            None,
            None,
            "127.0.0.1:1".into(),
            "tok".into(),
            Some("node-target".into()),
        );
        let delegate = |addr: String, nid: Option<String>| {
            let engine = &engine;
            let req = req.clone();
            async move {
                engine
                    .try_delegate_bootstrap_to_peer_with_timeouts(
                        "delegate",
                        &addr,
                        nid.as_deref(),
                        cap,
                        req,
                        std::time::Duration::from_secs(2),
                        std::time::Duration::from_secs(2),
                        std::time::Duration::from_secs(5),
                    )
                    .await
            }
        };

        // Same identity rolled back to N-1: its live HelloAck no longer proves the capability,
        // whatever our cached `ServerRecord` says, so the pinned request is never forwarded.
        let (old_addr, old_nid, old_forwarded) =
            spawn_capability_peer(tmate_protocol::default_control_capabilities()).await;
        let err = delegate(old_addr.clone(), Some(old_nid))
            .await
            .expect_err("N-1 delegate must not receive a pinned request");
        assert!(
            matches!(
                err,
                crate::handlers::servers::DelegateBootstrapError::Retryable(_)
            ),
            "{err:?}"
        );
        assert_eq!(old_forwarded.load(std::sync::atomic::Ordering::SeqCst), 0);
        // No NodeId to prove against: nothing is sent either.
        assert!(delegate(old_addr, None).await.is_err());
        assert_eq!(old_forwarded.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A capable live process is only reached when it is the pinned NodeId.
        let (new_addr, new_nid, new_forwarded) =
            spawn_capability_peer(tmate_protocol::default_mesh_control_capabilities()).await;
        assert!(
            delegate(new_addr.clone(), Some("node-someone-else".into()))
                .await
                .is_err()
        );
        assert_eq!(new_forwarded.load(std::sync::atomic::Ordering::SeqCst), 0);
        let err = delegate(new_addr, Some(new_nid))
            .await
            .expect_err("fake delegate answers with an error");
        assert!(err.message().contains("fake delegate"), "{err:?}");
        assert_eq!(new_forwarded.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Same certificate rolled back to N-1 between connections: only the first accepted
    /// connection's `HelloAck` advertises `pinned_bootstrap`; every request frame answers
    /// `Unsupported` (which would tempt a redial). A pinned request may only ever be written on
    /// a connection whose own `HelloAck` proved the capability, and is never re-sent.
    #[tokio::test]
    async fn pinned_delegation_never_reuses_a_capability_proof_across_connections() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: tmp.path().join("data"),
            config_dir: tmp.path().join("cfg"),
            ipc_endpoint: tmp.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("majian-mobl".into()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let peer_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
        let peer_nid = peer_id.node_id.clone();
        let (listener, sock_addr) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &peer_id)
                .await
                .unwrap();
        let conns = std::sync::Arc::new(AtomicUsize::new(0));
        let proven_forwards = std::sync::Arc::new(AtomicUsize::new(0));
        let unproven_forwards = std::sync::Arc::new(AtomicUsize::new(0));
        let (conns_srv, proven_srv, unproven_srv) = (
            std::sync::Arc::clone(&conns),
            std::sync::Arc::clone(&proven_forwards),
            std::sync::Arc::clone(&unproven_forwards),
        );
        let nid = peer_nid.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    continue;
                };
                let capable = conns_srv.fetch_add(1, Ordering::SeqCst) == 0;
                let (nid, proven_srv, unproven_srv) = (
                    nid.clone(),
                    std::sync::Arc::clone(&proven_srv),
                    std::sync::Arc::clone(&unproven_srv),
                );
                tokio::spawn(async move {
                    let mut proven = false;
                    while let Ok(frame) =
                        tmate_protocol::read_frame::<_, tmate_protocol::MeshFrame>(&mut stream)
                            .await
                    {
                        let reply = match frame {
                            tmate_protocol::MeshFrame::Hello { .. } => {
                                proven = capable;
                                tmate_protocol::MeshFrame::HelloAck {
                                    epoch: tmate_protocol::EPOCH,
                                    l0_version: tmate_protocol::L0_VERSION,
                                    l0_supported: tmate_protocol::L0_SUPPORTED,
                                    protocol_version: tmate_protocol::PROTOCOL_VERSION,
                                    min_supported_protocol:
                                        tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                                    app_version: "0.4.0".into(),
                                    node_id: nid.clone(),
                                    control_capabilities: if capable {
                                        tmate_protocol::default_mesh_control_capabilities()
                                    } else {
                                        tmate_protocol::default_control_capabilities()
                                    },
                                    assigned_server_slug: None,
                                    control_only: false,
                                    reason: None,
                                }
                            }
                            tmate_protocol::MeshFrame::ForwardRequest { .. } => {
                                if proven {
                                    proven_srv.fetch_add(1, Ordering::SeqCst);
                                } else {
                                    unproven_srv.fetch_add(1, Ordering::SeqCst);
                                }
                                tmate_protocol::MeshFrame::Unsupported {
                                    message: "rolled back".into(),
                                }
                            }
                            _ => continue,
                        };
                        if tmate_protocol::write_frame(&mut stream, &reply)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        let req = crate::handlers::servers::delegated_bootstrap_request(
            "target",
            "linux",
            "x86_64",
            None,
            None,
            "127.0.0.1:1".into(),
            "tok".into(),
            Some("node-target".into()),
        );
        let err = engine
            .try_delegate_bootstrap_to_peer_with_timeouts(
                "delegate",
                &sock_addr.to_string(),
                Some(&peer_nid),
                Some(tmate_domain::MESH_CAP_PINNED_BOOTSTRAP),
                req,
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(5),
            )
            .await
            .expect_err("a rolled-back delegate answers Unsupported");
        assert!(
            matches!(
                err,
                crate::handlers::servers::DelegateBootstrapError::Retryable(_)
            ),
            "{err:?}"
        );
        assert_eq!(
            unproven_forwards.load(Ordering::SeqCst),
            0,
            "a pinned request reached a connection that never proved the capability"
        );
        assert_eq!(proven_forwards.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn delegated_bootstrap_accepted_then_silent_peer_aborts_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: tmp.path().join("data"),
            config_dir: tmp.path().join("cfg"),
            ipc_endpoint: tmp.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("majian-mobl".into()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        // Spin up a real mTLS peer that completes Hello + HelloAck, reads the ForwardRequest
        // frame cleanly, and then holds the stream open without replying.
        let peer_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
        let peer_node_id = peer_id.node_id.clone();
        let (peer_listener, peer_sock_addr) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &peer_id)
                .await
                .unwrap();
        let peer_addr = peer_sock_addr.to_string();
        let _server = tokio::spawn(async move {
            let held = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
            loop {
                let Ok((mut stream, _remote_id)) = peer_listener.accept().await else {
                    continue;
                };
                let peer_node_id = peer_node_id.clone();
                let held = std::sync::Arc::clone(&held);
                tokio::spawn(async move {
                    while let Ok(frame) =
                        tmate_protocol::read_frame::<_, tmate_protocol::MeshFrame>(&mut stream)
                            .await
                    {
                        match frame {
                            tmate_protocol::MeshFrame::Hello { .. } => {
                                let ack = tmate_protocol::MeshFrame::HelloAck {
                                    epoch: tmate_protocol::EPOCH,
                                    l0_version: tmate_protocol::L0_VERSION,
                                    l0_supported: tmate_protocol::L0_SUPPORTED,
                                    protocol_version: tmate_protocol::PROTOCOL_VERSION,
                                    min_supported_protocol:
                                        tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                                    app_version: "0.4.0".into(),
                                    node_id: peer_node_id.clone(),
                                    control_capabilities:
                                        tmate_protocol::default_control_capabilities(),
                                    assigned_server_slug: None,
                                    control_only: false,
                                    reason: None,
                                };
                                let _ = tmate_protocol::write_frame(&mut stream, &ack).await;
                            }
                            tmate_protocol::MeshFrame::ForwardRequest { .. } => {
                                // Request accepted and read; hold socket open without replying.
                                held.lock().await.push(stream);
                                break;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let req = ClientRequest::ExecuteRemoteBootstrap {
            server_id: "foreign-024".into(),
            target_os: "linux".into(),
            target_arch: "x86_64".into(),
            release_tag: None,
            target_host: Some("10.238.4.56".into()),
            target_user: Some("tmtest".into()),
            target_port: Some(2224),
            delegated: true,
            initiator_mesh_addr: None,
            initiator_join_token: None,
            expected_node_id: None,
        };
        let err = engine
            .try_delegate_bootstrap_to_peer_with_timeouts(
                "slow-peer",
                &peer_addr,
                None,
                None,
                req,
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(2),
                std::time::Duration::from_millis(250),
            )
            .await
            .expect_err("silent peer after accepting request must time out");
        assert!(
            matches!(
                err,
                crate::handlers::servers::DelegateBootstrapError::AcceptedTimedOut(_)
            ),
            "peer that accepted ForwardRequest and timed out waiting for reply must return AcceptedTimedOut, got: {err:?}"
        );
        assert!(
            crate::handlers::servers::should_abort_fallback_after_delegation_error(
                "foreign-024",
                &err
            )
            .is_some(),
            "accepted-then-silent peer timeout must abort fallback chain"
        );
    }

    #[tokio::test]
    async fn delegated_bootstrap_accepted_then_connection_dropped_aborts_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: tmp.path().join("data"),
            config_dir: tmp.path().join("cfg"),
            ipc_endpoint: tmp.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("majian-mobl".into()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        // Spin up a real mTLS peer that completes Hello + HelloAck, reads ForwardRequest,
        // and immediately closes the connection (simulating NAT idle timeout / VPN reset).
        let peer_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
        let peer_node_id = peer_id.node_id.clone();
        let (peer_listener, peer_sock_addr) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &peer_id)
                .await
                .unwrap();
        let peer_addr = peer_sock_addr.to_string();
        let _server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _remote_id)) = peer_listener.accept().await else {
                    continue;
                };
                let peer_node_id = peer_node_id.clone();
                tokio::spawn(async move {
                    while let Ok(frame) =
                        tmate_protocol::read_frame::<_, tmate_protocol::MeshFrame>(&mut stream)
                            .await
                    {
                        match frame {
                            tmate_protocol::MeshFrame::Hello { .. } => {
                                let ack = tmate_protocol::MeshFrame::HelloAck {
                                    epoch: tmate_protocol::EPOCH,
                                    l0_version: tmate_protocol::L0_VERSION,
                                    l0_supported: tmate_protocol::L0_SUPPORTED,
                                    protocol_version: tmate_protocol::PROTOCOL_VERSION,
                                    min_supported_protocol:
                                        tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                                    app_version: "0.4.0".into(),
                                    node_id: peer_node_id.clone(),
                                    control_capabilities:
                                        tmate_protocol::default_control_capabilities(),
                                    assigned_server_slug: None,
                                    control_only: false,
                                    reason: None,
                                };
                                let _ = tmate_protocol::write_frame(&mut stream, &ack).await;
                            }
                            tmate_protocol::MeshFrame::ForwardRequest { .. } => {
                                // Drop stream immediately after reading the request.
                                drop(stream);
                                break;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let req = ClientRequest::ExecuteRemoteBootstrap {
            server_id: "foreign-024".into(),
            target_os: "linux".into(),
            target_arch: "x86_64".into(),
            release_tag: None,
            target_host: Some("10.238.4.56".into()),
            target_user: Some("tmtest".into()),
            target_port: Some(2224),
            delegated: true,
            initiator_mesh_addr: None,
            initiator_join_token: None,
            expected_node_id: None,
        };
        let err = engine
            .try_delegate_bootstrap_to_peer_with_timeouts(
                "drop-peer",
                &peer_addr,
                None,
                None,
                req,
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(5),
            )
            .await
            .expect_err("peer dropping connection after ForwardRequest must error");
        assert!(
            matches!(
                err,
                crate::handlers::servers::DelegateBootstrapError::AcceptedTimedOut(_)
            ),
            "post-delivery connection drop must return AcceptedTimedOut, got: {err:?}"
        );
        assert!(
            err.message()
                .contains("dropped after request was delivered"),
            "error message should clearly state connection dropped after delivery: {}",
            err.message()
        );
        assert!(
            crate::handlers::servers::should_abort_fallback_after_delegation_error(
                "foreign-024",
                &err
            )
            .is_some(),
            "post-delivery connection drop must abort fallback chain"
        );
    }

    #[tokio::test]
    async fn old_runner_without_scrollback_paging_returns_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "old-runner-no-paging");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&srv_ep);
            tokio::net::UnixListener::bind(&srv_ep).expect("bind mock old runner unix sock")
        };

        let saw_paging_req = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_paging_req_srv = Arc::clone(&saw_paging_req);
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);

        let mock_runner = tokio::spawn(async move {
            #[cfg(unix)]
            let _ = &srv_ep;
            loop {
                #[cfg(windows)]
                let mut stream = {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let srv = ServerOptions::new()
                        .create(&srv_ep)
                        .expect("create mock old runner pipe");
                    tokio::select! {
                        r = srv.connect() => {
                            if r.is_err() { break; }
                            srv
                        }
                        _ = stop_rx.changed() => break,
                    }
                };
                #[cfg(unix)]
                let mut stream = {
                    tokio::select! {
                        r = unix_listener.accept() => {
                            match r {
                                Ok((s, _)) => s,
                                Err(_) => break,
                            }
                        }
                        _ = stop_rx.changed() => break,
                    }
                };
                let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await else {
                    break;
                };
                let resp = match req {
                    RunnerRequest::Hello { .. } => RunnerResponse::HelloAck {
                        epoch: EPOCH,
                        l0_version: L0_VERSION,
                        l0_supported: L0_SUPPORTED,
                        protocol_version: PROTOCOL_VERSION,
                        min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                        app_version: "0.4.0-old".into(),
                        // Older runner omits CAP_SCROLLBACK_PAGING.
                        control_capabilities: default_control_capabilities(),
                        runner_id: "run-old".into(),
                    },
                    RunnerRequest::ReadHistory { .. }
                    | RunnerRequest::SearchHistory { .. }
                    | RunnerRequest::SetScrollbackLines { .. } => {
                        saw_paging_req_srv.store(true, Ordering::SeqCst);
                        RunnerResponse::Error {
                            message: "unknown variant".into(),
                        }
                    }
                    _ => RunnerResponse::Ok,
                };
                let _ = write_frame(&mut stream, &resp).await;
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated-old.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("old-runner-test".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: true,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let pane = PaneRecord {
            id: "pane-old".into(),
            title: "old-shell".into(),
            workspace_id: "ws-old".into(),
            workspace_name: "ws-old".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: dir.path().to_string_lossy().to_string(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            runner_id: Some("run-old".into()),
            runner_socket: Some(endpoint),
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();

        let resp_read = engine
            .handle_read_terminal_history("pane-old".into(), None, 500, None, false)
            .await;
        assert!(
            matches!(resp_read, ClientResponse::Error { ref code, .. } if code == "unsupported"),
            "expected unsupported for old runner ReadTerminalHistory, got {resp_read:?}"
        );

        let resp_search = engine
            .handle_search_terminal_history("pane-old".into(), "needle".into(), false, None, false)
            .await;
        assert!(
            matches!(resp_search, ClientResponse::Error { ref code, .. } if code == "unsupported"),
            "expected unsupported for old runner SearchTerminalHistory, got {resp_search:?}"
        );

        // SetTerminalScrollbackLines persists setting and skips old runners without sending L2 frame.
        let resp_set = engine.handle_set_terminal_scrollback_lines(25_000).await;
        match resp_set {
            ClientResponse::Status(st) => assert_eq!(st.terminal_scrollback_lines, Some(25_000)),
            other => panic!("expected Status response, got {other:?}"),
        }
        assert!(
            !saw_paging_req.load(Ordering::SeqCst),
            "daemon must not send ReadHistory/SearchHistory/SetScrollbackLines to a runner without scrollback_paging"
        );

        let _ = stop_tx.send(true);
        let _ = mock_runner.await;
    }

    #[tokio::test]
    async fn apply_runner_output_metadata_transitions_idle_pane_on_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("cfg"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("idle-exit-test".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: true,
        };
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");

        let ok_pane = PaneRecord {
            id: "pane-idle-ok".into(),
            server_id: engine.node_id.clone(),
            workspace_id: "ws-1".into(),
            status: PaneStatus::Idle,
            detected_agent: Some("Copilot".into()),
            ..Default::default()
        };
        let err_pane = PaneRecord {
            id: "pane-idle-err".into(),
            server_id: engine.node_id.clone(),
            workspace_id: "ws-1".into(),
            status: PaneStatus::NeedsApproval,
            detected_agent: Some("Copilot".into()),
            ..Default::default()
        };
        engine.store.upsert_pane(&ok_pane).unwrap();
        engine.store.upsert_pane(&err_pane).unwrap();

        engine.apply_runner_output_metadata("pane-idle-ok", None, None, false, true, Some(0));
        engine.apply_runner_output_metadata("pane-idle-err", None, None, false, true, Some(1));

        // A code-0 exit is confirmed final and retires the record once the output pump drained
        // the tail; a failure stays visible.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while engine.store.get_pane("pane-idle-ok").unwrap().is_some()
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(engine.store.get_pane("pane-idle-ok").unwrap().is_none());
        assert!(
            engine
                .store
                .has_causal_event("pane_deleted", "pane-idle-ok")
                .unwrap()
        );

        let stored_err = engine.store.get_pane("pane-idle-err").unwrap().unwrap();
        assert_eq!(stored_err.status, PaneStatus::Failed);
        assert!(stored_err.detected_agent.is_none());
    }
}

#[cfg(test)]
mod install_path_tests {
    use super::{Path, release, runner_search};

    #[test]
    fn only_a_real_non_sandbox_tmated_prefers_the_installed_runner() {
        assert!(!runner_search(false, true).isolated);
        assert!(runner_search(true, true).isolated);
        // Test harnesses are not a real tmated: stay on the build directory's runner.
        assert!(runner_search(false, false).isolated);
        assert!(!release::is_real_daemon_process());
        assert_eq!(
            runner_search(false, false).exe_dirs.first().cloned(),
            std::env::current_exe()
                .ok()
                .and_then(|e| e.parent().map(Path::to_path_buf))
        );
    }
}
