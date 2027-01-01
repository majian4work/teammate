use crate::*;

impl TmateApp {
    pub(crate) fn self_evolve_panes(&self) -> Vec<&PaneRecord> {
        let mut panes: Vec<&PaneRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| {
                s.workspace_name.starts_with("self-evolve-")
                    && self.is_local_server_id(&s.server_id)
            })
            .collect();
        panes.sort_by_key(|s| {
            let stopped = matches!(s.status, PaneStatus::Completed | PaneStatus::Failed);
            (stopped, s.workspace_name.as_str(), s.id.as_str())
        });
        panes
    }

    pub(crate) fn active_self_evolve_pane(&self) -> Option<&PaneRecord> {
        select_active_self_evolve_pane(
            &self.snapshot.sessions,
            self.self_evolve_pane_id.as_deref(),
            |sid| self.is_local_server_id(sid),
        )
    }

    /// Clear a pane's unread completed-turn marker once the user opens it.
    pub(crate) fn mark_pane_read(&mut self, sid: &str) {
        if let Some(sess) = self.snapshot.sessions.iter_mut().find(|s| s.id == sid)
            && sess.unread_completed
        {
            sess.unread_completed = false;
            let client = Arc::clone(&self.client);
            let read_sid = sid.to_string();
            self.runtime.spawn(async move {
                let _ = client.mark_pane_read(read_sid).await;
            });
        }
    }

    /// Self-Improve panes paired with owner liveness, for the attention marker on the
    /// Self-Improve & Debug activity icon (the sidebar never lists these panes).
    pub(crate) fn self_evolve_attention_inputs(&self) -> Vec<(&PaneRecord, bool)> {
        self.self_evolve_panes()
            .into_iter()
            .map(|s| (s, self.pane_owner_online(s)))
            .collect()
    }

    /// Show `sid` in the Self-Improve view and clear its unread marker.
    pub(crate) fn show_self_evolve_pane(&mut self, sid: String) {
        self.mark_pane_read(&sid);
        self.self_evolve_pane_id = Some(sid);
    }

    /// When the Self-Improve & Debug icon is opened while a live Self-Improve pane needs the
    /// user, land on it: keep the shown pane if it needs attention and the view was not already
    /// open, otherwise cycle to the next one. Exited panes are never targets.
    pub(crate) fn open_self_evolve_attention(&mut self, was_open: bool) {
        let target = {
            let panes = self.self_evolve_attention_inputs();
            let needs_you = self.needs_you_pane_ids();
            let current = self.active_self_evolve_pane().map(|p| p.id.clone());
            let current_has_attention = current.as_deref().is_some_and(|cur| {
                panes.iter().any(|(s, online)| {
                    s.id == cur
                        && crate::views::agent_activity::pane_attention(s, *online, &needs_you)
                            .is_some()
                })
            });
            if current_has_attention && !was_open {
                current
            } else {
                crate::views::agent_activity::next_workspace_attention_pane(
                    &panes,
                    &needs_you,
                    current.as_deref(),
                )
            }
        };
        if let Some(sid) = target {
            self.self_improve_tab = SelfImproveSubTab::SelfImprove;
            self.show_self_evolve_pane(sid);
        }
    }

    /// Return the well-known coding agents currently detected as installed on `local`.
    pub(crate) fn detected_local_self_improve_agents(&self) -> Vec<(&'static str, &'static str)> {
        const KNOWN: &[(&str, &str)] = &[
            ("copilot", "GitHub Copilot"),
            ("claude", "Claude Code"),
            ("codex", "Codex CLI"),
            ("opencode", "OpenCode"),
            ("gemini", "Gemini CLI"),
            ("aider", "Aider"),
        ];

        let Some(local) = self.snapshot.servers.iter().find(|s| s.id == "local") else {
            return Vec::new();
        };
        let caps = &local.capabilities;
        if !caps.detected_agents.is_empty() {
            return KNOWN
                .iter()
                .copied()
                .filter(|(id, _)| caps.detected_agents.iter().any(|d| d == id))
                .collect();
        }
        let mut fallback = Vec::new();
        if caps.copilot_cli.installed {
            fallback.push(("copilot", "GitHub Copilot"));
        }
        if caps.opencode.installed {
            fallback.push(("opencode", "OpenCode"));
        }
        fallback
    }

    /// Enter the Self-Improve tab without side effects:
    /// - If a live `tmate-runner` Self-Improve session already exists, resume & focus it.
    /// - Otherwise, show the empty-state chooser card and wait for explicit user click
    ///   before creating any git worktree or spawning an agent process.
    pub(crate) fn maybe_auto_launch_self_evolve(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.self_evolve_launching {
            return;
        }
        if self.active_self_evolve_pane().is_some() {
            window.focus(&self.term_focus_handle, cx);
        }
        self.refresh_async(cx);
    }

    pub(crate) fn launch_interactive_self_evolve_with_agent(
        &mut self,
        agent_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.self_evolve_agent_id = agent_id;
        self.launch_interactive_self_evolve(window, cx);
    }

    pub(crate) fn launch_interactive_self_evolve(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.self_evolve_launching {
            return;
        }
        self.self_evolve_launching = true;
        self.self_improve_tab = SelfImproveSubTab::SelfImprove;
        self.set_active_view(ActiveView::SelfImproveDebug, cx);
        cx.notify();

        let profile_id = self.self_evolve_agent_id.clone();
        let fallback_runtime = match profile_id.as_str() {
            "copilot" => RuntimeKind::CopilotCli,
            "opencode" => RuntimeKind::OpenCode,
            "claude" => RuntimeKind::ClaudeCode,
            "codex" => RuntimeKind::CodexCli,
            "gemini" => RuntimeKind::GeminiCli,
            _ => RuntimeKind::LoginShell,
        };
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let launched = client
                            .launch_self_evolve_with_profile(
                                String::new(),
                                fallback_runtime,
                                "local".into(),
                                Some(profile_id),
                            )
                            .await?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, tmate_client::ClientError>((launched, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.self_evolve_launching = false;
                match res {
                    Ok((launched, maybe_snap)) => {
                        this.banner_message = Some(
                            t(this.locale, TextKey::SelfImproveWorktreeReady)
                                .replace("{branch}", &launched.plan.branch),
                        );
                        this.last_evolve_plan = Some(launched.plan);
                        let pane_id = launched.pane.id.clone();
                        let should_select = if let Some(mut snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                            this.snapshot.sessions.iter().any(|s| s.id == pane_id)
                        } else {
                            this.insert_pane_if_absent_in_snapshot(launched.pane);
                            true
                        };
                        if should_select {
                            this.self_evolve_pane_id = Some(pane_id);
                        }
                        if this.active_view == ActiveView::SelfImproveDebug
                            && this.self_improve_tab == SelfImproveSubTab::SelfImprove
                        {
                            this.term_focus_handle.focus(window, cx);
                        }
                    }
                    Err(e) => {
                        this.banner_message = Some(self_improve_error_text(
                            this.locale,
                            TextKey::SelfImproveLaunchFailed,
                            &e,
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_self_evolve_worktree(
        &mut self,
        workspace_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.self_improve_deleting_ws_id.is_some() {
            return;
        }
        self.self_improve_confirm_delete_ws_id = None;
        self.self_improve_switcher_open = false;
        self.self_improve_deleting_ws_id = Some(workspace_id.clone());
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        client.delete_self_evolve_worktree(workspace_id).await?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<Option<WorkbenchSnapshot>, tmate_client::ClientError>(snap)
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.self_improve_deleting_ws_id = None;
                match res {
                    Ok(maybe_snap) => {
                        this.banner_message =
                            Some(t(this.locale, TextKey::SelfImproveWorktreeDeleted).to_string());
                        this.self_evolve_pane_id = None;
                        if let Some(mut snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                        }
                        // Automatically focus another running Self-Improve session if one exists.
                        if let Some(next_pane) = this.active_self_evolve_pane() {
                            this.self_evolve_pane_id = Some(next_pane.id.clone());
                        }
                    }
                    Err(e) => {
                        this.banner_message = Some(self_improve_error_text(
                            this.locale,
                            TextKey::SelfImproveDeleteFailed,
                            &e,
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[allow(dead_code)]
    pub(crate) fn submit_self_evolve_plan(&mut self, cx: &mut Context<Self>) {
        let idea = self.evolve_idea_input.read(cx).value().trim().to_string();
        if idea.is_empty() {
            self.banner_message = Some("Please describe an improvement idea first.".into());
            cx.notify();
            return;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .plan_self_evolve(idea, RuntimeKind::CopilotCli, "local".into())
                            .await
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(plan) => {
                        this.banner_message = Some(
                            t(this.locale, TextKey::SelfImprovePlanned)
                                .replace("{branch}", &plan.branch),
                        );
                        this.last_evolve_plan = Some(plan);
                    }
                    Err(e) => {
                        this.banner_message = Some(self_improve_error_text(
                            this.locale,
                            TextKey::SelfImproveLaunchFailed,
                            &e,
                        ))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[allow(dead_code)]
    pub(crate) fn submit_launch_self_evolve(&mut self, cx: &mut Context<Self>) {
        let idea = self.evolve_idea_input.read(cx).value().trim().to_string();
        if idea.is_empty() {
            self.banner_message = Some("Please describe an improvement idea first.".into());
            cx.notify();
            return;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let launched = client
                            .launch_self_evolve(idea, RuntimeKind::CopilotCli, "local".into())
                            .await?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, tmate_client::ClientError>((launched, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((launched, maybe_snap)) => {
                        this.banner_message = Some(
                            t(this.locale, TextKey::SelfImproveWorktreeReady)
                                .replace("{branch}", &launched.plan.branch),
                        );
                        this.last_evolve_plan = Some(launched.plan);
                        let pane_id = launched.pane.id.clone();
                        let should_select = if let Some(mut snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                            this.snapshot.sessions.iter().any(|s| s.id == pane_id)
                        } else {
                            this.insert_pane_if_absent_in_snapshot(launched.pane);
                            true
                        };
                        if should_select {
                            this.self_evolve_pane_id = Some(pane_id.clone());
                            this.terminal_buffers
                                .entry(pane_id)
                                .or_insert_with(PaneTerminalBuffer::new);
                        }
                        this.set_active_view(ActiveView::SelfImproveDebug, cx);
                        this.self_improve_tab = SelfImproveSubTab::SelfImprove;
                        this.active_modal = None;
                    }
                    Err(e) => {
                        this.banner_message = Some(self_improve_error_text(
                            this.locale,
                            TextKey::SelfImproveLaunchFailed,
                            &e,
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn submit_add_bot_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.bot_name_input.read(cx).value().trim().to_string();
        let cron_raw = self.bot_cron_input.read(cx).value().trim().to_string();
        let precheck_raw = self.bot_precheck_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let trigger = if cron_raw.is_empty() {
            BotTrigger::Manual
        } else {
            BotTrigger::Schedule { cron: cron_raw }
        };
        let rule = BotRule {
            id: new_id("bot"),
            name,
            enabled: false, // New rules always start paused for safety.
            trigger,
            target_server_id: "local".into(),
            precheck_command: (!precheck_raw.is_empty()).then_some(precheck_raw),
            instructions_md: "Review failing checks and propose minimal fix.".into(),
            ..Default::default()
        };
        self.bot_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.bot_cron_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.bot_precheck_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        if matches!(self.active_modal, Some(ActiveModal::AddBotRule)) {
            self.active_modal = None;
        }
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let maybe_snap = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let _ = client.upsert_bot_rule(rule).await;
                        fetch_snapshot(client).await.ok()
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(mut snap) = maybe_snap {
                    this.sync_tabs_with_snapshot(&mut snap);
                    this.snapshot = snap;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_bot_rule_enabled(
        &mut self,
        mut rule: BotRule,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        rule.enabled = enabled;
        let name = rule.name.clone();
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .upsert_bot_rule(rule)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok::<_, String>(fetch_snapshot(client).await.ok())
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(maybe_snap) => {
                        this.banner_message = Some(format!(
                            "Bot '{name}' {}",
                            if enabled { "enabled" } else { "paused" }
                        ));
                        if let Some(mut snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Bot update failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_bot_rule_by_id(&mut self, rule_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let maybe_snap = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let _ = client.delete_bot_rule(rule_id).await;
                        fetch_snapshot(client).await.ok()
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(mut snap) = maybe_snap {
                    this.sync_tabs_with_snapshot(&mut snap);
                    this.snapshot = snap;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn trigger_bot_rule_now(&mut self, rule_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let run = client
                            .trigger_bot_now(rule_id)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((run, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Ok((run, maybe_snap)) = res {
                    this.banner_message =
                        Some(format!("Bot run {:?}: {}", run.status, run.summary));
                    if let Some(mut snap) = maybe_snap {
                        this.sync_tabs_with_snapshot(&mut snap);
                        this.snapshot = snap;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Submit a decision. `in_pane` is fixed by the entry point: an Agent's in-pane card is
    /// locked while in flight and reports failures on the card itself (never the banner, even
    /// if the snapshot changed meanwhile); other approvals keep the banner. A snapshot fetched
    /// later can never revive a card this client already decided (see
    /// `PaneNeedsYouState::decided`).
    pub(crate) fn resolve_approval_item(
        &mut self,
        id: String,
        approved: bool,
        expected_version: u64,
        in_pane: bool,
        cx: &mut Context<Self>,
    ) {
        if in_pane && !self.pane_needs_you.in_flight.insert(id.clone()) {
            return;
        }
        self.pane_needs_you.errors.remove(&id);
        cx.notify();
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let req_id = id.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let item = client
                            .resolve_approval(req_id, approved, expected_version)
                            .await?;
                        Ok::<_, tmate_client::ClientError>((
                            item,
                            fetch_snapshot(client).await.ok(),
                        ))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.pane_needs_you.in_flight.remove(&id);
                match res {
                    Ok((item, maybe_snap)) => {
                        this.pane_needs_you
                            .decided
                            .insert(item.id.clone(), item.version);
                        if let Some(mut snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) if in_pane => {
                        let text = crate::views::pane_needs_you::pane_needs_you_error_text(
                            this.locale,
                            &e,
                        );
                        this.pane_needs_you.errors.insert(id.clone(), text);
                    }
                    Err(e) => this.banner_message = Some(format!("Approval conflict: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Localized banner for a failed Self-Improve action: never shows a raw daemon code or English
/// daemon text (the structured code picks the message).
pub(crate) fn self_improve_error_text(
    locale: Locale,
    template: TextKey,
    err: &tmate_client::ClientError,
) -> String {
    let code = match err {
        tmate_client::ClientError::Remote { code, .. } => Some(code.as_str()),
        tmate_client::ClientError::DaemonUnavailable { .. } => Some("daemon_unavailable"),
        _ => None,
    };
    let reason = tmate_i18n::format_workspace_action_error(locale, code, &err.to_string());
    t(locale, template).replace("{reason}", &reason)
}

#[cfg(test)]
mod self_improve_error_tests {
    use super::self_improve_error_text;
    use tmate_i18n::{Locale, TextKey, t};

    #[test]
    fn self_improve_error_banners_hide_raw_daemon_codes_in_chinese() {
        let remote = tmate_client::ClientError::Remote {
            code: "invalid_workspace".into(),
            message: "workspace 'self-evolve-x' has no recorded Self-Evolve worktree".into(),
        };
        let text = self_improve_error_text(Locale::ZhCn, TextKey::SelfImproveDeleteFailed, &remote);
        assert_eq!(
            text,
            t(Locale::ZhCn, TextKey::SelfImproveDeleteFailed).replace(
                "{reason}",
                t(Locale::ZhCn, TextKey::ErrorWorkspaceNoRecordedWorktree)
            )
        );
        assert!(!text.contains("invalid_workspace") && !text.contains("Self-Evolve"));

        let offline = tmate_client::ClientError::DaemonUnavailable {
            endpoint: r"\\.\pipe\tmate-ipc".into(),
            reason: "refused".into(),
        };
        let text =
            self_improve_error_text(Locale::ZhCn, TextKey::SelfImproveLaunchFailed, &offline);
        assert!(
            text.contains(t(Locale::ZhCn, TextKey::ErrorDaemonUnavailable)),
            "{text}"
        );
        assert!(
            !text.contains("tmated.sock") && !text.contains("{reason}"),
            "{text}"
        );
    }
}
