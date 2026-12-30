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

    pub async fn handle_mesh_frame(
        &self,
        frame: MeshFrame,
        authenticated_peer_node_id: Option<&str>,
    ) -> MeshFrame {
        // F7: Enforce pairing & per-identity `control_only` across ALL connections (new or pooled).
        if let Some(auth_id) = authenticated_peer_node_id
            && !frame.is_l0_control_frame()
        {
            if !self.mesh.is_paired_peer_node(auth_id) {
                return MeshFrame::Reject {
                    reason: format!("unpaired mTLS peer '{auth_id}' rejected"),
                };
            }
            if !self.mesh.is_peer_business_allowed(auth_id) {
                return MeshFrame::Unsupported {
                    message: "peer is in L0 control-only mode or has not completed a compatible Hello handshake; upgrade or reconnect required".into(),
                };
            }
        }
        match frame {
            MeshFrame::ForwardRequest {
                origin_node_id,
                request,
            } => {
                if let Some(auth_id) = authenticated_peer_node_id {
                    if auth_id != origin_node_id {
                        return MeshFrame::Reject {
                            reason: format!(
                                "mTLS peer '{auth_id}' cannot spoof origin_node_id '{origin_node_id}'"
                            ),
                        };
                    }
                    if !self.mesh.is_paired_peer_node(auth_id) {
                        return MeshFrame::Reject {
                            reason: format!("unpaired mTLS peer '{auth_id}' rejected"),
                        };
                    }
                }
                let env = ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: new_id("fwd"),
                    idempotency_key: None,
                    request: *request,
                };
                let response = self.handle_request_inner(env, true).await;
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
                if let Some(auth_id) = authenticated_peer_node_id
                    && !self.mesh.is_paired_peer_node(auth_id)
                {
                    return MeshFrame::Reject {
                        reason: format!("unpaired mTLS peer '{auth_id}' rejected for delta push"),
                    };
                }
                self.handle_apply_incoming_delta(
                    workspace_name,
                    target_root,
                    delta_json,
                    read_only_slot,
                )
            }
            MeshFrame::SyncUserSettings { doc } => {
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
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlUpgradeAck {
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        message: "unauthenticated peer cannot trigger ControlUpgrade".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlUpgradeAck {
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlUpgrade"
                        ),
                    };
                }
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
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlRestartAck {
                        request_id,
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        pid: None,
                        app_version: None,
                        message: "unauthenticated peer cannot trigger ControlRestart".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlRestartAck {
                        request_id,
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        pid: None,
                        app_version: None,
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlRestart"
                        ),
                    };
                }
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
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: false,
                        has_record: false,
                        phase: String::new(),
                        result: String::new(),
                        rolled_back: false,
                        previous_version: None,
                        target_version: None,
                        message: "unauthenticated peer cannot query ControlUpgradeStatus"
                            .to_string(),
                        started_at: None,
                        completed_at: None,
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: false,
                        has_record: false,
                        phase: String::new(),
                        result: String::new(),
                        rolled_back: false,
                        previous_version: None,
                        target_version: None,
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlUpgradeStatus"
                        ),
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
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlRollbackAck {
                        request_id,
                        accepted: false,
                        restored_binaries: Vec::new(),
                        message: "unauthenticated peer cannot trigger ControlRollback".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlRollbackAck {
                        request_id,
                        accepted: false,
                        restored_binaries: Vec::new(),
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlRollback"
                        ),
                    };
                }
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
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlDiagnosticsAck {
                        request_id,
                        accepted: false,
                        app_version: String::new(),
                        pid: 0,
                        uptime_secs: 0,
                        last_upgrade_result: None,
                        log_tail: Vec::new(),
                        message: "unauthenticated peer cannot query ControlDiagnostics".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlDiagnosticsAck {
                        request_id,
                        accepted: false,
                        app_version: String::new(),
                        pid: 0,
                        uptime_secs: 0,
                        last_upgrade_result: None,
                        log_tail: Vec::new(),
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlDiagnostics"
                        ),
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
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::Reject {
                        reason: "unauthenticated peer rejected for binary stage".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::Reject {
                        reason: format!("unpaired mTLS peer '{auth_id}' rejected for binary stage"),
                    };
                }
                self.handle_stage_binary_chunk(transfer_id, binary_name, offset, total_size, data)
            }
            MeshFrame::CommitBinaryUpgrade {
                transfer_id,
                files,
                restart_daemon,
            } => {
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::Reject {
                        reason: "unauthenticated peer rejected for binary upgrade commit"
                            .to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::Reject {
                        reason: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for binary upgrade commit"
                        ),
                    };
                }
                self.handle_commit_binary_upgrade(transfer_id, files, restart_daemon)
            }
            MeshFrame::ListArtifacts {
                request_id,
                version,
                os,
                arch,
            } => {
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ListArtifactsAck {
                        request_id,
                        accepted: false,
                        manifests: Vec::new(),
                        error: Some("unauthenticated peer rejected for ListArtifacts".to_string()),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ListArtifactsAck {
                        request_id,
                        accepted: false,
                        manifests: Vec::new(),
                        error: Some(format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ListArtifacts"
                        )),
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
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::FetchArtifactChunkAck {
                        request_id,
                        manifest_id,
                        file_name,
                        offset,
                        total_size: 0,
                        sha256: String::new(),
                        data: Vec::new(),
                        eof: true,
                        error: Some(
                            "unauthenticated peer rejected for FetchArtifactChunk".to_string(),
                        ),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::FetchArtifactChunkAck {
                        request_id,
                        manifest_id,
                        file_name,
                        offset,
                        total_size: 0,
                        sha256: String::new(),
                        data: Vec::new(),
                        eof: true,
                        error: Some(format!(
                            "unpaired mTLS peer '{auth_id}' rejected for FetchArtifactChunk"
                        )),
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
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::StageUpgradeAck {
                        request_id,
                        transfer_id,
                        staged: false,
                        verified_files: Vec::new(),
                        error: Some("unauthenticated peer rejected for StageUpgrade".to_string()),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::StageUpgradeAck {
                        request_id,
                        transfer_id,
                        staged: false,
                        verified_files: Vec::new(),
                        error: Some(format!(
                            "unpaired mTLS peer '{auth_id}' rejected for StageUpgrade"
                        )),
                    };
                }
                self.handle_stage_upgrade(request_id, transfer_id, files, target_version)
            }
            MeshFrame::ActivateUpgrade {
                request_id,
                transfer_id,
                restart_daemon,
            } => {
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ActivateUpgradeAck {
                        request_id,
                        transfer_id,
                        activated: false,
                        installed_dir: String::new(),
                        new_version: None,
                        restarting: false,
                        rolled_back: false,
                        error: Some(
                            "unauthenticated peer rejected for ActivateUpgrade".to_string(),
                        ),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ActivateUpgradeAck {
                        request_id,
                        transfer_id,
                        activated: false,
                        installed_dir: String::new(),
                        new_version: None,
                        restarting: false,
                        rolled_back: false,
                        error: Some(format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ActivateUpgrade"
                        )),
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
        Ok(report)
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
            let _ = self.store.upsert_pane(&session);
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
                    let _ = self.store.upsert_workspace(ws);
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
