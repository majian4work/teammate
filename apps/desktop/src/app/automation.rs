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
        self.active_view = ActiveView::SelfImproveDebug;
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
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((launched, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.self_evolve_launching = false;
                match res {
                    Ok((launched, maybe_snap)) => {
                        this.banner_message = Some(format!(
                            "Self-Improve worktree ready ({}) — agent started!",
                            launched.plan.branch
                        ));
                        this.last_evolve_plan = Some(launched.plan);
                        let pane_id = launched.pane.id.clone();
                        let should_select = if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                            this.snapshot.sessions.iter().any(|s| {
                                s.id == pane_id
                                    && !matches!(
                                        s.status,
                                        PaneStatus::Completed | PaneStatus::Failed
                                    )
                            })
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
                        this.banner_message = Some(format!("Self-Improve launch failed: {e}"));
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
                        let msg = client
                            .delete_self_evolve_worktree(workspace_id)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<(String, Option<WorkbenchSnapshot>), String>((msg, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.self_improve_deleting_ws_id = None;
                match res {
                    Ok((msg, maybe_snap)) => {
                        this.banner_message = Some(msg);
                        this.self_evolve_pane_id = None;
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                        // Automatically focus another running Self-Improve session if one exists.
                        if let Some(next_pane) = this.active_self_evolve_pane() {
                            this.self_evolve_pane_id = Some(next_pane.id.clone());
                        }
                    }
                    Err(e) => {
                        this.banner_message =
                            Some(format!("Delete Self-Improve worktree failed: {e}"));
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
                        this.banner_message = Some(format!(
                            "Self-Evolve planned: {} ({})",
                            plan.branch, plan.trial_mode
                        ));
                        this.last_evolve_plan = Some(plan);
                    }
                    Err(e) => this.banner_message = Some(format!("Self-Evolve error: {e}")),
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
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((launched, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((launched, maybe_snap)) => {
                        this.banner_message = Some(format!(
                            "Self-Evolve worktree ready ({}) — workspace launched!",
                            launched.plan.branch
                        ));
                        this.last_evolve_plan = Some(launched.plan);
                        let pane_id = launched.pane.id.clone();
                        let should_select = if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                            this.snapshot.sessions.iter().any(|s| {
                                s.id == pane_id
                                    && !matches!(
                                        s.status,
                                        PaneStatus::Completed | PaneStatus::Failed
                                    )
                            })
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
                        this.active_view = ActiveView::SelfImproveDebug;
                        this.self_improve_tab = SelfImproveSubTab::SelfImprove;
                        this.active_modal = None;
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Self-Evolve launch failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn submit_link_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo = self.pr_repo_input.read(cx).value().trim().to_string();
        let num_str = self.pr_number_input.read(cx).value().trim().to_string();
        let title = self.pr_title_input.read(cx).value().trim().to_string();
        let Ok(number) = num_str.parse::<u64>() else {
            self.banner_message = Some("Enter a valid numeric PR number.".into());
            cx.notify();
            return;
        };
        if repo.is_empty() || title.is_empty() {
            return;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let pr = client
                            .link_pr(repo, number, title, "main".into(), None, None)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((pr, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if let Ok((_, maybe_snap)) = res {
                    this.pr_number_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    this.pr_title_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    if matches!(this.active_modal, Some(ActiveModal::LinkPr)) {
                        this.active_modal = None;
                    }
                    if let Some(snap) = maybe_snap {
                        this.sync_tabs_with_snapshot(&snap);
                        this.snapshot = snap;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn sync_github_prs(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let report = client.sync_prs(None).await.map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((report, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((report, maybe_snap)) => {
                        if let Some(warn) = report.warning {
                            this.banner_message = Some(format!(
                                "PR sync: {} updated across {} repo(s) ({warn})",
                                report.prs_updated,
                                report.repos_synced.len()
                            ));
                        } else {
                            this.banner_message = Some(format!(
                                "Synced {} PRs across {} GitHub repo(s).",
                                report.prs_updated,
                                report.repos_synced.len()
                            ));
                        }
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("PR sync failed: {e}")),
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
                if let Some(snap) = maybe_snap {
                    this.sync_tabs_with_snapshot(&snap);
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
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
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
                if let Some(snap) = maybe_snap {
                    this.sync_tabs_with_snapshot(&snap);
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
                    if let Some(snap) = maybe_snap {
                        this.sync_tabs_with_snapshot(&snap);
                        this.snapshot = snap;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn resolve_approval_item(
        &mut self,
        id: String,
        approved: bool,
        expected_version: u64,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .resolve_approval(id, approved, expected_version)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok::<_, String>(fetch_snapshot(client).await.ok())
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(maybe_snap) => {
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Approval conflict: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
