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

    pub(crate) fn handle_link_pr(
        &self,
        repo: String,
        number: u64,
        title: String,
        branch: String,
        workspace_id: Option<String>,
        pane_id: Option<String>,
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
            pane_id,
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
        self.emit_event(
            "pr.linked",
            &pr.id,
            format!("Linked PR {}", pr.id),
            serde_json::json!({ "repo": pr.repo, "number": pr.number }),
        );
        ClientResponse::Pr(pr)
    }

    pub(crate) fn auto_link_prs_from_terminal_output(&self, sess: &PaneRecord, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        if !text.contains("github.com/") {
            return;
        }
        let refs = GitHubForgeAdapter.extract_pr_refs(&text);
        if refs.is_empty() {
            return;
        }
        let existing = self.store.list_prs().unwrap_or_default();
        let ws_name = self
            .store
            .get_workspace(&sess.workspace_id)
            .ok()
            .flatten()
            .map(|w| w.name);

        for (repo, number, _url) in refs {
            let pr_id = format!("{repo}#{number}");
            if existing.iter().any(|p| p.id == pr_id) {
                continue;
            }
            let pr = make_linked_pr(
                repo,
                number,
                format!("PR #{number} (detected in {})", sess.title),
                "detected".to_string(),
                Some(sess.workspace_id.clone()),
                ws_name.clone(),
                Some(sess.id.clone()),
                Some(sess.server_id.clone()),
            );
            if self.store.upsert_pr(&pr).is_ok() {
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "pr",
                    &pr.id,
                    &serde_json::to_string(&pr).unwrap_or_default(),
                );
                self.emit_event(
                    "pr.auto_linked",
                    &pr.id,
                    format!("Auto-linked PR {} from pane '{}'", pr.id, sess.title),
                    serde_json::json!({ "repo": pr.repo, "number": pr.number, "pane_id": sess.id }),
                );
            }
        }
    }

    pub(crate) async fn handle_sync_prs(&self, repo_filter: Option<String>) -> ClientResponse {
        // Respect Two-Zone Credentials: only invoke local `gh` CLI when Dynamic `GithubCli` is enabled.
        let gh_enabled = self
            .store
            .list_dynamic_credentials()
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.kind == tmate_domain::DynamicCredentialKind::GithubCli)
            .map(|c| c.enabled)
            .unwrap_or(false);

        if !gh_enabled {
            let prs = self.store.list_prs().unwrap_or_default();
            return ClientResponse::PrSync(PrSyncReport {
                repos_synced: Vec::new(),
                prs_updated: 0,
                prs,
                warning: Some(
                    "GitHub CLI (gh) dynamic credential toggle is OFF — enable it in Credentials to sync live PR status."
                        .to_string(),
                ),
            });
        }

        let existing = self.store.list_prs().unwrap_or_default();
        let mut target_repos: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        if let Some(r) = repo_filter.filter(|s| !s.trim().is_empty()) {
            target_repos.insert(r.trim().to_string());
        } else {
            for pr in &existing {
                target_repos.insert(pr.repo.clone());
            }
            for ws in self.store.list_workspaces().unwrap_or_default() {
                if let Some(r) = infer_github_repo_from_git_remote(Path::new(&ws.root_path)) {
                    target_repos.insert(r);
                }
                for m in &ws.repos {
                    let repo_path = Path::new(&ws.root_path).join(&m.relative_path);
                    if let Some(r) = infer_github_repo_from_git_remote(&repo_path) {
                        target_repos.insert(r);
                    }
                }
            }
            if let Some(hint) = &self.config.repo_root_hint
                && let Some(r) = infer_github_repo_from_git_remote(hint)
            {
                target_repos.insert(r);
            }
        }

        if target_repos.is_empty() {
            return ClientResponse::PrSync(PrSyncReport {
                repos_synced: Vec::new(),
                prs_updated: 0,
                prs: existing,
                warning: Some(
                    "No GitHub repositories detected yet. Link a PR or scan a workspace with a GitHub origin remote."
                        .to_string(),
                ),
            });
        }

        let existing_by_id: BTreeMap<String, tmate_domain::PrRecord> =
            existing.into_iter().map(|p| (p.id.clone(), p)).collect();

        let repos_vec: Vec<String> = target_repos.into_iter().collect();
        let mut synced_repos = Vec::new();
        let mut updated_count = 0usize;
        let mut warnings = Vec::new();

        for repo in repos_vec {
            let repo_clone = repo.clone();
            let fetched =
                tokio::task::spawn_blocking(move || sync_repo_prs_via_gh(&repo_clone)).await;
            match fetched {
                Ok(Ok(prs)) => {
                    synced_repos.push(repo);
                    for pr in prs {
                        let prev = existing_by_id.get(&pr.id);
                        let pr = merge_synced_pr_with_prev(pr, prev);
                        if self.store.upsert_pr(&pr).is_ok() {
                            let _ = self.store.append_local_causal_event(
                                &self.node_id,
                                "pr",
                                &pr.id,
                                &serde_json::to_string(&pr).unwrap_or_default(),
                            );
                            updated_count += 1;
                        }
                    }
                }
                Ok(Err(e)) => warnings.push(format!("{repo}: {e}")),
                Err(e) => warnings.push(format!("{repo}: {e}")),
            }
        }

        let all_prs = self.store.list_prs().unwrap_or_default();
        self.emit_event(
            "pr.synced",
            &self.node_id,
            format!(
                "Synced {} PRs across {} GitHub repo(s)",
                updated_count,
                synced_repos.len()
            ),
            serde_json::json!({ "repos": synced_repos, "updated": updated_count }),
        );
        ClientResponse::PrSync(PrSyncReport {
            repos_synced: synced_repos,
            prs_updated: updated_count,
            prs: all_prs,
            warning: if warnings.is_empty() {
                None
            } else {
                Some(warnings.join("; "))
            },
        })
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
    /// via optimistic CAS `ResolveApproval` (or until `timeout` expires).
    pub async fn request_interactive_approval(
        &self,
        server_id: &str,
        kind: &str,
        summary: String,
        timeout: std::time::Duration,
    ) -> Result<bool, String> {
        let item = tmate_domain::ApprovalItem {
            id: new_id("apr"),
            pane_id: None,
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
                let _ = self.store.resolve_approval_cas(&approval_id, false, 1);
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

/// Merge a freshly fetched PR record from `gh` with any existing local/replicated `prev` record,
/// preserving local workspace/pane links and unknown forward-compatible `extra` fields.
fn merge_synced_pr_with_prev(
    mut pr: tmate_domain::PrRecord,
    prev: Option<&tmate_domain::PrRecord>,
) -> tmate_domain::PrRecord {
    if let Some(prev) = prev {
        pr.workspace_id = prev.workspace_id.clone();
        pr.workspace_name = prev.workspace_name.clone();
        pr.pane_id = prev.pane_id.clone();
        pr.server_id = prev.server_id.clone();
        pr.extra = prev.extra.clone();
    }
    pr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_synced_pr_with_prev_preserves_links_and_unknown_extra() {
        let prev: tmate_domain::PrRecord = serde_json::from_value(serde_json::json!({
            "id": "octo/repo#42",
            "repo": "octo/repo",
            "number": 42,
            "title": "Old title",
            "workspace_id": "ws-1",
            "workspace_name": "repo",
            "pane_id": "pane-1",
            "server_id": "node-a",
            "future_pr_flag": true,
            "future_pr_reviewers": ["alice", "bob"]
        }))
        .unwrap();

        let fresh = tmate_domain::PrRecord {
            id: "octo/repo#42".into(),
            repo: "octo/repo".into(),
            number: 42,
            title: "Updated title from gh".into(),
            ..Default::default()
        };

        let merged = merge_synced_pr_with_prev(fresh, Some(&prev));
        assert_eq!(merged.title, "Updated title from gh");
        assert_eq!(merged.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(merged.workspace_name.as_deref(), Some("repo"));
        assert_eq!(merged.pane_id.as_deref(), Some("pane-1"));
        assert_eq!(merged.server_id.as_deref(), Some("node-a"));
        assert_eq!(
            merged.extra.get("future_pr_flag"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            merged.extra.get("future_pr_reviewers"),
            Some(&serde_json::json!(["alice", "bob"]))
        );
    }
}
