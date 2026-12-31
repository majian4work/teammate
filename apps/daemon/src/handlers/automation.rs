use crate::*;

impl TmatedEngine {
    pub(crate) fn handle_upsert_bot_rule(&self, rule: BotRule) -> ClientResponse {
        match self.store.upsert_bot_rule(&rule) {
            Ok(()) => {
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "bot_rule",
                    &rule.id,
                    &serde_json::to_string(&rule).unwrap_or_default(),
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

    /// Resolve an approval on its owner `tmated`: only the owner holds the live waiter, so a
    /// remote-owned card is forwarded there; an unreachable owner falls back to a local resolve.
    pub(crate) async fn handle_resolve_approval_routed(
        &self,
        approval_id: String,
        approved: bool,
        expected_version: u64,
        is_forwarded: bool,
    ) -> ClientResponse {
        let owner = (!is_forwarded)
            .then(|| self.store.list_approvals().ok())
            .flatten()
            .and_then(|list| list.into_iter().find(|a| a.id == approval_id))
            .map(|a| a.server_id)
            .filter(|sid| !self.is_local_server_id(sid));
        if let Some(peer_addr) = owner.as_deref().and_then(|sid| self.peer_mesh_addr(sid)) {
            let resp = self
                .forward_request_to_peer(
                    &peer_addr,
                    tmate_protocol::ClientRequest::ResolveApproval {
                        approval_id: approval_id.clone(),
                        approved,
                        expected_version,
                    },
                )
                .await;
            if let ClientResponse::Approval(item) = &resp {
                self.apply_resolved_remote_approval(item, approved);
            }
            return resp;
        }
        self.handle_resolve_approval(approval_id, approved, expected_version)
    }

    /// Mirror the owner's resolved card locally right away instead of waiting for Mesh sync.
    fn apply_resolved_remote_approval(&self, item: &tmate_domain::ApprovalItem, approved: bool) {
        let current = self
            .store
            .list_approvals()
            .ok()
            .and_then(|list| list.into_iter().find(|a| a.id == item.id))
            .map(|a| a.version)
            .unwrap_or(0);
        if item.version >= current && self.store.upsert_approval(item).is_ok() {
            self.emit_event(
                "approval.resolved",
                &item.id,
                format!("Approval {} resolved", item.id),
                serde_json::json!({ "approved": approved }),
            );
        }
    }

    pub(crate) fn handle_resolve_approval(
        &self,
        approval_id: String,
        approved: bool,
        expected_version: u64,
    ) -> ClientResponse {
        match self
            .store
            .resolve_approval_cas(&approval_id, approved, expected_version)
        {
            Ok(item) => {
                if let Some(run_id) = item.bot_run_id.as_deref()
                    && let Ok(Some(mut run)) = self.store.get_bot_run(run_id)
                {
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
                    let _ = self.store.update_bot_run(&run);
                }
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "approval",
                    &item.id,
                    &serde_json::to_string(&item).unwrap_or_default(),
                );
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
                self.emit_event(
                    "approval.resolved",
                    &approval_id,
                    format!("Approval {approval_id} resolved"),
                    serde_json::json!({ "approved": approved }),
                );
                ClientResponse::Approval(item)
            }
            Err(e) => err_resp("conflict", e),
        }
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
        // Mirror toggle into the Mesh-wide `SharedUserSettingsDoc`, recording this node as the
        // default `source_node_id` when enabling so only one explicit source pushes tokens.
        {
            let editor_label = self.local_editor_label();
            let mut guard = self.user_settings.write().expect("user_settings lock");
            let existing_source = guard
                .doc
                .dynamic_cred(kind)
                .and_then(|s| s.source_node_id.clone());
            let existing_label = guard
                .doc
                .dynamic_cred(kind)
                .and_then(|s| s.source_label.clone());
            let (source_node_id, source_label) = if enabled {
                (Some(self.node_id.clone()), Some(editor_label.clone()))
            } else {
                (existing_source, existing_label)
            };
            let stamp = guard.next_stamp(&self.node_id, &editor_label);
            guard.doc.apply_patch(
                tmate_domain::SharedUserSettingsPatch {
                    dynamic_creds: BTreeMap::from([(
                        kind,
                        tmate_domain::DynamicCredSetting {
                            enabled,
                            source_node_id,
                            source_label,
                        },
                    )]),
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
        if kind == tmate_domain::DynamicCredentialKind::GithubCli {
            self.refresh_dynamic_gh_token_and_sync(true).await;
        }
        match self.credential_catalog_view() {
            Ok(view) => ClientResponse::Credentials(view),
            Err(e) => err_resp("storage", e),
        }
    }

    /// Create a live **Needs You** approval card and suspend until any user client resolves it
    /// via optimistic CAS `ResolveApproval` (or until `timeout` expires). `pane_id` binds the
    /// card to the verified asking pane so clients surface it inside that pane only.
    pub async fn request_interactive_approval(
        &self,
        server_id: &str,
        kind: &str,
        summary: String,
        pane_id: Option<String>,
        timeout: std::time::Duration,
    ) -> Result<bool, String> {
        let item = tmate_domain::ApprovalItem {
            id: new_id("apr"),
            pane_id,
            bot_run_id: None,
            server_id: server_id.to_string(),
            kind: kind.to_string(),
            summary: summary.clone(),
            status: ApprovalStatus::Pending,
            version: 1,
            created_at: Utc::now(),
            extra: Default::default(),
        };
        let approval_id = item.id.clone();
        self.store
            .upsert_approval(&item)
            .map_err(|e| e.to_string())?;
        let _ = self.store.append_local_causal_event(
            &self.node_id,
            "approval",
            &item.id,
            &serde_json::to_string(&item).unwrap_or_default(),
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_approval_waiters
            .lock()
            .expect("pending_approval_waiters lock")
            .insert(approval_id.clone(), tx);
        self.emit_event(
            "approval.created",
            &approval_id,
            summary,
            serde_json::json!({ "kind": kind, "server_id": server_id }),
        );

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(approved)) => Ok(approved),
            Ok(Err(_)) => Err("approval waiter canceled".to_string()),
            Err(_) => {
                self.pending_approval_waiters
                    .lock()
                    .expect("pending_approval_waiters lock")
                    .remove(&approval_id);
                // Replicate and announce the expiry so no client keeps a stale pending card.
                if let Ok(item) = self.store.resolve_approval_cas(&approval_id, false, 1) {
                    let _ = self.store.append_local_causal_event(
                        &self.node_id,
                        "approval",
                        &item.id,
                        &serde_json::to_string(&item).unwrap_or_default(),
                    );
                    self.emit_event(
                        "approval.resolved",
                        &approval_id,
                        format!("Approval {approval_id} expired"),
                        serde_json::json!({ "approved": false, "expired": true }),
                    );
                }
                Err("approval request timed out".to_string())
            }
        }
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

    pub(crate) fn record_bot_run_and_approval(&self, rule: &BotRule, run: &BotRun) -> bool {
        let inserted = self.store.insert_bot_run_once(run).unwrap_or(false);
        if !inserted {
            return false;
        }
        self.emit_event(
            "bot.run",
            &run.id,
            run.summary.clone(),
            serde_json::json!({ "rule_id": rule.id, "status": run.status }),
        );
        if let Some(apr) = build_approval_for_bot_run(rule, run)
            && self.store.upsert_approval(&apr).is_ok()
        {
            let _ = self.store.append_local_causal_event(
                &self.node_id,
                "approval",
                &apr.id,
                &serde_json::to_string(&apr).unwrap_or_default(),
            );
            self.emit_event(
                "approval.created",
                &apr.id,
                apr.summary.clone(),
                serde_json::json!({ "bot_run_id": run.id, "rule_id": rule.id }),
            );
        }
        true
    }

    /// Evaluate all enabled local scheduled Bot rules whose cron slot matches `now`.
    /// Uses `insert_bot_run_once` with deterministic `idempotency_key` so each slot fires once.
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
                && self.record_bot_run_and_approval(&rule, &run)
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
            Ok(run) => {
                self.record_bot_run_and_approval(&rule, &run);
                ClientResponse::BotRun(run)
            }
            Err(e) => err_resp("bot_eval", e),
        }
    }
}
