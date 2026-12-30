use crate::*;

impl TmatedEngine {
    /// Handle an incoming Mesh frame authenticated by Mutual TLS (`peer_node_id` derived directly
    /// from the verified X.509 client certificate), enforcing identity binding & paired-peer trust
    /// on privileged cross-node requests (`ForwardRequest`, `ApplyWorkspaceDelta`, `CredentialProxyRelay`).
    pub(crate) async fn handle_join_peer(
        &self,
        peer_addr: String,
        token: String,
    ) -> ClientResponse {
        let caps = self
            .store
            .get_server("local")
            .ok()
            .flatten()
            .map(|s| s.capabilities)
            .unwrap_or_else(probe_local_capabilities);
        match self.mesh.join_peer(&peer_addr, &token, caps).await {
            Ok(merged) => {
                self.trigger_pending_peer_auto_upgrades();
                self.emit_event(
                    "mesh.peer_joined",
                    &peer_addr,
                    format!("Joined mesh peer {peer_addr} ({merged} peers synced)"),
                    serde_json::json!({ "merged": merged }),
                );
                ClientResponse::Ok {
                    message: format!(
                        "Joined Mesh peer {peer_addr} (synced {merged} peer record(s))"
                    ),
                }
            }
            Err(e) => err_resp("mesh_join", e),
        }
    }

    fn peer_identity(
        &self,
        authenticated_peer_node_id: Option<&str>,
    ) -> tmate_domain::authz::PeerIdentity {
        let (paired, business_allowed) = match authenticated_peer_node_id {
            Some(auth_id) => (
                self.mesh.is_paired_peer_node(auth_id),
                self.mesh.is_peer_business_allowed(auth_id),
            ),
            None => (false, false),
        };
        tmate_domain::authz::PeerIdentity::from_mtls(
            authenticated_peer_node_id,
            paired,
            business_allowed,
        )
    }

    /// Returns `true` iff `authenticated_peer_node_id` is the verified owner node of
    /// `workspace_id` (matching `WorkspaceRecord.primary_server_id` directly or via its
    /// `ServerRecord.node_id` / `id` / `server_slug`, and never allowing a remote peer to
    /// claim ownership of `"local"` or an unknown workspace).
    pub(crate) fn is_workspace_owner_peer(
        &self,
        workspace_id: &str,
        authenticated_peer_node_id: &str,
    ) -> bool {
        let Ok(Some(ws)) = self.store.get_workspace(workspace_id) else {
            return false;
        };
        if ws.primary_server_id == "local" || ws.primary_server_id.is_empty() {
            return false;
        }
        if ws.primary_server_id == authenticated_peer_node_id {
            return true;
        }
        self.store
            .list_servers()
            .map(|servers| {
                servers.iter().any(|s| {
                    let matches_ws = s.id == ws.primary_server_id
                        || s.node_id.as_deref() == Some(ws.primary_server_id.as_str())
                        || s.server_slug.as_deref() == Some(ws.primary_server_id.as_str());
                    let matches_peer = s.id == authenticated_peer_node_id
                        || s.node_id.as_deref() == Some(authenticated_peer_node_id);
                    matches_ws && matches_peer
                })
            })
            .unwrap_or(false)
    }

    fn deny_to_mesh_frame(reason: tmate_domain::authz::DenyReason) -> MeshFrame {
        match reason {
            tmate_domain::authz::DenyReason::ControlOnly { .. } => MeshFrame::Unsupported {
                message: reason.to_string(),
            },
            other => MeshFrame::Reject {
                reason: other.to_string(),
            },
        }
    }

    pub async fn handle_mesh_frame(
        &self,
        frame: MeshFrame,
        authenticated_peer_node_id: Option<&str>,
    ) -> MeshFrame {
        use tmate_domain::authz::{Action, Decision, ResourceRef, authorize};
        let peer = self.peer_identity(authenticated_peer_node_id);
        match frame {
            MeshFrame::ForwardRequest {
                origin_node_id,
                request,
            } => {
                let (action, resource) = classify_forwarded_request(&origin_node_id, &request);
                if let Decision::Deny(reason) = authorize(&peer, action, &resource) {
                    return Self::deny_to_mesh_frame(reason);
                }
                let env = ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: new_id("fwd"),
                    idempotency_key: None,
                    request: *request,
                };
                let response = self
                    .handle_request_inner(
                        env,
                        authenticated_peer_node_id.or(Some(origin_node_id.as_str())),
                    )
                    .await;
                MeshFrame::ForwardResponse {
                    response: Box::new(response),
                }
            }
            MeshFrame::ApplyWorkspaceDelta {
                workspace_name,
                target_root,
                delta_json,
                read_only_slot,
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::SyncPush("ApplyWorkspaceDelta"),
                    &ResourceRef::local_node(),
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                self.handle_apply_incoming_delta(
                    workspace_name,
                    target_root,
                    delta_json,
                    read_only_slot,
                )
            }
            MeshFrame::WorkspaceFilesChanged {
                workspace_id,
                rel_dir,
            } => {
                let resource = if workspace_id.is_empty() {
                    ResourceRef::local_node()
                } else {
                    ResourceRef::Workspace {
                        workspace_id: workspace_id.clone(),
                    }
                };
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ForwardRequest {
                        kind: "WorkspaceFilesChanged",
                        claimed_origin_node_id: None,
                    },
                    &resource,
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                let is_owner = authenticated_peer_node_id
                    .is_some_and(|auth_id| self.is_workspace_owner_peer(&workspace_id, auth_id));
                if !is_owner {
                    tracing::warn!(
                        workspace_id = %workspace_id,
                        peer = ?authenticated_peer_node_id,
                        "dropping WorkspaceFilesChanged from non-owner peer"
                    );
                    return MeshFrame::Unsupported {
                        message: format!(
                            "workspace '{workspace_id}' is not owned by authenticated peer"
                        ),
                    };
                }
                self.emit_event(
                    "workspace.files_changed",
                    &workspace_id,
                    format!("Files changed in {workspace_id}:{rel_dir}"),
                    serde_json::json!({
                        "workspace_id": workspace_id,
                        "rel_dir": rel_dir,
                    }),
                );
                MeshFrame::Heartbeat {
                    node_id: self.node_id.clone(),
                    timestamp: Utc::now(),
                }
            }
            MeshFrame::DispatchUpdated { dispatch } => {
                let resource = if dispatch.resolved_pane_id.is_empty() {
                    ResourceRef::local_node()
                } else {
                    ResourceRef::Pane {
                        pane_id: dispatch.resolved_pane_id.clone(),
                    }
                };
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ForwardRequest {
                        kind: "DispatchUpdated",
                        claimed_origin_node_id: None,
                    },
                    &resource,
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                self.handle_incoming_dispatch_updated(*dispatch, authenticated_peer_node_id);
                MeshFrame::Heartbeat {
                    node_id: self.node_id.clone(),
                    timestamp: Utc::now(),
                }
            }
            MeshFrame::SyncUserSettings { doc } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::SyncPush("SyncUserSettings"),
                    &ResourceRef::local_node(),
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                let merged = self.handle_incoming_sync_user_settings(*doc);
                MeshFrame::SyncUserSettings {
                    doc: Box::new(merged),
                }
            }
            MeshFrame::SyncDynamicVars {
                kind,
                source_node_id,
                source_instance_id,
                vars,
                generation,
            } => {
                // SECURITY INVARIANT: CredentialRelay never crosses a user boundary.
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::CredentialRelay {
                        claimed_origin_node_id: Some(source_node_id.clone()),
                    },
                    &ResourceRef::local_node(),
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                match self.handle_incoming_sync_dynamic_vars(
                    authenticated_peer_node_id,
                    kind,
                    &source_node_id,
                    source_instance_id.as_deref(),
                    vars,
                    generation,
                ) {
                    Ok(_) => MeshFrame::Heartbeat {
                        node_id: self.node_id.clone(),
                        timestamp: Utc::now(),
                    },
                    Err(reason) => MeshFrame::Reject { reason },
                }
            }
            MeshFrame::ControlUpgrade {
                target_version,
                artifact_url,
                sha256,
                dry_run,
            } => {
                // C5 security: L0 control upgrade over Mesh is strictly limited to
                // cryptographically verified mTLS + paired peers.
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("ControlUpgrade"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::ControlUpgradeAck {
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        message: reason.to_string(),
                    };
                }
                let auth_id = authenticated_peer_node_id.unwrap_or("unknown");
                let ver = target_version
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("latest")
                    .to_string();
                if dry_run {
                    return MeshFrame::ControlUpgradeAck {
                        accepted: true,
                        strategy: L0_STRATEGY_DRY_RUN.to_string(),
                        message: format!(
                            "dry-run ControlUpgrade validated for {}/{} -> {ver}",
                            std::env::consts::OS,
                            std::env::consts::ARCH
                        ),
                    };
                }
                let outcome = self
                    .handle_local_release_upgrade(Some(ver), artifact_url, sha256)
                    .await;
                if outcome.succeeded {
                    self.record_audit(auth_id, "daemon.control_upgrade", "local", &outcome.message);
                    MeshFrame::ControlUpgradeAck {
                        accepted: true,
                        strategy: L0_STRATEGY_IN_PLACE_RELEASE.to_string(),
                        message: outcome.message,
                    }
                } else {
                    MeshFrame::ControlUpgradeAck {
                        accepted: false,
                        strategy: L0_STRATEGY_UPGRADE_FAILED.to_string(),
                        message: outcome.message,
                    }
                }
            }
            MeshFrame::ControlRestart { request_id } => {
                // R3 security: L0 remote restart over Mesh is strictly limited to
                // cryptographically verified mTLS + paired peers (allowed in control_only).
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("ControlRestart"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::ControlRestartAck {
                        request_id,
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        pid: None,
                        app_version: None,
                        message: reason.to_string(),
                    };
                }
                let auth_id = authenticated_peer_node_id.unwrap_or("unknown");
                match self.resolve_self_daemon_binary() {
                    Ok(bin) => {
                        let msg = format!(
                            "Scheduled detached self-restart of {} (detached runners remain alive)",
                            bin.display()
                        );
                        self.record_audit(auth_id, "daemon.control_restart", "local", &msg);
                        self.schedule_detached_self_restart(bin);
                        MeshFrame::ControlRestartAck {
                            request_id,
                            accepted: true,
                            strategy: L0_STRATEGY_SELF_RESTART.to_string(),
                            pid: Some(std::process::id()),
                            app_version: Some(DAEMON_VERSION.to_string()),
                            message: msg,
                        }
                    }
                    Err(err) => MeshFrame::ControlRestartAck {
                        request_id,
                        accepted: false,
                        strategy: L0_STRATEGY_RESTART_UNAVAILABLE.to_string(),
                        pid: Some(std::process::id()),
                        app_version: Some(DAEMON_VERSION.to_string()),
                        message: err,
                    },
                }
            }
            MeshFrame::ControlUpgradeStatus { request_id } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("ControlUpgradeStatus"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: false,
                        has_record: false,
                        phase: String::new(),
                        result: String::new(),
                        rolled_back: false,
                        previous_version: None,
                        target_version: None,
                        message: reason.to_string(),
                        started_at: None,
                        completed_at: None,
                    };
                }
                match self.read_upgrade_result() {
                    Some(rec) => MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: true,
                        has_record: true,
                        phase: rec.phase,
                        result: rec.result,
                        rolled_back: rec.rolled_back,
                        previous_version: rec.previous_version,
                        target_version: rec.target_version,
                        message: rec.message,
                        started_at: Some(rec.started_at),
                        completed_at: rec.completed_at,
                    },
                    None => MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: true,
                        has_record: false,
                        phase: "idle".to_string(),
                        result: "none".to_string(),
                        rolled_back: false,
                        previous_version: None,
                        target_version: None,
                        message: "no upgrade recorded on this node".to_string(),
                        started_at: None,
                        completed_at: None,
                    },
                }
            }
            MeshFrame::ControlRollback { request_id } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("ControlRollback"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::ControlRollbackAck {
                        request_id,
                        accepted: false,
                        restored_binaries: Vec::new(),
                        message: reason.to_string(),
                    };
                }
                let auth_id = authenticated_peer_node_id.unwrap_or("unknown");
                match self.perform_local_rollback() {
                    Ok((restored, msg)) => {
                        self.record_audit(auth_id, "daemon.control_rollback", "local", &msg);
                        MeshFrame::ControlRollbackAck {
                            request_id,
                            accepted: true,
                            restored_binaries: restored,
                            message: msg,
                        }
                    }
                    Err(err) => MeshFrame::ControlRollbackAck {
                        request_id,
                        accepted: false,
                        restored_binaries: Vec::new(),
                        message: err,
                    },
                }
            }
            MeshFrame::ControlDiagnostics {
                request_id,
                tail_lines,
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("ControlDiagnostics"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::ControlDiagnosticsAck {
                        request_id,
                        accepted: false,
                        app_version: String::new(),
                        pid: 0,
                        uptime_secs: 0,
                        last_upgrade_result: None,
                        log_tail: Vec::new(),
                        message: reason.to_string(),
                    };
                }
                let (uptime_secs, last_upgrade_result, log_tail) =
                    self.collect_local_diagnostics(tail_lines);
                MeshFrame::ControlDiagnosticsAck {
                    request_id,
                    accepted: true,
                    app_version: DAEMON_VERSION.to_string(),
                    pid: std::process::id(),
                    uptime_secs,
                    last_upgrade_result,
                    log_tail,
                    message: "ok".to_string(),
                }
            }
            MeshFrame::StageBinaryChunk {
                transfer_id,
                binary_name,
                offset,
                total_size,
                data,
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("StageBinaryChunk"),
                    &ResourceRef::local_node(),
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                self.handle_stage_binary_chunk(transfer_id, binary_name, offset, total_size, data)
            }
            MeshFrame::CommitBinaryUpgrade {
                transfer_id,
                files,
                restart_daemon,
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("CommitBinaryUpgrade"),
                    &ResourceRef::local_node(),
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                self.handle_commit_binary_upgrade(transfer_id, files, restart_daemon)
            }
            MeshFrame::ListArtifacts {
                request_id,
                version,
                os,
                arch,
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("ListArtifacts"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::ListArtifactsAck {
                        request_id,
                        accepted: false,
                        manifests: Vec::new(),
                        error: Some(reason.to_string()),
                    };
                }
                let data_dir = self.config.data_dir.clone();
                let manifests = tokio::task::spawn_blocking(move || {
                    crate::artifacts::list_available_artifacts(
                        &data_dir,
                        DAEMON_VERSION,
                        version.as_deref(),
                        os.as_deref(),
                        arch.as_deref(),
                    )
                })
                .await
                .unwrap_or_default();
                MeshFrame::ListArtifactsAck {
                    request_id,
                    accepted: true,
                    manifests,
                    error: None,
                }
            }
            MeshFrame::FetchArtifactChunk {
                request_id,
                manifest_id,
                file_name,
                offset,
                max_len,
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("FetchArtifactChunk"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::FetchArtifactChunkAck {
                        request_id,
                        manifest_id,
                        file_name,
                        offset,
                        total_size: 0,
                        sha256: String::new(),
                        data: Vec::new(),
                        eof: true,
                        error: Some(reason.to_string()),
                    };
                }
                let data_dir = self.config.data_dir.clone();
                let req_manifest_id = manifest_id.clone();
                let req_file_name = file_name.clone();
                let chunk_res = tokio::task::spawn_blocking(move || {
                    crate::artifacts::read_artifact_chunk(
                        &data_dir,
                        &req_manifest_id,
                        &req_file_name,
                        offset,
                        max_len,
                    )
                })
                .await
                .unwrap_or_else(|e| Err(format!("artifact chunk task failed: {e}")));
                match chunk_res {
                    Ok((data, total_size, sha256, eof)) => MeshFrame::FetchArtifactChunkAck {
                        request_id,
                        manifest_id,
                        file_name,
                        offset,
                        total_size,
                        sha256,
                        data,
                        eof,
                        error: None,
                    },
                    Err(err) => MeshFrame::FetchArtifactChunkAck {
                        request_id,
                        manifest_id,
                        file_name,
                        offset,
                        total_size: 0,
                        sha256: String::new(),
                        data: Vec::new(),
                        eof: true,
                        error: Some(err),
                    },
                }
            }
            MeshFrame::StageUpgrade {
                request_id,
                transfer_id,
                files,
                target_version,
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("StageUpgrade"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::StageUpgradeAck {
                        request_id,
                        transfer_id,
                        staged: false,
                        verified_files: Vec::new(),
                        error: Some(reason.to_string()),
                    };
                }
                self.handle_stage_upgrade(request_id, transfer_id, files, target_version)
            }
            MeshFrame::ActivateUpgrade {
                request_id,
                transfer_id,
                restart_daemon,
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::ControlPlane("ActivateUpgrade"),
                    &ResourceRef::local_node(),
                ) {
                    return MeshFrame::ActivateUpgradeAck {
                        request_id,
                        transfer_id,
                        activated: false,
                        installed_dir: String::new(),
                        new_version: None,
                        restarting: false,
                        rolled_back: false,
                        error: Some(reason.to_string()),
                    };
                }
                self.handle_activate_upgrade(request_id, transfer_id, restart_daemon)
            }
            other => match self
                .mesh
                .handle_incoming_authenticated_with_applied(other, authenticated_peer_node_id)
            {
                Ok((reply, applied)) => {
                    if applied > 0 {
                        let peer_id = authenticated_peer_node_id.unwrap_or("mesh");
                        self.emit_event(
                            "mesh.synced",
                            peer_id,
                            format!("Applied {applied} inbound Mesh update(s)"),
                            serde_json::json!({ "applied": applied }),
                        );
                    }
                    reply
                }
                Err(e) => MeshFrame::Reject {
                    reason: e.to_string(),
                },
            },
        }
    }

    pub async fn sync_mesh_and_refresh_caches(&self) -> Result<MeshSyncReport, String> {
        self.sync_mesh_inner(true).await
    }

    pub async fn sync_mesh_background(&self) -> Result<MeshSyncReport, String> {
        self.sync_mesh_inner(false).await
    }

    pub(crate) async fn sync_mesh_inner(&self, force_all: bool) -> Result<MeshSyncReport, String> {
        let sum = if force_all {
            self.mesh.sync_all_peers_force().await
        } else {
            self.mesh.sync_all_peers().await
        }
        .map_err(|e| e.to_string())?;
        let report = MeshSyncReport {
            peers_checked: sum.peers_checked,
            peers_online: sum.peers_online,
            peers_offline: sum.peers_offline,
            events_pulled: sum.events_pulled,
            events_pushed: sum.events_pushed,
        };
        if report.events_pulled > 0
            || report.events_pushed > 0
            || report.peers_offline > 0
            || sum.peers_foreign > 0
            || sum.status_changed
        {
            self.emit_event(
                "mesh.synced",
                &self.node_id,
                format!(
                    "Mesh sync: {}/{} online (foreign {}, pulled {}, pushed {})",
                    report.peers_online,
                    report.peers_checked,
                    sum.peers_foreign,
                    report.events_pulled,
                    report.events_pushed
                ),
                serde_json::json!({
                    "online": report.peers_online,
                    "offline": report.peers_offline,
                    "foreign": sum.peers_foreign,
                    "pulled": report.events_pulled,
                    "pushed": report.events_pushed
                }),
            );
        }
        self.trigger_pending_peer_auto_upgrades();
        self.sync_peer_envs(false).await;
        if let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) {
            let has_online = report.peers_online > 0;
            tokio::spawn(async move {
                engine.reconcile_online_peer_mirrors().await;
                if has_online {
                    engine.reconcile_remote_dispatches(None).await;
                }
            });
        }
        Ok(report)
    }

    fn peer_owns_server_id(
        peer_server_id: &str,
        peer_node_id: Option<&str>,
        record_server_id: &str,
    ) -> bool {
        record_server_id == "local"
            || record_server_id == peer_server_id
            || peer_node_id.is_some_and(|nid| record_server_id == nid)
    }

    fn local_mirror_belongs_to_peer(
        &self,
        peer_server_id: &str,
        peer_node_id: Option<&str>,
        record_server_id: &str,
    ) -> bool {
        if self.is_local_server_id(record_server_id) {
            return false;
        }
        record_server_id == peer_server_id
            || peer_node_id.is_some_and(|nid| record_server_id == nid)
    }

    /// Reconcile local mirrored panes for `peer_server_id` against the authoritative list returned
    /// by that peer. Returns `(upserted, deleted)`.
    pub(crate) fn apply_authoritative_peer_panes(
        &self,
        peer_server_id: &str,
        peer_node_id: Option<&str>,
        remote_panes: Vec<PaneRecord>,
    ) -> (usize, usize) {
        let mut authoritative_ids = std::collections::HashSet::new();
        let mut upserted = 0usize;
        for mut pane in remote_panes {
            if !Self::peer_owns_server_id(peer_server_id, peer_node_id, &pane.server_id) {
                continue;
            }
            pane.server_id = peer_server_id.to_string();
            pane.runner_socket = None;
            authoritative_ids.insert(pane.id.clone());
            if self.persist_remote_pane_mirror(&pane).is_ok() {
                upserted += 1;
            }
        }
        let mut deleted = 0usize;
        if let Ok(local_panes) = self.store.list_panes() {
            for existing in local_panes {
                if self.local_mirror_belongs_to_peer(
                    peer_server_id,
                    peer_node_id,
                    &existing.server_id,
                ) && !authoritative_ids.contains(&existing.id)
                    && self.store.delete_pane(&existing.id).unwrap_or(false)
                {
                    deleted += 1;
                }
            }
        }
        (upserted, deleted)
    }

    /// Reconcile local mirrored workspaces for `peer_server_id` against the authoritative list
    /// returned by that peer. Returns `(upserted, deleted)`.
    pub(crate) fn apply_authoritative_peer_workspaces(
        &self,
        peer_server_id: &str,
        peer_node_id: Option<&str>,
        remote_workspaces: Vec<tmate_domain::WorkspaceRecord>,
    ) -> (usize, usize) {
        let mut authoritative_ids = std::collections::HashSet::new();
        let mut upserted = 0usize;
        for mut ws in remote_workspaces {
            if !Self::peer_owns_server_id(peer_server_id, peer_node_id, &ws.primary_server_id) {
                continue;
            }
            ws.primary_server_id = peer_server_id.to_string();
            authoritative_ids.insert(ws.id.clone());
            if self.persist_remote_workspace_mirror(&ws).is_ok() {
                upserted += 1;
            }
        }
        let mut deleted = 0usize;
        if let Ok(local_workspaces) = self.store.list_workspaces() {
            for existing in local_workspaces {
                if self.local_mirror_belongs_to_peer(
                    peer_server_id,
                    peer_node_id,
                    &existing.primary_server_id,
                ) && !authoritative_ids.contains(&existing.id)
                    && self.store.delete_workspace(&existing.id).unwrap_or(false)
                {
                    deleted += 1;
                }
            }
        }
        (upserted, deleted)
    }

    /// Reconcile remote pane & workspace mirrors for peers that have just transitioned to Online
    /// (and once on startup for already-online peers). Uses existing L1 forwarding (`ListPanes` /
    /// `ListWorkspaces`) with bounded timeouts so it never blocks sync or fails on older peers.
    pub(crate) async fn reconcile_online_peer_mirrors(&self) {
        let Ok(servers) = self.store.list_servers() else {
            return;
        };
        self.reconcile_peer_mirrors_for_servers(servers).await;
    }

    pub(crate) async fn reconcile_peer_mirrors_for_servers(&self, servers: Vec<ServerRecord>) {
        let online_ids: std::collections::HashSet<String> = servers
            .iter()
            .filter(|s| {
                !self.is_local_server_id(&s.id)
                    && s.status == ServerStatus::Online
                    && s.mesh_addr.is_some()
            })
            .map(|s| s.id.clone())
            .collect();

        let peers_to_reconcile: Vec<(String, Option<String>, String)> = {
            let mut reconciled = self
                .peer_mirror_reconciled
                .lock()
                .expect("peer_mirror_reconciled lock");
            // Drop peers that went offline so they reconcile again upon reconnecting.
            reconciled.retain(|id| online_ids.contains(id));

            let mut todo = Vec::new();
            for s in &servers {
                if !online_ids.contains(&s.id) {
                    continue;
                }
                if reconciled.contains(&s.id) {
                    continue;
                }
                if let Some(addr) = s.mesh_addr.clone() {
                    reconciled.insert(s.id.clone());
                    todo.push((s.id.clone(), s.node_id.clone(), addr));
                }
            }
            todo
        };

        const PEER_RECONCILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        for (peer_id, peer_node_id, peer_addr) in peers_to_reconcile {
            let mut panes_deleted = 0usize;
            let mut ws_deleted = 0usize;
            let mut any_ok = false;
            let mut transport_failed = false;

            match tokio::time::timeout(
                PEER_RECONCILE_TIMEOUT,
                self.forward_request_to_peer(&peer_addr, ClientRequest::ListPanes),
            )
            .await
            {
                Ok(ClientResponse::Panes(remote_panes)) => {
                    any_ok = true;
                    let (_, del) = self.apply_authoritative_peer_panes(
                        &peer_id,
                        peer_node_id.as_deref(),
                        remote_panes,
                    );
                    panes_deleted = del;
                }
                Ok(ClientResponse::Error { code, .. }) if code == "mesh_forward" => {
                    transport_failed = true;
                }
                Err(_) => {
                    transport_failed = true;
                }
                Ok(_) => {}
            }

            match tokio::time::timeout(
                PEER_RECONCILE_TIMEOUT,
                self.forward_request_to_peer(&peer_addr, ClientRequest::ListWorkspaces),
            )
            .await
            {
                Ok(ClientResponse::Workspaces(remote_workspaces)) => {
                    any_ok = true;
                    let (_, del) = self.apply_authoritative_peer_workspaces(
                        &peer_id,
                        peer_node_id.as_deref(),
                        remote_workspaces,
                    );
                    ws_deleted = del;
                }
                Ok(ClientResponse::Error { code, .. }) if code == "mesh_forward" => {
                    transport_failed = true;
                }
                Err(_) => {
                    transport_failed = true;
                }
                Ok(_) => {}
            }

            if !any_ok {
                if transport_failed {
                    // Allow a retry on the next sync cycle if the peer timed out transiently.
                    self.peer_mirror_reconciled
                        .lock()
                        .expect("peer_mirror_reconciled lock")
                        .remove(&peer_id);
                }
                continue;
            }

            if panes_deleted > 0 || ws_deleted > 0 {
                tracing::info!(
                    peer = %peer_id,
                    panes_deleted,
                    ws_deleted,
                    "reconciled stale remote mirrors against authoritative peer state"
                );
                self.emit_event(
                    "mesh.mirror_reconciled",
                    &peer_id,
                    format!(
                        "Reconciled remote mirrors for {peer_id} (pruned {panes_deleted} panes, {ws_deleted} workspaces)"
                    ),
                    serde_json::json!({
                        "server_id": peer_id,
                        "panes_deleted": panes_deleted,
                        "workspaces_deleted": ws_deleted,
                    }),
                );
            }
        }
    }

    pub fn notify_turn_started(&self, pane_id: &str) {
        self.agent_control.notify_turn_started(pane_id);
    }

    pub fn notify_turn_completed(&self, pane_id: &str) {
        self.agent_control.notify_turn_completed(pane_id);
    }

    pub fn drain_agent_contexts(&self, pane_id: &str) -> Vec<String> {
        self.agent_control
            .drain_context(pane_id)
            .into_iter()
            .collect()
    }

    pub fn is_runner_incompatible(&self, pane_id: &str) -> bool {
        self.incompatible_runners
            .lock()
            .expect("incompatible_runners lock")
            .iter()
            .any(|r| r.pane_id == pane_id || r.runner_id == pane_id)
    }

    pub(crate) fn isolated_server_ids_from(
        servers: &[ServerRecord],
    ) -> std::collections::HashSet<String> {
        let mut isolated = std::collections::HashSet::new();
        for s in servers {
            if s.status == ServerStatus::Foreign {
                isolated.insert(s.id.clone());
                if let Some(nid) = s.node_id.as_deref() {
                    isolated.insert(nid.to_string());
                }
                if let Some(slug) = s.server_slug.as_deref() {
                    isolated.insert(slug.to_string());
                }
            }
        }
        isolated
    }

    pub(crate) fn load_isolated_server_ids(&self) -> std::collections::HashSet<String> {
        // Persisted `ServerRecord.status == Foreign` is the single source of truth across
        // daemon restarts (in-memory `incompatible_peers` starts empty after restart).
        self.store
            .list_servers()
            .map(|servers| Self::isolated_server_ids_from(&servers))
            .unwrap_or_default()
    }

    pub(crate) fn is_server_isolated_in(
        &self,
        isolated: &std::collections::HashSet<String>,
        server_id: &str,
        node_id: Option<&str>,
    ) -> bool {
        self.mesh.is_peer_incompatible(server_id, node_id)
            || isolated.contains(server_id)
            || node_id.is_some_and(|nid| isolated.contains(nid))
    }

    pub(crate) fn is_pane_isolated_in(
        &self,
        isolated: &std::collections::HashSet<String>,
        sess: &PaneRecord,
    ) -> bool {
        self.is_runner_incompatible(&sess.id)
            || self.is_server_isolated_in(isolated, &sess.server_id, None)
    }

    pub fn is_server_isolated(&self, server_id: &str, node_id: Option<&str>) -> bool {
        if self.mesh.is_peer_incompatible(server_id, node_id) {
            return true;
        }
        let isolated = self.load_isolated_server_ids();
        self.is_server_isolated_in(&isolated, server_id, node_id)
    }

    pub fn is_pane_isolated(&self, sess: &PaneRecord) -> bool {
        if self.is_runner_incompatible(&sess.id) {
            return true;
        }
        let isolated = self.load_isolated_server_ids();
        self.is_pane_isolated_in(&isolated, sess)
    }

    pub fn record_incompatible_runner(&self, info: IncompatibleRunnerInfo) {
        let mut guard = self
            .incompatible_runners
            .lock()
            .expect("incompatible_runners lock");
        if let Some(existing) = guard
            .iter_mut()
            .find(|r| r.pane_id == info.pane_id || r.runner_id == info.runner_id)
        {
            *existing = info;
        } else {
            guard.push(info);
        }
    }

    pub fn incompatible_report(&self) -> IncompatibleEntitiesReport {
        let stored_servers = self.store.list_servers().unwrap_or_default();
        let mut peers = self.mesh.list_incompatible_peers();

        // Backfill empty app_version from persisted ServerRecord.daemon_version so
        // `tmate compat ls` shows `v0.2.4+hash` instead of `unknown` when known.
        for peer in &mut peers {
            if peer.app_version.trim().is_empty()
                && let Some(ver) = stored_servers
                    .iter()
                    .find(|s| {
                        s.id == peer.server_id
                            || s.node_id.as_deref() == Some(peer.node_id.as_str())
                            || (!peer.mesh_addr.is_empty()
                                && s.mesh_addr.as_deref() == Some(peer.mesh_addr.as_str()))
                    })
                    .and_then(|s| s.daemon_version.as_deref())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            {
                peer.app_version = ver.to_string();
            }
        }

        // Synthesize entries for persisted Foreign servers that have not yet been probed
        // in-memory after a daemon restart so `tmate status` / `tmate compat ls` stay
        // consistent with `ServerRecord.status == Foreign`.
        for srv in &stored_servers {
            if srv.status != ServerStatus::Foreign {
                continue;
            }
            let already_listed = peers.iter().any(|p| {
                p.server_id == srv.id
                    || srv.node_id.as_deref() == Some(p.node_id.as_str())
                    || (srv.mesh_addr.is_some()
                        && srv.mesh_addr.as_deref() == Some(p.mesh_addr.as_str()))
            });
            if !already_listed {
                peers.push(tmate_protocol::IncompatiblePeerInfo {
                    server_id: srv.id.clone(),
                    display_name: srv.display_name.clone(),
                    node_id: srv.node_id.clone().unwrap_or_else(|| srv.id.clone()),
                    mesh_addr: srv.mesh_addr.clone().unwrap_or_default(),
                    protocol_version: 0,
                    min_supported_protocol: 0,
                    app_version: srv.daemon_version.clone().unwrap_or_default(),
                    reason: "older version; needs update over SSH".to_string(),
                    detected_at_ms: srv.name_updated_at_ms,
                    foreign: true,
                });
            }
        }

        IncompatibleEntitiesReport {
            peers,
            runners: self
                .incompatible_runners
                .lock()
                .expect("incompatible_runners lock")
                .clone(),
            ignore_incompatible: self.ignore_incompatible_policy.load(Ordering::Relaxed),
            local_protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            local_app_version: DAEMON_VERSION.to_string(),
        }
    }

    /// Drain compatible-older peer candidates queued during Mesh handshakes and trigger
    /// debounced background rolling auto-upgrade (15-minute per-peer cooldown).
    pub fn trigger_pending_peer_auto_upgrades(&self) {
        const AUTO_UPGRADE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(15 * 60);
        let candidates = self.mesh.take_upgrade_candidates();
        if candidates.is_empty() {
            return;
        }
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let now = std::time::Instant::now();
        for peer_id in candidates {
            {
                let mut attempts = self
                    .auto_upgrade_last_attempt
                    .lock()
                    .expect("auto_upgrade_last_attempt lock");
                if let Some(last) = attempts.get(&peer_id)
                    && now.duration_since(*last) < AUTO_UPGRADE_BACKOFF
                {
                    continue;
                }
                attempts.insert(peer_id.clone(), now);
            }
            let eng = Arc::clone(&engine);
            tokio::spawn(async move {
                tracing::info!(
                    peer_id = %peer_id,
                    "triggering automatic rolling upgrade for compatible older peer"
                );
                let resp = eng
                    .handle_upgrade_node(peer_id.clone(), UpdateSource::Auto, None, None)
                    .await;
                match resp {
                    Ok(outcome) => {
                        tracing::info!(
                            peer_id = %peer_id,
                            succeeded = outcome.succeeded,
                            method = %outcome.method,
                            "automatic peer rolling upgrade completed"
                        );
                    }
                    Err((code, message)) => {
                        tracing::warn!(
                            peer_id = %peer_id,
                            %code,
                            %message,
                            "automatic peer rolling upgrade skipped/failed (will respect backoff)"
                        );
                    }
                }
            });
        }
    }

    pub(crate) async fn handle_cleanup_incompatible_runner(
        &self,
        pane_id: String,
    ) -> ClientResponse {
        let removed = {
            let mut guard = self
                .incompatible_runners
                .lock()
                .expect("incompatible_runners lock");
            let idx = guard
                .iter()
                .position(|r| r.pane_id == pane_id || r.runner_id == pane_id);
            idx.map(|i| guard.remove(i))
        };
        let Some(info) = removed else {
            return err_resp(
                "not_found",
                format!("incompatible runner '{pane_id}' not found"),
            );
        };

        // Best-effort graceful terminate over runner IPC, then OS kill by PID.
        let _ = send_runner_request(&info.endpoint, &RunnerRequest::Terminate).await;
        if info.pid > 0 {
            #[cfg(windows)]
            {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &info.pid.to_string(), "/F"])
                    .output();
            }
            #[cfg(unix)]
            {
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &info.pid.to_string()])
                    .output();
            }
        }

        // Remove stale descriptor file and mark stored session completed.
        let desc_path = self
            .config
            .data_dir
            .join("runners")
            .join(format!("{}.json", info.runner_id));
        let _ = std::fs::remove_file(&desc_path);
        if let Ok(Some(mut session)) = self.store.get_pane(&info.pane_id) {
            session.status = PaneStatus::Completed;
            session.runner_socket = None;
            session.updated_at = Utc::now();
            let _ = self.persist_local_pane(&session);
            self.prune_closed_pane_from_teams(&session.id);
        }

        ClientResponse::Ok {
            message: format!(
                "Terminated and cleaned up incompatible runner {} (pane {})",
                info.runner_id, info.pane_id
            ),
        }
    }

    pub(crate) fn handle_forget_incompatible_peer(&self, node_id: String) -> ClientResponse {
        let peer_label = self
            .mesh
            .list_incompatible_peers()
            .into_iter()
            .find(|p| p.node_id == node_id)
            .map(|p| p.display_name)
            .filter(|n| !n.trim().is_empty() && !n.to_ascii_lowercase().starts_with("node-"))
            .unwrap_or_else(|| self.display_server_slug(&node_id));
        let mut removed = self.mesh.forget_incompatible_peer(&node_id);
        // Also tombstone and remove any stale server record matching this node_id.
        if let Ok(servers) = self.store.list_servers() {
            for srv in servers {
                if srv.node_id.as_deref() == Some(node_id.as_str()) || srv.id == node_id {
                    self.mesh.forget_peer(
                        &srv.id,
                        srv.node_id.as_deref(),
                        srv.mesh_addr.as_deref(),
                    );
                    if self.store.remove_server(&srv.id).is_ok()
                        && srv.status == ServerStatus::Foreign
                    {
                        removed = true;
                    }
                }
            }
        }
        if removed {
            ClientResponse::Ok {
                message: format!("Forgot incompatible peer '{peer_label}'"),
            }
        } else {
            err_resp(
                "not_found",
                format!("incompatible peer '{peer_label}' not found"),
            )
        }
    }

    pub(crate) fn handle_apply_incoming_delta(
        &self,
        workspace_name: String,
        target_root: Option<String>,
        delta_json: String,
        read_only_slot: bool,
    ) -> MeshFrame {
        let delta: WorkspaceDelta = match serde_json::from_str(&delta_json) {
            Ok(d) => d,
            Err(e) => {
                return MeshFrame::Reject {
                    reason: format!("invalid workspace delta json: {e}"),
                };
            }
        };
        let expand_tilde = |raw: String| -> PathBuf {
            let trimmed = raw.trim();
            if trimmed == "~" {
                dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
            } else if let Some(rest) = trimmed.strip_prefix("~/") {
                dirs::home_dir()
                    .map(|h| h.join(rest))
                    .unwrap_or_else(|| PathBuf::from(trimmed))
            } else {
                PathBuf::from(trimmed)
            }
        };

        let (target_dir, patches_applied) = if read_only_slot {
            let slot_dir = target_root.map(expand_tilde).unwrap_or_else(|| {
                self.config
                    .data_dir
                    .join("remote-verify-slots")
                    .join(format!("{workspace_name}--ro"))
            });
            let patches = match apply_workspace_delta(&delta, &slot_dir) {
                Ok(n) => n,
                Err(e) => {
                    return MeshFrame::Reject {
                        reason: format!("failed to apply workspace delta: {e}"),
                    };
                }
            };
            (slot_dir, patches)
        } else {
            let isolated_fallback = self
                .config
                .data_dir
                .join("workspaces")
                .join(&workspace_name);
            let requested = target_root.map(expand_tilde);
            let home_dir = dirs::home_dir();
            match resolve_and_apply_workspace_delta(
                &delta,
                requested.as_deref(),
                &isolated_fallback,
                home_dir.as_deref(),
            ) {
                Ok(outcome) => (outcome.target_path, outcome.patches_applied),
                Err(e) => {
                    return MeshFrame::Reject {
                        reason: format!("failed to apply workspace delta: {e}"),
                    };
                }
            }
        };
        let workspace = if read_only_slot {
            None
        } else {
            scan_workspace(&self.node_id, &target_dir, Some(workspace_name.clone()))
                .ok()
                .inspect(|ws| {
                    let _ = self.persist_local_workspace(ws);
                })
        };
        self.emit_event(
            if read_only_slot {
                "workspace.remote_verify_received"
            } else {
                "workspace.handoff_received"
            },
            &workspace_name,
            format!(
                "Materialized workspace delta '{}' at {} ({} patches)",
                workspace_name,
                target_dir.display(),
                patches_applied
            ),
            serde_json::json!({ "patches": patches_applied, "read_only_slot": read_only_slot }),
        );
        MeshFrame::ApplyWorkspaceDeltaAck {
            target_path: target_dir.to_string_lossy().to_string(),
            patches_applied,
            workspace,
        }
    }
}

/// Classify a forwarded L1 `ClientRequest` arriving inside `MeshFrame::ForwardRequest`
/// into an `(Action, ResourceRef)` pair keyed by stable IDs for the authz chokepoint.
fn classify_forwarded_request(
    origin_node_id: &str,
    request: &ClientRequest,
) -> (
    tmate_domain::authz::Action,
    tmate_domain::authz::ResourceRef,
) {
    use tmate_domain::authz::{Action, ResourceRef};
    let origin = Some(origin_node_id.to_string());
    match request {
        ClientRequest::ReadTerminal { pane_id, .. }
        | ClientRequest::ReadTerminalHistory { pane_id, .. }
        | ClientRequest::SearchTerminalHistory { pane_id, .. }
        | ClientRequest::ResizeTerminal { pane_id, .. } => (
            Action::PtyAttach {
                claimed_origin_node_id: origin,
            },
            ResourceRef::Pane {
                pane_id: pane_id.clone(),
            },
        ),
        ClientRequest::WriteTerminal { pane_id, .. } => (
            Action::PtyInput {
                claimed_origin_node_id: origin,
            },
            ResourceRef::Pane {
                pane_id: pane_id.clone(),
            },
        ),
        ClientRequest::SendTeamMessage { team_id, .. }
        | ClientRequest::UpdateTeam { team_id, .. }
        | ClientRequest::DeleteTeam { team_id }
        | ClientRequest::AddTeamMember { team_id, .. }
        | ClientRequest::RemoveTeamMember { team_id, .. } => (
            Action::TeamChatSend {
                claimed_origin_node_id: origin,
            },
            ResourceRef::Team {
                team_id: team_id.clone(),
            },
        ),
        ClientRequest::CreateTeam { .. }
        | ClientRequest::CancelDispatch { .. }
        | ClientRequest::AwaitDispatch { .. }
        | ClientRequest::ListDispatches { .. } => (
            Action::TeamChatSend {
                claimed_origin_node_id: origin,
            },
            ResourceRef::local_node(),
        ),
        ClientRequest::CreateDispatch { target_pane_id, .. } => (
            Action::TeamChatSend {
                claimed_origin_node_id: origin,
            },
            ResourceRef::Pane {
                pane_id: target_pane_id.clone(),
            },
        ),
        ClientRequest::RequestDynamicCredentialUse { .. }
        | ClientRequest::ToggleDynamicCredential { .. } => (
            Action::CredentialRelay {
                claimed_origin_node_id: origin,
            },
            ResourceRef::local_node(),
        ),
        ClientRequest::RenameWorkspace { workspace_id, .. }
        | ClientRequest::UpdateTabLayout { workspace_id, .. }
        | ClientRequest::SetWorkspaceAutoCheckpoint { workspace_id, .. }
        | ClientRequest::DeleteSelfEvolveWorktree { workspace_id } => (
            Action::ForwardRequest {
                kind: "WorkspaceOp",
                claimed_origin_node_id: origin,
            },
            ResourceRef::Workspace {
                workspace_id: workspace_id.clone(),
            },
        ),
        ClientRequest::WatchWorkspaceFiles { workspace_id, .. }
        | ClientRequest::UnwatchWorkspaceFiles { workspace_id, .. } => (
            Action::ForwardRequest {
                kind: "WorkspaceFilesWatch",
                claimed_origin_node_id: origin,
            },
            if workspace_id.is_empty() {
                ResourceRef::local_node()
            } else {
                ResourceRef::Workspace {
                    workspace_id: workspace_id.clone(),
                }
            },
        ),
        ClientRequest::ListWorkspaceFiles { .. }
        | ClientRequest::ReadWorkspaceFile { .. }
        | ClientRequest::GetWorkspaceDiff { .. } => (
            Action::ForwardRequest {
                kind: "WorkspaceOp",
                claimed_origin_node_id: origin,
            },
            ResourceRef::local_node(),
        ),
        ClientRequest::StopPane { pane_id }
        | ClientRequest::SplitPane {
            target_pane_id: pane_id,
            ..
        }
        | ClientRequest::EnqueuePaneContext { pane_id, .. }
        | ClientRequest::MarkPaneRead { pane_id } => (
            Action::ForwardRequest {
                kind: "PaneOp",
                claimed_origin_node_id: origin,
            },
            ResourceRef::Pane {
                pane_id: pane_id.clone(),
            },
        ),
        _ => (
            Action::ForwardRequest {
                kind: "ClientRequest",
                claimed_origin_node_id: origin,
            },
            ResourceRef::local_node(),
        ),
    }
}

#[cfg(test)]
mod authz_guard_tests {
    /// Extract the body of a `fn <fn_name>(` definition up to its matching closing brace
    /// and check that every `MeshFrame::` match arm calls `authorize(`.
    fn find_unprotected_mesh_arms(source: &str, fn_name: &str) -> Vec<String> {
        let marker = format!("fn {fn_name}(");
        let Some(fn_start) = source.find(&marker) else {
            return vec![format!("function `{fn_name}` not found")];
        };
        let rest = &source[fn_start..];
        let Some(match_pos) = rest.find("match frame {") else {
            return vec![format!("`match frame {{` not found inside `{fn_name}`")];
        };
        let after_match = &rest[match_pos + "match frame {".len()..];
        // Collect lines inside `match frame { ... }` tracking brace depth.
        let mut depth: i32 = 1;
        let mut match_body = String::new();
        for ch in after_match.chars() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            match_body.push(ch);
        }

        // Split top-level arms at brace depth 0 where a line starts with `MeshFrame::`.
        let mut arms: Vec<(String, String)> = Vec::new();
        let mut cur_arm: Option<(String, String)> = None;
        let mut arm_depth: i32 = 0;
        for line in match_body.lines() {
            let trimmed = line.trim();
            if arm_depth == 0
                && (trimmed.starts_with("MeshFrame::") || trimmed.starts_with("other =>"))
            {
                if let Some(prev) = cur_arm.take() {
                    arms.push(prev);
                }
                cur_arm = Some((trimmed.to_string(), String::new()));
            }
            if let Some((_, ref mut body)) = cur_arm {
                body.push_str(line);
                body.push('\n');
            }
            for ch in line.chars() {
                match ch {
                    '{' => arm_depth += 1,
                    '}' => arm_depth -= 1,
                    _ => {}
                }
            }
        }
        if let Some(last) = cur_arm {
            arms.push(last);
        }

        let mut missing = Vec::new();
        let mut checked = 0usize;
        for (header, body) in arms {
            // Skip delegation to `handle_incoming_authenticated_with_applied`, non-inbound reply
            // arms (`HelloAck | Welcome | ...`), and `MeshFrame::Unknown`.
            if header.starts_with("other =>")
                || header.starts_with("MeshFrame::HelloAck")
                || header.starts_with("MeshFrame::Unknown")
            {
                continue;
            }
            checked += 1;
            let has_call = body.lines().any(|line| {
                let code = line.split("//").next().unwrap_or("");
                code.contains("authorize(")
            });
            if !has_call {
                missing.push(header);
            }
        }
        if checked == 0 {
            missing.push(format!("no inbound MeshFrame arms parsed in `{fn_name}`"));
        }
        missing
    }

    #[test]
    fn inbound_mesh_handlers_route_through_authz_chokepoint() {
        let daemon_mesh_src = include_str!("mesh.rs");
        let daemon_missing = find_unprotected_mesh_arms(daemon_mesh_src, "handle_mesh_frame");
        assert!(
            daemon_missing.is_empty(),
            "apps/daemon/src/handlers/mesh.rs::handle_mesh_frame has inbound MeshFrame arm(s) bypassing authz::authorize: {daemon_missing:?}"
        );

        let mesh_sync_src = include_str!("../../../../crates/mesh-sync/src/lib.rs");
        let sync_missing =
            find_unprotected_mesh_arms(mesh_sync_src, "handle_incoming_authenticated_inner");
        assert!(
            sync_missing.is_empty(),
            "crates/mesh-sync/src/lib.rs::handle_incoming_authenticated_inner has inbound MeshFrame arm(s) bypassing authz::authorize: {sync_missing:?}"
        );
    }

    #[tokio::test]
    async fn authoritative_reconcile_upserts_present_prunes_stale_and_respects_ownership() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = dir.path().join("data");
        cfg.config_dir = dir.path().join("config");
        cfg.ipc_endpoint = dir.path().join("tm.sock").display().to_string();
        cfg.mesh_listen_addr = "127.0.0.1:0".into();
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        let now = Utc::now();
        // Seed: 1 local pane, 2 peer-a panes (one live, one stale ghost), 1 peer-b pane.
        let mk_pane = |id: &str, srv: &str, ws: &str, status: PaneStatus| PaneRecord {
            id: id.into(),
            server_id: srv.into(),
            workspace_id: ws.into(),
            status,
            created_at: now,
            updated_at: now,
            ..PaneRecord::default()
        };
        let mk_ws = |id: &str, srv: &str| tmate_domain::WorkspaceRecord {
            id: id.into(),
            name: id.into(),
            primary_server_id: srv.into(),
            root_path: format!("/tmp/{id}"),
            updated_at: now,
            ..Default::default()
        };

        engine
            .persist_local_pane(&mk_pane(
                "p-local",
                &engine.node_id,
                "ws-local",
                PaneStatus::Running,
            ))
            .unwrap();
        engine
            .persist_remote_pane_mirror(&mk_pane(
                "p-a-keep",
                "peer-a",
                "ws-a-keep",
                PaneStatus::Running,
            ))
            .unwrap();
        engine
            .persist_remote_pane_mirror(&mk_pane(
                "p-a-ghost",
                "peer-a",
                "ws-a-ghost",
                PaneStatus::Running,
            ))
            .unwrap();
        engine
            .persist_remote_pane_mirror(&mk_pane(
                "p-b-keep",
                "peer-b",
                "ws-b-keep",
                PaneStatus::Running,
            ))
            .unwrap();

        engine
            .persist_local_workspace(&mk_ws("ws-local", &engine.node_id))
            .unwrap();
        engine
            .persist_remote_workspace_mirror(&mk_ws("ws-a-keep", "peer-a"))
            .unwrap();
        engine
            .persist_remote_workspace_mirror(&mk_ws("ws-a-ghost", "peer-a"))
            .unwrap();
        engine
            .persist_remote_workspace_mirror(&mk_ws("ws-b-keep", "peer-b"))
            .unwrap();

        // peer-a reports: p-a-keep (now Completed), p-a-new (Running), plus a mirrored peer-b row
        // (which MUST be ignored because peer-a does not own peer-b).
        let (upserted_p, deleted_p) = engine.apply_authoritative_peer_panes(
            "peer-a",
            Some("node-peer-a"),
            vec![
                mk_pane("p-a-keep", "local", "ws-a-keep", PaneStatus::Completed),
                mk_pane("p-a-new", "node-peer-a", "ws-a-keep", PaneStatus::Running),
                mk_pane("p-b-forged", "peer-b", "ws-b-keep", PaneStatus::Completed),
            ],
        );
        assert_eq!(upserted_p, 2);
        assert_eq!(deleted_p, 1);

        assert_eq!(
            engine.store.get_pane("p-a-keep").unwrap().unwrap().status,
            PaneStatus::Completed
        );
        assert!(engine.store.get_pane("p-a-new").unwrap().is_some());
        assert!(engine.store.get_pane("p-a-ghost").unwrap().is_none());
        assert!(engine.store.get_pane("p-b-forged").unwrap().is_none());
        assert!(engine.store.get_pane("p-local").unwrap().is_some());
        assert!(engine.store.get_pane("p-b-keep").unwrap().is_some());

        // Same for workspaces.
        let (upserted_w, deleted_w) = engine.apply_authoritative_peer_workspaces(
            "peer-a",
            Some("node-peer-a"),
            vec![
                mk_ws("ws-a-keep", "local"),
                mk_ws("ws-a-new", "node-peer-a"),
                mk_ws("ws-b-forged", "peer-b"),
            ],
        );
        assert_eq!(upserted_w, 2);
        assert_eq!(deleted_w, 1);

        assert!(engine.store.get_workspace("ws-a-keep").unwrap().is_some());
        assert!(engine.store.get_workspace("ws-a-new").unwrap().is_some());
        assert!(engine.store.get_workspace("ws-a-ghost").unwrap().is_none());
        assert!(engine.store.get_workspace("ws-b-forged").unwrap().is_none());
        assert!(engine.store.get_workspace("ws-local").unwrap().is_some());
        assert!(engine.store.get_workspace("ws-b-keep").unwrap().is_some());
    }

    #[test]
    fn static_guard_catches_unprotected_inbound_mesh_arm() {
        let bad_src = r#"
            pub async fn handle_mesh_frame(&self, frame: MeshFrame) -> MeshFrame {
                match frame {
                    MeshFrame::ForwardRequest { .. } => {
                        authorize(&peer, action, &resource);
                        MeshFrame::Heartbeat { node_id: String::new(), timestamp: Utc::now() }
                    }
                    MeshFrame::ApplyWorkspaceDelta { .. } => {
                        // OOPS: forgot authorize()!
                        MeshFrame::Reject { reason: String::new() }
                    }
                }
            }
        "#;
        let missing = find_unprotected_mesh_arms(bad_src, "handle_mesh_frame");
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("ApplyWorkspaceDelta"));
    }
}
