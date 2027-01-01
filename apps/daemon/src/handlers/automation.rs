use crate::*;

impl TmatedEngine {
    pub(crate) fn handle_upsert_bot_rule(&self, rule: BotRule) -> ClientResponse {
        let payload = serde_json::to_string(&rule).unwrap_or_default();
        // A rule too large to replicate is refused before it is saved, never saved unsynced.
        if let Err(e) =
            tmate_storage::check_causal_event_size(&self.node_id, "bot_rule", &rule.id, &payload)
        {
            return err_resp("storage", e);
        }
        match self.store.upsert_bot_rule(&rule) {
            Ok(()) => {
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "bot_rule",
                    &rule.id,
                    &payload,
                );
                self.emit_event(
                    "bot.updated",
                    &rule.id,
                    format!("Saved bot rule '{}'", rule.name),
                    serde_json::json!({ "enabled": rule.enabled }),
                );
                ClientResponse::Ok {
                    message: format!("Saved bot rule {}", rule.id),
                }
            }
            Err(e) => err_resp("storage", e),
        }
    }

    pub(crate) fn handle_delete_bot_rule(&self, rule_id: String) -> ClientResponse {
        match self.store.delete_bot_rule(&rule_id) {
            Ok(removed) => {
                self.record_audit("client", "bot.delete", &rule_id, "Deleted bot rule");
                self.emit_event(
                    "bot.deleted",
                    &rule_id,
                    format!("Deleted bot rule {rule_id}"),
                    serde_json::json!({ "removed": removed }),
                );
                ClientResponse::Ok {
                    message: if removed {
                        format!("Deleted bot rule {rule_id}")
                    } else {
                        format!("Bot rule {rule_id} did not exist")
                    },
                }
            }
            Err(e) => err_resp("storage", e),
        }
    }

    /// Resolve an approval. An owner-routed card (Team decision / chain gate) is decided only
    /// by its owner `tmated`, which holds the live waiter: a remote-owned card is forwarded there
    /// and an offline or unroutable owner is refused, never decided locally. A forwarded request
    /// may not be relayed again, and a non-owner that receives one refuses it. Bot cards keep
    /// their local CAS.
    pub(crate) async fn handle_resolve_approval_routed(
        &self,
        approval_id: String,
        approved: bool,
        expected_version: u64,
        is_forwarded: bool,
    ) -> ClientResponse {
        let card = match self.store.get_approval(&approval_id) {
            Ok(card) => card,
            Err(e) => return err_resp("storage", e),
        };
        let remote_owner = card
            .and_then(|c| c.routing_owner().map(str::to_string))
            .filter(|owner| !self.is_local_server_id(owner));
        let Some(owner) = remote_owner else {
            return self.handle_resolve_approval(approval_id, approved, expected_version);
        };
        if is_forwarded {
            return ClientResponse::Error {
                code: "not_owner".into(),
                message: format!("approval {approval_id} is owned by another server"),
            };
        }
        let Some(peer_addr) = self.peer_mesh_addr(&owner) else {
            return ClientResponse::Error {
                code: "owner_offline".into(),
                message: format!("the server that owns approval {approval_id} is offline"),
            };
        };
        let resp = self
            .forward_request_to_peer(
                &peer_addr,
                tmate_protocol::ClientRequest::ResolveApproval {
                    approval_id,
                    approved,
                    expected_version,
                },
            )
            .await;
        if let ClientResponse::Approval(item) = &resp {
            self.apply_resolved_remote_approval(item, &owner);
        }
        resp
    }

    /// Mirror the owner's resolved card locally right away instead of waiting for Mesh sync,
    /// under the same owner-authority merge rule as replication.
    fn apply_resolved_remote_approval(&self, item: &tmate_domain::ApprovalItem, owner: &str) {
        if let Ok(Some(stored)) = self
            .store
            .merge_replicated_approval(item, |sid| sid == owner)
        {
            self.emit_approval_resolved(&stored);
        }
    }

    fn emit_approval_resolved(&self, item: &tmate_domain::ApprovalItem) {
        let approved = item.status == ApprovalStatus::Approved;
        self.emit_event(
            "approval.resolved",
            &item.id,
            if item.expired {
                format!("Approval {} expired", item.id)
            } else {
                format!("Approval {} resolved", item.id)
            },
            serde_json::json!({ "approved": approved, "expired": item.expired, "kind": item.kind }),
        );
    }

    pub(crate) fn emit_approval_created(&self, item: &tmate_domain::ApprovalItem) {
        self.emit_event(
            "approval.created",
            &item.id,
            item.summary.clone(),
            serde_json::json!({
                "kind": item.kind,
                "server_id": item.server_id,
                "pane_id": item.pane_id,
            }),
        );
    }

    pub(crate) fn handle_resolve_approval(
        &self,
        approval_id: String,
        approved: bool,
        expected_version: u64,
    ) -> ClientResponse {
        let item = match self.store.resolve_approval_and_record_with_run(
            &self.node_id,
            &approval_id,
            approved,
            expected_version,
            |owner| self.is_local_server_id(owner),
            |run| {
                run.status = if approved {
                    BotRunStatus::Succeeded
                } else {
                    BotRunStatus::Failed
                };
                run.summary = format!(
                    "{} — {} by user",
                    run.summary,
                    if approved { "Approved" } else { "Rejected" }
                );
                run.finished_at = Some(Utc::now());
            },
        ) {
            Ok(tmate_storage::ApprovalResolution::Resolved(item)) => item,
            // The same decision already won (e.g. a retry after a lost reply): report it as is.
            Ok(tmate_storage::ApprovalResolution::AlreadyApplied(item)) => {
                return ClientResponse::Approval(item);
            }
            Err(e @ tmate_storage::StorageError::ApprovalDecided { .. }) => {
                return err_resp("already_decided", e);
            }
            Err(e @ tmate_storage::StorageError::ApprovalNotOwner { .. }) => {
                return err_resp("not_owner", e);
            }
            Err(e @ tmate_storage::StorageError::BotRunMissing { .. }) => {
                return err_resp("bot_run_missing", e);
            }
            Err(e) => return err_resp("conflict", e),
        };
        if let Some(tx) = self
            .pending_approval_waiters
            .lock()
            .expect("pending_approval_waiters lock")
            .remove(&approval_id)
        {
            let _ = tx.send(approved);
        }
        self.record_audit(
            "client",
            "approval.resolve",
            &approval_id,
            if approved { "approved" } else { "rejected" },
        );
        self.emit_approval_resolved(&item);
        ClientResponse::Approval(item)
    }

    pub(crate) fn credential_catalog_view(
        &self,
    ) -> Result<CredentialCatalogView, tmate_storage::StorageError> {
        // Re-probe local metadata (named pipe / hosts.yml) so newly installed/authenticated
        // tools like `gh` appear without restarting `tmated`.
        let _ = self.seed_dynamic_credentials();
        let dynamic = self.store.list_dynamic_credentials()?;
        Ok(CredentialCatalogView { dynamic })
    }

    pub(crate) async fn handle_toggle_dynamic_cred(
        &self,
        kind: tmate_domain::DynamicCredentialKind,
        enabled: bool,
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
        if let Err(e) = self.store.upsert_dynamic_credential(cred) {
            return err_resp("storage", e);
        }
        // Mirror the toggle into the Mesh-wide `SharedUserSettingsDoc`. The switch only means
        // "enabled across the Mesh"; it no longer makes the toggling node the source. A preferred
        // provider is only defaulted here when none exists and this node can provide it.
        {
            let editor_label = self.local_editor_label();
            let local_available = self.local_cred_available(kind);
            let mut guard = self.user_settings.write().expect("user_settings lock");
            let mut next = guard.doc.dynamic_cred(kind).cloned().unwrap_or_default();
            next.enabled = enabled;
            if enabled && next.effective_preferred().is_none() && local_available {
                next.preferred_node_id = Some(self.node_id.clone());
                // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 peers read source_node_id only)
                next.source_node_id = Some(self.node_id.clone());
                next.source_label = Some(editor_label.clone());
            }
            let stamp = guard.next_stamp(&self.node_id, &editor_label);
            guard.doc.apply_patch(
                tmate_domain::SharedUserSettingsPatch {
                    dynamic_creds: BTreeMap::from([(kind, next)]),
                    ..Default::default()
                },
                stamp,
            );
            guard.hydrated = true;
            guard.is_holder = true;
            let _ = self.store.set_meta("user_settings_mesh_synced", "1");
            self.persist_user_settings_if_holder(&guard);
        }
        self.record_audit(
            "client",
            "credential.toggle_dynamic",
            &cred.id,
            &format!("enabled={enabled}"),
        );
        self.emit_event(
            "credential.toggled",
            &cred.id,
            format!("Toggled {} -> {}", cred.display_name, enabled),
            serde_json::json!({ "enabled": enabled }),
        );
        self.on_dynamic_cred_state_changed();
        if kind == tmate_domain::DynamicCredentialKind::GithubCli {
            self.refresh_dynamic_gh_token_and_sync(true).await;
        } else {
            self.sync_peer_envs(true).await;
        }
        match self.credential_catalog_view() {
            Ok(view) => ClientResponse::Credentials(view),
            Err(e) => err_resp("storage", e),
        }
    }

    /// Create a live **Needs You** approval card and suspend until any user client resolves it
    /// via optimistic CAS `ResolveApproval` (or until `timeout` expires). `pane_id` binds the
    /// card to the verified asking pane so clients surface it inside that pane only. The waiter
    /// is registered before the card becomes visible, so no early decision is ever missed.
    pub async fn request_interactive_approval(
        &self,
        approval_id: String,
        server_id: &str,
        kind: &str,
        summary: String,
        pane_id: Option<String>,
        timeout: std::time::Duration,
    ) -> Result<bool, String> {
        let item = tmate_domain::ApprovalItem {
            id: approval_id.clone(),
            pane_id,
            bot_run_id: None,
            server_id: server_id.to_string(),
            kind: kind.to_string(),
            summary,
            status: ApprovalStatus::Pending,
            version: 1,
            created_at: Utc::now(),
            ..Default::default()
        };
        self.claim_live_approval(&approval_id);
        let rx = self.register_approval_waiter(&approval_id);
        if let Err(e) = self.store.insert_approval_and_record(&self.node_id, &item) {
            self.drop_approval_waiter(&approval_id);
            self.release_live_approval(&approval_id);
            return Err(e.to_string());
        }
        self.emit_approval_created(&item);
        let decision = self
            .await_approval_decision(&approval_id, rx, timeout)
            .await;
        self.release_live_approval(&approval_id);
        decision
    }

    /// Mark a card this process is creating as owned by its creating path until released.
    pub(crate) fn claim_live_approval(&self, approval_id: &str) {
        self.live_approvals
            .lock()
            .expect("live_approvals lock")
            .insert(approval_id.to_string());
    }

    pub(crate) fn release_live_approval(&self, approval_id: &str) {
        self.live_approvals
            .lock()
            .expect("live_approvals lock")
            .remove(approval_id);
    }

    pub(crate) fn is_live_approval(&self, approval_id: &str) -> bool {
        self.live_approvals
            .lock()
            .expect("live_approvals lock")
            .contains(approval_id)
    }

    pub(crate) fn register_approval_waiter(
        &self,
        approval_id: &str,
    ) -> tokio::sync::oneshot::Receiver<bool> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_approval_waiters
            .lock()
            .expect("pending_approval_waiters lock")
            .insert(approval_id.to_string(), tx);
        rx
    }

    /// Register a waiter only if none is active: an active waiter belongs to the path that
    /// created or already recovered the card and is never replaced.
    pub(crate) fn try_register_approval_waiter(
        &self,
        approval_id: &str,
    ) -> Option<tokio::sync::oneshot::Receiver<bool>> {
        let mut waiters = self
            .pending_approval_waiters
            .lock()
            .expect("pending_approval_waiters lock");
        if waiters.contains_key(approval_id) {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        waiters.insert(approval_id.to_string(), tx);
        Some(rx)
    }

    /// Wait for the user's decision on an existing card; on timeout expire it unless a decision
    /// won the race, in which case that real decision is returned.
    pub(crate) async fn await_approval_decision(
        &self,
        approval_id: &str,
        rx: tokio::sync::oneshot::Receiver<bool>,
        timeout: std::time::Duration,
    ) -> Result<bool, String> {
        let mut rx = rx;
        match tokio::time::timeout(timeout, &mut rx).await {
            Ok(Ok(approved)) => Ok(approved),
            Ok(Err(_)) => match self.store.get_approval(approval_id) {
                Ok(Some(card)) if card.status != ApprovalStatus::Pending => {
                    Ok(card.status == ApprovalStatus::Approved)
                }
                _ => Err("approval waiter canceled".to_string()),
            },
            Err(_) => self.expire_approval_durably(approval_id, Some(rx)).await,
        }
    }

    /// Expire a pending card (replicated and announced so no client keeps a stale card). A
    /// storage failure is retried with backoff while the waiter stays registered, so a user's
    /// decision arriving meanwhile still wins; a timeout is reported only after the expired
    /// state is durable.
    pub(crate) async fn expire_approval_durably(
        &self,
        approval_id: &str,
        mut rx: Option<tokio::sync::oneshot::Receiver<bool>>,
    ) -> Result<bool, String> {
        let mut delay = std::time::Duration::from_millis(200);
        loop {
            match self
                .store
                .expire_pending_approval_and_record(&self.node_id, approval_id)
            {
                Ok(Ok(expired)) => {
                    self.drop_approval_waiter(approval_id);
                    self.emit_approval_resolved(&expired);
                    return Err("approval request timed out".to_string());
                }
                Ok(Err(decided)) => {
                    self.drop_approval_waiter(approval_id);
                    return Ok(decided.status == ApprovalStatus::Approved);
                }
                Err(tmate_storage::StorageError::NotFound(_)) => {
                    self.drop_approval_waiter(approval_id);
                    return Err("approval request disappeared".to_string());
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    approval = %approval_id,
                    "expiring approval failed; retrying"
                ),
            }
            match rx.as_mut() {
                Some(waiter) => match tokio::time::timeout(delay, waiter).await {
                    Ok(Ok(approved)) => return Ok(approved),
                    Ok(Err(_)) => rx = None,
                    Err(_) => {}
                },
                None => tokio::time::sleep(delay).await,
            }
            delay = (delay * 2).min(std::time::Duration::from_secs(60));
        }
    }

    pub(crate) fn drop_approval_waiter(&self, approval_id: &str) {
        self.pending_approval_waiters
            .lock()
            .expect("pending_approval_waiters lock")
            .remove(approval_id);
    }

    pub(crate) async fn handle_request_dynamic_cred_use(
        &self,
        kind: tmate_domain::DynamicCredentialKind,
        reason: String,
        target_host: Option<String>,
        _timeout_secs: u64,
    ) -> ClientResponse {
        let Ok(list) = self.store.list_dynamic_credentials() else {
            return ClientResponse::Error {
                code: "storage".into(),
                message: "failed to read dynamic credential state".into(),
            };
        };
        let Some(cred) = list.into_iter().find(|c| c.kind == kind) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: "dynamic credential not found".into(),
            };
        };
        let host_label = target_host.as_deref().unwrap_or("(default)");
        if !cred.enabled {
            self.record_audit(
                "client",
                "credential.dynamic_denied",
                &cred.id,
                &format!("Disabled: {reason} (host={host_label})"),
            );
            return ClientResponse::Error {
                code: "credential_disabled".into(),
                message: format!(
                    "{} is currently toggled OFF in Credentials",
                    cred.display_name
                ),
            };
        }

        self.record_audit(
            "client",
            "credential.dynamic_use",
            &cred.id,
            &format!("Granted: {reason} (host={host_label})"),
        );
        ClientResponse::Ok {
            message: format!("Allowed {}", cred.display_name),
        }
    }

    /// Claim the run and create its approval card (if it needs one) in one transaction, so a
    /// `NeedsApproval` run never lands without the card that gates it.
    /// `Ok(false)` means the run was already claimed and nothing was written.
    pub(crate) fn record_bot_run_and_approval(
        &self,
        rule: &BotRule,
        run: &BotRun,
    ) -> Result<bool, tmate_storage::StorageError> {
        // The card is decided where the run lives: stamping this node's ID routes a decision
        // made on any other node back here, where the run is updated.
        let approval = build_approval_for_bot_run(rule, run).map(|mut apr| {
            apr.executor_node_id = Some(self.node_id.clone());
            apr
        });
        match self
            .store
            .insert_bot_run_once_with_approval(&self.node_id, run, approval.as_ref())
        {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) => {
                tracing::warn!(error = %e, run = %run.id, "recording bot run failed");
                return Err(e);
            }
        }
        self.emit_event(
            "bot.run",
            &run.id,
            run.summary.clone(),
            serde_json::json!({ "rule_id": rule.id, "status": run.status }),
        );
        if let Some(apr) = approval {
            self.emit_event(
                "approval.created",
                &apr.id,
                apr.summary.clone(),
                serde_json::json!({ "bot_run_id": run.id, "rule_id": rule.id }),
            );
        }
        Ok(true)
    }

    /// Evaluate all enabled local scheduled Bot rules whose cron slot matches `now`.
    /// Claims runs by deterministic `idempotency_key` so each slot fires once.
    pub fn run_scheduled_bots_tick(&self, now: DateTime<Utc>) -> usize {
        let Ok(rules) = self.store.list_bot_rules() else {
            return 0;
        };
        let mut fired = 0usize;
        for rule in rules {
            if !rule.enabled || rule.target_server_id != "local" {
                continue;
            }
            let BotTrigger::Schedule { ref cron } = rule.trigger else {
                continue;
            };
            let Some(slot) = cron_slot_for_time(cron, now) else {
                continue;
            };
            let work_dir = rule
                .workspace_id
                .as_deref()
                .and_then(|id| self.store.get_workspace(id).ok().flatten())
                .map(|w| PathBuf::from(w.root_path))
                .unwrap_or_else(std::env::temp_dir);
            if let Ok(run) = evaluate_bot_rule(&rule, &self.node_id, &slot, &work_dir, false)
                && matches!(self.record_bot_run_and_approval(&rule, &run), Ok(true))
            {
                fired += 1;
            }
        }
        fired
    }

    pub(crate) fn handle_trigger_bot_now(&self, rule_id: String) -> ClientResponse {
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
            Ok(run) => match self.record_bot_run_and_approval(&rule, &run) {
                Ok(true) => ClientResponse::BotRun(run),
                Ok(false) => ClientResponse::Error {
                    code: "already_triggered".into(),
                    message: format!("bot rule {rule_id} was already triggered for this slot"),
                },
                Err(e) => err_resp("storage", e),
            },
            Err(e) => err_resp("bot_eval", e),
        }
    }
}
