use crate::*;

/// Server record a request was forwarded to, plus the node it was bound to and that node's Mesh
/// address, all taken from one `ServerRecord` snapshot so the address, the TLS identity the
/// request is sent to and the mirror write-back key can never belong to different nodes.
#[derive(Debug, Clone)]
pub(crate) struct ForwardPin {
    server_id: String,
    node_id: Option<String>,
    addr: String,
}

/// Events moved in one Mesh round beyond which freed heap is returned to the OS right away.
const LARGE_SYNC_EVENTS: usize = 256;

impl TmatedEngine {
    /// Handle an incoming Mesh frame authenticated by Mutual TLS (`peer_node_id` derived directly
    /// from the verified X.509 client certificate), enforcing identity binding & paired-peer trust
    /// on privileged cross-node requests (`ForwardRequest`, `CredentialProxyRelay`).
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
        let joined = self.mesh.join_peer(&peer_addr, &token, caps).await;
        // The join pull may have committed events even when it then failed.
        self.reconcile_team_report_events();
        self.spawn_delegation_reconcile(Vec::new());
        match joined {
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
                let merged =
                    self.handle_incoming_sync_user_settings(authenticated_peer_node_id, *doc);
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
            MeshFrame::SshAgentRelay { conn_id, seq, msg } => {
                // SECURITY INVARIANT: CredentialRelay never crosses a user boundary, and the
                // agent is only ever served to an mTLS-authenticated, paired peer.
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::CredentialRelay {
                        claimed_origin_node_id: None,
                    },
                    &ResourceRef::local_node(),
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                let Some(peer_node) =
                    authenticated_peer_node_id.filter(|id| self.mesh.is_paired_peer_node(id))
                else {
                    return MeshFrame::Reject {
                        reason: "ssh agent relay requires an authenticated paired peer".into(),
                    };
                };
                self.handle_ssh_agent_relay_frame(peer_node, conn_id, seq, msg)
                    .await
            }
            MeshFrame::SshAgentClose { conn_id } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::CredentialRelay {
                        claimed_origin_node_id: None,
                    },
                    &ResourceRef::local_node(),
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                if let Some(peer_node) = authenticated_peer_node_id {
                    self.handle_ssh_agent_close_frame(peer_node, &conn_id);
                }
                MeshFrame::Heartbeat {
                    node_id: self.node_id.clone(),
                    timestamp: Utc::now(),
                }
            }
            MeshFrame::SshAgentRelayResult { .. } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::CredentialRelay {
                        claimed_origin_node_id: None,
                    },
                    &ResourceRef::local_node(),
                ) {
                    return Self::deny_to_mesh_frame(reason);
                }
                MeshFrame::Reject {
                    reason: "unexpected SshAgentRelayResult request".into(),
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
                    // Same tag resolution, downgrade refusal and asset check as the real run.
                    let has_artifact_url = artifact_url
                        .as_deref()
                        .is_some_and(|u| !u.trim().is_empty());
                    let (accepted, message) = match self
                        .dry_run_local_release(Some(ver), has_artifact_url)
                        .await
                    {
                        Ok(message) => (
                            true,
                            format!(
                                "{message} ({}/{})",
                                std::env::consts::OS,
                                std::env::consts::ARCH
                            ),
                        ),
                        Err((code, message)) => (false, format!("{code}: {message}")),
                    };
                    return MeshFrame::ControlUpgradeAck {
                        accepted,
                        strategy: L0_STRATEGY_DRY_RUN.to_string(),
                        message,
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
            other => {
                let (reply, applied) = self
                    .mesh
                    .handle_incoming_authenticated_with_applied(other, authenticated_peer_node_id);
                // Projected even when the batch is refused for one origin: the others are
                // committed, and their resend is a no-op that would never project them.
                if applied > 0 {
                    self.reconcile_team_report_events();
                    self.spawn_delegation_reconcile(Vec::new());
                    let peer_id = authenticated_peer_node_id.unwrap_or("mesh");
                    self.emit_event(
                        "mesh.synced",
                        peer_id,
                        format!("Applied {applied} inbound Mesh update(s)"),
                        serde_json::json!({ "applied": applied }),
                    );
                }
                reply.unwrap_or_else(|e| MeshFrame::Reject {
                    reason: e.to_string(),
                })
            }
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
        // A catch-up (restart, new peer) moves the log in bounded chunks but still peaks the
        // per-thread malloc arenas; hand that back now instead of at the next maintenance.
        if report.events_pulled + report.events_pushed >= LARGE_SYNC_EVENTS {
            tokio::task::spawn_blocking(crate::platform::release_free_heap);
        }
        // Deferred reports may be unblocked by pane/team mirrors that arrive outside the
        // causal log (authoritative peer snapshots), so retry them on every sync cycle.
        if report.events_pulled > 0 || self.has_deferred_team_reports() {
            self.reconcile_team_report_events();
        }
        if report.events_pulled > 0 {
            self.spawn_delegation_reconcile(Vec::new());
        }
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
        if sum.status_changed {
            // A provider going online/offline (or gaining the relay capability) changes the
            // usable SSH providers, hence the consumer socket and pane ssh_config mappings.
            self.on_dynamic_cred_state_changed();
        }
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

    /// Whether local server record `peer_server_id` is still bound to `peer_node_id`. Call with
    /// [`tmate_storage::Store::lock_server_bindings`] held so the answer stays valid while the
    /// caller writes mirrors keyed by `peer_server_id`.
    fn peer_binding_is_current(&self, peer_server_id: &str, peer_node_id: Option<&str>) -> bool {
        self.store
            .get_server(peer_server_id)
            .ok()
            .flatten()
            .is_some_and(|s| s.node_id.as_deref() == peer_node_id)
    }

    /// Resolve the online remote peer `server_id` refers to and capture, from one bound
    /// `ServerRecord` snapshot, its address and the node bound to it: the request is then sent
    /// only to that node ([`Self::forward_request_pinned`]) and its response mirrored under that
    /// node even if the slug was rebound while the request was in flight. `None` when
    /// `server_id` is local, unknown, offline or has no Mesh address.
    pub(crate) fn forward_target(&self, server_id: &str) -> Option<ForwardPin> {
        if self.is_local_server_id(server_id) {
            return None;
        }
        let _bindings = self.store.lock_server_bindings();
        let srv = self.resolve_server(server_id)?;
        if srv.node_id.as_deref() == Some(self.node_id.as_str())
            || srv.status != ServerStatus::Online
        {
            return None;
        }
        let addr = srv.mesh_addr.filter(|a| !a.is_empty())?;
        Some(ForwardPin {
            server_id: srv.id,
            node_id: srv.node_id,
            addr,
        })
    }

    /// Forward `request` to the node captured in `pin`, pinning the TLS peer certificate to
    /// that node so a different node now answering at the same address is rejected.
    pub(crate) async fn forward_request_pinned(
        &self,
        pin: &ForwardPin,
        request: ClientRequest,
    ) -> ClientResponse {
        let frame = MeshFrame::ForwardRequest {
            origin_node_id: self.node_id.clone(),
            request: Box::new(request),
        };
        let sent = self
            .mesh
            .send_frame_to_node(&pin.addr, pin.node_id.as_deref(), &frame)
            .await;
        forward_reply_to_response(sent)
    }

    /// Current local server id of the node that was bound to `server_id` as `node_id`: `server_id`
    /// itself while that binding holds, else the remote id the node was rekeyed to, else `None`.
    /// Call with [`tmate_storage::Store::lock_server_bindings`] held.
    pub(crate) fn bound_server_key(
        &self,
        server_id: &str,
        node_id: Option<&str>,
    ) -> Option<String> {
        if self.peer_binding_is_current(server_id, node_id) {
            return Some(server_id.to_string());
        }
        let node_id = node_id?;
        self.store.list_servers().ok()?.into_iter().find_map(|s| {
            (!self.is_local_server_id(&s.id) && s.node_id.as_deref() == Some(node_id))
                .then_some(s.id)
        })
    }

    pub(crate) fn forward_pin_current_key(&self, pin: &ForwardPin) -> Option<String> {
        self.bound_server_key(&pin.server_id, pin.node_id.as_deref())
    }

    /// Resolve a `wN` / `ws-*` selector for a request forwarded to `pin`, under the binding lock
    /// against the pinned node's *current* key, accepting only a workspace owned by that node, so
    /// a slug rebound after the pin was taken can never select another node's workspace.
    pub(crate) fn resolve_forwarded_workspace(
        &self,
        pin: &ForwardPin,
        selector: &str,
    ) -> Option<tmate_domain::WorkspaceRecord> {
        let _bindings = self.store.lock_server_bindings();
        let key = self.forward_pin_current_key(pin)?;
        self.resolve_workspace_selector(&key, selector)
            .filter(|ws| {
                ws.primary_server_id == key
                    || pin.node_id.as_deref() == Some(ws.primary_server_id.as_str())
            })
    }

    /// Mirror a pane returned by a forwarded request under the node it was forwarded to: keyed by
    /// that node's current server id, or not persisted at all when the node is no longer bound
    /// locally (Mesh sync mirrors it later). Returns whether the mirror was written.
    pub(crate) fn persist_forwarded_pane_mirror(
        &self,
        pin: &ForwardPin,
        pane: &mut PaneRecord,
    ) -> bool {
        let _bindings = self.store.lock_server_bindings();
        let Some(key) = self.forward_pin_current_key(pin) else {
            return false;
        };
        pane.server_id = key;
        self.persist_remote_pane_mirror(pane).is_ok()
    }

    /// Workspace counterpart of [`Self::persist_forwarded_pane_mirror`].
    pub(crate) fn persist_forwarded_workspace_mirror(
        &self,
        pin: &ForwardPin,
        ws: &mut tmate_domain::WorkspaceRecord,
    ) -> bool {
        let _bindings = self.store.lock_server_bindings();
        let Some(key) = self.forward_pin_current_key(pin) else {
            return false;
        };
        ws.primary_server_id = key;
        self.persist_remote_workspace_mirror(ws).is_ok()
    }

    /// Reconcile local mirrored panes for `peer_server_id` against the authoritative list returned
    /// by that peer (`peer_node_id`). Returns `(upserted, deleted)`; a response that arrives after
    /// `peer_server_id` was rebound to another node (or removed) is dropped as `(0, 0)`.
    pub(crate) fn apply_authoritative_peer_panes(
        &self,
        peer_server_id: &str,
        peer_node_id: Option<&str>,
        remote_panes: Vec<PaneRecord>,
    ) -> (usize, usize) {
        let _bindings = self.store.lock_server_bindings();
        if !self.peer_binding_is_current(peer_server_id, peer_node_id) {
            return (0, 0);
        }
        // The snapshot came from `peer_node_id` itself: only that node's tombstones count.
        let owner = peer_node_id
            .map(str::to_string)
            .or_else(|| self.mirror_owner_node_id(peer_server_id));
        let Some(owner) = owner else {
            // Without the owner's identity its tombstones cannot be honored: a late snapshot
            // could resurrect deleted panes. Keep the current mirrors until it is known.
            tracing::warn!(
                peer_server_id,
                "skipping pane snapshot from a peer with unknown node id"
            );
            return (0, 0);
        };
        let owner = Some(owner);
        let mut authoritative_ids = std::collections::HashSet::new();
        let mut upserted = 0usize;
        for mut pane in remote_panes {
            if !Self::peer_owns_server_id(peer_server_id, peer_node_id, &pane.server_id) {
                continue;
            }
            pane.server_id = peer_server_id.to_string();
            pane.runner_socket = None;
            authoritative_ids.insert(pane.id.clone());
            if self
                .persist_remote_pane_mirror_from(&pane, owner.as_deref())
                .is_ok()
            {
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
        let peer_node = peer_node_id
            .map(str::to_string)
            .unwrap_or_else(|| self.resolve_owner_node_id(peer_server_id));
        self.spawn_delegation_reconcile(vec![peer_node]);
        (upserted, deleted)
    }

    /// Reconcile local mirrored workspaces for `peer_server_id` against the authoritative list
    /// returned by that peer (`peer_node_id`). Returns `(upserted, deleted)`; dropped as `(0, 0)`
    /// when the binding changed meanwhile (see [`Self::apply_authoritative_peer_panes`]).
    pub(crate) fn apply_authoritative_peer_workspaces(
        &self,
        peer_server_id: &str,
        peer_node_id: Option<&str>,
        remote_workspaces: Vec<tmate_domain::WorkspaceRecord>,
    ) -> (usize, usize) {
        let _bindings = self.store.lock_server_bindings();
        if !self.peer_binding_is_current(peer_server_id, peer_node_id) {
            return (0, 0);
        }
        let owner = peer_node_id
            .map(str::to_string)
            .or_else(|| self.mirror_owner_node_id(peer_server_id));
        let Some(owner) = owner else {
            tracing::warn!(
                peer_server_id,
                "skipping workspace snapshot from a peer with unknown node id"
            );
            return (0, 0);
        };
        let owner = Some(owner);
        let mut authoritative_ids = std::collections::HashSet::new();
        let mut upserted = 0usize;
        for mut ws in remote_workspaces {
            if !Self::peer_owns_server_id(peer_server_id, peer_node_id, &ws.primary_server_id) {
                continue;
            }
            ws.primary_server_id = peer_server_id.to_string();
            authoritative_ids.insert(ws.id.clone());
            if self
                .persist_remote_workspace_mirror_from(&ws, owner.as_deref())
                .is_ok()
            {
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
        // Reconcile state is keyed by `(server id, NodeId)`: a rebound id is a different peer.
        let online_ids: std::collections::HashSet<(String, Option<String>)> = servers
            .iter()
            .filter(|s| {
                !self.is_local_server_id(&s.id)
                    && s.status == ServerStatus::Online
                    && s.mesh_addr.is_some()
            })
            .map(|s| (s.id.clone(), s.node_id.clone()))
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
                let key = (s.id.clone(), s.node_id.clone());
                if !online_ids.contains(&key) || reconciled.contains(&key) {
                    continue;
                }
                if let Some(addr) = s.mesh_addr.clone() {
                    reconciled.insert(key);
                    todo.push((s.id.clone(), s.node_id.clone(), addr));
                }
            }
            todo
        };

        const PEER_RECONCILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        let peer_came_online = !peers_to_reconcile.is_empty();
        for (peer_id, peer_node_id, peer_addr) in peers_to_reconcile {
            // Both authoritative lists go only to the node captured with this binding: another
            // node answering at a reused address must never reconcile (delete) its mirrors.
            let pin = ForwardPin {
                server_id: peer_id.clone(),
                node_id: peer_node_id.clone(),
                addr: peer_addr,
            };
            let mut panes_deleted = 0usize;
            let mut ws_deleted = 0usize;
            let mut any_ok = false;
            let mut transport_failed = false;

            match tokio::time::timeout(
                PEER_RECONCILE_TIMEOUT,
                self.forward_request_pinned(&pin, ClientRequest::ListPanes),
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
                self.forward_request_pinned(&pin, ClientRequest::ListWorkspaces),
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
                        .remove(&(peer_id.clone(), peer_node_id.clone()));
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
        if peer_came_online {
            // Remote output pumps exit while their peer is offline; restart them for panes that
            // are still shown so a reconnect resumes output (and re-announces the owner's end)
            // without the viewer having to re-select the pane.
            self.ensure_pane_output_pumps();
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
            .drain_context_with_sources(pane_id)
            .map(|(text, sources)| {
                self.on_context_delivered(&sources);
                text
            })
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
        if self
            .update_local_pane(&info.pane_id, |cur| {
                // Only close the pane if it is still live and still bound to this runner: an
                // already-exited pane keeps its final status (e.g. Failed), and a pane that a
                // replacement runner now serves is left alone.
                let bound = cur.runner_id.as_deref() == Some(info.runner_id.as_str())
                    || cur.runner_socket.as_deref() == Some(info.endpoint.as_str());
                if !cur.status.is_live() || !bound {
                    return false;
                }
                cur.status = PaneStatus::Completed;
                cur.runner_socket = None;
                true
            })
            .updated()
            .is_some()
        {
            self.prune_closed_pane_from_teams(&info.pane_id);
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
        let _bindings = self.store.lock_server_bindings();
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
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "peer-a".into(),
                node_id: Some("node-peer-a".into()),
                source: tmate_domain::ServerSource::MeshPeer,
                ..Default::default()
            })
            .unwrap();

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

        // A peer whose node id is unknown cannot have its tombstones checked: its snapshot is
        // skipped instead of pruning (or resurrecting) mirrors.
        engine
            .persist_remote_pane_mirror(&mk_pane("p-z", "peer-z", "ws-z", PaneStatus::Running))
            .unwrap();
        engine
            .persist_remote_workspace_mirror(&mk_ws("ws-z", "peer-z"))
            .unwrap();
        assert_eq!(
            engine.apply_authoritative_peer_panes(
                "peer-z",
                None,
                vec![mk_pane("p-z-new", "peer-z", "ws-z", PaneStatus::Running)],
            ),
            (0, 0)
        );
        assert_eq!(
            engine.apply_authoritative_peer_workspaces("peer-z", None, Vec::new()),
            (0, 0)
        );
        assert!(engine.store.get_pane("p-z").unwrap().is_some());
        assert!(engine.store.get_pane("p-z-new").unwrap().is_none());
        assert!(engine.store.get_workspace("ws-z").unwrap().is_some());
    }

    #[tokio::test]
    async fn slug_rebind_keeps_old_node_mirrors_out_of_new_node_snapshot_and_deletable_by_old_owner()
     {
        use super::*;
        use tmate_domain::{CausalEvent, HlcTimestamp, ServerSource, ServerStatus};
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = dir.path().join("data");
        cfg.config_dir = dir.path().join("config");
        cfg.ipc_endpoint = dir.path().join("tm.sock").display().to_string();
        cfg.mesh_listen_addr = "127.0.0.1:0".into();
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        let (old_node, new_node) = ("node-0ldd0ldd", "node-11ee11ee");
        let now = Utc::now();
        let ev = |origin: &str, seq: u64, ty: &str, id: &str, payload: String| CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: seq,
            hlc: HlcTimestamp::now(origin),
            entity_type: ty.into(),
            entity_id: id.into(),
            payload_json: payload,
            extra: Default::default(),
        };
        let server = |nid: &str| ServerRecord {
            id: "worker".into(),
            node_id: Some(nid.into()),
            server_slug: Some("worker".into()),
            server_slug_claimed: true,
            display_name: "worker".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Offline,
            ..Default::default()
        };
        let ws = |id: &str, srv: &str| tmate_domain::WorkspaceRecord {
            id: id.into(),
            name: id.into(),
            primary_server_id: srv.into(),
            root_path: format!("/home/u/{id}"),
            updated_at: now,
            ..Default::default()
        };
        let pane = |id: &str, srv: &str, wsid: &str| PaneRecord {
            id: id.into(),
            server_id: srv.into(),
            workspace_id: wsid.into(),
            status: PaneStatus::Running,
            created_at: now,
            updated_at: now,
            ..PaneRecord::default()
        };
        fn json<T: serde::Serialize>(v: &T) -> String {
            serde_json::to_string(v).unwrap()
        }

        // 1. Old node publishes itself and its workspace/panes (keyed by its NodeId and "local").
        let mut old_ws = ws("ws-old", old_node);
        old_ws
            .extra
            .insert("future_field".into(), serde_json::json!(7));
        engine
            .mesh
            .apply_causal_batch(&[
                ev(old_node, 1, "server", "worker", json(&server(old_node))),
                ev(old_node, 2, "workspace", "ws-old", json(&old_ws)),
                ev(
                    old_node,
                    3,
                    "pane",
                    "pane-old-a",
                    json(&pane("pane-old-a", old_node, "ws-old")),
                ),
                ev(
                    old_node,
                    4,
                    "pane",
                    "pane-old-b",
                    json(&pane("pane-old-b", "local", "ws-old")),
                ),
            ])
            .unwrap();
        assert_eq!(
            engine
                .store
                .get_pane("pane-old-a")
                .unwrap()
                .unwrap()
                .server_id,
            "worker"
        );

        // 2. The same slug is rebound to a reinstalled node.
        engine
            .mesh
            .apply_causal_batch(&[ev(new_node, 1, "server", "worker", json(&server(new_node)))])
            .unwrap();
        let servers = engine.store.list_servers().unwrap();
        let old_key = servers
            .iter()
            .find(|s| s.node_id.as_deref() == Some(old_node))
            .map(|s| s.id.clone())
            .expect("old node record preserved");
        assert_ne!(old_key, "worker");
        assert_eq!(
            engine
                .store
                .get_server("worker")
                .unwrap()
                .unwrap()
                .node_id
                .as_deref(),
            Some(new_node)
        );
        let old_ws_now = engine.store.get_workspace("ws-old").unwrap().unwrap();
        assert_eq!(old_ws_now.primary_server_id, old_key);
        assert_eq!(
            old_ws_now.extra.get("future_field"),
            Some(&serde_json::json!(7))
        );
        for id in ["pane-old-a", "pane-old-b"] {
            assert_eq!(
                engine.store.get_pane(id).unwrap().unwrap().server_id,
                old_key
            );
        }

        // 3a. A reconcile response captured for the OLD binding before the rebind arrives late:
        //     it is dropped and neither adopts nor prunes anything under the rebound id.
        let late_p = engine.apply_authoritative_peer_panes(
            "worker",
            Some(old_node),
            vec![pane("pane-late", "local", "ws-old")],
        );
        let late_w = engine.apply_authoritative_peer_workspaces(
            "worker",
            Some(old_node),
            vec![ws("ws-late", "local")],
        );
        assert_eq!((late_p, late_w), ((0, 0), (0, 0)));
        assert!(engine.store.get_pane("pane-late").unwrap().is_none());
        assert!(engine.store.get_workspace("ws-late").unwrap().is_none());
        assert_eq!(
            engine
                .store
                .get_pane("pane-old-a")
                .unwrap()
                .unwrap()
                .server_id,
            old_key
        );

        // 3b. The new node's authoritative snapshot neither adopts nor prunes old-node mirrors.
        let (_, deleted_p) = engine.apply_authoritative_peer_panes(
            "worker",
            Some(new_node),
            vec![pane("pane-new", "local", "ws-new")],
        );
        let (_, deleted_w) = engine.apply_authoritative_peer_workspaces(
            "worker",
            Some(new_node),
            vec![ws("ws-new", "local")],
        );
        assert_eq!((deleted_p, deleted_w), (0, 0));
        assert_eq!(
            engine
                .store
                .get_pane("pane-new")
                .unwrap()
                .unwrap()
                .server_id,
            "worker"
        );
        assert!(engine.store.get_pane("pane-old-a").unwrap().is_some());
        assert!(engine.store.get_workspace("ws-old").unwrap().is_some());

        // 4. A tombstone from the new node cannot delete the old node's mirrors...
        engine
            .mesh
            .apply_causal_batch(&[ev(new_node, 2, "pane_deleted", "pane-old-a", "{}".into())])
            .unwrap();
        assert!(engine.store.get_pane("pane-old-a").unwrap().is_some());
        // ...while the old owner's pane tombstone alone still hits its rekeyed mirror...
        engine
            .mesh
            .apply_causal_batch(&[ev(old_node, 5, "pane_deleted", "pane-old-a", "{}".into())])
            .unwrap();
        assert!(engine.store.get_pane("pane-old-a").unwrap().is_none());
        assert_eq!(
            engine
                .store
                .get_pane("pane-old-b")
                .unwrap()
                .unwrap()
                .server_id,
            old_key
        );
        assert!(engine.store.get_workspace("ws-old").unwrap().is_some());
        // ...and its workspace tombstone cascades, leaving the new node untouched.
        engine
            .mesh
            .apply_causal_batch(&[ev(old_node, 6, "workspace_deleted", "ws-old", "{}".into())])
            .unwrap();
        assert!(engine.store.get_pane("pane-old-b").unwrap().is_none());
        assert!(engine.store.get_workspace("ws-old").unwrap().is_none());
        assert!(engine.store.get_pane("pane-new").unwrap().is_some());
        assert!(engine.store.get_workspace("ws-new").unwrap().is_some());
    }

    #[tokio::test]
    async fn forwarded_response_mirrors_under_the_node_it_was_forwarded_to_after_a_rebind() {
        use super::*;
        use tmate_domain::{CausalEvent, HlcTimestamp, ServerSource, ServerStatus};
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = dir.path().join("data");
        cfg.config_dir = dir.path().join("config");
        cfg.ipc_endpoint = dir.path().join("tm.sock").display().to_string();
        cfg.mesh_listen_addr = "127.0.0.1:0".into();
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        let (old_node, new_node) = ("node-0ldd0ldd", "node-11ee11ee");
        let announce = |nid: &str| CausalEvent {
            origin_node_id: nid.into(),
            origin_seq: 1,
            hlc: HlcTimestamp::now(nid),
            entity_type: "server".into(),
            entity_id: "worker".into(),
            payload_json: serde_json::to_string(&ServerRecord {
                id: "worker".into(),
                node_id: Some(nid.into()),
                server_slug: Some("worker".into()),
                server_slug_claimed: true,
                display_name: "worker".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(format!("{nid}.test:7000")),
                ..Default::default()
            })
            .unwrap(),
            extra: Default::default(),
        };
        let pane = |id: &str| PaneRecord {
            id: id.into(),
            server_id: "worker".into(),
            workspace_id: "ws-fwd".into(),
            status: PaneStatus::Running,
            ..PaneRecord::default()
        };
        let ws = || tmate_domain::WorkspaceRecord {
            id: "ws-fwd".into(),
            name: "ws-fwd".into(),
            primary_server_id: "worker".into(),
            root_path: "/home/u/fwd".into(),
            ..Default::default()
        };

        engine
            .mesh
            .apply_causal_batch(&[announce(old_node)])
            .unwrap();
        // Liveness is local (replicated records arrive Offline): a heartbeat marks it online.
        let mut live = engine.store.get_server("worker").unwrap().unwrap();
        live.status = ServerStatus::Online;
        engine.store.upsert_server(&live).unwrap();
        // A request is forwarded to `worker` while it is the old node...
        let old_pin = engine.forward_target("worker").expect("online peer");
        // Address, TLS identity and write-back key all come from the same record snapshot.
        assert_eq!(old_pin.addr, format!("{old_node}.test:7000"));
        assert_eq!(old_pin.node_id.as_deref(), Some(old_node));
        // ...and the slug is rebound to a reinstalled node before the response arrives.
        engine
            .mesh
            .apply_causal_batch(&[announce(new_node)])
            .unwrap();
        let old_key = engine
            .store
            .list_servers()
            .unwrap()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(old_node))
            .map(|s| s.id)
            .expect("old node record preserved");
        assert_ne!(old_key, "worker");

        let mut created = pane("pane-fwd");
        assert!(engine.persist_forwarded_pane_mirror(&old_pin, &mut created));
        assert_eq!(created.server_id, old_key);
        assert_eq!(
            engine
                .store
                .get_pane("pane-fwd")
                .unwrap()
                .unwrap()
                .server_id,
            old_key
        );
        let mut updated = ws();
        assert!(engine.persist_forwarded_workspace_mirror(&old_pin, &mut updated));
        assert_eq!(
            engine
                .store
                .get_workspace("ws-fwd")
                .unwrap()
                .unwrap()
                .primary_server_id,
            old_key
        );

        // A request forwarded to the new binding keeps the plain slug.
        let new_pin = engine.forward_target("worker").expect("online peer");
        assert_eq!(new_pin.addr, format!("{new_node}.test:7000"));
        assert_eq!(new_pin.node_id.as_deref(), Some(new_node));
        let mut fresh = pane("pane-new");
        assert!(engine.persist_forwarded_pane_mirror(&new_pin, &mut fresh));
        assert_eq!(fresh.server_id, "worker");

        // An N-1 peer reply without placement derives its workspace and numbering under the
        // answering node's key, never reusing or creating workspaces on the rebound slug.
        engine
            .store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-new-node".into(),
                name: "n1".into(),
                workspace_num: 1,
                primary_server_id: "worker".into(),
                root_path: "/home/u/n1".into(),
                ..Default::default()
            })
            .unwrap();
        let mut n1 = PaneRecord {
            id: "pane-n1".into(),
            working_dir: "/home/u/n1".into(),
            status: PaneStatus::Running,
            ..PaneRecord::default()
        };
        {
            let _bindings = engine.store.lock_server_bindings();
            n1.server_id = engine.forward_pin_current_key(&old_pin).unwrap();
            engine.fill_n1_pane_placement(
                &mut n1,
                Some("ws-new-node"),
                "/home/u/n1",
                None,
                None,
                false,
            );
        }
        assert_eq!(n1.server_id, old_key);
        assert_ne!(n1.workspace_id, "ws-new-node");
        assert!(n1.workspace_num > 0 && n1.tab_num > 0 && n1.pane_num > 0);
        let n1_ws = engine
            .store
            .get_workspace(&n1.workspace_id)
            .unwrap()
            .unwrap();
        assert_eq!(n1_ws.primary_server_id, old_key);
        let on_slug: Vec<String> = engine
            .store
            .list_workspaces()
            .unwrap()
            .into_iter()
            .filter(|w| w.primary_server_id == "worker")
            .map(|w| w.id)
            .collect();
        assert_eq!(on_slug, vec!["ws-new-node".to_string()]);

        // A CreatePane pinned to the old node resolves `wN` / `ws-*` only among that node's
        // workspaces, under its current key, never the rebound slug's.
        let old_w = format!("w{}", n1_ws.workspace_num);
        assert_eq!(
            engine
                .resolve_forwarded_workspace(&old_pin, &old_w)
                .map(|w| w.id),
            Some(n1_ws.id.clone())
        );
        assert!(
            engine
                .resolve_forwarded_workspace(&old_pin, "ws-new-node")
                .is_none()
        );
        assert_eq!(
            engine
                .resolve_forwarded_workspace(&new_pin, "w1")
                .map(|w| w.id),
            Some("ws-new-node".to_string())
        );
        assert!(
            engine
                .resolve_forwarded_workspace(&new_pin, &n1_ws.id)
                .is_none()
        );

        // Once the old node is gone locally, its late responses are not mirrored at all.
        engine.store.remove_server(&old_key).unwrap();
        assert!(
            engine
                .resolve_forwarded_workspace(&old_pin, &old_w)
                .is_none()
        );
        let mut late = pane("pane-late");
        assert!(!engine.persist_forwarded_pane_mirror(&old_pin, &mut late));
        assert!(engine.store.get_pane("pane-late").unwrap().is_none());
    }

    async fn reconcile_test_engine(dir: &std::path::Path) -> std::sync::Arc<super::TmatedEngine> {
        use super::*;
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = dir.join("data");
        cfg.config_dir = dir.join("config");
        cfg.ipc_endpoint = dir.join("tm.sock").display().to_string();
        cfg.mesh_listen_addr = "127.0.0.1:0".into();
        TmatedEngine::initialize(cfg).await.unwrap()
    }

    /// Review P1: the reconnect reconcile's authoritative `ListPanes` / `ListWorkspaces` go only
    /// to the NodeId captured with the binding. Another node now answering at the same (reused)
    /// address must never have its lists reconcile - and delete - the original node's mirrors.
    #[tokio::test]
    async fn reconnect_reconcile_pins_authoritative_lists_to_the_captured_node() {
        use super::*;
        use tmate_domain::{ServerSource, ServerStatus};
        let dir = tempfile::tempdir().unwrap();
        let engine = reconcile_test_engine(dir.path()).await;

        // Node B answers every forwarded list with an empty authoritative list.
        let id_b = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
        let node_b = id_b.node_id.clone();
        let (listener, addr) = tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &id_b)
            .await
            .unwrap();
        let node_b_task = tokio::spawn(async move {
            loop {
                // A handshake pinned to another node surfaces as an accept error; keep serving.
                let Ok((mut sock, _)) = listener.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    while let Ok(frame) =
                        tmate_protocol::read_frame::<_, MeshFrame>(&mut sock).await
                    {
                        let response = match frame {
                            MeshFrame::ForwardRequest { request, .. } => match *request {
                                ClientRequest::ListPanes => ClientResponse::Panes(vec![]),
                                ClientRequest::ListWorkspaces => ClientResponse::Workspaces(vec![]),
                                _ => ClientResponse::Ok {
                                    message: String::new(),
                                },
                            },
                            _ => ClientResponse::Ok {
                                message: String::new(),
                            },
                        };
                        let reply = MeshFrame::ForwardResponse {
                            response: Box::new(response),
                        };
                        let _ = tmate_protocol::write_frame(&mut sock, &reply).await;
                    }
                });
            }
        });
        let addr = addr.to_string();
        let record = |id: &str, nid: &str| ServerRecord {
            id: id.into(),
            node_id: Some(nid.into()),
            server_slug: Some(id.into()),
            display_name: id.into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some(addr.clone()),
            ..Default::default()
        };
        // `worker` was captured as node A; node B now answers at the reused address (its record
        // sorts first, so an address-only lookup would pick B).
        engine
            .store
            .upsert_server(&record("aaa-reused", &node_b))
            .unwrap();
        engine
            .store
            .upsert_server(&record("worker", "node-0ldd0ldd"))
            .unwrap();
        engine.mesh.mark_peer_compatible(&node_b);
        let pane = |id: &str, key: &str, ws: &str| PaneRecord {
            id: id.into(),
            server_id: key.into(),
            workspace_id: ws.into(),
            status: PaneStatus::Running,
            ..PaneRecord::default()
        };
        let ws = |id: &str, key: &str| tmate_domain::WorkspaceRecord {
            id: id.into(),
            name: id.into(),
            primary_server_id: key.into(),
            root_path: format!("/home/u/{id}"),
            ..Default::default()
        };
        engine
            .persist_remote_pane_mirror(&pane("pane-worker", "worker", "ws-worker"))
            .unwrap();
        engine
            .persist_remote_workspace_mirror(&ws("ws-worker", "worker"))
            .unwrap();
        // Control: B's own stale mirror is reconciled by B's (correctly pinned) lists.
        engine
            .persist_remote_pane_mirror(&pane("pane-b-ghost", "aaa-reused", "ws-b-ghost"))
            .unwrap();

        let servers = engine.store.list_servers().unwrap();
        engine.reconcile_peer_mirrors_for_servers(servers).await;

        assert!(
            engine.store.get_pane("pane-worker").unwrap().is_some(),
            "node B's list must not reconcile node A's pane mirrors"
        );
        assert!(engine.store.get_workspace("ws-worker").unwrap().is_some());
        assert!(
            engine.store.get_pane("pane-b-ghost").unwrap().is_none(),
            "node B's own lists still reconcile its mirrors"
        );
        // A's lists were never answered, so A is retried on the next cycle.
        assert!(
            !engine
                .peer_mirror_reconciled
                .lock()
                .unwrap()
                .contains(&("worker".to_string(), Some("node-0ldd0ldd".to_string())))
        );
        node_b_task.abort();
    }

    /// Review P2-1: every Team read-modify-write path shares the server binding lock, so a rekey
    /// that moves member keys meanwhile is never reverted by a stale whole-row write-back.
    #[tokio::test]
    async fn team_write_paths_wait_for_the_binding_lock_and_keep_rekeyed_members() {
        use super::*;
        use tmate_domain::{Team, TeamMember};
        let dir = tempfile::tempdir().unwrap();
        let engine = reconcile_test_engine(dir.path()).await;
        let member = |id: &str, pane: &str| TeamMember {
            id: id.into(),
            alias: id.into(),
            server_id: "worker".into(),
            workspace_id: "ws-team".into(),
            pane_id: Some(pane.into()),
            ..Default::default()
        };
        let seeded = Team {
            id: "team-lock".into(),
            name: "lock".into(),
            members: vec![member("m1", "pane-closed"), member("m2", "pane-live")],
            ..Default::default()
        };
        let removed_m1 = |t: &Team| !t.members.iter().any(|m| m.id == "m1");
        type Op = Box<dyn FnOnce(&TmatedEngine) + Send>;
        type Case = (&'static str, Op, fn(&Team) -> bool);
        let cases: Vec<Case> = vec![
            (
                "RemoveTeamMember",
                Box::new(|e: &TmatedEngine| {
                    e.handle_remove_team_member(
                        "team-lock".into(),
                        "ws-team".into(),
                        Some("pane-closed".into()),
                    );
                }),
                removed_m1,
            ),
            (
                "AddTeamMember",
                Box::new(|e: &TmatedEngine| {
                    e.handle_add_team_member(
                        "team-lock".into(),
                        TeamMember {
                            id: "m3".into(),
                            alias: "m3".into(),
                            server_id: "worker".into(),
                            workspace_id: "ws-other".into(),
                            ..Default::default()
                        },
                    );
                }),
                |t: &Team| t.members.iter().any(|m| m.id == "m3"),
            ),
            (
                "ListTeams lazy prune",
                Box::new(|e: &TmatedEngine| {
                    e.handle_list_teams();
                }),
                removed_m1,
            ),
            (
                "exit prune",
                Box::new(|e: &TmatedEngine| e.prune_closed_pane_from_teams("pane-closed")),
                removed_m1,
            ),
        ];
        for (name, op, applied) in cases {
            engine.store.upsert_team(&seeded).unwrap();
            engine
                .store
                .upsert_pane(&PaneRecord {
                    id: "pane-closed".into(),
                    server_id: "worker".into(),
                    workspace_id: "ws-team".into(),
                    status: PaneStatus::Completed,
                    ..PaneRecord::default()
                })
                .unwrap();

            let bindings = engine.store.lock_server_bindings();
            let e = engine.clone();
            let task = tokio::task::spawn_blocking(move || op(&e));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert_eq!(
                engine.store.get_team("team-lock").unwrap().unwrap(),
                seeded,
                "{name} must wait for the binding lock"
            );
            // A rekey moves m2's key while the write path is blocked.
            let mut rekeyed = seeded.clone();
            rekeyed.members[1].server_id = "worker-moved".into();
            engine.store.upsert_team(&rekeyed).unwrap();
            drop(bindings);
            task.await.unwrap();

            let team = engine.store.get_team("team-lock").unwrap().unwrap();
            assert!(applied(&team), "{name} applied: {team:?}");
            assert_eq!(
                team.members
                    .iter()
                    .find(|m| m.id == "m2")
                    .map(|m| m.server_id.as_str()),
                Some("worker-moved"),
                "{name} kept the rekeyed member key"
            );
        }
    }

    /// Review P2-2: a Team that arrived before its mirrors (naming a stale key) is rebound when
    /// the mirror is materialized by the reconnect authoritative list or a forwarded response,
    /// not only by causal events.
    #[tokio::test]
    async fn authoritative_and_forwarded_mirrors_rebind_teams_that_arrived_first() {
        use super::*;
        use tmate_domain::{ServerSource, ServerStatus, Team, TeamMember};
        let dir = tempfile::tempdir().unwrap();
        let engine = reconcile_test_engine(dir.path()).await;
        let node = "node-0ldd0ldd";
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "worker".into(),
                node_id: Some(node.into()),
                server_slug: Some("worker".into()),
                display_name: "worker".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some("worker.test:7000".into()),
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_team(&Team {
                id: "team-early".into(),
                name: "early".into(),
                members: vec![
                    TeamMember {
                        id: "m-pane".into(),
                        server_id: "stale-alias".into(),
                        workspace_id: "ws-auth".into(),
                        pane_id: Some("pane-auth".into()),
                        ..Default::default()
                    },
                    TeamMember {
                        id: "m-ws".into(),
                        server_id: "stale-alias".into(),
                        workspace_id: "ws-fwd".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })
            .unwrap();
        let key_of = |id: &str| {
            engine
                .store
                .get_team("team-early")
                .unwrap()
                .unwrap()
                .members
                .into_iter()
                .find(|m| m.id == id)
                .unwrap()
                .server_id
        };

        // Reconnect authoritative list materializes the pane mirror.
        engine.apply_authoritative_peer_panes(
            "worker",
            Some(node),
            vec![PaneRecord {
                id: "pane-auth".into(),
                server_id: "worker".into(),
                workspace_id: "ws-auth".into(),
                status: PaneStatus::Running,
                ..PaneRecord::default()
            }],
        );
        assert_eq!(key_of("m-pane"), "worker");
        assert_eq!(key_of("m-ws"), "stale-alias");

        // A forwarded response materializes the workspace mirror.
        let pin = engine.forward_target("worker").expect("online peer");
        let mut ws = tmate_domain::WorkspaceRecord {
            id: "ws-fwd".into(),
            name: "fwd".into(),
            primary_server_id: "worker".into(),
            root_path: "/home/u/fwd".into(),
            ..Default::default()
        };
        assert!(engine.persist_forwarded_workspace_mirror(&pin, &mut ws));
        assert_eq!(key_of("m-ws"), "worker");
    }

    /// Review P1: DeleteTeam shares the binding lock with mirror rebinds, so a rebind that
    /// read the Team cannot write it back after the delete, and later mirrors never revive it.
    #[tokio::test]
    async fn delete_team_waits_for_the_binding_lock_and_rebinds_never_revive_it() {
        use super::*;
        use tmate_domain::{Team, TeamMember};
        let dir = tempfile::tempdir().unwrap();
        let engine = reconcile_test_engine(dir.path()).await;
        engine
            .store
            .upsert_team(&Team {
                id: "team-gone".into(),
                name: "gone".into(),
                members: vec![TeamMember {
                    id: "m1".into(),
                    server_id: "stale-alias".into(),
                    workspace_id: "ws-gone".into(),
                    pane_id: Some("pane-gone".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();

        let bindings = engine.store.lock_server_bindings();
        let e = engine.clone();
        let task = tokio::task::spawn_blocking(move || e.handle_delete_team("team-gone".into()));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            engine.store.get_team("team-gone").unwrap().is_some(),
            "DeleteTeam must wait for the binding lock"
        );
        drop(bindings);
        assert!(matches!(task.await.unwrap(), ClientResponse::Ok { .. }));
        assert!(engine.store.get_team("team-gone").unwrap().is_none());

        engine
            .persist_remote_pane_mirror(&PaneRecord {
                id: "pane-gone".into(),
                server_id: "worker".into(),
                workspace_id: "ws-gone".into(),
                status: PaneStatus::Running,
                ..PaneRecord::default()
            })
            .unwrap();
        assert!(
            engine.store.get_team("team-gone").unwrap().is_none(),
            "a later mirror rebind must not revive a deleted Team"
        );
    }

    /// Review P1: a Team update appends its replication event inside the binding-lock critical
    /// section, so it is strictly ordered against a concurrent DeleteTeam's `team_deleted` and a
    /// stale snapshot can never follow the delete (peers replaying the log would revive it).
    #[tokio::test]
    async fn team_update_events_never_follow_a_concurrent_delete() {
        use tmate_domain::Team;
        let src = include_str!("../team.rs");
        assert!(
            !src.contains("drop(bindings);\n        self.replicate_team("),
            "Team writes must append their causal event before releasing the binding lock"
        );
        assert_eq!(
            src.matches("self.append_team_causal_event(&team);\n        drop(bindings);")
                .count(),
            4,
            "create/update/add/remove must append under the binding lock"
        );

        let dir = tempfile::tempdir().unwrap();
        let engine = reconcile_test_engine(dir.path()).await;
        for i in 0..40 {
            let id = format!("team-race-{i}");
            engine
                .store
                .upsert_team(&Team {
                    id: id.clone(),
                    name: "race".into(),
                    ..Default::default()
                })
                .unwrap();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let (e1, b1, id1) = (engine.clone(), barrier.clone(), id.clone());
            let upd = tokio::task::spawn_blocking(move || {
                b1.wait();
                e1.handle_update_team(id1, Some("renamed".into()), None, None, None)
            });
            let (e2, b2, id2) = (engine.clone(), barrier, id.clone());
            let del = tokio::task::spawn_blocking(move || {
                b2.wait();
                e2.handle_delete_team(id2)
            });
            upd.await.unwrap();
            del.await.unwrap();
            assert!(engine.store.get_team(&id).unwrap().is_none());
            let last_of = |ty: &str| {
                engine
                    .store
                    .list_causal_events_of_type_after(ty, 0)
                    .unwrap()
                    .into_iter()
                    .filter(|(_, ev)| ev.entity_id == id)
                    .map(|(rowid, _)| rowid)
                    .max()
            };
            let deleted = last_of("team_deleted").expect("team_deleted appended");
            assert!(
                last_of("team").is_none_or(|upserted| upserted < deleted),
                "iteration {i}: a team snapshot followed team_deleted"
            );
        }
    }

    /// Review P2: without a local mirror, the same stable member keeps its migrated key even
    /// when an older client's alias now names a different node.
    #[tokio::test]
    async fn add_team_member_stale_alias_reused_by_another_node_keeps_the_migrated_key() {
        use super::*;
        use tmate_domain::{ServerSource, ServerStatus, Team, TeamMember};
        let dir = tempfile::tempdir().unwrap();
        let engine = reconcile_test_engine(dir.path()).await;
        for (id, node) in [("worker", "node-0ldd0ldd"), ("old-alias", "node-n3wn3wn3")] {
            engine
                .store
                .upsert_server(&ServerRecord {
                    id: id.into(),
                    node_id: Some(node.into()),
                    server_slug: Some(id.into()),
                    display_name: id.into(),
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    ..Default::default()
                })
                .unwrap();
        }
        let member = |server: &str, pane: Option<&str>, ws: &str, id: &str| TeamMember {
            id: id.into(),
            alias: id.into(),
            server_id: server.into(),
            workspace_id: ws.into(),
            pane_id: pane.map(Into::into),
            ..Default::default()
        };
        engine
            .store
            .upsert_team(&Team {
                id: "team-reuse".into(),
                name: "reuse".into(),
                members: vec![
                    member("worker", None, "ws-nomirror", "m-ws"),
                    member("worker", Some("pane-nomirror"), "ws-p", "m-pane"),
                ],
                ..Default::default()
            })
            .unwrap();
        let key_of = |id: &str| {
            engine
                .store
                .get_team("team-reuse")
                .unwrap()
                .unwrap()
                .members
                .into_iter()
                .find(|m| m.id == id)
                .map(|m| m.server_id)
        };
        engine.handle_add_team_member(
            "team-reuse".into(),
            member("old-alias", None, "ws-nomirror", "m-ws"),
        );
        engine.handle_add_team_member(
            "team-reuse".into(),
            member("old-alias", Some("pane-nomirror"), "ws-p", "m-pane"),
        );
        assert_eq!(key_of("m-ws").as_deref(), Some("worker"));
        assert_eq!(key_of("m-pane").as_deref(), Some("worker"));
    }
    /// Review P2: an older client naming an already-migrated member by its pre-rekey server
    /// alias keeps the migrated key; with a local mirror the mirror's owner key wins.
    #[tokio::test]
    async fn add_team_member_with_a_stale_alias_keeps_the_migrated_key() {
        use super::*;
        use tmate_domain::{ServerSource, ServerStatus, Team, TeamMember};
        let dir = tempfile::tempdir().unwrap();
        let engine = reconcile_test_engine(dir.path()).await;
        let node = "node-0ldd0ldd";
        for id in ["aaa-reused", "worker"] {
            engine
                .store
                .upsert_server(&ServerRecord {
                    id: id.into(),
                    node_id: Some(node.into()),
                    server_slug: Some(id.into()),
                    display_name: id.into(),
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    ..Default::default()
                })
                .unwrap();
        }
        let migrated = |id: &str, ws: &str, pane: Option<&str>| TeamMember {
            id: id.into(),
            alias: id.into(),
            server_id: "worker".into(),
            workspace_id: ws.into(),
            pane_id: pane.map(Into::into),
            ..Default::default()
        };
        engine
            .store
            .upsert_team(&Team {
                id: "team-alias".into(),
                name: "alias".into(),
                members: vec![migrated("m-ws", "ws-nomirror", None)],
                ..Default::default()
            })
            .unwrap();
        let key_of = |id: &str| {
            engine
                .store
                .get_team("team-alias")
                .unwrap()
                .unwrap()
                .members
                .into_iter()
                .find(|m| m.id == id)
                .map(|m| m.server_id)
        };

        // Existing member, no local mirror: the stale alias names the same node.
        let mut stale = migrated("m-ws", "ws-nomirror", None);
        stale.server_id = "aaa-reused".into();
        stale.role_label = "reviewer".into();
        engine.handle_add_team_member("team-alias".into(), stale);
        assert_eq!(key_of("m-ws").as_deref(), Some("worker"));

        // New member with a local mirror: the mirror's owner key wins over the stale alias.
        engine
            .persist_remote_pane_mirror(&PaneRecord {
                id: "pane-mirror".into(),
                server_id: "worker".into(),
                workspace_id: "ws-mirror".into(),
                status: PaneStatus::Running,
                ..PaneRecord::default()
            })
            .unwrap();
        let mut fresh = migrated("m-pane", "ws-mirror", Some("pane-mirror"));
        fresh.server_id = "aaa-reused".into();
        engine.handle_add_team_member("team-alias".into(), fresh);
        assert_eq!(key_of("m-pane").as_deref(), Some("worker"));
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
                    MeshFrame::SyncUserSettings { .. } => {
                        // OOPS: forgot authorize()!
                        MeshFrame::Reject { reason: String::new() }
                    }
                }
            }
        "#;
        let missing = find_unprotected_mesh_arms(bad_src, "handle_mesh_frame");
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("SyncUserSettings"));
    }
}
