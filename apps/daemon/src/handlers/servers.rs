use crate::*;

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
        let online_servers = servers
            .iter()
            .filter(|s| s.status == ServerStatus::Online)
            .count();
        let sessions: Vec<PaneRecord> = self
            .store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !self.is_pane_isolated_in(&isolated, s))
            .collect();
        let active_panes = sessions
            .iter()
            .filter(|s| {
                matches!(
                    s.status,
                    PaneStatus::Running | PaneStatus::Starting | PaneStatus::NeedsApproval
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

        let (executable_path, build_mtime) = std::env::current_exe()
            .ok()
            .map(|p| {
                let mtime = std::fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .ok()
                    .map(DateTime::<Utc>::from);
                (Some(p.to_string_lossy().to_string()), mtime)
            })
            .unwrap_or((None, None));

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
            total_servers: servers.len(),
            active_panes,
            pending_approvals,
            started_at: self.started_at,
            executable_path,
            build_mtime,
            incompatible_count: incompat.total_count(),
            ignore_incompatible: incompat.ignore_incompatible,
            instance_id: self.instance_id.clone(),
            current_revision: self.current_revision(),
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
    pub(crate) fn handle_add_custom_server(
        &self,
        id: String,
        _display_name: String,
        hostname: String,
        user: Option<String>,
        port: Option<u16>,
        identity_file: Option<String>,
        default_workspace_root: Option<String>,
    ) -> ClientResponse {
        let raw_id = id.trim().to_string();
        let clean_id = tmate_domain::normalize_server_id(&raw_id);
        if clean_id.is_empty() {
            return ClientResponse::Error {
                code: "invalid_arg".into(),
                message: "server id must not be empty".into(),
            };
        }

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

        let servers_toml = self.config.config_dir.join("servers.toml");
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
            }),
            mesh_addr: None,
            daemon_version: None,
            default_workspace_root,
            capabilities: Default::default(),
            path_aliases: Vec::new(),
            local_venvs: Vec::new(),
            last_seen_at: None,
            is_local_alias: false,
        };
        if let Err(e) = self.store.upsert_server(&rec) {
            return err_resp("storage", e);
        }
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
                for sess in sessions.into_iter().filter(|s| {
                    s.server_id == server_id
                        && matches!(s.status, PaneStatus::Running | PaneStatus::Starting)
                }) {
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
        let (mut ws_deleted, mut panes_deleted) = match self.store.purge_server_state(&server_id) {
            Ok(counts) => counts,
            Err(e) => return err_resp("storage", e),
        };
        // Also purge any duplicate sibling MeshPeer rows pointing to the same physical node
        // (e.g. an unlinked hostname alias like `jf-aifw2` alongside SSH alias `dvt02`).
        if let Ok(all_servers) = self.store.list_servers() {
            for dup in all_servers {
                if dup.id == "local" || dup.id == server_id || dup.source != ServerSource::MeshPeer
                {
                    continue;
                }
                let same_node = srv.node_id.is_some() && dup.node_id == srv.node_id;
                let same_addr = srv.mesh_addr.is_some() && dup.mesh_addr == srv.mesh_addr;
                if same_node || same_addr {
                    self.mesh.forget_peer(
                        &dup.id,
                        dup.node_id.as_deref(),
                        dup.mesh_addr.as_deref(),
                    );
                    if let Ok((w, p)) = self.store.purge_server_state(&dup.id) {
                        ws_deleted += w;
                        panes_deleted += p;
                    }
                }
            }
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

    pub(crate) async fn handle_execute_remote_bootstrap(
        &self,
        server_id: String,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
    ) -> ClientResponse {
        let total_started = std::time::Instant::now();
        let srv_record = self.store.get_server(&server_id).ok().flatten();
        let ssh = srv_record.as_ref().and_then(|s| s.ssh.clone());
        let prev_ver = srv_record.as_ref().and_then(|s| s.daemon_version.clone());
        let existing_mesh_peer = self.peer_mesh_addr(&server_id);
        let token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let peer_addr = self.advertise_mesh_addr();
        let explicit_version_pin = release_tag
            .as_deref()
            .is_some_and(|t| !t.is_empty() && t != "latest");
        // Never default to `"latest"` (which may resolve to a pre-Epoch-1 release like v0.2.4
        // and silently reinstall the same incompatible binary onto a Foreign peer). Pin to the
        // local daemon's own SemVer tag when no explicit release tag is provided.
        let tag = resolve_bootstrap_release_tag(release_tag, env!("CARGO_PKG_VERSION"));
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
        // Check local artifact directory first for known target OS/arch before deciding whether
        // to preflight GitHub Releases (404 fast-fail). If a verified local artifact exists,
        // skip the GitHub 404 preflight; if it exists but fails SHA-256 verification, fail fast.
        let mut preflight_checked_url: Option<String> = None;
        let mut early_outcome: Option<(
            &'static str,
            tmate_ssh_bootstrap::RemoteBootstrapExecution,
        )> = None;
        let known_local_artifact =
            lookup_local_artifact_dir(&self.config.data_dir, &tag, &known_os, &known_arch);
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
                if should_preflight_release_before_ssh(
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

        let (audit_action, outcome) = if let Some(early) = early_outcome {
            early
        } else {
            // Probe remote OS/arch and existing binaries first so we pick the right strategy.
            let ssh_probe_started = std::time::Instant::now();
            let ssh_probe = ssh.clone();
            let sid_probe = server_id.clone();
            let probe = tokio::task::spawn_blocking(move || {
                probe_remote_ssh_host(&sid_probe, ssh_probe.as_ref(), 10)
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
                // 0. If the remote host already has tmated + tmate-ctl installed (and no specific version
                //    upgrade was requested, and the peer is NOT Foreign), try connecting/joining directly
                //    before downloading anything. Foreign (pre-Epoch-1) peers MUST reinstall fresh binaries.
                let existing_join_outcome =
                    if remote_already_installed && !explicit_version_pin && !is_foreign_peer {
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
                let try_mesh_push = |mesh_peer: String,
                                     src_dir: PathBuf,
                                     bins: Vec<(String, PathBuf)>,
                                     prev_ver: Option<String>,
                                     server_id: String| async move {
                    self.upgrade_remote_via_mesh(&server_id, &mesh_peer, &src_dir, &bins, prev_ver)
                        .await
                };

                if let Some(exec) = existing_join_outcome {
                    ("server.bootstrap_existing_join", exec)
                } else {
                    // Artifact selection order:
                    // ① Local artifact directory (<data_dir>/artifacts/<version>/<os>-<arch>/, SHA-256 verified)
                    // ② Same OS/arch running local binaries (tmated / tmate-runner / tmate)
                    // ③ GitHub Release fallback
                    let artifact_source = resolve_bootstrap_artifact_source(
                        &self.config.data_dir,
                        &tag,
                        &effective_os,
                        &effective_arch,
                        std::env::consts::OS,
                        std::env::consts::ARCH,
                        &local_bins,
                    );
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
                            if !is_foreign_peer && let Some(mesh_peer) = existing_mesh_peer.clone()
                            {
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
                                let ssh_clone = ssh.clone();
                                let peer_addr_clone = peer_addr.clone();
                                let token_clone = token.clone();
                                match tokio::task::spawn_blocking(move || {
                                    execute_remote_local_binary_bootstrap(
                                        ssh_clone.as_ref(),
                                        plan,
                                        &bin_paths,
                                        &peer_addr_clone,
                                        &token_clone,
                                        15,
                                    )
                                })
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
                            if !is_foreign_peer && let Some(mesh_peer) = existing_mesh_peer.clone()
                            {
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
                                let ssh_clone = ssh.clone();
                                let peer_addr_clone = peer_addr.clone();
                                let token_clone = token.clone();
                                match tokio::task::spawn_blocking(move || {
                                    execute_remote_local_binary_bootstrap(
                                        ssh_clone.as_ref(),
                                        plan,
                                        &bin_paths,
                                        &peer_addr_clone,
                                        &token_clone,
                                        15,
                                    )
                                })
                                .await
                                {
                                    Ok(out) => ("server.bootstrap_local_scp", out),
                                    Err(e) => return err_resp("bootstrap_join", e),
                                }
                            }
                        }
                        Ok(BootstrapArtifactSource::GitHubRelease) => {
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
                                let err_msg = format_bootstrap_download_failure(
                                    &tag,
                                    &effective_os,
                                    &effective_arch,
                                    "HTTP 404 Not Found",
                                    "HTTP 404 Not Found",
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
                                            if let Some(mesh_peer) = existing_mesh_peer.clone() {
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
                                                    Ok(out) => ("server.bootstrap_relay_scp", out),
                                                    Err(e) => {
                                                        let _ = std::fs::remove_dir_all(&tmp_dir);
                                                        return err_resp("bootstrap_join", e);
                                                    }
                                                }
                                            }
                                        }
                                        Ok(Err(local_err)) => {
                                            let mut failed = remote_out;
                                            failed.stderr = format_bootstrap_download_failure(
                                                &tag,
                                                &effective_os,
                                                &effective_arch,
                                                &failed.stderr,
                                                &local_err,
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
            artifact_source: None,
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
