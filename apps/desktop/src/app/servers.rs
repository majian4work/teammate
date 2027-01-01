use crate::*;

/// Returns `(os, arch)` when a `Foreign` server already has a known platform in its cached
/// capabilities, allowing Desktop `connect_server` to skip the pre-bootstrap SSH probe so
/// daemon-side GitHub release preflight can fast-fail missing assets before opening SSH.
pub(crate) fn known_platform_for_foreign_update(
    server: &tmate_domain::ServerRecord,
) -> Option<(String, String)> {
    if server.status != tmate_domain::ServerStatus::Foreign {
        return None;
    }
    let os = server.capabilities.os.trim();
    let arch = server.capabilities.arch.trim();
    if os.is_empty() || os == "unknown" || arch.is_empty() || arch == "unknown" {
        return None;
    }
    Some((os.to_string(), arch.to_string()))
}

impl TmateApp {
    /// Resolve the human-friendly display label for a server ID (preserving SSH config aliases
    /// such as `dvt02` instead of exposing raw Mesh peer IDs like `jf-aifw2`).
    pub(crate) fn is_local_server_id(&self, server_id: &str) -> bool {
        let trimmed = server_id.trim();
        if trimmed.is_empty() || trimmed == "local" {
            return true;
        }
        if self
            .snapshot
            .status
            .as_ref()
            .is_some_and(|st| st.node_id == trimmed)
        {
            return true;
        }
        self.snapshot
            .servers
            .iter()
            .find(|s| s.id == trimmed || s.node_id.as_deref() == Some(trimmed))
            .is_some_and(|s| s.id == "local" || s.is_local_alias)
    }

    /// True when the server owning `sess` is reachable, so its mirrored agent state is current.
    pub(crate) fn pane_owner_online(&self, sess: &tmate_domain::PaneRecord) -> bool {
        if self.is_local_server_id(&sess.server_id) {
            return true;
        }
        let id = sess.server_id.trim();
        self.snapshot
            .servers
            .iter()
            .find(|s| {
                s.id == id
                    || s.server_slug.as_deref() == Some(id)
                    || s.node_id.as_deref() == Some(id)
            })
            .is_some_and(|s| s.status == tmate_domain::ServerStatus::Online)
    }

    /// Owner-authoritative agent activity aggregated over `panes`.
    pub(crate) fn agent_activity_of<'a>(
        &self,
        panes: impl IntoIterator<Item = &'a tmate_domain::PaneRecord>,
    ) -> crate::views::agent_activity::AgentActivity {
        crate::views::agent_activity::aggregate_agent_activity(
            panes.into_iter().map(|s| (s, self.pane_owner_online(s))),
        )
    }

    pub(crate) fn server_display_label(&self, server_id: &str) -> String {
        let srv_rec = self.snapshot.servers.iter().find(|s| {
            s.id == server_id
                || s.server_slug.as_deref() == Some(server_id)
                || s.node_id.as_deref() == Some(server_id)
        });
        let local_slug = self.local_server_slug();
        let local_node_id = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.node_id.as_str())
            .unwrap_or("");
        let canonical = tmate_domain::format_display_server_id(
            server_id,
            &local_slug,
            local_node_id,
            &self.snapshot.servers,
        );
        if srv_rec.is_some_and(|s| s.is_local_alias) {
            format!(
                "{canonical} {}",
                t(self.locale, TextKey::ServerLocalAliasSuffix)
            )
        } else {
            canonical
        }
    }

    /// Server label for multi-client Team Chat views: single canonical server name across the Mesh.
    pub(crate) fn team_server_label(&self, server_id: &str) -> String {
        let local_slug = self.local_server_slug();
        let local_node_id = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.node_id.as_str())
            .unwrap_or("");
        tmate_domain::format_display_server_id(
            server_id,
            &local_slug,
            local_node_id,
            &self.snapshot.servers,
        )
    }

    pub(crate) fn ignore_incompatible_and_continue(&mut self, cx: &mut Context<Self>) {
        self.compat_modal_dismissed = true;
        self.active_modal = None;
        let client = Arc::clone(&self.client);
        let rt = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let _ = rt
                .spawn(async move { client.set_incompatible_policy(true).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_async(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn go_to_servers_to_update_incompatible(&mut self, cx: &mut Context<Self>) {
        self.highlighted_incompatible_node_id = self
            .snapshot
            .incompatible
            .peers
            .first()
            .map(|p| p.node_id.clone());
        self.pending_scroll_to_incompat_row = self.highlighted_incompatible_node_id.is_some();
        self.set_active_view(ActiveView::Servers, cx);
        self.server_sub_tab = ServerSubTab::Nodes;
        self.ignore_incompatible_and_continue(cx);
    }

    pub(crate) fn navigate_to_server_card(&mut self, server_id: String, cx: &mut Context<Self>) {
        let highlight_key = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == server_id)
            .and_then(|s| s.node_id.clone())
            .unwrap_or(server_id);
        self.highlighted_incompatible_node_id = Some(highlight_key);
        self.pending_scroll_to_incompat_row = true;
        self.set_active_view(ActiveView::Servers, cx);
        self.server_sub_tab = ServerSubTab::Nodes;
        cx.notify();
    }

    pub(crate) fn cleanup_incompatible_runner_action(
        &mut self,
        pane_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { client.cleanup_incompatible_runner(pane_id).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_async(cx);
                match res {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => this.snapshot.last_error = Some(format!("Cleanup failed: {e}")),
                    Err(e) => this.snapshot.last_error = Some(format!("Cleanup failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn forget_incompatible_peer_action(
        &mut self,
        node_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { client.forget_incompatible_peer(node_id).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_async(cx);
                match res {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        this.snapshot.last_error = Some(format!("Forget peer failed: {e}"))
                    }
                    Err(e) => this.snapshot.last_error = Some(format!("Forget peer failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_rename_server_modal(
        &mut self,
        server_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_name = self.server_display_label(&server_id);
        self.rename_server_input.update(cx, |input, cx| {
            input.set_value(current_name, window, cx);
            input.focus(window, cx);
        });
        self.active_modal = Some(ActiveModal::RenameServer { server_id });
        cx.notify();
    }

    /// Real-time validation for the Rename Server modal (`[a-z0-9._-]`, reserved words, uniqueness).
    pub(crate) fn validate_rename_server_input(
        &self,
        server_id: &str,
        raw: &str,
    ) -> Result<String, TextKey> {
        let valid =
            tmate_domain::validate_server_name(raw).map_err(|_| TextKey::ServerNameInvalidError)?;
        let target_node_id = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == server_id)
            .and_then(|s| s.node_id.as_deref());
        let taken = self.snapshot.servers.iter().any(|other| {
            if other.id == server_id {
                return false;
            }
            if let (Some(a), Some(b)) = (other.node_id.as_deref(), target_node_id)
                && a == b
            {
                return false;
            }
            other.server_slug.as_deref() == Some(valid.as_str())
                || (other.id != "local" && !other.id.starts_with("node-") && other.id == valid)
        });
        if taken {
            return Err(TextKey::ServerNameTakenError);
        }
        Ok(valid)
    }

    pub(crate) fn confirm_rename_server(&mut self, cx: &mut Context<Self>) {
        let Some(ActiveModal::RenameServer { server_id }) = self.active_modal.clone() else {
            return;
        };
        let raw = self.rename_server_input.read(cx).value().to_string();
        let Ok(valid) = self.validate_rename_server_input(&server_id, &raw) else {
            return;
        };
        self.active_modal = None;
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = server_id.clone();
        let new_name = valid.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(client.rename_server(sid, new_name)) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(_) => {
                        this.banner_message = None;
                        this.refresh_async(cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Rename failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn is_node_updating(&self, server_id: &str) -> bool {
        matches!(
            self.node_update_status.get(server_id),
            Some(NodeUpdateUiStatus::Updating(_) | NodeUpdateUiStatus::Restarting)
        )
    }

    pub(crate) fn trigger_check_updates(&mut self, force_refresh: bool, cx: &mut Context<Self>) {
        if self.checking_updates {
            return;
        }
        self.checking_updates = true;
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = rt
                .spawn(async move {
                    let check_res = tokio::time::timeout(
                        Duration::from_secs(20),
                        client.check_updates(force_refresh),
                    )
                    .await;
                    let upgrade_status = tokio::time::timeout(
                        Duration::from_secs(3),
                        client.control_upgrade_status(None),
                    )
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                    (check_res, upgrade_status)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.checking_updates = false;
                match res {
                    Ok((check_res, upgrade_status)) => {
                        let check_err: Option<String> = match check_res {
                            Ok(Ok(report)) => {
                                let err = report.error.clone();
                                this.update_check = Some(report);
                                err
                            }
                            Ok(Err(e)) => {
                                let msg = e.to_string();
                                this.update_check = Some(tmate_protocol::UpdateCheckReport {
                                    error: Some(msg.clone()),
                                    ..Default::default()
                                });
                                Some(msg)
                            }
                            Err(_) => {
                                let msg = "Timed out checking GitHub Releases".to_string();
                                this.update_check = Some(tmate_protocol::UpdateCheckReport {
                                    error: Some(msg.clone()),
                                    ..Default::default()
                                });
                                Some(msg)
                            }
                        };
                        let failure_kind = check_err
                            .as_deref()
                            .map(crate::views::servers::classify_update_check_failure);
                        if crate::views::servers::should_notify_update_check_failure(
                            force_refresh,
                            failure_kind,
                            &mut this.last_update_check_failure_kind,
                        ) && let Some(err) = check_err.as_deref()
                        {
                            let notice = crate::views::servers::format_update_check_failure_notice(
                                err,
                                this.locale,
                            );
                            this.banner_message = Some(notice);
                            this.last_recorded_banner = None;
                            this.status_notice_last = None;
                            this.sync_status_notice_timer(cx);
                        }
                        if let Some(tmate_protocol::L0Response::UpgradeStatus {
                            rolled_back,
                            previous_version,
                            target_version,
                            message,
                            completed_at,
                            ..
                        }) = upgrade_status
                        {
                            if rolled_back {
                                let next = UpgradeRollbackNotice {
                                    previous_version,
                                    target_version,
                                    message,
                                    completed_at,
                                };
                                if this.upgrade_rollback_notice.as_ref() != Some(&next) {
                                    this.upgrade_rollback_notice = Some(next);
                                    this.upgrade_rollback_dismissed = false;
                                }
                            } else {
                                this.upgrade_rollback_notice = None;
                            }
                        }
                    }
                    Err(e) => {
                        this.update_check = Some(tmate_protocol::UpdateCheckReport {
                            error: Some(e.to_string()),
                            ..Default::default()
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn trigger_upgrade_node(
        &mut self,
        server_id: String,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.is_node_updating(&server_id) {
            return;
        }
        self.node_update_status
            .insert(server_id.clone(), NodeUpdateUiStatus::Updating(source));
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let sid = server_id.clone();
            let res = rt
                .spawn(async move {
                    let prev_pid = if sid == "local" {
                        client.status().await.ok().map(|s| s.pid)
                    } else {
                        None
                    };
                    let out = match tokio::time::timeout(
                        Duration::from_secs(240),
                        client.upgrade_node(sid.clone(), source, local_bin_dir, release_tag),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => {
                            return Ok(tmate_protocol::NodeUpgradeOutcome {
                                server_id: sid,
                                succeeded: false,
                                method: "timeout".to_string(),
                                previous_version: None,
                                new_version: None,
                                restarted_daemon: false,
                                desktop_updated: false,
                                desktop_bin_path: None,
                                message: "Update timed out after 240s".to_string(),
                                error_code: None,
                            });
                        }
                    };
                    if let Ok(ref o) = out
                        && sid == "local"
                        && o.restarted_daemon
                    {
                        wait_for_local_daemon_ready(&client, prev_pid).await;
                    }
                    out
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                let mut restart_desktop: Option<String> = None;
                match res {
                    Ok(Ok(out)) if out.succeeded => {
                        let summary = match &out.new_version {
                            Some(v) => format!("{} ({v})", out.method),
                            None => out.method.clone(),
                        };
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Done(summary));
                        this.banner_message = Some(out.message.clone());
                        if out.desktop_updated {
                            restart_desktop = out.desktop_bin_path.clone();
                        }
                    }
                    Ok(Ok(out)) if out.is_install_dir_not_writable() => {
                        let label = this.server_display_label(&server_id);
                        let friendly =
                            tmate_i18n::format_user_facing_update_error(this.locale, &out.message);
                        this.node_update_status.insert(
                            server_id.clone(),
                            NodeUpdateUiStatus::SkippedReadOnly(friendly.clone()),
                        );
                        this.banner_message = Some(format!("Update {label}: {friendly}"));
                    }
                    Ok(Ok(out)) => {
                        eprintln!(
                            "[tmate-desktop] upgrade_node failed server={} raw={}",
                            server_id, out.message
                        );
                        let label = this.server_display_label(&server_id);
                        let friendly =
                            tmate_i18n::format_user_facing_update_error(this.locale, &out.message);
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::failed(out.message));
                        this.banner_message = Some(format!("Update {label}: {friendly}"));
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        eprintln!(
                            "[tmate-desktop] upgrade_node error server={} raw={}",
                            server_id, msg
                        );
                        let label = this.server_display_label(&server_id);
                        let friendly =
                            tmate_i18n::format_user_facing_update_error(this.locale, &msg);
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::failed(msg));
                        this.banner_message = Some(format!("Update {label}: {friendly}"));
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        eprintln!(
                            "[tmate-desktop] upgrade_node task error server={} raw={}",
                            server_id, msg
                        );
                        let label = this.server_display_label(&server_id);
                        let friendly =
                            tmate_i18n::format_user_facing_update_error(this.locale, &msg);
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::failed(msg));
                        this.banner_message = Some(format!("Update {label}: {friendly}"));
                    }
                }
                if let Some(bin_path) = restart_desktop {
                    this.banner_message =
                        Some(t(this.locale, TextKey::RestartingDesktopNotice).to_string());
                    cx.notify();
                    if spawn_detached_desktop_restart(&bin_path) {
                        cx.quit();
                        return;
                    }
                }
                this.refresh_async(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Returns `(local_needs_update, outdated_online_remote_ids)` against the latest
    /// official GitHub Release version.
    pub(crate) fn outdated_release_targets(&self) -> (bool, Vec<String>) {
        let Some(latest) = self
            .update_check
            .as_ref()
            .and_then(|r| r.latest_release_version.as_deref())
        else {
            return (false, Vec::new());
        };
        let local_daemon_ver = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.daemon_version.as_str())
            .unwrap_or(tmate_domain::BUILD_VERSION);
        compute_outdated_release_targets(latest, local_daemon_ver, &self.snapshot.servers)
    }

    /// Returns `(local_needs_sync, outdated_same_platform_remote_ids)` against the
    /// discovered local developer build version.
    pub(crate) fn outdated_dev_sync_targets(&self) -> (bool, Vec<String>) {
        let dev_ver = self
            .update_check
            .as_ref()
            .and_then(|r| r.local_dev_build_version.as_deref())
            .unwrap_or(tmate_domain::BUILD_VERSION);
        let local_daemon_ver = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.daemon_version.as_str())
            .unwrap_or(tmate_domain::BUILD_VERSION);
        compute_outdated_dev_sync_targets(
            dev_ver,
            local_daemon_ver,
            std::env::consts::OS,
            std::env::consts::ARCH,
            &self.snapshot.servers,
        )
    }

    pub(crate) fn trigger_upgrade_all_nodes(
        &mut self,
        source: UpdateSource,
        local_needs_update: bool,
        remote_ids: Vec<String>,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let local_needs_update = local_needs_update && !self.is_node_updating("local");
        let remote_ids: Vec<String> = remote_ids
            .into_iter()
            .filter(|id| !self.is_node_updating(id))
            .collect();
        if !local_needs_update && remote_ids.is_empty() {
            self.banner_message = Some(t(self.locale, TextKey::AllServersUpToDate).to_string());
            cx.notify();
            return;
        }

        if local_needs_update {
            self.node_update_status
                .insert("local".to_string(), NodeUpdateUiStatus::Updating(source));
        }
        for id in &remote_ids {
            self.node_update_status
                .insert(id.clone(), NodeUpdateUiStatus::Updating(source));
        }
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            // Step 1: Upgrade outdated remote nodes concurrently.
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(
                String,
                Result<tmate_protocol::NodeUpgradeOutcome, String>,
            )>();
            let client_remotes = Arc::clone(&client);
            let remote_count = remote_ids.len();
            let remote_bin_dir = local_bin_dir.clone();
            let remote_tag = release_tag.clone();
            let remotes_handle = rt.spawn(async move {
                let mut set = tokio::task::JoinSet::new();
                for sid in remote_ids {
                    let c = Arc::clone(&client_remotes);
                    let tx_i = tx.clone();
                    let bin_dir = remote_bin_dir.clone();
                    let tag = remote_tag.clone();
                    set.spawn(async move {
                        let r = match tokio::time::timeout(
                            Duration::from_secs(240),
                            c.upgrade_node(sid.clone(), source, bin_dir, tag),
                        )
                        .await
                        {
                            Ok(res) => res.map_err(|e| e.to_string()),
                            Err(_) => Err("Update timed out after 240s".to_string()),
                        };
                        let _ = tx_i.send((sid, r));
                    });
                }
                while set.join_next().await.is_some() {}
            });

            let mut ok_count = 0usize;
            let mut fail_count = 0usize;
            let mut skipped_readonly: Vec<String> = Vec::new();
            for _ in 0..remote_count {
                if let Some((sid, outcome)) = rx.recv().await {
                    let _ = weak.update(cx, |this, cx| {
                        match outcome {
                            Ok(o) if o.succeeded => {
                                ok_count += 1;
                                let label = match &o.new_version {
                                    Some(v) => format!("{} ({v})", o.method),
                                    None => o.method.clone(),
                                };
                                this.node_update_status
                                    .insert(sid, NodeUpdateUiStatus::Done(label));
                            }
                            Ok(o) if o.is_install_dir_not_writable() => {
                                let display = this.server_display_label(&sid);
                                skipped_readonly.push(display);
                                let friendly = tmate_i18n::format_user_facing_update_error(
                                    this.locale,
                                    &o.message,
                                );
                                this.node_update_status
                                    .insert(sid, NodeUpdateUiStatus::SkippedReadOnly(friendly));
                            }
                            Ok(o) => {
                                fail_count += 1;
                                eprintln!(
                                    "[tmate-desktop] upgrade_all failed server={} raw={}",
                                    sid, o.message
                                );
                                this.node_update_status
                                    .insert(sid, NodeUpdateUiStatus::failed(o.message));
                            }
                            Err(e) => {
                                fail_count += 1;
                                eprintln!(
                                    "[tmate-desktop] upgrade_all error server={} raw={}",
                                    sid, e
                                );
                                this.node_update_status
                                    .insert(sid, NodeUpdateUiStatus::failed(e));
                            }
                        }
                        cx.notify();
                    });
                }
            }
            let _ = remotes_handle.await;

            // Step 2: Upgrade local only when local itself is outdated.
            let local_res = if local_needs_update {
                Some(
                    rt.spawn(async move {
                        let prev_pid = client.status().await.ok().map(|s| s.pid);
                        let out = match tokio::time::timeout(
                            Duration::from_secs(240),
                            client.upgrade_node(
                                "local".to_string(),
                                source,
                                local_bin_dir,
                                release_tag,
                            ),
                        )
                        .await
                        {
                            Ok(r) => r,
                            Err(_) => {
                                return Ok(tmate_protocol::NodeUpgradeOutcome {
                                    server_id: "local".to_string(),
                                    succeeded: false,
                                    method: "timeout".to_string(),
                                    previous_version: None,
                                    new_version: None,
                                    restarted_daemon: false,
                                    desktop_updated: false,
                                    desktop_bin_path: None,
                                    message: "Update timed out after 240s".to_string(),
                                    error_code: None,
                                });
                            }
                        };
                        if let Ok(ref o) = out
                            && o.restarted_daemon
                        {
                            wait_for_local_daemon_ready(&client, prev_pid).await;
                        }
                        out
                    })
                    .await,
                )
            } else {
                None
            };

            let _ = weak.update(cx, |this, cx| {
                let mut restart_desktop: Option<String> = None;
                if let Some(local_res) = local_res {
                    match local_res {
                        Ok(Ok(out)) if out.succeeded => {
                            ok_count += 1;
                            let label = match &out.new_version {
                                Some(v) => format!("{} ({v})", out.method),
                                None => out.method.clone(),
                            };
                            this.node_update_status
                                .insert("local".to_string(), NodeUpdateUiStatus::Done(label));
                            if out.desktop_updated {
                                restart_desktop = out.desktop_bin_path.clone();
                            }
                        }
                        Ok(Ok(out)) if out.is_install_dir_not_writable() => {
                            let display = this.server_display_label("local");
                            skipped_readonly.push(display);
                            let friendly = tmate_i18n::format_user_facing_update_error(
                                this.locale,
                                &out.message,
                            );
                            this.node_update_status.insert(
                                "local".to_string(),
                                NodeUpdateUiStatus::SkippedReadOnly(friendly),
                            );
                        }
                        Ok(Ok(out)) => {
                            fail_count += 1;
                            eprintln!(
                                "[tmate-desktop] upgrade_all failed server=local raw={}",
                                out.message
                            );
                            this.node_update_status.insert(
                                "local".to_string(),
                                NodeUpdateUiStatus::failed(out.message),
                            );
                        }
                        Ok(Err(e)) => {
                            fail_count += 1;
                            let msg = e.to_string();
                            eprintln!("[tmate-desktop] upgrade_all error server=local raw={}", msg);
                            this.node_update_status
                                .insert("local".to_string(), NodeUpdateUiStatus::failed(msg));
                        }
                        Err(e) => {
                            fail_count += 1;
                            let msg = e.to_string();
                            eprintln!(
                                "[tmate-desktop] upgrade_all task error server=local raw={}",
                                msg
                            );
                            this.node_update_status
                                .insert("local".to_string(), NodeUpdateUiStatus::failed(msg));
                        }
                    }
                }
                this.banner_message = Some(if skipped_readonly.is_empty() {
                    format!(
                        "Update All finished: {ok_count} succeeded, {fail_count} failed."
                    )
                } else {
                    format!(
                        "Update All finished: {ok_count} succeeded, {} skipped (read-only: {}), {fail_count} failed.",
                        skipped_readonly.len(),
                        skipped_readonly.join(", ")
                    )
                });
                if let Some(bin_path) = restart_desktop {
                    this.banner_message =
                        Some(t(this.locale, TextKey::RestartingDesktopNotice).to_string());
                    cx.notify();
                    if spawn_detached_desktop_restart(&bin_path) {
                        cx.quit();
                        return;
                    }
                }
                this.refresh_async(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn close_active_modal(&mut self, cx: &mut Context<Self>) {
        if matches!(self.active_modal, Some(ActiveModal::AddServer)) {
            self.add_srv_verify_gen = self.add_srv_verify_gen.wrapping_add(1);
            self.add_srv_verify_state = AddServerVerifyState::Idle;
        }
        self.active_modal = None;
        cx.notify();
    }

    pub(crate) fn open_add_machine_modal(&mut self, cx: &mut Context<Self>) {
        // Trigger a fresh `ListServers` call asynchronously so `tmated` rescans `~/.ssh/config` live
        // without blocking modal open.
        self.add_srv_scroll_handle
            .set_offset(point(px(0.0), px(0.0)));
        self.add_srv_verify_gen = self.add_srv_verify_gen.wrapping_add(1);
        self.add_srv_verify_state = AddServerVerifyState::Idle;
        self.active_modal = Some(ActiveModal::AddServer);
        self.refresh_async(cx);
        cx.notify();
    }

    pub(crate) fn submit_add_custom_server(
        &mut self,
        open_setup: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.add_srv_verify_state, AddServerVerifyState::Verifying) {
            return;
        }
        let raw = self.add_srv_ssh_cmd_input.read(cx).value().to_string();
        let Some(parsed) = parse_ssh_command(&raw) else {
            let msg = match self.locale {
                Locale::ZhCn => "请输入有效的 SSH 命令或主机地址（例如 ssh -p 2222 user@host）。",
                Locale::En => "Enter a valid SSH command or host (e.g. ssh -p 2222 user@host).",
            };
            self.add_srv_verify_state = AddServerVerifyState::Failed {
                friendly_error: msg.to_string(),
                raw_detail: String::new(),
                details_expanded: false,
                copied: false,
            };
            cx.notify();
            return;
        };
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        let id = parsed.id.clone();
        let display_name = parsed.id.clone();
        let host = parsed.hostname.clone();
        let user = parsed.user.clone();
        let port = parsed.port;
        let identity = parsed.identity_file.clone();
        self.add_srv_verify_gen = self.add_srv_verify_gen.wrapping_add(1);
        let req_gen = self.add_srv_verify_gen;
        self.add_srv_verify_state = AddServerVerifyState::Verifying;
        cx.notify();

        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let srv = client
                            .add_custom_server_with_verify(
                                id,
                                display_name,
                                host,
                                user,
                                port,
                                identity,
                                None,
                                true,
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((srv, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.add_srv_verify_gen != req_gen {
                    // User cancelled via Esc / × while verifying; undo any late persistence.
                    if let Ok((srv, _)) = res {
                        let cleanup_client = Arc::clone(&this.client);
                        let cleanup_rt = Arc::clone(&this.runtime);
                        let cleanup_id = srv.id;
                        cx.background_executor()
                            .spawn(async move {
                                let _ =
                                    cleanup_rt.block_on(cleanup_client.remove_server(cleanup_id));
                            })
                            .detach();
                    }
                    return;
                }
                match res {
                    Ok((srv, maybe_snap)) => {
                        this.add_srv_verify_state = AddServerVerifyState::Idle;
                        this.add_srv_ssh_cmd_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        if let Some(mut snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                        }
                        this.active_modal = None;
                        if open_setup {
                            this.connect_server(srv.id, cx);
                            return;
                        }
                        this.banner_message =
                            Some(format!("Saved '{}' to Teammate servers.toml", srv.id));
                    }
                    Err(e) => {
                        eprintln!("[tmate-desktop] add_custom_server failed raw={e}");
                        let friendly = tmate_i18n::format_user_facing_error(this.locale, &e);
                        this.add_srv_verify_state = AddServerVerifyState::Failed {
                            friendly_error: friendly,
                            raw_detail: e,
                            details_expanded: false,
                            copied: false,
                        };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Direct one-click server connection: closes any open modal, shows a non-blocking
    /// animated connecting toast, probes remote OS/arch over SSH, and bootstraps/connects
    /// in the background. On failure, surfaces a notification with Retry & Manual Setup actions.
    pub(crate) fn connect_server(&mut self, server_id: String, cx: &mut Context<Self>) {
        if matches!(
            &self.connect_notice,
            Some(ServerConnectNotice::Connecting { server_id: cur, .. }) if cur == &server_id
        ) {
            self.active_modal = None;
            cx.notify();
            return;
        }
        let is_update = self
            .snapshot
            .servers
            .iter()
            .any(|s| s.id == server_id && s.status == tmate_domain::ServerStatus::Foreign);
        let known_foreign_platform = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == server_id)
            .and_then(known_platform_for_foreign_update);
        let label = self.server_display_label(&server_id);
        let ssh_summary = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == server_id)
            .and_then(|s| s.ssh.as_ref())
            .map(|ssh| {
                format!(
                    "ssh {}{}",
                    ssh.user
                        .as_deref()
                        .map(|u| format!("{u}@"))
                        .unwrap_or_default(),
                    ssh.hostname
                )
            });
        let click_started = std::time::Instant::now();
        self.active_modal = None;
        self.bootstrap_probe = None;
        self.bootstrap_outcome = None;
        self.bootstrap_progress.remove(&server_id);
        self.pending_connect_servers.insert(
            server_id.clone(),
            PendingConnectCard {
                server_id: server_id.clone(),
                display_label: label.clone(),
                ssh_summary,
                is_update,
                recorded_status: None,
                state: PendingConnectState::Connecting,
            },
        );
        self.bootstrap_busy = Some(if is_update {
            format!("Updating {label}")
        } else {
            format!("Connecting to {label}")
        });
        self.connect_notice = Some(ServerConnectNotice::Connecting {
            server_id: server_id.clone(),
            is_update,
        });
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = server_id.clone();
        let default_os = self.bootstrap_os.clone();
        let default_arch = self.bootstrap_arch.clone();
        let try_mesh_reconnect_first = self.snapshot.servers.iter().any(|s| {
            s.id == server_id
                && s.status == tmate_domain::ServerStatus::Offline
                && s.mesh_addr.is_some()
        });

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        // Fast path for offline paired Mesh peers: bypass offline backoff
                        // and attempt direct mTLS reconnect before falling back to SSH.
                        if try_mesh_reconnect_first {
                            let mesh_started = std::time::Instant::now();
                            let _ = client.sync_mesh_now().await;
                            eprintln!(
                                "[tmate-desktop] connect_server server={} mesh_reconnect_ms={}",
                                sid,
                                mesh_started.elapsed().as_millis()
                            );
                            if let Ok(servers) = client.list_servers().await
                                && let Some(srv) = servers.iter().find(|s| s.id == sid)
                            {
                                if srv.status == tmate_domain::ServerStatus::Online {
                                    return (None, default_os, default_arch, None, false, Ok(None));
                                }
                                if srv.status == tmate_domain::ServerStatus::Foreign {
                                    return (None, default_os, default_arch, None, true, Ok(None));
                                }
                            }
                        }

                        // Skip the pre-bootstrap SSH probe for Foreign peers whose OS/arch is
                        // already known from capabilities so daemon-side release preflight can
                        // fast-fail missing assets before opening any SSH connection.
                        let (probe, os, arch) = if let Some((known_os, known_arch)) =
                            known_foreign_platform
                        {
                            eprintln!(
                                "[tmate-desktop] connect_server server={} skipped_ssh_probe=true os={} arch={}",
                                sid, known_os, known_arch
                            );
                            (None, known_os, known_arch)
                        } else {
                            let probe_started = std::time::Instant::now();
                            let probe = client.probe_remote_ssh(sid.clone()).await.ok();
                            eprintln!(
                                "[tmate-desktop] connect_server server={} probe_ms={} reachable={:?}",
                                sid,
                                probe_started.elapsed().as_millis(),
                                probe.as_ref().map(|p| p.reachable)
                            );
                            let os = probe
                                .as_ref()
                                .and_then(|p| p.detected_os.clone())
                                .unwrap_or(default_os);
                            let arch = probe
                                .as_ref()
                                .and_then(|p| p.detected_arch.clone())
                                .unwrap_or(default_arch);

                            if let Some(ref p) = probe
                                && !p.reachable
                            {
                                let err = p.detail.clone();
                                let plan = client
                                    .build_bootstrap_plan(
                                        sid.clone(),
                                        os.clone(),
                                        arch.clone(),
                                        None,
                                    )
                                    .await
                                    .ok();
                                return (probe, os, arch, plan, false, Err(err));
                            }
                            (probe, os, arch)
                        };

                        let bootstrap_started = std::time::Instant::now();
                        let outcome_res = client
                            .execute_remote_bootstrap(sid.clone(), os.clone(), arch.clone(), None)
                            .await
                            .map(Some)
                            .map_err(|e| e.to_string());
                        eprintln!(
                            "[tmate-desktop] connect_server server={} bootstrap_ms={} total_ms={} succeeded={}",
                            sid,
                            bootstrap_started.elapsed().as_millis(),
                            click_started.elapsed().as_millis(),
                            matches!(&outcome_res, Ok(Some(o)) if o.succeeded)
                        );
                        let plan = match &outcome_res {
                            Ok(Some(o)) => Some(o.plan.clone()),
                            _ => client
                                .build_bootstrap_plan(sid, os.clone(), arch.clone(), None)
                                .await
                                .ok(),
                        };
                        (probe, os, arch, plan, false, outcome_res)
                    })
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                let (probe, os, arch, plan, became_foreign, outcome_res) = result;
                this.bootstrap_busy = None;
                this.bootstrap_progress.remove(&server_id);
                this.bootstrap_os = os;
                this.bootstrap_arch = arch;
                this.bootstrap_probe = probe;
                if let Some(p) = plan {
                    this.bootstrap_plan = Some(p);
                }

                if became_foreign {
                    // Peer was classified as Foreign during reconnect; refresh so the
                    // card switches to the inline "Reinstall over SSH" state without a toast.
                    this.pending_connect_servers.remove(&server_id);
                    this.refresh_async(cx);
                    this.connect_notice = None;
                    cx.notify();
                    return;
                }

                match outcome_res {
                    Ok(None) => {
                        this.pending_connect_servers.remove(&server_id);
                        this.connect_notice = None;
                        this.refresh_async(cx);
                    }
                    Ok(Some(outcome)) if outcome.succeeded => {
                        if let Some(peer) = outcome.executed_by.as_deref()
                            && outcome.artifact_source.as_deref() == Some("delegated_peer")
                        {
                            this.banner_message = Some(
                                t(this.locale, TextKey::UpdatedViaPeer).replace("{server}", peer),
                            );
                        }
                        this.bootstrap_outcome = Some(outcome);
                        this.pending_connect_servers.remove(&server_id);
                        this.connect_notice = None;
                        this.refresh_async(cx);
                    }
                    Ok(Some(outcome)) => {
                        let raw_err = outcome.stderr.trim().to_string();
                        eprintln!(
                            "[tmate-desktop] connect_server failed server={} raw={}",
                            server_id, raw_err
                        );
                        let friendly =
                            tmate_i18n::format_user_facing_error(this.locale, &raw_err);
                        this.bootstrap_outcome = Some(outcome);
                        this.refresh_async(cx);
                        this.record_pending_connect_failure(
                            &server_id,
                            is_update,
                            friendly.clone(),
                            raw_err.clone(),
                        );
                        this.connect_notice = Some(ServerConnectNotice::Failed {
                            server_id: server_id.clone(),
                            detail: friendly,
                            raw_detail: raw_err,
                            details_expanded: false,
                            copied: false,
                            is_update,
                        });
                    }
                    Err(raw_err) => {
                        eprintln!(
                            "[tmate-desktop] connect_server error server={} raw={}",
                            server_id, raw_err
                        );
                        let friendly =
                            tmate_i18n::format_user_facing_error(this.locale, &raw_err);
                        this.refresh_async(cx);
                        this.record_pending_connect_failure(
                            &server_id,
                            is_update,
                            friendly.clone(),
                            raw_err.clone(),
                        );
                        this.connect_notice = Some(ServerConnectNotice::Failed {
                            server_id: server_id.clone(),
                            detail: friendly,
                            raw_detail: raw_err,
                            details_expanded: false,
                            copied: false,
                            is_update,
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn record_pending_connect_failure(
        &mut self,
        server_id: &str,
        is_update: bool,
        friendly_error: String,
        raw_detail: String,
    ) {
        let current_status = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == server_id)
            .map(|s| s.status);
        if current_status == Some(tmate_domain::ServerStatus::Online) {
            self.pending_connect_servers.remove(server_id);
            return;
        }
        let label = self.server_display_label(server_id);
        let entry = self
            .pending_connect_servers
            .entry(server_id.to_string())
            .or_insert_with(|| PendingConnectCard {
                server_id: server_id.to_string(),
                display_label: label,
                ssh_summary: None,
                is_update,
                recorded_status: current_status,
                state: PendingConnectState::Connecting,
            });
        entry.recorded_status = current_status;
        entry.state = PendingConnectState::Failed {
            friendly_error,
            raw_detail,
            details_expanded: false,
            copied: false,
        };
    }

    pub(crate) fn reconcile_pending_connect_servers(
        pending: &mut std::collections::BTreeMap<String, PendingConnectCard>,
        notice: &mut Option<ServerConnectNotice>,
        servers: &[tmate_domain::ServerRecord],
    ) {
        pending.retain(|sid, card| {
            let PendingConnectState::Failed { .. } = card.state else {
                return true;
            };
            let Some(srv) = servers.iter().find(|s| s.id == *sid) else {
                return false;
            };
            if srv.status == tmate_domain::ServerStatus::Online {
                return false;
            }
            if let Some(prev_status) = card.recorded_status
                && srv.status != prev_status
            {
                return false;
            }
            true
        });

        if let Some(ServerConnectNotice::Failed { server_id, .. }) = notice {
            let drop_notice = match servers.iter().find(|s| s.id == *server_id) {
                None => true,
                Some(srv) => srv.status == tmate_domain::ServerStatus::Online,
            };
            if drop_notice {
                *notice = None;
            }
        }
    }

    pub(crate) fn dismiss_pending_connect_server(
        &mut self,
        server_id: String,
        cx: &mut Context<Self>,
    ) {
        self.pending_connect_servers.remove(&server_id);
        if matches!(
            &self.connect_notice,
            Some(ServerConnectNotice::Failed { server_id: cur, .. }) if cur == &server_id
        ) {
            self.connect_notice = None;
        }
        cx.notify();
    }

    pub(crate) fn open_setup_server_modal(&mut self, server_id: String, cx: &mut Context<Self>) {
        if self.bootstrap_plan.as_ref().map(|p| p.server_id.as_str()) != Some(server_id.as_str()) {
            self.bootstrap_probe = None;
            self.bootstrap_outcome = None;
            self.refresh_bootstrap_plan(&server_id, cx);
        }
        self.bootstrap_busy = None;
        self.bootstrap_commands_expanded = true;
        self.active_modal = Some(ActiveModal::SetupServer { server_id });
        cx.notify();
    }

    pub(crate) fn refresh_bootstrap_plan(&mut self, server_id: &str, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = server_id.to_string();
        let os = self.bootstrap_os.clone();
        let arch = self.bootstrap_arch.clone();
        cx.spawn(async move |weak, cx| {
            let plan = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(
                        async move { client.build_bootstrap_plan(sid, os, arch, None).await },
                    )
                    .ok()
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.bootstrap_plan = plan;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn run_remote_ssh_probe(&mut self, server_id: String, cx: &mut Context<Self>) {
        if self.bootstrap_busy.is_some() {
            return;
        }
        let label = self.server_display_label(&server_id);
        self.bootstrap_busy = Some(format!("Probing {label} over SSH"));
        self.bootstrap_probe = None;
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = server_id.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(
                    async move { rt.block_on(async move { client.probe_remote_ssh(sid).await }) },
                )
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.bootstrap_busy = None;
                match res {
                    Ok(probe) => {
                        if let Some(os) = &probe.detected_os {
                            this.bootstrap_os = os.clone();
                        }
                        if let Some(arch) = &probe.detected_arch {
                            this.bootstrap_arch = arch.clone();
                        }
                        this.banner_message = Some(probe.detail.clone());
                        this.bootstrap_probe = Some(probe);
                        this.refresh_bootstrap_plan(&server_id, cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("SSH probe error: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn run_remote_github_bootstrap(
        &mut self,
        server_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.bootstrap_busy.is_some() {
            return;
        }
        let label = self.server_display_label(&server_id);
        self.bootstrap_busy = Some(format!("Connecting & bootstrapping {label} over SSH"));
        self.bootstrap_outcome = None;
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let os = self.bootstrap_os.clone();
        let arch = self.bootstrap_arch.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .execute_remote_bootstrap(server_id, os, arch, None)
                            .await
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.bootstrap_busy = None;
                match res {
                    Ok(outcome) => {
                        this.bootstrap_plan = Some(outcome.plan.clone());
                        this.banner_message = Some(if outcome.succeeded {
                            if let Some(peer) = outcome.executed_by.as_deref()
                                && outcome.artifact_source.as_deref() == Some("delegated_peer")
                            {
                                t(this.locale, TextKey::UpdatedViaPeer).replace("{server}", peer)
                            } else {
                                format!("Updated {}.", outcome.plan.server_id)
                            }
                        } else {
                            format!(
                                "Auto-download failed for {} — copy manual fallback commands.",
                                outcome.plan.server_id
                            )
                        });
                        this.bootstrap_outcome = Some(outcome);
                        this.refresh_async(cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Bootstrap error: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn restart_server_daemon(&mut self, server_id: String, cx: &mut Context<Self>) {
        if self.is_node_updating(&server_id) {
            return;
        }
        let label = self.server_display_label(&server_id);
        self.node_update_status
            .insert(server_id.clone(), NodeUpdateUiStatus::Restarting);
        self.snapshot.last_error = None;
        cx.notify();

        let client = Arc::clone(&self.client);
        let runtime = Arc::clone(&self.runtime);
        let target_id = server_id.clone();
        cx.spawn(async move |this, cx| {
            let result = runtime
                .spawn(async move {
                    if target_id == "local" {
                        let st = client
                            .restart_local_daemon()
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(Arc::clone(&client))
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok::<_, String>((
                            format!("v{}, pid {}", st.app_version, st.pid),
                            Some(snap),
                        ))
                    } else {
                        let resp = match tokio::time::timeout(
                            Duration::from_secs(90),
                            client.control_restart_server(target_id.clone()),
                        )
                        .await
                        {
                            Ok(Ok(r)) => r,
                            Ok(Err(e)) => return Err(e.to_string()),
                            Err(_) => return Err("Restart timed out after 90s".to_string()),
                        };
                        match resp {
                            tmate_protocol::l0::L0Response::RestartResult {
                                restarted: true,
                                method,
                                mode,
                                pid,
                                ..
                            } => {
                                let snap = fetch_snapshot(Arc::clone(&client)).await.ok();
                                let detail = match pid {
                                    Some(p) => format!("{method}/{mode} (pid {p})"),
                                    None => format!("{method}/{mode}"),
                                };
                                Ok((detail, snap))
                            }
                            tmate_protocol::l0::L0Response::RestartResult {
                                restarted: false,
                                message,
                                ..
                            } => Err(message),
                            tmate_protocol::l0::L0Response::Error { message, .. } => Err(message),
                            other => Err(format!("Unexpected L0 response: {other:?}")),
                        }
                    }
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok((detail, snap))) => {
                        if let Some(mut snap) = snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                        }
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Done(detail.clone()));
                        this.banner_message =
                            Some(format!("Daemon restarted on {label} ({detail})"));
                    }
                    Ok(Err(err)) => {
                        eprintln!(
                            "[tmate-desktop] restart_server_daemon failed server={} raw={}",
                            server_id, err
                        );
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::failed(err));
                        this.banner_message = None;
                    }
                    Err(join_err) => {
                        let msg = join_err.to_string();
                        eprintln!(
                            "[tmate-desktop] restart_server_daemon task error server={} raw={}",
                            server_id, msg
                        );
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::failed(msg));
                        this.banner_message = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn restart_local_daemon(&mut self, cx: &mut Context<Self>) {
        self.banner_message = Some("Restarting local tmated".to_string());
        self.snapshot.last_error = None;
        cx.notify();

        let client = Arc::clone(&self.client);
        let runtime = Arc::clone(&self.runtime);
        cx.spawn(async move |this, cx| {
            let result = runtime
                .spawn(async move {
                    let st = client.restart_local_daemon().await?;
                    let snap = fetch_snapshot(Arc::clone(&client)).await?;
                    Ok::<_, tmate_client::ClientError>((st, snap))
                })
                .await;

            cx.update(|cx| {
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(Ok((st, mut snap))) => {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                            this.banner_message = Some(format!(
                                "Local tmated restarted (v{}, pid {})",
                                st.app_version, st.pid
                            ));
                        }
                        Ok(Err(err)) => {
                            this.banner_message = None;
                            this.snapshot.last_error = Some(err.to_string());
                        }
                        Err(join_err) => {
                            this.banner_message = None;
                            this.snapshot.last_error = Some(join_err.to_string());
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    pub(crate) fn sync_mesh_now(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let rep = client.sync_mesh_now().await.map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((rep, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((rep, maybe_snap)) => {
                        this.banner_message = Some(format!(
                            "Mesh sync complete: {}/{} peers online (pulled {}, pushed {})",
                            rep.peers_online,
                            rep.peers_checked,
                            rep.events_pulled,
                            rep.events_pushed
                        ));
                        if let Some(mut snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Mesh sync failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn remove_server(&mut self, server_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let runtime = Arc::clone(&self.runtime);
        let label = self.server_display_label(&server_id);
        let sid_bg = server_id.clone();
        self.banner_message = Some(format!(
            "Removing server {label} (stopping remote processes & cleaning workspaces)…"
        ));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { runtime.block_on(client.remove_server(sid_bg)) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(msg) => {
                        if this
                            .selected_pane_id
                            .as_deref()
                            .and_then(|sid| this.snapshot.sessions.iter().find(|s| s.id == sid))
                            .is_some_and(|s| s.server_id == server_id)
                        {
                            this.selected_pane_id = None;
                            this.reconcile_terminal_search();
                        }
                        this.banner_message = Some(msg);
                        this.refresh_async(cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Remove server failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn generate_mesh_join_token(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(async move { client.create_join_token().await }) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((token, mesh_addr)) => {
                        this.mesh_generated_token = Some((token, mesh_addr));
                        this.banner_message =
                            Some("Generated one-time mTLS Mesh pairing token.".to_string());
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Join token generation failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn submit_join_mesh_peer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let peer_addr = self
            .mesh_peer_addr_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let token = self
            .mesh_peer_token_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if peer_addr.is_empty() || token.is_empty() {
            self.banner_message =
                Some("Enter both Peer Mesh Address and Join Token first.".to_string());
            cx.notify();
            return;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let msg = client
                            .join_peer(peer_addr, token)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((msg, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                match res {
                    Ok((msg, maybe_snap)) => {
                        this.mesh_peer_addr_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.mesh_peer_token_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.banner_message = Some(msg);
                        this.active_modal = None;
                        if let Some(mut snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&mut snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Mesh join failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
