use crate::*;

fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

pub(crate) fn canonicalize_exe_path_for_display(p: &Path) -> String {
    let resolved = match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) => {
            let canon_parent =
                std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            canon_parent.join(name)
        }
        _ => std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()),
    };
    strip_windows_verbatim_prefix(&resolved.to_string_lossy())
}

fn cached_daemon_executable_info() -> (Option<String>, Option<DateTime<Utc>>) {
    static INFO: std::sync::OnceLock<(Option<String>, Option<DateTime<Utc>>)> =
        std::sync::OnceLock::new();
    INFO.get_or_init(|| {
        let exe = initial_current_exe()
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_exe().ok());
        exe.map(|p| {
            let mtime = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .map(DateTime::<Utc>::from);
            (Some(canonicalize_exe_path_for_display(&p)), mtime)
        })
        .unwrap_or((None, None))
    })
    .clone()
}

fn strip_ansi_codes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for nc in chars.by_ref() {
                if nc.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Fast TCP reachability probe before delegating a bootstrap over Mesh L3 so an unreachable
/// peer fails in <=3s instead of blocking on the OS TCP SYN timeout (~127s).
const DELEGATE_TCP_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Deadline for the delivery phase (Mesh Hello + mTLS handshake + writing `ForwardRequest`).
/// Timing out here means the request was not accepted by the peer, so it is safely retryable.
const DELEGATE_DELIVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Overall deadline for waiting for the reply AFTER `ForwardRequest` has been delivered.
/// Healthy slow installs (scp ~28MiB + stop old daemon + wait for socket + Mesh join) routinely
/// exceed 30s, so once accepted we allow up to 180s before treating the status as unknown.
const DELEGATE_BOOTSTRAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
/// Deadline for the initial L0 `ListArtifacts` RPC when falling back to peer artifact fetch.
const L0_LIST_ARTIFACTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
/// Tight SSH/SCP connect timeout used on the delegated executor side.
const DELEGATED_SSH_CONNECT_TIMEOUT_SECS: u64 = 5;
/// How long a peer that timed out during delegation stays demoted to the back of the candidate list.
const DELEGATE_PEER_DEMOTION_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// Outcome error of a single delegated bootstrap attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DelegateBootstrapError {
    /// Peer was unreachable during the fast pre-probe, or returned a definite failure.
    /// Safe to try the next delegate peer or fall back to L0 + SSH.
    Retryable(String),
    /// The peer passed the TCP reachability check and accepted the `ForwardRequest`, then
    /// timed out before returning a response. Because the remote executor may still be running
    /// `scp` / `mv -f` / `pkill tmated` against the target, callers MUST NOT start another
    /// concurrent installer via another peer or local L0+SSH fallback.
    AcceptedTimedOut(String),
}

impl DelegateBootstrapError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Retryable(m) | Self::AcceptedTimedOut(m) => m,
        }
    }
}

/// Mesh capability a delegate must advertise for this bootstrap: pinned requests require an
/// executor that enforces `expected_node_id`; unpinned requests accept any Epoch-1 peer.
pub(crate) fn delegation_required_capability(
    expected_node_id: Option<&str>,
) -> Option<&'static str> {
    expected_node_id
        .filter(|n| !n.trim().is_empty())
        .map(|_| tmate_domain::MESH_CAP_PINNED_BOOTSTRAP)
}

pub(crate) const ERR_PINNED_SSH_ENDPOINT_MISSING: &str = "pinned_ssh_endpoint_missing";

/// Resolve the SSH endpoint a bootstrap may use. Unpinned requests may fall back to the
/// caller-supplied `target_*` address; a pinned request only ever trusts the SSH endpoint of
/// this node's own record for the verified NodeId and fails closed without one.
pub(crate) fn bootstrap_ssh_endpoint(
    server_id: &str,
    expected_node_id: Option<&str>,
    record_ssh: Option<tmate_domain::SshEndpoint>,
    target_host: Option<&str>,
    target_user: Option<&str>,
    target_port: Option<u16>,
) -> Result<Option<tmate_domain::SshEndpoint>, Box<ClientResponse>> {
    if let Some(expected) = expected_node_id.filter(|n| !n.trim().is_empty()) {
        return match record_ssh {
            Some(ssh) => Ok(Some(ssh)),
            None => Err(Box::new(ClientResponse::Error {
                code: ERR_PINNED_SSH_ENDPOINT_MISSING.to_string(),
                message: format!(
                    "'{server_id}' (node {expected}) has no locally trusted SSH endpoint on this node; refusing to use the requested address"
                ),
            })),
        };
    }
    Ok(record_ssh.or_else(|| {
        target_host.map(|host| tmate_domain::SshEndpoint {
            host_alias: server_id.to_string(),
            hostname: host.to_string(),
            user: target_user.map(str::to_string),
            port: target_port,
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        })
    }))
}

/// Build the request an initiator forwards to a delegate executor. The pinned NodeId travels
/// with it so the executor applies the same fail-closed identity check as the initiator.
#[allow(clippy::too_many_arguments)]
pub(crate) fn delegated_bootstrap_request(
    server_id: &str,
    target_os: &str,
    target_arch: &str,
    release_tag: Option<String>,
    ssh: Option<&tmate_domain::SshEndpoint>,
    initiator_mesh_addr: String,
    initiator_join_token: String,
    expected_node_id: Option<String>,
) -> ClientRequest {
    ClientRequest::ExecuteRemoteBootstrap {
        server_id: server_id.to_string(),
        target_os: target_os.to_string(),
        target_arch: target_arch.to_string(),
        release_tag,
        target_host: ssh.map(|s| s.hostname.clone()),
        target_user: ssh.and_then(|s| s.user.clone()),
        target_port: ssh.and_then(|s| s.port),
        delegated: true,
        initiator_mesh_addr: Some(initiator_mesh_addr),
        initiator_join_token: Some(initiator_join_token),
        expected_node_id,
    }
}

/// Decide whether a delegated bootstrap error must stop the entire fallback chain instead of
/// trying another peer or L0+SSH fallback.
pub(crate) fn should_abort_fallback_after_delegation_error(
    server_id: &str,
    err: &DelegateBootstrapError,
) -> Option<String> {
    match err {
        DelegateBootstrapError::AcceptedTimedOut(msg) => Some(msg.clone()),
        DelegateBootstrapError::Retryable(msg) => {
            extract_remote_start_failure_summary(server_id, msg)
        }
    }
}

/// Whether `handle_execute_remote_bootstrap` may take the `existing-join` shortcut instead of
/// pushing fresh binaries. Delegated bootstraps MUST always reinstall binaries because the
/// executor's local store may have never seen the target and therefore cannot tell whether the
/// remote binaries are pre-Epoch-1 / outdated.
pub(crate) fn should_try_existing_join_shortcut(
    remote_already_installed: bool,
    explicit_version_pin: bool,
    is_foreign_peer: bool,
    delegated: bool,
) -> bool {
    remote_already_installed && !explicit_version_pin && !is_foreign_peer && !delegated
}

pub(crate) fn extract_remote_start_failure_summary(
    server_id: &str,
    raw_stderr: &str,
) -> Option<String> {
    let trimmed = raw_stderr.trim();
    if trimmed.starts_with("Updated binaries on ") && trimmed.contains("tmated failed to start:") {
        return trimmed.lines().next().map(str::to_string);
    }
    const MARKER: &str = "tmated socket did not become ready";
    let idx = trimmed.find(MARKER)?;
    let after = &trimmed[idx..];
    let log_lines: Vec<String> = after
        .lines()
        .skip(1)
        .map(|l| strip_ansi_codes(l).trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let best_line = log_lines
        .iter()
        .rev()
        .find(|l| {
            let lower = l.to_ascii_lowercase();
            lower.contains("error")
                || lower.contains("failed")
                || lower.contains("refusing")
                || lower.contains("incompatible")
                || lower.contains("panic")
        })
        .or_else(|| log_lines.last())
        .cloned()
        .unwrap_or_else(|| "daemon exited before creating IPC socket".to_string());
    Some(format!(
        "Updated binaries on {server_id} but tmated failed to start: {best_line}"
    ))
}

pub(crate) fn select_primary_bootstrap_error(
    server_id: &str,
    delegation_failures: &[(String, String)],
    peer_fetch_failures: &[(String, String)],
    github_err: &str,
) -> String {
    // 1. Most informative: binaries were pushed via a delegated peer, but remote tmated failed to start.
    for (peer, detail) in delegation_failures {
        if let Some(summary) = extract_remote_start_failure_summary(server_id, detail) {
            let mut msg = format!("{summary} (via {peer})");
            if let Some((fp, fe)) = peer_fetch_failures.first() {
                msg.push_str(&format!("; fallback fetch from {fp} failed: {fe}"));
            }
            return msg;
        }
    }
    // 2. L0 FetchArtifactChunk fallback was attempted and failed.
    if let Some((peer, detail)) = peer_fetch_failures.first() {
        let mut msg = format!("Fetching artifacts from {peer} failed: {detail}");
        if let Some((dp, de)) = delegation_failures.first() {
            msg.push_str(&format!("; delegation via {dp} failed: {de}"));
        }
        return msg;
    }
    // 3. Delegation was attempted and failed (e.g. peer SSH error).
    if let Some((peer, detail)) = delegation_failures.first() {
        return format!("Delegated update via {peer} failed: {detail}");
    }
    // 4. Only surface GitHub Releases 404/error when earlier stages were not applicable.
    github_err.to_string()
}

pub(crate) struct ExecuteRemoteBootstrapArgs {
    pub(crate) server_id: String,
    pub(crate) target_os: String,
    pub(crate) target_arch: String,
    pub(crate) release_tag: Option<String>,
    pub(crate) target_host: Option<String>,
    pub(crate) target_user: Option<String>,
    pub(crate) target_port: Option<u16>,
    pub(crate) delegated: bool,
    pub(crate) initiator_mesh_addr: Option<String>,
    pub(crate) initiator_join_token: Option<String>,
    /// Stable NodeId the caller resolved for `server_id`; every Mesh push in the bootstrap is
    /// pinned to it, and a target record that now names a different node is refused.
    pub(crate) expected_node_id: Option<String>,
}

impl TmatedEngine {
    pub(crate) fn handle_list_servers(&self) -> ClientResponse {
        let _ = self.sync_ssh_config_servers();
        match self.store.list_servers() {
            Ok(servers) => {
                let isolated = Self::isolated_server_ids_from(&servers);
                let filtered = self
                    .dedupe_local_servers(servers)
                    .into_iter()
                    .filter(|s| {
                        s.status == ServerStatus::Foreign
                            || self.mesh.is_peer_foreign(
                                &s.id,
                                s.node_id.as_deref(),
                                s.mesh_addr.as_deref(),
                            )
                            || !self.is_server_isolated_in(&isolated, &s.id, s.node_id.as_deref())
                    })
                    .map(|mut s| {
                        if self.mesh.is_peer_foreign(
                            &s.id,
                            s.node_id.as_deref(),
                            s.mesh_addr.as_deref(),
                        ) {
                            s.status = ServerStatus::Foreign;
                        }
                        s
                    })
                    .collect();
                ClientResponse::Servers(filtered)
            }
            Err(e) => err_resp("storage", e),
        }
    }

    pub(crate) fn handle_get_status(&self) -> ClientResponse {
        let all_servers = self.store.list_servers().unwrap_or_default();
        let isolated = Self::isolated_server_ids_from(&all_servers);
        let servers: Vec<ServerRecord> = all_servers
            .into_iter()
            .filter(|s| !self.is_server_isolated_in(&isolated, &s.id, s.node_id.as_deref()))
            .collect();
        let (online_servers, total_servers, ssh_candidates) =
            compute_server_status_counts(&servers);
        let sessions: Vec<PaneRecord> = self
            .store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !self.is_pane_isolated_in(&isolated, s))
            .collect();
        let active_panes = sessions.iter().filter(|s| s.status.is_live()).count();
        let pending_approvals = self
            .store
            .list_approvals()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.status == ApprovalStatus::Pending)
            .count();

        let (executable_path, build_mtime) = cached_daemon_executable_info();

        let incompat = self.incompatible_report();
        let server_slug = self.local_server_slug();

        ClientResponse::Status(DaemonStatus {
            node_id: self.node_id.clone(),
            server_slug,
            daemon_version: DAEMON_VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION,
            pid: std::process::id(),
            sandbox_mode: self.config.sandbox_mode,
            ipc_endpoint: self.config.ipc_endpoint.clone(),
            mesh_listen_addr: self.mesh.mesh_addr(),
            mesh_tls: self.mesh.mesh_addr().is_some(),
            online_servers,
            total_servers,
            ssh_candidates,
            active_panes,
            pending_approvals,
            started_at: self.started_at,
            executable_path,
            build_mtime,
            incompatible_count: incompat.total_count(),
            ignore_incompatible: incompat.ignore_incompatible,
            instance_id: self.instance_id.clone(),
            current_revision: self.current_revision(),
            terminal_scrollback_lines: Some(self.terminal_scrollback_lines()),
        })
    }

    /// Readable lowercase canonical slug (`[a-z0-9._-]`) for this local server.
    /// Reflects persisted rename / adder-assigned canonical name, `config.node_name`,
    /// or the local machine's hostname slug. `self.node_id` remains the internal Mesh identity.
    pub(crate) fn local_server_slug(&self) -> String {
        self.mesh.local_server_slug()
    }

    /// Resolve the desired canonical slug to push to a remote server during Setup/Bootstrap.
    pub(crate) fn desired_slug_for_server(&self, server_id: &str) -> Option<String> {
        let srv = self.store.get_server(server_id).ok().flatten();
        let candidate = srv
            .as_ref()
            .and_then(|s| s.server_slug.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(server_id);
        let slug = tmate_domain::normalize_server_id(candidate);
        if slug.is_empty() || tmate_domain::is_reserved_server_name(&slug) {
            None
        } else {
            Some(slug)
        }
    }

    /// Resolve the human-readable `server_slug` for any `server_id` (local `node-*` / `"local"`
    /// -> `local_server_slug()`, remote -> matching `ServerRecord` slug).
    pub(crate) fn display_server_slug(&self, server_id: &str) -> String {
        let servers = self.store.list_servers().unwrap_or_default();
        let local_slug = self.local_server_slug();
        tmate_domain::format_display_server_id(server_id, &local_slug, &self.node_id, &servers)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_add_custom_server(
        &self,
        id: String,
        _display_name: String,
        hostname: String,
        user: Option<String>,
        port: Option<u16>,
        identity_file: Option<String>,
        default_workspace_root: Option<String>,
        verify_ssh: bool,
    ) -> ClientResponse {
        let raw_id = id.trim().to_string();
        let clean_id = tmate_domain::normalize_server_id(&raw_id);
        if clean_id.is_empty() {
            return ClientResponse::Error {
                code: "invalid_arg".into(),
                message: "server id must not be empty".into(),
            };
        }

        let servers_toml = self.config.config_dir.join("servers.toml");
        let existing_servers = self.store.list_servers().unwrap_or_default();
        let custom_file = load_custom_servers(&servers_toml).unwrap_or_default();

        if verify_ssh {
            // `tmated` runs per-user, so `dev@box:22` and `root@box:22` are distinct servers.
            // When an SSH user is omitted, resolve it to the local OS username so two implicit
            // entries (or one implicit + one matching explicit local user) still dedupe cleanly.
            let local_os_user = std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_default();
            let effective_user = |u: Option<&str>| -> String {
                u.map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| local_os_user.clone())
            };

            let target_host = hostname.trim().to_ascii_lowercase();
            let target_port = port.unwrap_or(22);
            let target_user = effective_user(user.as_deref());
            let local_slug = self.local_server_slug();
            if local_slug.eq_ignore_ascii_case(&clean_id) {
                return ClientResponse::Error {
                    code: "already_exists".into(),
                    message: format!("server already exists: {local_slug}"),
                };
            }
            for s in &existing_servers {
                let id_matches = s.id.eq_ignore_ascii_case(&clean_id)
                    || s.server_slug
                        .as_deref()
                        .is_some_and(|slug| slug.eq_ignore_ascii_case(&clean_id));
                let host_matches = s.id != "local"
                    && s.ssh.as_ref().is_some_and(|ssh| {
                        ssh.hostname.trim().eq_ignore_ascii_case(&target_host)
                            && ssh.port.unwrap_or(22) == target_port
                            && effective_user(ssh.user.as_deref()) == target_user
                    });
                if id_matches || host_matches {
                    let label = s
                        .server_slug
                        .as_deref()
                        .filter(|v| !v.is_empty())
                        .unwrap_or(&s.id);
                    return ClientResponse::Error {
                        code: "already_exists".into(),
                        message: format!(
                            "server already exists: {label} ({target_host}:{target_port})"
                        ),
                    };
                }
            }
            for entry in &custom_file.servers {
                let entry_id = tmate_domain::normalize_server_id(&entry.id);
                let host_matches = entry.hostname.trim().eq_ignore_ascii_case(&target_host)
                    && entry.port.unwrap_or(22) == target_port
                    && effective_user(entry.user.as_deref()) == target_user;
                if entry_id.eq_ignore_ascii_case(&clean_id) || host_matches {
                    return ClientResponse::Error {
                        code: "already_exists".into(),
                        message: format!(
                            "server already exists: {} ({target_host}:{target_port})",
                            entry.id
                        ),
                    };
                }
            }
        }

        let probed_caps = if verify_ssh {
            let probe_id = clean_id.clone();
            let probe_ssh = SshEndpoint {
                host_alias: raw_id.clone(),
                hostname: hostname.clone(),
                user: user.clone(),
                port,
                identity_file: identity_file.clone(),
                proxy_jump: None,
                extra: Default::default(),
            };
            let probe = tokio::task::spawn_blocking(move || {
                probe_remote_ssh_host(&probe_id, Some(&probe_ssh), 10)
            })
            .await;
            match probe {
                Ok(p) if p.reachable => {
                    let mut caps = tmate_domain::ServerCapabilities::default();
                    if let Some(os) = p.detected_os {
                        caps.os = os;
                    }
                    if let Some(arch) = p.detected_arch {
                        caps.arch = arch;
                    }
                    caps
                }
                Ok(p) => {
                    return ClientResponse::Error {
                        code: "ssh_verify_failed".into(),
                        message: p.detail,
                    };
                }
                Err(e) => {
                    return ClientResponse::Error {
                        code: "ssh_verify_failed".into(),
                        message: format!("ssh probe task failed: {e}"),
                    };
                }
            }
        } else {
            tmate_domain::ServerCapabilities::default()
        };

        // Hold the binding lock from the uniqueness check until the record is written, so a
        // concurrent Mesh rekey cannot claim the chosen id in between.
        let bindings = self.store.lock_server_bindings();
        // Enforce uniqueness against all other known servers (auto-suffix `-2`, `-3`, ...).
        let occupied: std::collections::HashSet<String> = self
            .store
            .list_servers()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.id != clean_id)
            .flat_map(|s| {
                let mut names = Vec::new();
                if let Some(slug) = s.server_slug.filter(|v| !v.is_empty()) {
                    names.push(slug);
                }
                if s.id != "local" && !s.id.starts_with("node-") {
                    names.push(s.id);
                }
                names
            })
            .chain(std::iter::once(self.local_server_slug()))
            .collect();
        let unique_id = tmate_domain::allocate_unique_server_name(
            &clean_id,
            occupied.iter().map(String::as_str),
        );

        let mut file = load_custom_servers(&servers_toml).unwrap_or_default();
        file.servers
            .retain(|s| tmate_domain::normalize_server_id(&s.id) != unique_id);
        let entry = CustomServerEntry {
            id: unique_id.clone(),
            display_name: unique_id.clone(),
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
            server_slug: Some(entry.id.clone()),
            server_slug_claimed: false,
            name_updated_at_ms: 0,
            display_name: entry.id.clone(),
            source: ServerSource::Custom,
            status: ServerStatus::NotInitialized,
            ssh: Some(SshEndpoint {
                host_alias: raw_id,
                hostname,
                user,
                port,
                identity_file,
                proxy_jump: None,
                extra: Default::default(),
            }),
            mesh_addr: None,
            daemon_version: None,
            default_workspace_root,
            capabilities: probed_caps,
            path_aliases: Vec::new(),
            local_venvs: Vec::new(),
            last_seen_at: None,
            is_local_alias: false,
            superseded: false,
            extra: Default::default(),
        };
        if let Err(e) = self.store.upsert_server(&rec) {
            return err_resp("storage", e);
        }
        drop(bindings);
        self.record_audit(
            "client",
            "server.add_custom",
            &rec.id,
            "Saved custom server to Teammate servers.toml",
        );
        self.emit_event(
            "server.added",
            &rec.id,
            format!("Added custom server {}", rec.id),
            serde_json::json!({ "source": "custom" }),
        );
        ClientResponse::Server(Box::new(rec))
    }

    /// Explicitly forget a server record (e.g. a stale self-identity Mesh peer ghost, or a
    /// no-longer-wanted custom/SSH-discovered entry). For a `Custom` record this also removes it
    /// Remove a server: best-effort shut down all Teammate processes & workspace state on the
    /// remote host (via SSH teardown when an SSH endpoint is known, or via Mesh `StopSession`
    /// fallback for pure Mesh peers), purge all local workspace/session records and counters for
    /// that server, and remove it from `servers.toml` if custom. `local` can never be removed.
    pub(crate) async fn handle_remove_server(&self, server_id: String) -> ClientResponse {
        if server_id == "local" {
            return ClientResponse::Error {
                code: "invalid_arg".into(),
                message: "the 'local' server cannot be removed".into(),
            };
        }
        let Some(srv) = self.resolve_server(&server_id) else {
            let label = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("server {label} not found"),
            };
        };
        let server_id = srv.id.clone();

        // Tombstone this peer immediately (before remote teardown) so any in-flight
        // `sync_all_peers()` or incoming `GossipPeers` during the remote daemon's 250ms exit
        // window cannot resurrect `server_id` or materialize its raw hostname alias.
        self.mesh
            .forget_peer(&server_id, srv.node_id.as_deref(), srv.mesh_addr.as_deref());

        // 1. Best-effort remote teardown:
        //    Priority A: Mesh `TeardownNode` (gracefully terminates all remote workspaces/runners,
        //                purges remote workspace/session DB state, and exits remote `tmated`).
        //    Priority B: SSH teardown fallback (when Mesh is unreachable or peer is an N-1 daemon
        //                without `TeardownNode`).
        //    Priority C: Mesh `StopSession` per running session (pure MeshPeer N-1 without SSH).
        let is_self_node = srv.node_id.as_deref() == Some(self.node_id.as_str());
        let mut remote_torn_down = false;
        let mut remote_note = String::new();

        if !is_self_node && let Some(peer_addr) = self.peer_mesh_addr(&server_id) {
            match tokio::time::timeout(
                std::time::Duration::from_secs(6),
                self.forward_request_to_peer(&peer_addr, ClientRequest::TeardownNode),
            )
            .await
            {
                Ok(ClientResponse::Ok { message }) => {
                    remote_torn_down = true;
                    remote_note = format!("mesh teardown ok ({message})");
                }
                Ok(ClientResponse::Error { message, .. }) => {
                    tracing::info!(
                        server_id = %server_id,
                        error = %message,
                        "mesh TeardownNode unsupported/failed, trying fallback"
                    );
                    remote_note = format!("mesh teardown failed ({message})");
                }
                Ok(_) => {
                    remote_note = "mesh teardown unexpected response".to_string();
                }
                Err(_) => {
                    remote_note = "mesh teardown timed out".to_string();
                }
            }
        }

        if !remote_torn_down && let Some(ssh) = srv.ssh.clone() {
            let sid = server_id.clone();
            match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::task::spawn_blocking(move || {
                    tmate_ssh_bootstrap::teardown_remote_server(&sid, &ssh, 8)
                }),
            )
            .await
            {
                Ok(Ok(Ok(_))) => {
                    remote_torn_down = true;
                    remote_note = "ssh fallback: remote processes stopped & state cleared".into();
                }
                Ok(Ok(Err(e))) => {
                    tracing::warn!(server_id = %server_id, error = %e, "remote SSH teardown skipped/failed");
                    remote_note = format!("ssh fallback skipped ({e})");
                }
                Ok(Err(e)) => remote_note = format!("ssh fallback task error ({e})"),
                Err(_) => remote_note = "ssh fallback timed out".to_string(),
            }
        }

        if !remote_torn_down
            && !is_self_node
            && let Some(peer_addr) = self.peer_mesh_addr(&server_id)
        {
            let mut stopped = 0usize;
            if let Ok(sessions) = self.store.list_panes() {
                for sess in sessions
                    .into_iter()
                    .filter(|s| s.server_id == server_id && s.status.is_live())
                {
                    if let Ok(ClientResponse::Pane(_) | ClientResponse::Ok { .. }) =
                        tokio::time::timeout(
                            std::time::Duration::from_secs(3),
                            self.forward_request_to_peer(
                                &peer_addr,
                                ClientRequest::StopPane { pane_id: sess.id },
                            ),
                        )
                        .await
                    {
                        stopped += 1;
                    }
                }
            }
            remote_note = format!("mesh N-1 fallback: stopped {stopped} remote pane(s)");
        }

        if remote_note.is_empty() {
            remote_note = "offline/unconfigured (local cleanup only)".to_string();
        }

        if srv.source == ServerSource::Custom {
            let servers_toml = self.config.config_dir.join("servers.toml");
            if let Ok(mut file) = load_custom_servers(&servers_toml) {
                file.servers.retain(|s| s.id != server_id);
                let _ = save_custom_servers(&servers_toml, &file);
            }
        }
        // The teardown awaits above may have let Mesh rebind `server_id` to another node or move
        // this node to another id; purge only the state that still belongs to the removed node.
        let bindings = self.store.lock_server_bindings();
        let (mut ws_deleted, mut panes_deleted) =
            match self.bound_server_key(&server_id, srv.node_id.as_deref()) {
                Some(key) => match self.store.purge_server_state(&key) {
                    Ok(counts) => counts,
                    Err(e) => return err_resp("storage", e),
                },
                None => (0, 0),
            };
        // Emit a durable `server_tombstone` causal event ONLY when the removed record has a
        // Mesh `node_id`. Records without a `node_id` (unbound ssh_config candidates, unjoined
        // custom entries, unpaired ghosts) stay local-only so they can never block or forget a
        // real paired peer that happens to share the same slug.
        let mut emitted_tombstone = false;
        let mut emit_server_tombstone = |sid: &str, nid: Option<&str>| {
            let Some(nid) = nid.map(str::trim).filter(|s| !s.is_empty()) else {
                return;
            };
            let tomb = tmate_domain::ServerTombstone {
                server_id: sid.to_string(),
                node_id: Some(nid.to_string()),
                extra: Default::default(),
            };
            if let Ok(json) = serde_json::to_string(&tomb)
                && self
                    .store
                    .append_local_causal_event(&self.node_id, "server_tombstone", sid, &json)
                    .is_ok()
            {
                emitted_tombstone = true;
            }
        };
        emit_server_tombstone(&server_id, srv.node_id.as_deref());
        // Also purge any duplicate sibling MeshPeer rows pointing to the same physical node
        // (e.g. an unlinked hostname alias like `jf-aifw2` alongside SSH alias `dvt02`).
        if let Ok(all_servers) = self.store.list_servers() {
            for dup in all_servers {
                if dup.id == "local" || dup.id == server_id || dup.source != ServerSource::MeshPeer
                {
                    continue;
                }
                if is_duplicate_mesh_sibling(&srv, &dup) {
                    self.mesh.forget_peer(
                        &dup.id,
                        dup.node_id.as_deref(),
                        dup.mesh_addr.as_deref(),
                    );
                    emit_server_tombstone(&dup.id, dup.node_id.as_deref());
                    if let Ok((w, p)) = self.store.purge_server_state(&dup.id) {
                        ws_deleted += w;
                        panes_deleted += p;
                    }
                }
            }
        }
        drop(bindings);
        // If this record corresponded to a host in `~/.ssh/config` (e.g. resetting a mis-bound
        // SSH host), restore the clean unbound SSH candidate entry (`NotInitialized`, no Mesh ID).
        if srv.ssh.is_some() && srv.source != ServerSource::Custom {
            let _ = self.sync_ssh_config_servers();
        }
        if emitted_tombstone {
            let mesh = self.mesh.clone();
            tokio::spawn(async move {
                let _ = mesh.sync_all_peers_force().await;
            });
        }
        let server_label = self.display_server_slug(&server_id);
        let summary = format!(
            "Removed server {server_label} (cleaned {ws_deleted} workspaces, {panes_deleted} panes; {remote_note})"
        );
        self.record_audit("client", "server.removed", &server_id, &summary);
        self.emit_event(
            "server.removed",
            &server_id,
            summary.clone(),
            serde_json::json!({
                "workspaces_deleted": ws_deleted,
                "panes_deleted": panes_deleted,
                "remote_note": remote_note,
            }),
        );
        ClientResponse::Ok { message: summary }
    }

    /// Gracefully tear down this daemon when requested by a peer removing this server:
    /// 1) Terminate all local `tmate-runner` processes and inline PTY hosts.
    /// 2) Remove runner descriptor files under `<data_dir>/runners`.
    /// 3) Purge all workspaces, panes, and hierarchy counters from SQLite.
    /// 4) Schedule `tmated` process exit shortly after replying `ClientResponse::Ok`.
    pub(crate) async fn handle_teardown_node(&self) -> ClientResponse {
        let mut stopped_runners = 0usize;
        if let Ok(panes) = self.store.list_panes() {
            for pane in panes {
                if let Some(endpoint) = pane.runner_socket.as_deref()
                    && tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        send_runner_request(endpoint, &RunnerRequest::Terminate),
                    )
                    .await
                    .is_ok()
                {
                    stopped_runners += 1;
                }
            }
        }

        // Remove any lingering runner descriptor files and sockets under <data_dir>/runners.
        let runners_dir = self.config.data_dir.join("runners");
        if runners_dir.exists() {
            let _ = std::fs::remove_dir_all(&runners_dir);
        }

        let (ws_deleted, panes_deleted) = self
            .store
            .purge_all_workspaces_and_panes()
            .unwrap_or((0, 0));

        let msg = format!(
            "stopped {} runner(s), purged {} workspaces & {} panes; exiting",
            stopped_runners, ws_deleted, panes_deleted
        );
        tracing::info!(%msg, "received TeardownNode; scheduling daemon exit");

        let ipc_path = self.config.ipc_endpoint.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            #[cfg(unix)]
            {
                let _ = std::fs::remove_file(&ipc_path);
            }
            let _ = ipc_path;
            std::process::exit(0);
        });

        ClientResponse::Ok { message: msg }
    }

    pub(crate) fn handle_set_server_aliases(
        &self,
        server_id: String,
        path_aliases: Vec<PathAlias>,
        local_venvs: Vec<LocalVenv>,
    ) -> ClientResponse {
        let bindings = self.store.lock_server_bindings();
        let Some(mut srv) = self.resolve_server(&server_id) else {
            let label = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("server {label} not found"),
            };
        };
        let server_id = srv.id.clone();
        srv.path_aliases = path_aliases.clone();
        srv.local_venvs = local_venvs.clone();
        if let Err(e) = self.store.upsert_server(&srv) {
            return err_resp("storage", e);
        }
        drop(bindings);
        // Mirror aliases into Teammate servers.toml if custom
        let servers_toml = self.config.config_dir.join("servers.toml");
        if let Ok(mut file) = load_custom_servers(&servers_toml)
            && let Some(entry) = file.servers.iter_mut().find(|s| s.id == server_id)
        {
            entry.path_aliases = path_aliases;
            entry.local_venvs = local_venvs;
            let _ = save_custom_servers(&servers_toml, &file);
        }
        self.emit_event(
            "server.aliases_updated",
            &server_id,
            format!("Updated server-local path aliases/venvs for {server_id}"),
            serde_json::json!({}),
        );
        ClientResponse::Server(Box::new(srv))
    }

    pub(crate) fn handle_probe_local(&self) -> ClientResponse {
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
        self.emit_event(
            "server.probed",
            "local",
            "Re-probed local server capabilities",
            serde_json::json!({}),
        );
        ClientResponse::Server(Box::new(local))
    }

    pub(crate) async fn handle_probe_remote_ssh(&self, server_id: String) -> ClientResponse {
        let ssh = self
            .store
            .get_server(&server_id)
            .ok()
            .flatten()
            .and_then(|s| s.ssh);
        let sid = server_id.clone();
        let probe =
            tokio::task::spawn_blocking(move || probe_remote_ssh_host(&sid, ssh.as_ref(), 6)).await;
        match probe {
            Ok(p) => {
                self.emit_event(
                    "server.ssh_probed",
                    &p.server_id,
                    p.detail.clone(),
                    serde_json::json!({
                        "reachable": p.reachable,
                        "os": p.detected_os,
                        "arch": p.detected_arch
                    }),
                );
                ClientResponse::RemoteSshProbe(RemoteSshProbeResult {
                    server_id: p.server_id,
                    ssh_target: p.ssh_target,
                    reachable: p.reachable,
                    detected_os: p.detected_os,
                    detected_arch: p.detected_arch,
                    hostname: p.hostname,
                    tmated_installed: p.tmated_installed,
                    tmate_installed: p.tmate_installed,
                    detail: p.detail,
                })
            }
            Err(e) => err_resp("ssh_probe_join", e),
        }
    }

    /// Return a peer-reachable `ip:port` for this daemon's Mesh listener.
    /// When bound to `0.0.0.0` (or loopback outside sandbox), probes the host's primary outbound
    /// LAN IPv4 via a non-sending UDP socket so remote servers can connect back.
    pub(crate) fn advertise_mesh_addr(&self) -> String {
        let raw = self
            .mesh
            .mesh_addr()
            .unwrap_or_else(|| self.config.mesh_listen_addr.clone());
        if self.config.sandbox_mode {
            return raw;
        }
        if let Ok(sock_addr) = raw.parse::<std::net::SocketAddr>()
            && (sock_addr.ip().is_unspecified() || sock_addr.ip().is_loopback())
            && let Some(lan_ip) = detect_primary_lan_ipv4()
        {
            return format!("{lan_ip}:{}", sock_addr.port());
        }
        raw
    }

    pub(crate) async fn handle_push_local_bootstrap(&self, server_id: String) -> ClientResponse {
        let ssh = self
            .store
            .get_server(&server_id)
            .ok()
            .flatten()
            .and_then(|s| s.ssh);
        let token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let peer_addr = self.advertise_mesh_addr();
        let plan = build_github_release_plan(
            &server_id,
            ssh.as_ref(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            "local-dev",
            &peer_addr,
            &token,
        );

        let local_bins = find_local_server_binaries();
        if local_bins.is_empty() {
            return err_resp(
                "missing_binaries",
                "Could not locate local tmated / tmate-runner / tmate binaries to push.",
            );
        }

        let peer_addr_clone = peer_addr.clone();
        let token_clone = token.clone();
        let res = tokio::task::spawn_blocking(move || {
            execute_remote_local_binary_bootstrap(
                ssh.as_ref(),
                plan,
                &local_bins,
                &peer_addr_clone,
                &token_clone,
                15,
            )
        })
        .await;

        match res {
            Ok(outcome) => {
                if outcome.succeeded {
                    let _ = self.sync_mesh_and_refresh_caches().await;
                }
                self.record_audit(
                    "client",
                    "server.bootstrap_local_scp",
                    &outcome.plan.server_id,
                    if outcome.succeeded {
                        "succeeded"
                    } else {
                        "failed"
                    },
                );
                ClientResponse::BootstrapOutcome(RemoteBootstrapOutcome {
                    succeeded: outcome.succeeded,
                    fallback_required: outcome.fallback_required,
                    stdout: outcome.stdout,
                    stderr: outcome.stderr,
                    plan: BootstrapPlanSummary {
                        server_id: outcome.plan.server_id,
                        target_os: outcome.plan.target_os,
                        target_arch: outcome.plan.target_arch,
                        release_tag: outcome.plan.release_tag,
                        archive_url: outcome.plan.archive_url,
                        checksums_url: outcome.plan.checksums_url,
                        auto_ssh_command: outcome.plan.auto_ssh_command,
                        manual_desktop_scp_commands: outcome.plan.manual_desktop_scp_commands,
                        manual_direct_commands: outcome.plan.manual_direct_commands,
                    },
                    executed_by: Some(self.mesh.local_server_slug()),
                    artifact_source: Some("local_binaries".to_string()),
                })
            }
            Err(e) => err_resp("bootstrap_join", e),
        }
    }

    /// Record a peer that successfully reached `target_server_id` during delegated bootstrap
    /// so subsequent attempts try it first without wasting seconds on unreachable peers.
    pub(crate) fn record_preferred_delegate_peer(&self, target_server_id: &str, peer_slug: &str) {
        let mut map = self
            .preferred_delegate_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(target_server_id.to_string(), peer_slug.to_string());
        map.insert("*".to_string(), peer_slug.to_string());
        drop(map);
        self.demoted_delegate_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(peer_slug);
    }

    /// Demote a delegate peer that timed out (at TCP probe, delivery, or response stage) so
    /// retries within the next 10 minutes try healthier peers first.
    pub(crate) fn record_demoted_delegate_peer(&self, peer_slug: &str) {
        let until = std::time::Instant::now() + DELEGATE_PEER_DEMOTION_TTL;
        self.demoted_delegate_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(peer_slug.to_string(), until);
        self.preferred_delegate_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, v| v != peer_slug);
    }

    /// Find online, non-isolated Epoch-1 Mesh peers matching `(target_os, target_arch)`
    /// (excluding `"local"` and the target server itself), prioritizing:
    /// 0. Last peer that successfully reached `target_server_id`
    /// 1. Peer sharing the same host IP/hostname as `target_server_id`'s SSH endpoint
    /// 2. Most recently successful delegate peer overall
    /// 3. Remaining peers ordered by most recently seen
    pub(crate) fn find_same_platform_epoch1_peers(
        &self,
        target_server_id: &str,
        target_os: &str,
        target_arch: &str,
    ) -> Vec<(String, String)> {
        self.find_same_platform_epoch1_peers_with(target_server_id, target_os, target_arch, None)
    }

    /// Like [`Self::find_same_platform_epoch1_peers`], additionally keeping only peers that
    /// advertise `required_capability` in their L3 `mesh_capabilities` (when given).
    pub(crate) fn find_same_platform_epoch1_peers_with(
        &self,
        target_server_id: &str,
        target_os: &str,
        target_arch: &str,
        required_capability: Option<&str>,
    ) -> Vec<(String, String)> {
        self.find_same_platform_epoch1_delegates(
            target_server_id,
            target_os,
            target_arch,
            required_capability,
        )
        .into_iter()
        .map(|(slug, addr, _)| (slug, addr))
        .collect()
    }

    /// Like [`Self::find_same_platform_epoch1_peers_with`], also returning each candidate's
    /// recorded NodeId so delegation can be pinned to (and capability-proven by) that node.
    pub(crate) fn find_same_platform_epoch1_delegates(
        &self,
        target_server_id: &str,
        target_os: &str,
        target_arch: &str,
        required_capability: Option<&str>,
    ) -> Vec<(String, String, Option<String>)> {
        if target_os.is_empty()
            || target_os == "unknown"
            || target_arch.is_empty()
            || target_arch == "unknown"
        {
            return Vec::new();
        }
        let Ok(servers) = self.store.list_servers() else {
            return Vec::new();
        };
        let target_ssh_host = servers
            .iter()
            .find(|s| s.id == target_server_id)
            .and_then(|s| s.ssh.as_ref())
            .map(|e| e.hostname.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty());
        let (pref_for_target, pref_global) = {
            let map = self
                .preferred_delegate_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (map.get(target_server_id).cloned(), map.get("*").cloned())
        };
        let demoted: std::collections::HashSet<String> = {
            let now = std::time::Instant::now();
            let mut map = self
                .demoted_delegate_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.retain(|_, expires_at| *expires_at > now);
            map.keys().cloned().collect()
        };
        let isolated = Self::isolated_server_ids_from(&servers);
        let local_slug = self.mesh.local_server_slug();
        #[allow(clippy::type_complexity)]
        let mut candidates: Vec<(
            u8,
            Option<chrono::DateTime<chrono::Utc>>,
            String,
            String,
            Option<String>,
        )> = servers
            .into_iter()
            .filter(|s| {
                s.id != "local"
                    && s.id != local_slug
                    && s.id != target_server_id
                    && s.status == ServerStatus::Online
                    && !self.is_server_isolated_in(&isolated, &s.id, s.node_id.as_deref())
                    && !self.mesh.is_peer_foreign(
                        &s.id,
                        s.node_id.as_deref(),
                        s.mesh_addr.as_deref(),
                    )
                    && s.capabilities.os.eq_ignore_ascii_case(target_os)
                    && s.capabilities.arch.eq_ignore_ascii_case(target_arch)
                    && required_capability.is_none_or(|c| s.capabilities.has_mesh_capability(c))
            })
            .filter_map(|s| {
                let addr = s.mesh_addr.filter(|a| !a.trim().is_empty())?;
                let mesh_host = addr.rsplit_once(':').map(|(h, _)| {
                    h.trim_matches(|c| c == '[' || c == ']')
                        .to_ascii_lowercase()
                });
                let ssh_host = s
                    .ssh
                    .as_ref()
                    .map(|e| e.hostname.trim().to_ascii_lowercase());
                let same_host = target_ssh_host.as_deref().is_some_and(|th| {
                    mesh_host.as_deref() == Some(th) || ssh_host.as_deref() == Some(th)
                });
                let rank = if demoted.contains(&s.id) {
                    4
                } else if pref_for_target.as_deref() == Some(s.id.as_str()) {
                    0
                } else if same_host {
                    1
                } else if pref_global.as_deref() == Some(s.id.as_str()) {
                    2
                } else {
                    3
                };
                let node_id = s.node_id.filter(|n| !n.trim().is_empty());
                Some((rank, s.last_seen_at, s.id, addr, node_id))
            })
            .collect();
        candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        candidates
            .into_iter()
            .map(|(_, _, slug, addr, node_id)| (slug, addr, node_id))
            .collect()
    }

    /// **Option A (Primary Path)**: Delegate `ExecuteRemoteBootstrap` over Mesh L3
    /// (`MeshFrame::ForwardRequest`) to an online same-platform Epoch-1 peer so it pushes
    /// its own local binaries over its own SSH credentials directly to the target.
    pub(crate) async fn try_delegate_bootstrap_to_peer(
        &self,
        peer_slug: &str,
        peer_mesh_addr: &str,
        peer_node_id: Option<&str>,
        required_capability: Option<&str>,
        req: ClientRequest,
    ) -> Result<RemoteBootstrapOutcome, DelegateBootstrapError> {
        self.try_delegate_bootstrap_to_peer_with_timeouts(
            peer_slug,
            peer_mesh_addr,
            peer_node_id,
            required_capability,
            req,
            DELEGATE_TCP_PROBE_TIMEOUT,
            DELEGATE_DELIVER_TIMEOUT,
            DELEGATE_BOOTSTRAP_TIMEOUT,
        )
        .await
    }

    /// With `required_capability`, the request is only written on a fresh stream pinned to
    /// `peer_node_id` whose own `HelloAck` advertises it; without proof nothing is sent and
    /// nothing is re-dialed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn try_delegate_bootstrap_to_peer_with_timeouts(
        &self,
        peer_slug: &str,
        peer_mesh_addr: &str,
        peer_node_id: Option<&str>,
        required_capability: Option<&str>,
        req: ClientRequest,
        tcp_probe_timeout: std::time::Duration,
        deliver_timeout: std::time::Duration,
        response_timeout: std::time::Duration,
    ) -> Result<RemoteBootstrapOutcome, DelegateBootstrapError> {
        // Fast TCP reachability pre-check so an unreachable Mesh peer never stalls for 120+s.
        match tokio::time::timeout(
            tcp_probe_timeout,
            tokio::net::TcpStream::connect(peer_mesh_addr),
        )
        .await
        {
            Ok(Ok(_stream)) => {}
            Ok(Err(e)) => {
                return Err(DelegateBootstrapError::Retryable(format!(
                    "peer `{peer_slug}` ({peer_mesh_addr}) unreachable for delegation: {e}"
                )));
            }
            Err(_) => {
                self.record_demoted_delegate_peer(peer_slug);
                return Err(DelegateBootstrapError::Retryable(format!(
                    "peer `{peer_slug}` ({peer_mesh_addr}) timed out after {}s during delegation reachability probe",
                    tcp_probe_timeout.as_secs()
                )));
            }
        }
        let peer_node_id = peer_node_id.map(str::trim).filter(|n| !n.is_empty());
        let frame = MeshFrame::ForwardRequest {
            origin_node_id: self.node_id.clone(),
            request: Box::new(req),
        };
        let delivered = match required_capability {
            // The capability proof and the request share one fresh, NodeId-pinned stream, so
            // a rollback or redial between them can never reach an unproven process.
            Some(cap) => {
                let Some(nid) = peer_node_id else {
                    return Err(DelegateBootstrapError::Retryable(format!(
                        "peer `{peer_slug}` has no known NodeId to prove `{cap}`; not delegating"
                    )));
                };
                self.mesh
                    .send_frame_phased_with_live_capability(
                        peer_mesh_addr,
                        nid,
                        cap,
                        &frame,
                        deliver_timeout,
                        response_timeout,
                    )
                    .await
            }
            None => {
                self.mesh
                    .send_frame_phased_to_node(
                        peer_mesh_addr,
                        peer_node_id,
                        &frame,
                        deliver_timeout,
                        response_timeout,
                    )
                    .await
            }
        };
        let send_res = match delivered {
            Ok(reply) => Ok(reply),
            Err(tmate_mesh_sync::PhasedFrameError::DeliveryTimedOut) => {
                self.record_demoted_delegate_peer(peer_slug);
                return Err(DelegateBootstrapError::Retryable(format!(
                    "peer `{peer_slug}` ({peer_mesh_addr}) timed out after {}s before accepting delegated bootstrap request",
                    deliver_timeout.as_secs()
                )));
            }
            Err(tmate_mesh_sync::PhasedFrameError::ResponseTimedOut) => {
                self.record_demoted_delegate_peer(peer_slug);
                return Err(DelegateBootstrapError::AcceptedTimedOut(format!(
                    "delegated bootstrap accepted by peer `{peer_slug}` timed out after {}s; remote installation may still be in progress — check target status before retrying",
                    response_timeout.as_secs()
                )));
            }
            Err(tmate_mesh_sync::PhasedFrameError::ResponseFailed(e)) => {
                self.record_demoted_delegate_peer(peer_slug);
                return Err(DelegateBootstrapError::AcceptedTimedOut(format!(
                    "connection to delegated peer `{peer_slug}` dropped after request was delivered ({e}); remote installation may still be in progress — check target status before retrying"
                )));
            }
            Err(tmate_mesh_sync::PhasedFrameError::Other(e)) => Err(e),
        };
        match send_res {
            Ok(MeshFrame::ForwardResponse { response }) => match *response {
                ClientResponse::BootstrapOutcome(mut outcome) if outcome.succeeded => {
                    if outcome.executed_by.is_none() {
                        outcome.executed_by = Some(peer_slug.to_string());
                    }
                    outcome.artifact_source = Some("delegated_peer".to_string());
                    Ok(outcome)
                }
                ClientResponse::BootstrapOutcome(outcome) => {
                    Err(DelegateBootstrapError::Retryable(format!(
                        "delegated peer `{peer_slug}` SSH bootstrap failed: {}",
                        outcome.stderr.trim()
                    )))
                }
                ClientResponse::Error { code, message } => Err(DelegateBootstrapError::Retryable(
                    format!("delegated peer `{peer_slug}` returned error ({code}): {message}"),
                )),
                other => Err(DelegateBootstrapError::Retryable(format!(
                    "delegated peer `{peer_slug}` returned unexpected response: {other:?}"
                ))),
            },
            Ok(MeshFrame::Unsupported { message }) => Err(DelegateBootstrapError::Retryable(
                format!("peer `{peer_slug}` does not support delegated bootstrap: {message}"),
            )),
            Ok(MeshFrame::Reject { reason }) => Err(DelegateBootstrapError::Retryable(format!(
                "peer `{peer_slug}` rejected delegation: {reason}"
            ))),
            Ok(other) => Err(DelegateBootstrapError::Retryable(format!(
                "peer `{peer_slug}` returned unexpected Mesh frame: {other:?}"
            ))),
            Err(e) => Err(DelegateBootstrapError::Retryable(format!(
                "peer `{peer_slug}` ({peer_mesh_addr}) unreachable: {e}"
            ))),
        }
    }

    /// **Option A (Fallback Path)**: Pull verified target-platform binaries from a paired
    /// Epoch-1 Mesh peer over L0 `ListArtifacts` + chunked `FetchArtifactChunk`, verify
    /// SHA-256 on every file, and persist into `<data_dir>/artifacts/<ver>/<os>-<arch>/`.
    pub(crate) fn emit_bootstrap_progress(
        &self,
        server_id: &str,
        stage: &str,
        peer: Option<&str>,
        fetched_bytes: Option<u64>,
        total_bytes: Option<u64>,
    ) {
        let summary = match (stage, peer, fetched_bytes, total_bytes) {
            ("delegating", Some(p), _, _) => format!("Delegating update to {p}"),
            ("fetching", Some(p), Some(fetched), Some(total)) if total > 0 => {
                format!(
                    "Fetching artifacts from {p} ({:.1}/{:.1} MiB)",
                    fetched as f64 / (1024.0 * 1024.0),
                    total as f64 / (1024.0 * 1024.0)
                )
            }
            ("fetching", Some(p), _, _) => format!("Fetching artifacts from {p}"),
            ("installing", _, _, _) => "Installing via SSH".to_string(),
            ("starting", _, _, _) => "Waiting for startup".to_string(),
            _ => format!("Updating ({stage})"),
        };
        self.emit_event(
            "server.bootstrap.progress",
            server_id,
            summary,
            serde_json::json!({
                "stage": stage,
                "peer": peer,
                "fetched_bytes": fetched_bytes,
                "total_bytes": total_bytes,
            }),
        );
    }

    async fn run_scp_bootstrap_with_progress(
        &self,
        ssh: Option<tmate_domain::SshEndpoint>,
        plan: tmate_ssh_bootstrap::ReleaseBootstrapPlan,
        bin_paths: Vec<PathBuf>,
        join_targets: (String, String, Option<(String, String)>),
        timeout_secs: u64,
    ) -> Result<tmate_ssh_bootstrap::RemoteBootstrapExecution, tokio::task::JoinError> {
        let server_id = plan.server_id.clone();
        let (peer_addr, token, extra_join) = join_targets;
        let (stage_tx, mut stage_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let mut handle = tokio::task::spawn_blocking(move || {
            let extra_ref = extra_join.as_ref().map(|(a, t)| (a.as_str(), t.as_str()));
            tmate_ssh_bootstrap::execute_remote_local_binary_bootstrap_with_options(
                ssh.as_ref(),
                plan,
                &bin_paths,
                &peer_addr,
                &token,
                extra_ref,
                timeout_secs,
                |stage| {
                    let _ = stage_tx.send(stage);
                },
            )
        });
        loop {
            tokio::select! {
                Some(stage) = stage_rx.recv() => {
                    self.emit_bootstrap_progress(&server_id, stage, None, None, None);
                }
                res = &mut handle => {
                    while let Ok(stage) = stage_rx.try_recv() {
                        self.emit_bootstrap_progress(&server_id, stage, None, None, None);
                    }
                    return res;
                }
            }
        }
    }

    pub(crate) async fn fetch_artifact_bundle_from_peer(
        &self,
        peer_slug: &str,
        peer_mesh_addr: &str,
        version: &str,
        target_os: &str,
        target_arch: &str,
        progress_server_id: Option<&str>,
    ) -> Result<crate::artifacts::LocalArtifactBundle, String> {
        let nonce = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let req_id = format!("l0-art-{nonce}");
        let list_req = MeshFrame::ListArtifacts {
            request_id: req_id.clone(),
            version: Some(version.to_string()),
            os: Some(target_os.to_string()),
            arch: Some(target_arch.to_string()),
        };
        let list_res = match tokio::time::timeout(
            L0_LIST_ARTIFACTS_TIMEOUT,
            self.mesh.send_frame(peer_mesh_addr, &list_req),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                return Err(format!(
                    "L0 ListArtifacts to `{peer_slug}` timed out after {}s",
                    L0_LIST_ARTIFACTS_TIMEOUT.as_secs()
                ));
            }
        };
        let mut manifests = match list_res {
            Ok(MeshFrame::ListArtifactsAck {
                accepted: true,
                manifests,
                ..
            }) => manifests,
            Ok(MeshFrame::ListArtifactsAck {
                accepted: false,
                error,
                ..
            }) => {
                return Err(format!(
                    "peer `{peer_slug}` rejected ListArtifacts: {}",
                    error.unwrap_or_else(|| "unknown error".to_string())
                ));
            }
            Ok(other) => {
                return Err(format!(
                    "peer `{peer_slug}` unexpected ListArtifacts reply: {other:?}"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "ListArtifacts to `{peer_slug}` ({peer_mesh_addr}) failed: {e}"
                ));
            }
        };

        // If exact version wasn't found, allow any Epoch-1 running/cached manifest for the same os/arch.
        if manifests.is_empty() {
            let fallback_list = MeshFrame::ListArtifacts {
                request_id: format!("l0-art-any-{nonce}"),
                version: None,
                os: Some(target_os.to_string()),
                arch: Some(target_arch.to_string()),
            };
            if let Ok(MeshFrame::ListArtifactsAck {
                accepted: true,
                manifests: any_manifests,
                ..
            }) = self.mesh.send_frame(peer_mesh_addr, &fallback_list).await
            {
                manifests = any_manifests;
            }
        }

        let required = crate::artifacts::required_server_binary_names(target_os);
        let chosen = manifests
            .into_iter()
            .find(|m| {
                m.os.eq_ignore_ascii_case(target_os)
                    && m.arch.eq_ignore_ascii_case(target_arch)
                    && required
                        .iter()
                        .all(|req| m.files.iter().any(|f| f.name == *req))
            })
            .ok_or_else(|| {
                format!(
                    "peer `{peer_slug}` has no complete artifact manifest for {target_os}/{target_arch}"
                )
            })?;
        crate::artifacts::validate_artifact_manifest_for_cache(&chosen, target_os, target_arch)?;

        let tmp_dir =
            std::env::temp_dir().join(format!("tmate-peer-fetch-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&tmp_dir)
            .map_err(|e| format!("create temp dir {}: {e}", tmp_dir.display()))?;

        let bundle_total_bytes: u64 = required
            .iter()
            .filter_map(|name| {
                chosen
                    .files
                    .iter()
                    .find(|f| f.name == *name)
                    .map(|f| f.size)
            })
            .sum();
        let mut bundle_fetched_bytes: u64 = 0;
        let mut last_progress_bytes: u64 = 0;
        let mut last_progress_at = std::time::Instant::now();
        if let Some(sid) = progress_server_id {
            self.emit_bootstrap_progress(
                sid,
                "fetching",
                Some(peer_slug),
                Some(0),
                Some(bundle_total_bytes),
            );
        }

        let mut fetched_files: Vec<(String, PathBuf, String)> = Vec::with_capacity(required.len());
        let fetch_res: Result<(), String> = async {
            for bin_name in required {
                let file_meta = chosen
                    .files
                    .iter()
                    .find(|f| f.name == bin_name)
                    .ok_or_else(|| format!("manifest missing `{bin_name}`"))?;
                let dst_path = tmp_dir.join(bin_name);
                let mut out_file = std::fs::File::create(&dst_path)
                    .map_err(|e| format!("create temp file {}: {e}", dst_path.display()))?;
                let mut offset: u64 = 0;
                let mut total_size: u64 = file_meta.size;
                let mut expected_sha = file_meta.sha256.clone();

                loop {
                    let chunk_req = MeshFrame::FetchArtifactChunk {
                        request_id: format!("l0-chunk-{bin_name}-{offset}"),
                        manifest_id: chosen.manifest_id.clone(),
                        file_name: bin_name.to_string(),
                        offset,
                        max_len: crate::artifacts::DEFAULT_ARTIFACT_CHUNK_LEN,
                    };
                    match self.mesh.send_frame(peer_mesh_addr, &chunk_req).await {
                        Ok(MeshFrame::FetchArtifactChunkAck {
                            error: None,
                            offset: ack_off,
                            total_size: ack_total,
                            sha256: ack_sha,
                            data,
                            eof,
                            ..
                        }) => {
                            if ack_off != offset {
                                return Err(format!(
                                    "offset mismatch for `{bin_name}` from `{peer_slug}`: expected {offset}, got {ack_off}"
                                ));
                            }
                            if ack_total > 0 {
                                total_size = ack_total;
                            }
                            if !ack_sha.is_empty() {
                                expected_sha = ack_sha;
                            }
                            if !data.is_empty() {
                                use std::io::Write;
                                out_file.write_all(&data).map_err(|e| {
                                    format!("write temp `{bin_name}`: {e}")
                                })?;
                                offset += data.len() as u64;
                                bundle_fetched_bytes += data.len() as u64;
                                if let Some(sid) = progress_server_id
                                    && (bundle_fetched_bytes.saturating_sub(last_progress_bytes)
                                        >= 1024 * 1024
                                        || last_progress_at.elapsed()
                                            >= std::time::Duration::from_millis(250)
                                        || bundle_fetched_bytes >= bundle_total_bytes)
                                {
                                    last_progress_bytes = bundle_fetched_bytes;
                                    last_progress_at = std::time::Instant::now();
                                    self.emit_bootstrap_progress(
                                        sid,
                                        "fetching",
                                        Some(peer_slug),
                                        Some(bundle_fetched_bytes),
                                        Some(bundle_total_bytes),
                                    );
                                }
                            }
                            if eof || offset >= total_size {
                                break;
                            }
                            if data.is_empty() {
                                return Err(format!(
                                    "stalled FetchArtifactChunk for `{bin_name}` from `{peer_slug}` at offset {offset}/{total_size}"
                                ));
                            }
                        }
                        Ok(MeshFrame::FetchArtifactChunkAck {
                            error: Some(err), ..
                        }) => {
                            return Err(format!(
                                "peer `{peer_slug}` FetchArtifactChunk `{bin_name}` failed: {err}"
                            ));
                        }
                        Ok(other) => {
                            return Err(format!(
                                "peer `{peer_slug}` unexpected FetchArtifactChunk reply: {other:?}"
                            ));
                        }
                        Err(e) => {
                            return Err(format!(
                                "FetchArtifactChunk `{bin_name}` from `{peer_slug}` failed: {e}"
                            ));
                        }
                    }
                }
                drop(out_file);
                if offset != total_size {
                    return Err(format!(
                        "short read for `{bin_name}` from `{peer_slug}`: got {offset}, expected {total_size}"
                    ));
                }
                fetched_files.push((bin_name.to_string(), dst_path, expected_sha));
            }
            Ok(())
        }
        .await;

        let persist_res = match fetch_res {
            Ok(()) => {
                let data_dir = self.config.data_dir.clone();
                let chosen_version = chosen.version.clone();
                let os_owned = target_os.to_string();
                let arch_owned = target_arch.to_string();
                tokio::task::spawn_blocking(move || {
                    crate::artifacts::persist_verified_artifact_bundle(
                        &data_dir,
                        &chosen_version,
                        &os_owned,
                        &arch_owned,
                        &fetched_files,
                    )
                })
                .await
                .unwrap_or_else(|e| Err(format!("persist artifact bundle task failed: {e}")))
            }
            Err(e) => Err(e),
        };
        let _ = std::fs::remove_dir_all(&tmp_dir);
        persist_res
    }

    pub(crate) async fn handle_execute_remote_bootstrap(
        &self,
        args: ExecuteRemoteBootstrapArgs,
    ) -> ClientResponse {
        let ExecuteRemoteBootstrapArgs {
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
        } = args;
        let total_started = std::time::Instant::now();
        let srv_record = self.store.get_server(&server_id).ok().flatten();
        let expected_node_id = expected_node_id.filter(|n| !n.trim().is_empty());
        let record_node_id = srv_record
            .as_ref()
            .and_then(|s| s.node_id.clone())
            .filter(|n| !n.trim().is_empty());
        // A pinned request fails closed: a missing record or one without that exact NodeId
        // (e.g. re-added as SSH-only) must never lend us its unverified SSH endpoint.
        if let Some(expected) = &expected_node_id
            && record_node_id.as_ref() != Some(expected)
        {
            let now = record_node_id.as_deref().unwrap_or("unidentified");
            return ClientResponse::Error {
                code: crate::handlers::updates::ERR_PEER_IDENTITY_MISMATCH.to_string(),
                message: format!(
                    "'{server_id}' is now {now}, not the requested node {expected}; refusing to push binaries to another node"
                ),
            };
        }
        // Mesh pushes are only ever pinned to a known NodeId, never re-resolved by address.
        let pinned_node_id = expected_node_id.clone().or(record_node_id);
        // An executor (`delegated`) rejects immediately; an initiator may still delegate to a
        // peer that holds its own trusted endpoint, but never runs local SSH against it.
        let (ssh, pinned_ssh_missing) = match bootstrap_ssh_endpoint(
            &server_id,
            expected_node_id.as_deref(),
            srv_record.as_ref().and_then(|s| s.ssh.clone()),
            target_host.as_deref(),
            target_user.as_deref(),
            target_port,
        ) {
            Ok(ssh) => (ssh, None),
            Err(resp) if !delegated => (None, Some(resp)),
            Err(resp) => return *resp,
        };
        let prev_ver = srv_record.as_ref().and_then(|s| s.daemon_version.clone());
        let existing_mesh_peer = self.peer_mesh_addr(&server_id);
        let mesh_push_target = existing_mesh_peer.clone().zip(pinned_node_id);
        let local_token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let local_peer_addr = self.advertise_mesh_addr();
        // When executing a delegated bootstrap on behalf of an initiator, have the target join
        // the initiator directly with the initiator's own one-time token (no transitive trust),
        // and best-effort also join this executor with our own token.
        let (peer_addr, token, extra_join) = match (
            delegated,
            initiator_mesh_addr.filter(|s| !s.trim().is_empty()),
            initiator_join_token.filter(|s| !s.trim().is_empty()),
        ) {
            (true, Some(init_addr), Some(init_tok)) => {
                (init_addr, init_tok, Some((local_peer_addr, local_token)))
            }
            _ => (local_peer_addr, local_token, None),
        };
        let explicit_version_pin = release_tag
            .as_deref()
            .is_some_and(|t| !t.is_empty() && t != "latest");
        // Never default to `"latest"` (which may resolve to a pre-Epoch-1 release like v0.2.4
        // and silently reinstall the same incompatible binary onto a Foreign peer). Pin to the
        // local daemon's own SemVer tag when no explicit release tag is provided.
        let tag = resolve_bootstrap_release_tag(release_tag.clone(), env!("CARGO_PKG_VERSION"));
        // For local artifact cache lookup, match the exact normalized `DAEMON_VERSION` (including
        // `+hash` on dev builds) unless an explicit release tag was requested, so a stale
        // `0.4.0+OLD` cache never shadows a newer build.
        let cache_version = if explicit_version_pin {
            tag.clone()
        } else {
            crate::artifacts::normalize_version_tag(DAEMON_VERSION)
        };
        let local_bins = find_local_server_binaries();
        let is_foreign_peer = srv_record
            .as_ref()
            .is_some_and(|s| s.status == ServerStatus::Foreign)
            || self.mesh.is_peer_foreign(
                &server_id,
                srv_record.as_ref().and_then(|s| s.node_id.as_deref()),
                existing_mesh_peer.as_deref(),
            );

        // Fast-fail missing GitHub release tags (404) BEFORE opening any SSH connection
        // when the target platform is already known to require a cross-platform release download.
        let known_os = srv_record
            .as_ref()
            .map(|s| s.capabilities.os.as_str())
            .filter(|s| !s.is_empty() && *s != "unknown")
            .unwrap_or(target_os.as_str())
            .to_string();
        let known_arch = srv_record
            .as_ref()
            .map(|s| s.capabilities.arch.as_str())
            .filter(|s| !s.is_empty() && *s != "unknown")
            .unwrap_or(target_arch.as_str())
            .to_string();

        // Option A (Primary Path): when this node is the initiator (`!delegated`) and target
        // OS/arch differs from local host (cross-platform Foreign update), prefer delegating to
        // an online same-platform Epoch-1 Mesh peer to push directly over its own SSH.
        let required_delegate_cap = delegation_required_capability(expected_node_id.as_deref());
        let candidate_peers = if !delegated {
            // A pinned request may only be delegated to executors that enforce the pin
            // themselves; N-1 peers would silently ignore `expected_node_id`.
            self.find_same_platform_epoch1_delegates(
                &server_id,
                &known_os,
                &known_arch,
                required_delegate_cap,
            )
        } else {
            Vec::new()
        };
        let mut delegation_failures: Vec<(String, String)> = Vec::new();
        let mut peer_fetch_failures: Vec<(String, String)> = Vec::new();
        let mut early_outcome: Option<(
            &'static str,
            tmate_ssh_bootstrap::RemoteBootstrapExecution,
        )> = None;
        let is_cross_platform = !known_os.eq_ignore_ascii_case(std::env::consts::OS)
            || !known_arch.eq_ignore_ascii_case(std::env::consts::ARCH);
        if !delegated && is_cross_platform && !candidate_peers.is_empty() {
            for (peer_slug, peer_mesh_addr, peer_node_id) in &candidate_peers {
                tracing::info!(
                    server_id = %server_id,
                    peer_slug = %peer_slug,
                    peer_mesh_addr = %peer_mesh_addr,
                    known_os = %known_os,
                    known_arch = %known_arch,
                    "attempting delegated SSH bootstrap via same-platform Epoch-1 peer"
                );
                self.emit_bootstrap_progress(&server_id, "delegating", Some(peer_slug), None, None);
                let delegated_token = self
                    .mesh
                    .create_join_token_for(self.desired_slug_for_server(&server_id));
                let delegated_req = delegated_bootstrap_request(
                    &server_id,
                    &known_os,
                    &known_arch,
                    release_tag.clone(),
                    ssh.as_ref(),
                    peer_addr.clone(),
                    delegated_token,
                    expected_node_id.clone(),
                );
                match self
                    .try_delegate_bootstrap_to_peer(
                        peer_slug,
                        peer_mesh_addr,
                        peer_node_id.as_deref(),
                        required_delegate_cap,
                        delegated_req,
                    )
                    .await
                {
                    Ok(delegated_outcome) => {
                        self.record_preferred_delegate_peer(&server_id, peer_slug);
                        let _ = self.sync_mesh_and_refresh_caches().await;
                        self.record_audit(
                            "client",
                            "server.bootstrap_delegated_peer",
                            &server_id,
                            &format!("succeeded via {peer_slug}"),
                        );
                        self.emit_event(
                            "server.bootstrap",
                            &server_id,
                            format!("Updated {server_id} via {peer_slug}"),
                            serde_json::json!({
                                "succeeded": true,
                                "executed_by": peer_slug,
                                "artifact_source": "delegated_peer",
                            }),
                        );
                        return ClientResponse::BootstrapOutcome(delegated_outcome);
                    }
                    Err(err) => {
                        // Stop the fallback chain if (a) the peer already accepted the request and
                        // timed out (avoid launching a concurrent installer against the same target)
                        // or (b) binaries were already installed and remote `tmated` failed to start.
                        if let Some(summary) =
                            should_abort_fallback_after_delegation_error(&server_id, &err)
                        {
                            if matches!(err, DelegateBootstrapError::Retryable(_)) {
                                self.record_preferred_delegate_peer(&server_id, peer_slug);
                            }
                            tracing::info!(
                                server_id = %server_id,
                                peer_slug = %peer_slug,
                                summary = %summary,
                                "delegated SSH bootstrap aborted fallback chain"
                            );
                            let fail_plan = build_github_release_plan(
                                &server_id,
                                ssh.as_ref(),
                                &known_os,
                                &known_arch,
                                &tag,
                                &peer_addr,
                                &token,
                            );
                            early_outcome = Some((
                                "server.bootstrap_delegated_peer",
                                tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                    succeeded: false,
                                    fallback_required: false,
                                    stdout: String::new(),
                                    stderr: summary,
                                    plan: fail_plan,
                                },
                            ));
                            break;
                        }
                        tracing::info!(
                            server_id = %server_id,
                            peer_slug = %peer_slug,
                            error = %err.message(),
                            "delegated SSH bootstrap failed; will try next peer or fall back to L0 FetchArtifact"
                        );
                        delegation_failures.push((peer_slug.clone(), err.message().to_string()));
                    }
                }
            }
        }
        if early_outcome.is_none()
            && let Some(resp) = pinned_ssh_missing
        {
            return *resp;
        }

        // Check local artifact directory first for known target OS/arch before deciding whether
        // to preflight GitHub Releases (404 fast-fail). If a verified local artifact exists OR
        // an online same-platform peer can serve artifacts via L0 FetchArtifact, skip the GitHub
        // 404 preflight; if a local artifact exists but fails SHA-256 verification, fail fast.
        let mut preflight_checked_url: Option<String> = None;
        if early_outcome.is_none() {
            let known_local_artifact = {
                let data_dir = self.config.data_dir.clone();
                let ver_lookup = cache_version.clone();
                let os_lookup = known_os.clone();
                let arch_lookup = known_arch.clone();
                tokio::task::spawn_blocking(move || {
                    lookup_local_artifact_dir(&data_dir, &ver_lookup, &os_lookup, &arch_lookup)
                })
                .await
                .unwrap_or_else(|e| Err(format!("local artifact lookup task failed: {e}")))
            };
            match known_local_artifact {
                Err(artifact_err) => {
                    let preflight_plan = build_github_release_plan(
                        &server_id,
                        ssh.as_ref(),
                        &known_os,
                        &known_arch,
                        &tag,
                        &peer_addr,
                        &token,
                    );
                    early_outcome = Some((
                        "server.bootstrap_local_artifact",
                        tmate_ssh_bootstrap::RemoteBootstrapExecution {
                            succeeded: false,
                            fallback_required: true,
                            stdout: String::new(),
                            stderr: artifact_err,
                            plan: preflight_plan,
                        },
                    ));
                }
                Ok(Some(_)) => {
                    // Verified local artifact covers this platform; no GitHub HEAD preflight needed.
                }
                Ok(None)
                    if candidate_peers.is_empty()
                        && should_preflight_release_before_ssh(
                            &known_os,
                            &known_arch,
                            std::env::consts::OS,
                            std::env::consts::ARCH,
                            is_foreign_peer,
                            explicit_version_pin,
                        ) =>
                {
                    let preflight_started = std::time::Instant::now();
                    let preflight_plan = build_github_release_plan(
                        &server_id,
                        ssh.as_ref(),
                        &known_os,
                        &known_arch,
                        &tag,
                        &peer_addr,
                        &token,
                    );
                    let check_url = preflight_plan.archive_url.clone();
                    preflight_checked_url = Some(check_url.clone());
                    let probe_res = tokio::task::spawn_blocking(move || {
                        probe_github_release_asset_status(&check_url)
                    })
                    .await
                    .unwrap_or(ReleaseAssetProbe::Unreachable);
                    tracing::info!(
                        server_id = %server_id,
                        known_os = %known_os,
                        known_arch = %known_arch,
                        tag = %tag,
                        result = ?probe_res,
                        preflight_ms = preflight_started.elapsed().as_millis() as u64,
                        "bootstrap preflight before SSH finished"
                    );
                    if probe_res == ReleaseAssetProbe::NotFound {
                        let err_msg = format_bootstrap_download_failure(
                            &tag,
                            &known_os,
                            &known_arch,
                            "HTTP 404 Not Found",
                            "HTTP 404 Not Found",
                        );
                        early_outcome = Some((
                            "server.bootstrap_github",
                            tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                succeeded: false,
                                fallback_required: true,
                                stdout: String::new(),
                                stderr: err_msg,
                                plan: preflight_plan,
                            },
                        ));
                    }
                }
                Ok(None) => {}
            }
        }

        let (audit_action, mut outcome) = if let Some(early) = early_outcome {
            early
        } else {
            // Probe remote OS/arch and existing binaries first so we pick the right strategy.
            let ssh_probe_timeout = if delegated {
                DELEGATED_SSH_CONNECT_TIMEOUT_SECS
            } else {
                10
            };
            let scp_connect_timeout = if delegated {
                DELEGATED_SSH_CONNECT_TIMEOUT_SECS
            } else {
                15
            };
            let ssh_probe_started = std::time::Instant::now();
            let ssh_probe = ssh.clone();
            let sid_probe = server_id.clone();
            let probe = tokio::task::spawn_blocking(move || {
                probe_remote_ssh_host(&sid_probe, ssh_probe.as_ref(), ssh_probe_timeout)
            })
            .await;
            tracing::info!(
                server_id = %server_id,
                ssh_probe_ms = ssh_probe_started.elapsed().as_millis() as u64,
                "bootstrap daemon SSH probe finished"
            );
            let (effective_os, effective_arch, remote_already_installed, unreachable_detail) =
                match probe {
                    Ok(p) => (
                        p.detected_os
                            .filter(|s| !s.is_empty() && s != "unknown")
                            .unwrap_or(target_os),
                        p.detected_arch
                            .filter(|s| !s.is_empty() && s != "unknown")
                            .unwrap_or(target_arch),
                        p.reachable && p.tmated_installed && p.tmate_installed,
                        (!p.reachable).then_some(p.detail),
                    ),
                    Err(_) => (target_os, target_arch, false, None),
                };
            let ssh_unreachable_early = if let Some(detail) = unreachable_detail
                && (is_foreign_peer || existing_mesh_peer.is_none())
            {
                let plan = build_github_release_plan(
                    &server_id,
                    ssh.as_ref(),
                    &effective_os,
                    &effective_arch,
                    &tag,
                    &peer_addr,
                    &token,
                );
                Some((
                    "server.bootstrap_ssh_unreachable",
                    tmate_ssh_bootstrap::RemoteBootstrapExecution {
                        succeeded: false,
                        fallback_required: true,
                        stdout: String::new(),
                        stderr: detail,
                        plan,
                    },
                ))
            } else {
                None
            };
            if let Some(early) = ssh_unreachable_early {
                early
            } else {
                // 0. If the remote host already has tmated + tmate installed (and no specific version
                //    upgrade was requested, the peer is NOT Foreign, and this is NOT a delegated
                //    reinstall request), try connecting/joining directly before downloading anything.
                //    Foreign peers and delegated bootstraps MUST always push fresh binaries.
                let existing_join_outcome = if should_try_existing_join_shortcut(
                    remote_already_installed,
                    explicit_version_pin,
                    is_foreign_peer,
                    delegated,
                ) {
                    let join_plan = build_github_release_plan(
                        &server_id,
                        ssh.as_ref(),
                        &effective_os,
                        &effective_arch,
                        &tag,
                        &peer_addr,
                        &token,
                    );
                    let ssh_join = ssh.clone();
                    match tokio::task::spawn_blocking(move || {
                        execute_remote_existing_join(ssh_join.as_ref(), join_plan, 15)
                    })
                    .await
                    {
                        Ok(exec) if exec.succeeded => Some(exec),
                        _ => None,
                    }
                } else {
                    None
                };

                // Helper: try pushing a set of binaries over an existing Mesh connection first.
                let try_mesh_push = |(mesh_peer, mesh_node): (String, String),
                                     src_dir: PathBuf,
                                     bins: Vec<(String, PathBuf)>,
                                     prev_ver: Option<String>,
                                     server_id: String| async move {
                    self.upgrade_remote_via_mesh(
                        &server_id, &mesh_peer, &mesh_node, &src_dir, &bins, prev_ver,
                    )
                    .await
                };

                if let Some(exec) = existing_join_outcome {
                    ("server.bootstrap_existing_join", exec)
                } else {
                    // Artifact selection order:
                    // ① Local artifact directory (<data_dir>/artifacts/<version>/<os>-<arch>/, SHA-256 verified)
                    // ② Same OS/arch running local binaries (tmated / tmate-runner / tmate)
                    // ③ GitHub Release fallback
                    let artifact_source = {
                        let data_dir = self.config.data_dir.clone();
                        let ver_resolve = cache_version.clone();
                        let os_resolve = effective_os.clone();
                        let arch_resolve = effective_arch.clone();
                        let bins_resolve = local_bins.clone();
                        tokio::task::spawn_blocking(move || {
                            resolve_bootstrap_artifact_source(
                                &data_dir,
                                &ver_resolve,
                                &os_resolve,
                                &arch_resolve,
                                std::env::consts::OS,
                                std::env::consts::ARCH,
                                &bins_resolve,
                            )
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(format!("resolve artifact source task failed: {e}"))
                        })
                    };
                    match artifact_source {
                        Err(artifact_err) => {
                            let plan = build_github_release_plan(
                                &server_id,
                                ssh.as_ref(),
                                &effective_os,
                                &effective_arch,
                                &tag,
                                &peer_addr,
                                &token,
                            );
                            (
                                "server.bootstrap_local_artifact",
                                tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                    succeeded: false,
                                    fallback_required: true,
                                    stdout: String::new(),
                                    stderr: artifact_err,
                                    plan,
                                },
                            )
                        }
                        Ok(BootstrapArtifactSource::LocalArtifactDir(bundle)) => {
                            tracing::info!(
                                server_id = %server_id,
                                dir = %bundle.dir.display(),
                                version = %bundle.version,
                                os = %bundle.target_os,
                                arch = %bundle.target_arch,
                                "bootstrap using verified local artifact directory"
                            );
                            let plan = build_github_release_plan(
                                &server_id,
                                ssh.as_ref(),
                                &effective_os,
                                &effective_arch,
                                &bundle.version,
                                &peer_addr,
                                &token,
                            );
                            let mut mesh_outcome: Option<
                                tmate_ssh_bootstrap::RemoteBootstrapExecution,
                            > = None;
                            if !is_foreign_peer && let Some(mesh_peer) = mesh_push_target.clone() {
                                match try_mesh_push(
                                    mesh_peer,
                                    bundle.dir.clone(),
                                    bundle.binaries.clone(),
                                    prev_ver.clone(),
                                    server_id.clone(),
                                )
                                .await
                                {
                                    Ok(o) if o.succeeded => {
                                        mesh_outcome =
                                            Some(tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                                succeeded: true,
                                                fallback_required: false,
                                                stdout: o.message,
                                                stderr: String::new(),
                                                plan: plan.clone(),
                                            });
                                    }
                                    Ok(o) => {
                                        tracing::info!(
                                            server_id = %server_id,
                                            msg = %o.message,
                                            "Mesh artifact push did not succeed; falling back to SCP"
                                        );
                                    }
                                    Err(MeshOtaError::IdentityMismatch(message)) => {
                                        return ClientResponse::Error {
                                            code:
                                                crate::handlers::updates::ERR_PEER_IDENTITY_MISMATCH
                                                    .to_string(),
                                            message,
                                        };
                                    }
                                    Err(MeshOtaError::UnsupportedByPeer(reason))
                                    | Err(MeshOtaError::Failed(reason)) => {
                                        tracing::info!(
                                            server_id = %server_id,
                                            reason = %reason,
                                            "Mesh artifact push unavailable; falling back to SCP"
                                        );
                                    }
                                }
                            }
                            if let Some(out) = mesh_outcome {
                                ("server.bootstrap_artifact_mesh", out)
                            } else {
                                let bin_paths: Vec<PathBuf> =
                                    bundle.binaries.into_iter().map(|(_, p)| p).collect();
                                match self
                                    .run_scp_bootstrap_with_progress(
                                        ssh.clone(),
                                        plan,
                                        bin_paths,
                                        (peer_addr.clone(), token.clone(), extra_join.clone()),
                                        scp_connect_timeout,
                                    )
                                    .await
                                {
                                    Ok(out) => ("server.bootstrap_artifact_scp", out),
                                    Err(e) => return err_resp("bootstrap_join", e),
                                }
                            }
                        }
                        Ok(BootstrapArtifactSource::LocalRunningBinaries(named_bins)) => {
                            let plan = build_github_release_plan(
                                &server_id,
                                ssh.as_ref(),
                                &effective_os,
                                &effective_arch,
                                "local-dev",
                                &peer_addr,
                                &token,
                            );
                            let mut mesh_outcome: Option<
                                tmate_ssh_bootstrap::RemoteBootstrapExecution,
                            > = None;
                            if !is_foreign_peer && let Some(mesh_peer) = mesh_push_target.clone() {
                                let src_dir = named_bins[0]
                                    .1
                                    .parent()
                                    .map(Path::to_path_buf)
                                    .unwrap_or_else(|| PathBuf::from("."));
                                match try_mesh_push(
                                    mesh_peer,
                                    src_dir,
                                    named_bins.clone(),
                                    prev_ver.clone(),
                                    server_id.clone(),
                                )
                                .await
                                {
                                    Ok(o) if o.succeeded => {
                                        mesh_outcome =
                                            Some(tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                                succeeded: true,
                                                fallback_required: false,
                                                stdout: o.message,
                                                stderr: String::new(),
                                                plan: plan.clone(),
                                            });
                                    }
                                    Ok(o) => {
                                        tracing::info!(
                                            server_id = %server_id,
                                            msg = %o.message,
                                            "Mesh local push did not succeed; falling back to SCP"
                                        );
                                    }
                                    Err(MeshOtaError::IdentityMismatch(message)) => {
                                        return ClientResponse::Error {
                                            code:
                                                crate::handlers::updates::ERR_PEER_IDENTITY_MISMATCH
                                                    .to_string(),
                                            message,
                                        };
                                    }
                                    Err(MeshOtaError::UnsupportedByPeer(reason))
                                    | Err(MeshOtaError::Failed(reason)) => {
                                        tracing::info!(
                                            server_id = %server_id,
                                            reason = %reason,
                                            "Mesh local push unavailable; falling back to SCP"
                                        );
                                    }
                                }
                            }
                            if let Some(out) = mesh_outcome {
                                ("server.bootstrap_local_mesh", out)
                            } else {
                                let bin_paths: Vec<PathBuf> =
                                    named_bins.into_iter().map(|(_, p)| p).collect();
                                match self
                                    .run_scp_bootstrap_with_progress(
                                        ssh.clone(),
                                        plan,
                                        bin_paths,
                                        (peer_addr.clone(), token.clone(), extra_join.clone()),
                                        scp_connect_timeout,
                                    )
                                    .await
                                {
                                    Ok(out) => ("server.bootstrap_local_scp", out),
                                    Err(e) => return err_resp("bootstrap_join", e),
                                }
                            }
                        }
                        Ok(BootstrapArtifactSource::GitHubRelease) => {
                            // Option A (Fallback Path): before falling back to GitHub Releases,
                            // try pulling verified binaries over L0 ListArtifacts/FetchArtifactChunk
                            // from an online same-platform Epoch-1 Mesh peer and push via our own SSH.
                            let mut peer_fetched_bundle: Option<(
                                String,
                                crate::artifacts::LocalArtifactBundle,
                            )> = None;
                            if !delegated {
                                let fetch_peers = self.find_same_platform_epoch1_peers(
                                    &server_id,
                                    &effective_os,
                                    &effective_arch,
                                );
                                for (peer_slug, peer_mesh_addr) in fetch_peers {
                                    tracing::info!(
                                        server_id = %server_id,
                                        peer_slug = %peer_slug,
                                        effective_os = %effective_os,
                                        effective_arch = %effective_arch,
                                        "fetching target-platform artifacts via L0 FetchArtifactChunk from peer"
                                    );
                                    match self
                                        .fetch_artifact_bundle_from_peer(
                                            &peer_slug,
                                            &peer_mesh_addr,
                                            &tag,
                                            &effective_os,
                                            &effective_arch,
                                            Some(&server_id),
                                        )
                                        .await
                                    {
                                        Ok(bundle) => {
                                            peer_fetched_bundle = Some((peer_slug, bundle));
                                            break;
                                        }
                                        Err(err) => {
                                            tracing::info!(
                                                server_id = %server_id,
                                                peer_slug = %peer_slug,
                                                error = %err,
                                                "L0 FetchArtifactChunk from peer failed"
                                            );
                                            peer_fetch_failures.push((peer_slug.clone(), err));
                                        }
                                    }
                                }
                            }

                            if let Some((peer_slug, bundle)) = peer_fetched_bundle {
                                tracing::info!(
                                    server_id = %server_id,
                                    peer_slug = %peer_slug,
                                    dir = %bundle.dir.display(),
                                    "pushing L0 peer-fetched artifacts over initiator SSH"
                                );
                                let plan = build_github_release_plan(
                                    &server_id,
                                    ssh.as_ref(),
                                    &effective_os,
                                    &effective_arch,
                                    &bundle.version,
                                    &peer_addr,
                                    &token,
                                );
                                let bin_paths: Vec<PathBuf> =
                                    bundle.binaries.into_iter().map(|(_, p)| p).collect();
                                match self
                                    .run_scp_bootstrap_with_progress(
                                        ssh.clone(),
                                        plan,
                                        bin_paths,
                                        (peer_addr.clone(), token.clone(), extra_join.clone()),
                                        15,
                                    )
                                    .await
                                {
                                    Ok(out) => ("server.bootstrap_peer_fetch_scp", out),
                                    Err(e) => return err_resp("bootstrap_join", e),
                                }
                            } else {
                                // ③ GitHub Release fallback: preflight release URL if not yet checked, then try remote pull.
                                let plan = build_github_release_plan(
                                    &server_id,
                                    ssh.as_ref(),
                                    &effective_os,
                                    &effective_arch,
                                    &tag,
                                    &peer_addr,
                                    &token,
                                );
                                let preflight_not_found = if preflight_checked_url.as_deref()
                                    != Some(plan.archive_url.as_str())
                                {
                                    let check_url = plan.archive_url.clone();
                                    tokio::task::spawn_blocking(move || {
                                        probe_github_release_asset_status(&check_url)
                                    })
                                    .await
                                    .unwrap_or(ReleaseAssetProbe::Unreachable)
                                        == ReleaseAssetProbe::NotFound
                                } else {
                                    false
                                };
                                if preflight_not_found {
                                    let github_err = format_bootstrap_download_failure(
                                        &tag,
                                        &effective_os,
                                        &effective_arch,
                                        "HTTP 404 Not Found",
                                        "HTTP 404 Not Found",
                                    );
                                    let err_msg = select_primary_bootstrap_error(
                                        &server_id,
                                        &delegation_failures,
                                        &peer_fetch_failures,
                                        &github_err,
                                    );
                                    (
                                        "server.bootstrap_github",
                                        tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                            succeeded: false,
                                            fallback_required: true,
                                            stdout: String::new(),
                                            stderr: err_msg,
                                            plan,
                                        },
                                    )
                                } else {
                                    self.emit_bootstrap_progress(
                                        &server_id,
                                        "installing",
                                        None,
                                        None,
                                        None,
                                    );
                                    let remote_started = std::time::Instant::now();
                                    let ssh_clone = ssh.clone();
                                    let plan_for_remote = plan.clone();
                                    let remote_out = match tokio::task::spawn_blocking(move || {
                                        execute_remote_github_bootstrap(
                                            ssh_clone.as_ref(),
                                            plan_for_remote,
                                            15,
                                        )
                                    })
                                    .await
                                    {
                                        Ok(out) => out,
                                        Err(e) => return err_resp("bootstrap_join", e),
                                    };
                                    tracing::info!(
                                        server_id = %server_id,
                                        succeeded = remote_out.succeeded,
                                        remote_github_ms = remote_started.elapsed().as_millis() as u64,
                                        "bootstrap remote GitHub pull finished"
                                    );

                                    if remote_out.succeeded {
                                        ("server.bootstrap_github", remote_out)
                                    } else {
                                        // 3. Remote cannot reach GitHub: download locally (honoring local/WPAD proxy)
                                        //    and relay to remote (Mesh first, fallback to SCP).
                                        tracing::info!(
                                            server_id = %server_id,
                                            remote_err = %remote_out.stderr,
                                            "Remote GitHub pull failed; attempting local download + relay"
                                        );
                                        let relay_dl_started = std::time::Instant::now();
                                        let tmp_dir = std::env::temp_dir().join(format!(
                                            "tmate-relay-{}-{}",
                                            std::process::id(),
                                            new_id("dl")
                                        ));
                                        let archive_url = plan.archive_url.clone();
                                        let checksums_url = plan.checksums_url.clone();
                                        let tmp_dl = tmp_dir.clone();
                                        let dl_res = tokio::task::spawn_blocking(move || {
                                            download_and_extract_github_release(
                                                &archive_url,
                                                Some(&checksums_url),
                                                None,
                                                &tmp_dl,
                                            )
                                        })
                                        .await;
                                        tracing::info!(
                                            server_id = %server_id,
                                            ok = matches!(&dl_res, Ok(Ok(_))),
                                            local_relay_dl_ms = relay_dl_started.elapsed().as_millis() as u64,
                                            "bootstrap local relay download finished"
                                        );

                                        let relay_result = match dl_res {
                                            Ok(Ok(downloaded_bins)) => {
                                                let mut mesh_out: Option<
                                                    tmate_ssh_bootstrap::RemoteBootstrapExecution,
                                                > = None;
                                                if let Some(mesh_peer) = mesh_push_target.clone() {
                                                    match try_mesh_push(
                                                        mesh_peer,
                                                        tmp_dir.clone(),
                                                        downloaded_bins.clone(),
                                                        prev_ver.clone(),
                                                        server_id.clone(),
                                                    )
                                                    .await
                                                    {
                                                        Ok(o) if o.succeeded => {
                                                            mesh_out = Some(
                                                    tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                                        succeeded: true,
                                                        fallback_required: false,
                                                        stdout: format!(
                                                            "Downloaded locally & pushed via Mesh: {}",
                                                            o.message
                                                        ),
                                                        stderr: String::new(),
                                                        plan: plan.clone(),
                                                    },
                                                );
                                                        }
                                                        Ok(o) => {
                                                            tracing::info!(
                                                                server_id = %server_id,
                                                                msg = %o.message,
                                                                "Mesh relay push did not succeed; falling back to SCP"
                                                            );
                                                        }
                                                        Err(MeshOtaError::IdentityMismatch(
                                                            message,
                                                        )) => {
                                                            let _ =
                                                                std::fs::remove_dir_all(&tmp_dir);
                                                            return ClientResponse::Error {
                                                                code: crate::handlers::updates::ERR_PEER_IDENTITY_MISMATCH.to_string(),
                                                                message,
                                                            };
                                                        }
                                                        Err(MeshOtaError::UnsupportedByPeer(
                                                            reason,
                                                        ))
                                                        | Err(MeshOtaError::Failed(reason)) => {
                                                            tracing::info!(
                                                                server_id = %server_id,
                                                                reason = %reason,
                                                                "Mesh relay push unavailable; falling back to SCP"
                                                            );
                                                        }
                                                    }
                                                }

                                                if let Some(out) = mesh_out {
                                                    ("server.bootstrap_relay_mesh", out)
                                                } else {
                                                    let bin_paths: Vec<PathBuf> = downloaded_bins
                                                        .into_iter()
                                                        .map(|(_, p)| p)
                                                        .collect();
                                                    let ssh_clone = ssh.clone();
                                                    let peer_addr_clone = peer_addr.clone();
                                                    let token_clone = token.clone();
                                                    let plan_scp = plan.clone();
                                                    match tokio::task::spawn_blocking(move || {
                                                        execute_remote_local_binary_bootstrap(
                                                            ssh_clone.as_ref(),
                                                            plan_scp,
                                                            &bin_paths,
                                                            &peer_addr_clone,
                                                            &token_clone,
                                                            20,
                                                        )
                                                    })
                                                    .await
                                                    {
                                                        Ok(out) => {
                                                            ("server.bootstrap_relay_scp", out)
                                                        }
                                                        Err(e) => {
                                                            let _ =
                                                                std::fs::remove_dir_all(&tmp_dir);
                                                            return err_resp("bootstrap_join", e);
                                                        }
                                                    }
                                                }
                                            }
                                            Ok(Err(local_err)) => {
                                                let mut failed = remote_out;
                                                let github_err = format_bootstrap_download_failure(
                                                    &tag,
                                                    &effective_os,
                                                    &effective_arch,
                                                    &failed.stderr,
                                                    &local_err,
                                                );
                                                failed.stderr = select_primary_bootstrap_error(
                                                    &server_id,
                                                    &delegation_failures,
                                                    &peer_fetch_failures,
                                                    &github_err,
                                                );
                                                ("server.bootstrap_github", failed)
                                            }
                                            Err(e) => {
                                                let _ = std::fs::remove_dir_all(&tmp_dir);
                                                return err_resp("bootstrap_join", e);
                                            }
                                        };
                                        let _ = std::fs::remove_dir_all(&tmp_dir);
                                        relay_result
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };

        if !outcome.succeeded
            && let Some(summary) =
                extract_remote_start_failure_summary(&outcome.plan.server_id, &outcome.stderr)
            && !outcome.stderr.trim_start().starts_with(&summary)
        {
            outcome.stderr = format!("{summary}\n{}", outcome.stderr.trim());
        }

        let artifact_source_tag = match audit_action {
            "server.bootstrap_peer_fetch_scp" => Some("peer_fetch".to_string()),
            "server.bootstrap_artifact_scp"
            | "server.bootstrap_artifact_mesh"
            | "server.bootstrap_local_artifact" => Some("local_artifact".to_string()),
            "server.bootstrap_local_scp" | "server.bootstrap_local_mesh" => {
                Some("local_binaries".to_string())
            }
            "server.bootstrap_github" | "server.bootstrap_relay_scp" => {
                Some("github_release".to_string())
            }
            _ => None,
        };

        if outcome.succeeded {
            let _ = self.sync_mesh_and_refresh_caches().await;
        }
        tracing::info!(
            server_id = %outcome.plan.server_id,
            audit_action,
            succeeded = outcome.succeeded,
            total_ms = total_started.elapsed().as_millis() as u64,
            "handle_execute_remote_bootstrap completed"
        );
        self.record_audit(
            "client",
            audit_action,
            &outcome.plan.server_id,
            if outcome.succeeded {
                "succeeded"
            } else {
                "fallback_required"
            },
        );
        self.emit_event(
            "server.bootstrap",
            &outcome.plan.server_id,
            if outcome.succeeded {
                format!("Connected {} to Mesh", outcome.plan.server_id)
            } else {
                format!(
                    "Auto-connect failed for {} — manual fallback commands ready",
                    outcome.plan.server_id
                )
            },
            serde_json::json!({
                "succeeded": outcome.succeeded,
                "fallback_required": outcome.fallback_required
            }),
        );
        ClientResponse::BootstrapOutcome(RemoteBootstrapOutcome {
            succeeded: outcome.succeeded,
            fallback_required: outcome.fallback_required,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            plan: BootstrapPlanSummary {
                server_id: outcome.plan.server_id,
                target_os: outcome.plan.target_os,
                target_arch: outcome.plan.target_arch,
                release_tag: outcome.plan.release_tag,
                archive_url: outcome.plan.archive_url,
                checksums_url: outcome.plan.checksums_url,
                auto_ssh_command: outcome.plan.auto_ssh_command,
                manual_desktop_scp_commands: outcome.plan.manual_desktop_scp_commands,
                manual_direct_commands: outcome.plan.manual_direct_commands,
            },
            executed_by: Some(self.mesh.local_server_slug()),
            artifact_source: artifact_source_tag,
        })
    }

    pub(crate) fn handle_build_bootstrap_plan(
        &self,
        server_id: String,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
    ) -> ClientResponse {
        let srv = self.store.get_server(&server_id).ok().flatten();
        let ssh = srv.as_ref().and_then(|s| s.ssh.as_ref());
        let token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let peer_addr = self.advertise_mesh_addr();
        let tag = resolve_bootstrap_release_tag(release_tag, env!("CARGO_PKG_VERSION"));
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
}

/// Return `true` if `dup` is a duplicate `MeshPeer` alias pointing to the same physical node as
/// `removed`.
///
/// Matches by identical `node_id`, or by identical `mesh_addr` ONLY when at least one record lacks
/// a `node_id` (legacy/unpaired ghost). Distinct non-empty `node_id`s sharing a container/NAT
/// `mesh_addr` (e.g. `172.18.0.2:9876`) are separate nodes and must not cascade-delete each other.
pub(crate) fn is_duplicate_mesh_sibling(removed: &ServerRecord, dup: &ServerRecord) -> bool {
    if dup.id == "local" || dup.id == removed.id || dup.source != ServerSource::MeshPeer {
        return false;
    }
    let same_node = removed.node_id.is_some() && dup.node_id == removed.node_id;
    let same_addr_without_conflicting_node = (removed.node_id.is_none() || dup.node_id.is_none())
        && removed.mesh_addr.is_some()
        && dup.mesh_addr == removed.mesh_addr;
    same_node || same_addr_without_conflicting_node
}

/// Compute `(online_servers, total_servers, ssh_candidates)` for `DaemonStatus`.
///
/// Only initialized `Local` + `MeshPeer` + `Custom` (`servers.toml`) entries are included in
/// `total_servers` and `online_servers`. Uninitialized `~/.ssh/config` candidates are counted
/// separately in `ssh_candidates`.
pub(crate) fn compute_server_status_counts(servers: &[ServerRecord]) -> (usize, usize, usize) {
    let is_managed_initialized = |s: &ServerRecord| {
        matches!(
            s.source,
            ServerSource::Local | ServerSource::MeshPeer | ServerSource::Custom
        ) && s.status != ServerStatus::NotInitialized
    };
    let total_servers = servers.iter().filter(|s| is_managed_initialized(s)).count();
    let online_servers = servers
        .iter()
        .filter(|s| is_managed_initialized(s) && s.status == ServerStatus::Online)
        .count();
    let ssh_candidates = servers
        .iter()
        .filter(|s| s.source == ServerSource::SshConfig && s.status == ServerStatus::NotInitialized)
        .count();
    (online_servers, total_servers, ssh_candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_server(id: &str, source: ServerSource, status: ServerStatus) -> ServerRecord {
        ServerRecord {
            id: id.to_string(),
            display_name: id.to_string(),
            source,
            status,
            ..Default::default()
        }
    }

    #[test]
    fn fu81_status_counts_exclude_uninitialized_ssh_candidates_and_uninitialized_custom() {
        let servers = vec![
            mk_server("local", ServerSource::Local, ServerStatus::Online),
            mk_server("peer-online", ServerSource::MeshPeer, ServerStatus::Online),
            mk_server(
                "peer-offline",
                ServerSource::MeshPeer,
                ServerStatus::Offline,
            ),
            mk_server("custom-online", ServerSource::Custom, ServerStatus::Online),
            mk_server(
                "custom-offline",
                ServerSource::Custom,
                ServerStatus::Offline,
            ),
            mk_server(
                "custom-uninit",
                ServerSource::Custom,
                ServerStatus::NotInitialized,
            ),
            mk_server(
                "ssh-cand-1",
                ServerSource::SshConfig,
                ServerStatus::NotInitialized,
            ),
            mk_server(
                "ssh-cand-2",
                ServerSource::SshConfig,
                ServerStatus::NotInitialized,
            ),
        ];

        let (online, total, candidates) = compute_server_status_counts(&servers);
        assert_eq!(online, 3, "local + peer-online + custom-online");
        assert_eq!(
            total, 5,
            "initialized local/mesh_peer/custom only; exclude ssh candidates and uninit custom"
        );
        assert_eq!(candidates, 2, "only uninitialized ssh_config candidates");
    }

    #[test]
    fn fu81_duplicate_mesh_sibling_does_not_cascade_across_distinct_node_ids_sharing_addr() {
        let mut removed = mk_server("10.238.4.56", ServerSource::MeshPeer, ServerStatus::Offline);
        removed.node_id = Some("node-aaa".into());
        removed.mesh_addr = Some("172.18.0.2:9876".into());

        // Different node_id on the same Docker bridge IP must NOT cascade.
        let mut other_container =
            mk_server("foreign-024", ServerSource::MeshPeer, ServerStatus::Offline);
        other_container.node_id = Some("node-bbb".into());
        other_container.mesh_addr = Some("172.18.0.2:9876".into());
        assert!(!is_duplicate_mesh_sibling(&removed, &other_container));

        // Same node_id (alias like jf-aifw2 alongside dvt02) MUST cascade.
        let mut same_node_alias =
            mk_server("alias-same", ServerSource::MeshPeer, ServerStatus::Offline);
        same_node_alias.node_id = Some("node-aaa".into());
        same_node_alias.mesh_addr = Some("10.0.0.5:9876".into());
        assert!(is_duplicate_mesh_sibling(&removed, &same_node_alias));

        // Unpaired ghost without node_id on the same mesh_addr still cascades.
        let mut unpaired_ghost =
            mk_server("ghost-addr", ServerSource::MeshPeer, ServerStatus::Offline);
        unpaired_ghost.node_id = None;
        unpaired_ghost.mesh_addr = Some("172.18.0.2:9876".into());
        assert!(is_duplicate_mesh_sibling(&removed, &unpaired_ghost));
    }
}
