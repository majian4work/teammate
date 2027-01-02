use super::*;

impl TmateApp {
    pub(crate) fn render_servers_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let is_nodes = self.server_sub_tab == ServerSubTab::Nodes;
        let is_env = self.server_sub_tab == ServerSubTab::Environment;

        let (local_rel_outdated, remote_rel_outdated) = self.outdated_release_targets();
        let has_outdated_node = local_rel_outdated || !remote_rel_outdated.is_empty();
        let has_idle_release_outdated = (local_rel_outdated && !self.is_node_updating("local"))
            || remote_rel_outdated
                .iter()
                .any(|id| !self.is_node_updating(id));

        let desktop_ver = tmate_domain::BUILD_VERSION.to_string();
        let local_daemon_ver = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.daemon_version.clone())
            .unwrap_or_else(|| desktop_ver.clone());
        let check_report = self.update_check.as_ref();
        let latest_release_ver = check_report.and_then(|r| r.latest_release_version.as_deref());
        let latest_release_tag = check_report.and_then(|r| r.latest_release_tag.clone());
        let local_dev_ver = check_report
            .and_then(|r| r.local_dev_build_version.clone())
            .unwrap_or_else(|| desktop_ver.clone());
        let local_dev_dir = check_report.and_then(|r| r.local_dev_build_dir.clone());
        let local_dev_newer = check_report
            .and_then(|r| r.local_dev_build_version.as_deref())
            .is_some_and(|dev_v| {
                latest_release_ver
                    .is_none_or(|rel_v| tmate_protocol::is_version_older(rel_v, dev_v))
            });

        let release_summary = format_release_summary(
            self.checking_updates,
            latest_release_tag.as_deref(),
            None,
            loc,
        );
        let latest_release_compatible =
            is_release_compatible_with_local(latest_release_ver, &local_daemon_ver);
        let incompat_release_tooltip = (!latest_release_compatible)
            .then(|| format_no_compatible_release_tooltip(latest_release_tag.as_deref(), loc));

        let release_tag_for_all = latest_release_tag.clone();
        let update_all_tooltip = incompat_release_tooltip.clone();
        let tab_bar = h_flex()
            .flex_shrink_0()
            .h(px(38.0))
            .pr_3()
            .justify_between()
            .items_center()
            .gap_3()
            .bg(cx.theme().tab_bar)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .h_full()
                    .items_center()
                    .child(
                        h_flex()
                            .id("srv-tab-nodes")
                            .h_full()
                            .px_4()
                            .gap_1p5()
                            .items_center()
                            .text_xs()
                            .border_b_2()
                            .when(is_nodes, |el| {
                                el.bg(cx.theme().background)
                                    .border_color(cx.theme().primary)
                                    .text_color(cx.theme().foreground)
                                    .font_semibold()
                            })
                            .when(!is_nodes, |el| {
                                el.border_color(gpui::transparent_black())
                                    .text_color(cx.theme().muted_foreground)
                                    .hover(|s| {
                                        s.bg(cx.theme().secondary).text_color(cx.theme().foreground)
                                    })
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.server_sub_tab = ServerSubTab::Nodes;
                                    if this.update_check.is_none() && !this.checking_updates {
                                        this.trigger_check_updates(false, cx);
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(t(loc, TextKey::TabServerNodes))
                            .when(
                                has_outdated_node || self.snapshot.incompatible.total_count() > 0,
                                |el| {
                                    el.child(
                                        div().size(px(6.)).rounded_full().bg(cx.theme().yellow),
                                    )
                                },
                            ),
                    )
                    .child(
                        h_flex()
                            .id("srv-tab-env")
                            .h_full()
                            .px_4()
                            .gap_1p5()
                            .items_center()
                            .text_xs()
                            .border_b_2()
                            .when(is_env, |el| {
                                el.bg(cx.theme().background)
                                    .border_color(cx.theme().primary)
                                    .text_color(cx.theme().foreground)
                                    .font_semibold()
                            })
                            .when(!is_env, |el| {
                                el.border_color(gpui::transparent_black())
                                    .text_color(cx.theme().muted_foreground)
                                    .hover(|s| {
                                        s.bg(cx.theme().secondary).text_color(cx.theme().foreground)
                                    })
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.server_sub_tab = ServerSubTab::Environment;
                                    this.reprobe_dynamic_credentials(cx);
                                    cx.notify();
                                }),
                            )
                            .child(t(loc, TextKey::TabEnvironment)),
                    ),
            )
            .when(is_nodes, |bar| {
                let mut actions = h_flex().items_center().gap_2();
                for slot in
                    servers_header_action_slots(!release_summary.is_empty(), has_outdated_node)
                {
                    match slot {
                        ServersHeaderActionSlot::ReleaseSummary => {
                            actions = actions.child(
                                div()
                                    .id("srv-release-summary")
                                    .text_xs()
                                    .max_w(px(280.))
                                    .truncate()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(release_summary.clone()),
                            );
                        }
                        ServersHeaderActionSlot::UpdateAll => {
                            let release_tag_for_all = release_tag_for_all.clone();
                            actions = actions.child(
                                div()
                                    .id("srv-update-all-wrap")
                                    .when_some(update_all_tooltip.clone(), |w, tip| {
                                        w.tooltip(move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                                .build(window, cx)
                                        })
                                    })
                                    .child(
                                        header_action_button("srv-update-all-btn")
                                            .primary()
                                            .disabled(
                                                !has_idle_release_outdated
                                                    || !latest_release_compatible,
                                            )
                                            .label(t(loc, TextKey::UpdateAllAction))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let (local_needs, remotes) =
                                                    this.outdated_release_targets();
                                                this.trigger_upgrade_all_nodes(
                                                    tmate_protocol::UpdateSource::GithubRelease,
                                                    local_needs,
                                                    remotes,
                                                    None,
                                                    release_tag_for_all.clone(),
                                                    cx,
                                                );
                                            })),
                                    ),
                            );
                        }
                        ServersHeaderActionSlot::CheckUpdates => {
                            actions = actions.child(
                                header_action_button("srv-check-updates-btn")
                                    .outline()
                                    .loading(self.checking_updates)
                                    .disabled(self.checking_updates)
                                    .label(if self.checking_updates {
                                        t(loc, TextKey::UpdatesCheckingStatus)
                                    } else {
                                        t(loc, TextKey::UpdatesCheckNowAction)
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_check_updates(true, cx);
                                    })),
                            );
                        }
                    }
                }
                bar.child(actions)
            });

        if is_env {
            use crate::app::on_demand::OnDemandPanel;
            let loading = self.on_demand.slot(OnDemandPanel::EnvConfig).loading()
                || self.on_demand.slot(OnDemandPanel::Credentials).loading();
            let page = v_flex()
                .flex_1()
                .size_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .bg(cx.theme().background)
                .child(tab_bar);
            // Env rows are built from the owner's config: never from the placeholder default.
            return if loading {
                page.child(
                    div()
                        .p_4()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(self.locale, TextKey::PanelLoading)),
                )
            } else {
                page.child(self.render_credentials_view(window, cx))
            };
        }

        let mut col = v_flex()
            .id("servers-nodes-scroll")
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scroll()
            .track_scroll(&self.servers_scroll_handle);

        let mut child_idx: usize = 0;
        let mut highlighted_child_idx: Option<usize> = None;

        if !self.upgrade_rollback_dismissed
            && let Some(notice) = self.upgrade_rollback_notice.clone()
        {
            let transition = match (
                notice.target_version.as_deref(),
                notice.previous_version.as_deref(),
            ) {
                (Some(t), Some(p)) if !t.is_empty() && !p.is_empty() => {
                    format!(" ({t} → {p})")
                }
                (None, Some(p)) if !p.is_empty() => format!(" ({p})"),
                _ => String::new(),
            };
            let detail = if notice.message.trim().is_empty() {
                t(loc, TextKey::UpgradeRollbackBannerDetail).to_string()
            } else {
                format!(
                    "{} — {}",
                    t(loc, TextKey::UpgradeRollbackBannerDetail),
                    notice.message.trim()
                )
            };
            col = col.child(
                h_flex()
                    .id("srv-upgrade-rollback-banner")
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .items_start()
                    .justify_between()
                    .rounded(px(6.0))
                    .bg(cx.theme().warning.opacity(0.10))
                    .border_1()
                    .border_color(cx.theme().warning.opacity(0.35))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(cx.theme().warning)
                                    .child(format!(
                                        "{}{}",
                                        t(loc, TextKey::UpgradeRollbackBannerTitle),
                                        transition
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(detail),
                            ),
                    )
                    .child(
                        Button::new("srv-rollback-banner-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip(t(loc, TextKey::UpgradeRollbackBannerDismissTooltip))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.upgrade_rollback_dismissed = true;
                                cx.notify();
                            })),
                    ),
            );
            child_idx += 1;
        }

        match self.server_sub_tab {
            ServerSubTab::Environment => {}
            ServerSubTab::Nodes => {
                let mut node_idx: Vec<usize> = self
                    .snapshot
                    .servers
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| {
                        (s.id == "local"
                            || s.status != ServerStatus::NotInitialized
                            || s.source == tmate_domain::ServerSource::MeshPeer
                            || s.source == tmate_domain::ServerSource::Custom
                            || self.pending_connect_servers.contains_key(&s.id))
                        .then_some(i)
                    })
                    .collect();
                node_idx.sort_by(|&a, &b| {
                    super::cmp_servers_stable(&self.snapshot.servers[a], &self.snapshot.servers[b])
                });

                if !node_idx.is_empty() {
                    const NODE_ACTION_MIN_W: f32 = 88.0;
                    for &idx in &node_idx {
                        let srv = &self.snapshot.servers[idx];
                        let pending_card = self.pending_connect_servers.get(&srv.id).cloned();
                        let pending_failed = srv.status != ServerStatus::Online
                            && matches!(
                                pending_card.as_ref().map(|c| &c.state),
                                Some(crate::PendingConnectState::Failed { .. })
                            );
                        let pending_connecting = matches!(
                            pending_card.as_ref().map(|c| &c.state),
                            Some(crate::PendingConnectState::Connecting)
                        );
                        let dot_color = if pending_failed {
                            cx.theme().red
                        } else if pending_connecting {
                            cx.theme().accent_foreground
                        } else {
                            match srv.status {
                                ServerStatus::Online => cx.theme().green,
                                ServerStatus::NotInitialized => cx.theme().yellow,
                                ServerStatus::Offline => cx.theme().red,
                                ServerStatus::Upgrading => cx.theme().accent_foreground,
                                ServerStatus::Foreign => cx.theme().warning,
                            }
                        };
                        let foreign_ver = if srv.status == ServerStatus::Foreign {
                            srv.daemon_version
                                .as_deref()
                                .filter(|v| !v.trim().is_empty())
                                .or_else(|| {
                                    self.snapshot
                                        .incompatible
                                        .peers
                                        .iter()
                                        .find(|p| {
                                            srv.node_id.as_deref() == Some(p.node_id.as_str())
                                                || srv.id == p.server_id
                                        })
                                        .map(|p| p.app_version.as_str())
                                        .filter(|v| !v.trim().is_empty())
                                })
                        } else {
                            None
                        };
                        let foreign_peer_is_newer = srv.status == ServerStatus::Foreign
                            && peer_version_direction_is_newer(
                                foreign_ver,
                                env!("CARGO_PKG_VERSION"),
                            );
                        let srv_label = self.server_display_label(&srv.id);
                        let srv_label_env = srv_label.clone();
                        let mut detail = if srv.status == ServerStatus::Online {
                            let ver_prefix = srv
                                .daemon_version
                                .as_deref()
                                .map(|v| format!("v{} · ", format_version_for_display(v)))
                                .unwrap_or_default();
                            format!(
                                "{ver_prefix}{}/{}",
                                srv.capabilities.os, srv.capabilities.arch,
                            )
                        } else if srv.status == ServerStatus::Foreign {
                            let mut parts = Vec::with_capacity(3);
                            if let Some(ver) = foreign_ver {
                                parts.push(format!("v{}", format_version_for_display(ver)));
                            }
                            parts.push(
                                if foreign_peer_is_newer {
                                    t(loc, TextKey::ServerStatusNewerVersion)
                                } else {
                                    t(loc, TextKey::ServerStatusIncompatibleVersion)
                                }
                                .to_string(),
                            );
                            if let Some(addr) =
                                srv.mesh_addr.as_deref().filter(|a| !a.trim().is_empty())
                            {
                                parts.push(addr.to_string());
                            }
                            parts.join(" · ")
                        } else if srv.status == ServerStatus::Offline {
                            const STALE_PEER_THRESHOLD_DAYS: i64 = 7;
                            let is_stale = srv.source == tmate_domain::ServerSource::MeshPeer
                                && srv.last_seen_at.is_some_and(|ts| {
                                    (chrono::Utc::now() - ts).num_days()
                                        >= STALE_PEER_THRESHOLD_DAYS
                                });
                            let offline = if srv.superseded {
                                t(loc, TextKey::StatusSuperseded)
                            } else if is_stale {
                                t(loc, TextKey::StatusStale)
                            } else {
                                t(loc, TextKey::StatusOffline)
                            };
                            if let Some(addr) = &srv.mesh_addr {
                                format!("{offline} · {addr}")
                            } else if let Some(ssh) = &srv.ssh {
                                format!(
                                    "{offline} · ssh {}{}",
                                    ssh.user
                                        .as_deref()
                                        .map(|u| format!("{u}@"))
                                        .unwrap_or_default(),
                                    ssh.hostname
                                )
                            } else {
                                offline.to_string()
                            }
                        } else if srv.status == ServerStatus::Upgrading {
                            format!("{}…", t(loc, TextKey::StatusUpgrading))
                        } else if let Some(ssh) = &srv.ssh {
                            let status_lbl = if srv.status == ServerStatus::NotInitialized {
                                t(loc, TextKey::StatusNotInstalled)
                            } else {
                                t(loc, TextKey::StatusOffline)
                            };
                            format!(
                                "{status_lbl} · ssh {}{}",
                                ssh.user
                                    .as_deref()
                                    .map(|u| format!("{u}@"))
                                    .unwrap_or_default(),
                                ssh.hostname
                            )
                        } else {
                            t(loc, TextKey::StatusNotInstalled).to_string()
                        };
                        if let Some(alias) = super::secondary_local_alias(srv, &srv_label) {
                            detail.push_str(&format!(
                                " · {}: {alias}",
                                t(loc, TextKey::ServerSshAliasPrefix)
                            ));
                        }

                        let sid = srv.id.clone();
                        let sid_rm = srv.id.clone();
                        let sid_custom = srv.id.clone();
                        let env_hook_on = self.on_demand.dotenv_config.enabled
                            && !self
                                .on_demand
                                .dotenv_config
                                .disabled_servers
                                .iter()
                                .any(|d| d == &srv.id);
                        let mut right = h_flex().gap_2().items_center().flex_shrink_0();

                        let node_ver_opt: Option<&str> = if srv.id == "local" {
                            Some(local_daemon_ver.as_str())
                        } else {
                            srv.daemon_version.as_deref()
                        };
                        let node_is_updating = self.is_node_updating(&srv.id);
                        let needs_rel_update =
                            srv.status == ServerStatus::Online
                                && !srv.is_local_alias
                                && latest_release_ver.zip(node_ver_opt).is_some_and(
                                    |(latest, cur)| tmate_protocol::is_version_older(cur, latest),
                                );
                        let same_plat = srv.id == "local"
                            || (srv.capabilities.os == std::env::consts::OS
                                && srv.capabilities.arch == std::env::consts::ARCH);
                        let needs_dev_sync = local_dev_newer
                            && srv.status == ServerStatus::Online
                            && !srv.is_local_alias
                            && same_plat
                            && node_ver_opt != Some(local_dev_ver.as_str());

                        let updating_source = match self.node_update_status.get(&srv.id) {
                            Some(crate::NodeUpdateUiStatus::Updating(src)) => Some(*src),
                            _ => None,
                        };
                        let is_rel_updating = matches!(
                            updating_source,
                            Some(tmate_protocol::UpdateSource::GithubRelease)
                        );
                        let is_dev_updating = matches!(
                            updating_source,
                            Some(tmate_protocol::UpdateSource::LocalCopy)
                        );
                        let update_shown_on_button = (needs_rel_update && is_rel_updating)
                            || (needs_dev_sync && is_dev_updating);

                        let is_connecting = pending_connecting
                            || matches!(
                                &self.connect_notice,
                                Some(crate::ServerConnectNotice::Connecting { server_id, .. })
                                    if server_id == &srv.id
                            );
                        let active_bootstrap_stage = if is_connecting || node_is_updating {
                            self.bootstrap_progress
                                .get(&srv.id)
                                .map(|p| crate::format_bootstrap_progress(loc, p))
                        } else {
                            None
                        };

                        if let Some(stage_label) = active_bootstrap_stage {
                            right = right.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .max_w(px(260.))
                                    .truncate()
                                    .child(stage_label),
                            );
                        } else {
                            match self.node_update_status.get(&srv.id) {
                                Some(crate::NodeUpdateUiStatus::Updating(_))
                                    if !update_shown_on_button =>
                                {
                                    right = right.child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                gpui_kit::component::spinner::Spinner::new()
                                                    .xsmall(),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(t(loc, TextKey::UpdateStatusUpdating)),
                                            ),
                                    );
                                }
                                Some(crate::NodeUpdateUiStatus::Updating(_)) => {}
                                Some(crate::NodeUpdateUiStatus::Restarting) => {
                                    right = right.child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                gpui_kit::component::spinner::Spinner::new()
                                                    .xsmall(),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(t(
                                                        loc,
                                                        TextKey::RestartStatusRestarting,
                                                    )),
                                            ),
                                    );
                                }
                                Some(crate::NodeUpdateUiStatus::Done(done_detail)) => {
                                    right = right.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().success)
                                            .max_w(px(220.))
                                            .truncate()
                                            .child(format!(
                                                "{} · {done_detail}",
                                                t(loc, TextKey::UpdateStatusDone)
                                            )),
                                    );
                                }
                                Some(crate::NodeUpdateUiStatus::SkippedReadOnly(_)) => {
                                    right = right.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().warning)
                                            .max_w(px(220.))
                                            .truncate()
                                            .child(t(loc, TextKey::UpdateSkippedReadOnlyLabel)),
                                    );
                                }
                                Some(crate::NodeUpdateUiStatus::Failed { .. }) => {}
                                None => {}
                            }
                        }

                        if needs_rel_update {
                            let target_id = srv.id.clone();
                            let tag_clone = latest_release_tag.clone();
                            right = right.child(
                                row_action_button(("srv-rel-update", idx))
                                    .primary()
                                    .min_w(px(NODE_ACTION_MIN_W))
                                    .loading(is_rel_updating)
                                    .disabled(node_is_updating)
                                    .label(if is_rel_updating {
                                        t(loc, TextKey::UpdateStatusUpdating)
                                    } else {
                                        t(loc, TextKey::UpdateNodeAction)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.trigger_upgrade_node(
                                            target_id.clone(),
                                            tmate_protocol::UpdateSource::GithubRelease,
                                            None,
                                            tag_clone.clone(),
                                            cx,
                                        );
                                    })),
                            );
                        }

                        if needs_dev_sync {
                            let target_id = srv.id.clone();
                            let dir_clone = local_dev_dir.clone();
                            right = right.child(
                                row_action_button(("srv-dev-sync", idx))
                                    .outline()
                                    .min_w(px(NODE_ACTION_MIN_W))
                                    .loading(is_dev_updating)
                                    .disabled(node_is_updating)
                                    .label(if is_dev_updating {
                                        t(loc, TextKey::UpdateStatusUpdating)
                                    } else {
                                        t(loc, TextKey::UpdatesDevSyncAction)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.trigger_upgrade_node(
                                            target_id.clone(),
                                            tmate_protocol::UpdateSource::LocalCopy,
                                            dir_clone.clone(),
                                            None,
                                            cx,
                                        );
                                    })),
                            );
                        }

                        if pending_failed {
                            let sid_retry = sid.clone();
                            let sid_dismiss = sid.clone();
                            let retry_label = if srv.status == ServerStatus::NotInitialized {
                                t(loc, TextKey::ActionRetryInstall)
                            } else {
                                t(loc, TextKey::RetryAction)
                            };
                            right = right
                                .child(
                                    row_action_button(("srv-pending-retry", idx))
                                        .primary()
                                        .min_w(px(NODE_ACTION_MIN_W))
                                        .label(retry_label)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.connect_server(sid_retry.clone(), cx);
                                        })),
                                )
                                .child(
                                    row_action_button(("srv-pending-remove", idx))
                                        .outline()
                                        .label(t(loc, TextKey::ActionDismiss))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dismiss_pending_connect_server(
                                                sid_dismiss.clone(),
                                                cx,
                                            );
                                        })),
                                );
                        } else if srv.status != ServerStatus::Online && !foreign_peer_is_newer {
                            right = right.child(
                                row_action_button(("srv-setup", idx))
                                    .primary()
                                    .min_w(px(NODE_ACTION_MIN_W))
                                    .loading(is_connecting)
                                    .disabled(is_connecting)
                                    .label(if is_connecting {
                                        if srv.status == ServerStatus::Foreign {
                                            t(loc, TextKey::UpdateStatusUpdating)
                                        } else {
                                            t(loc, TextKey::ConnectingStatus)
                                        }
                                    } else if srv.status == ServerStatus::Foreign {
                                        t(loc, TextKey::ActionReinstallServer)
                                    } else if srv.status == ServerStatus::Offline {
                                        t(loc, TextKey::ActionReconnectServer)
                                    } else {
                                        t(loc, TextKey::ActionRetryInstall)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.connect_server(sid.clone(), cx);
                                    })),
                            );
                        }

                        let matched_incompat_node_id = self
                            .snapshot
                            .incompatible
                            .peers
                            .iter()
                            .find(|p| {
                                srv.node_id.as_deref() == Some(p.node_id.as_str())
                                    || srv.id == p.server_id
                            })
                            .map(|p| p.node_id.clone());

                        let env_action_meta = Some((srv_label_env.clone(), env_hook_on));
                        let can_rename_srv = !srv.is_local_alias;
                        let _ = &sid_custom;

                        let allow_restart = srv.status != ServerStatus::Foreign;
                        {
                            let sid_menu = sid_rm.clone();
                            let removable = srv.id != "local";
                            let incompat_nid = matched_incompat_node_id.clone();
                            let env_meta = env_action_meta.clone();
                            right = right.child(
                                Button::new(("srv-overflow", idx))
                                    .ghost()
                                    .small()
                                    .icon(IconName::Ellipsis)
                                    .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                    .on_click(cx.listener(
                                        move |this, ev: &gpui::ClickEvent, _, cx| {
                                            this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                                target: crate::RowOverflowTarget::ServerActions {
                                                    server_id: sid_menu.clone(),
                                                    removable,
                                                    incompatible_node_id: incompat_nid.clone(),
                                                    allow_restart,
                                                    env_action: env_meta.clone(),
                                                    can_rename: can_rename_srv,
                                                },
                                                position: ev.position(),
                                                align_right: true,
                                                confirming: false,
                                            });
                                            cx.notify();
                                        },
                                    )),
                            );
                        }

                        let sid_ctx = sid_rm.clone();
                        let removable_ctx = srv.id != "local";
                        let is_highlighted = (matched_incompat_node_id.is_some()
                            && matched_incompat_node_id == self.highlighted_incompatible_node_id)
                            || self.highlighted_incompatible_node_id.as_deref()
                                == Some(srv.id.as_str())
                            || (srv.node_id.is_some()
                                && srv.node_id == self.highlighted_incompatible_node_id);
                        let incompat_nid_ctx = matched_incompat_node_id;
                        if is_highlighted && highlighted_child_idx.is_none() {
                            highlighted_child_idx = Some(child_idx);
                        }
                        let card_outer = v_flex()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .border_1()
                            .border_color(if pending_failed {
                                cx.theme().red
                            } else if is_highlighted {
                                cx.theme().warning
                            } else {
                                cx.theme().border
                            })
                            .when(is_highlighted && !pending_failed, |s| {
                                s.bg(cx.theme().warning.opacity(0.08))
                            })
                            .rounded(cx.theme().radius)
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                        target: crate::RowOverflowTarget::ServerActions {
                                            server_id: sid_ctx.clone(),
                                            removable: removable_ctx,
                                            incompatible_node_id: incompat_nid_ctx.clone(),
                                            allow_restart,
                                            env_action: env_action_meta.clone(),
                                            can_rename: can_rename_srv,
                                        },
                                        position: ev.position,
                                        align_right: false,
                                        confirming: false,
                                    });
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            );

                        let top_row = h_flex()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div().size_2().flex_shrink_0().rounded_full().bg(dot_color),
                                    )
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .truncate()
                                                    .child(srv_label.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(detail),
                                            ),
                                    ),
                            )
                            .child(right);

                        let mut card_el = card_outer.child(top_row);
                        if let Some(crate::PendingConnectCard {
                            state:
                                crate::PendingConnectState::Failed {
                                    friendly_error,
                                    raw_detail,
                                    details_expanded,
                                    copied,
                                },
                            ..
                        }) = pending_card
                        {
                            let has_raw = !raw_detail.trim().is_empty();
                            let sid_toggle = srv.id.clone();
                            let sid_copy = srv.id.clone();
                            let raw_for_copy = raw_detail.clone();
                            let mut err_bar = h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .pt_1()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(cx.theme().red)
                                        .child(friendly_error),
                                );
                            if has_raw {
                                let mut detail_btns =
                                    h_flex().items_center().gap_1p5().flex_shrink_0();
                                detail_btns = detail_btns.child(
                                    row_action_button(("srv-err-toggle", idx))
                                        .outline()
                                        .label(if details_expanded {
                                            t(loc, TextKey::HideDetails)
                                        } else {
                                            t(loc, TextKey::ShowDetails)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(card) =
                                                this.pending_connect_servers.get_mut(&sid_toggle)
                                                && let crate::PendingConnectState::Failed {
                                                    details_expanded,
                                                    ..
                                                } = &mut card.state
                                            {
                                                *details_expanded = !*details_expanded;
                                                cx.notify();
                                            }
                                        })),
                                );
                                if details_expanded {
                                    detail_btns = detail_btns.child(
                                        row_action_button(("srv-err-copy", idx))
                                            .outline()
                                            .label(if copied {
                                                t(loc, TextKey::CopiedDetails)
                                            } else {
                                                t(loc, TextKey::CopyDetails)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(
                                                    gpui::ClipboardItem::new_string(
                                                        raw_for_copy.clone(),
                                                    ),
                                                );
                                                if let Some(card) =
                                                    this.pending_connect_servers.get_mut(&sid_copy)
                                                    && let crate::PendingConnectState::Failed {
                                                        copied,
                                                        ..
                                                    } = &mut card.state
                                                {
                                                    *copied = true;
                                                    cx.notify();
                                                }
                                            })),
                                    );
                                }
                                err_bar = err_bar.child(detail_btns);
                            }
                            card_el = card_el.child(err_bar);
                            if has_raw && details_expanded {
                                card_el = card_el.child(
                                    div()
                                        .px_2()
                                        .py_1p5()
                                        .rounded(cx.theme().radius)
                                        .bg(cx.theme().muted)
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .text_xs()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_color(cx.theme().muted_foreground)
                                        .child(raw_detail),
                                );
                            }
                        } else if let Some(crate::NodeUpdateUiStatus::SkippedReadOnly(msg)) =
                            self.node_update_status.get(&srv.id).cloned()
                        {
                            let sid_dismiss = srv.id.clone();
                            card_el = card_el.child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .pt_1()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(cx.theme().warning)
                                            .child(msg),
                                    )
                                    .child(
                                        Button::new(("srv-ro-dismiss", idx))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Close)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.node_update_status.remove(&sid_dismiss);
                                                cx.notify();
                                            })),
                                    ),
                            );
                        } else if let Some(crate::NodeUpdateUiStatus::Failed {
                            raw_error,
                            details_expanded,
                            copied,
                        }) = self.node_update_status.get(&srv.id).cloned()
                        {
                            let raw_detail = raw_error;
                            let friendly_error =
                                tmate_i18n::format_user_facing_update_error(loc, &raw_detail);
                            let has_raw = !raw_detail.trim().is_empty();
                            let sid_toggle = srv.id.clone();
                            let sid_copy = srv.id.clone();
                            let sid_dismiss = srv.id.clone();
                            let raw_for_copy = raw_detail.clone();
                            let mut err_bar = h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .pt_1()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(cx.theme().red)
                                        .child(friendly_error),
                                );
                            let mut detail_btns = h_flex().items_center().gap_1p5().flex_shrink_0();
                            if has_raw {
                                detail_btns = detail_btns.child(
                                    row_action_button(("srv-upd-err-toggle", idx))
                                        .outline()
                                        .label(if details_expanded {
                                            t(loc, TextKey::HideDetails)
                                        } else {
                                            t(loc, TextKey::ShowDetails)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(crate::NodeUpdateUiStatus::Failed {
                                                details_expanded,
                                                ..
                                            }) = this.node_update_status.get_mut(&sid_toggle)
                                            {
                                                *details_expanded = !*details_expanded;
                                                cx.notify();
                                            }
                                        })),
                                );
                                if details_expanded {
                                    detail_btns = detail_btns.child(
                                        row_action_button(("srv-upd-err-copy", idx))
                                            .outline()
                                            .label(if copied {
                                                t(loc, TextKey::CopiedDetails)
                                            } else {
                                                t(loc, TextKey::CopyDetails)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(
                                                    gpui::ClipboardItem::new_string(
                                                        raw_for_copy.clone(),
                                                    ),
                                                );
                                                if let Some(crate::NodeUpdateUiStatus::Failed {
                                                    copied,
                                                    ..
                                                }) = this.node_update_status.get_mut(&sid_copy)
                                                {
                                                    *copied = true;
                                                    cx.notify();
                                                }
                                            })),
                                    );
                                }
                            }
                            detail_btns = detail_btns.child(
                                row_action_button(("srv-upd-err-dismiss", idx))
                                    .outline()
                                    .label(t(loc, TextKey::ActionDismiss))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.node_update_status.remove(&sid_dismiss);
                                        cx.notify();
                                    })),
                            );
                            err_bar = err_bar.child(detail_btns);
                            card_el = card_el.child(err_bar);
                            if has_raw && details_expanded {
                                card_el = card_el.child(
                                    div()
                                        .px_2()
                                        .py_1p5()
                                        .rounded(cx.theme().radius)
                                        .bg(cx.theme().muted)
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .text_xs()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_color(cx.theme().muted_foreground)
                                        .child(raw_detail),
                                );
                            }
                        }

                        col = col.child(card_el);
                        child_idx += 1;
                    }
                }

                // Remote incompatible Epoch 1 servers rendered inline in the Servers list with
                // "Needs update" status + inline outline "Update" button (Tier 1).
                // Foreign servers are rendered exclusively from ServerRecord.status == Foreign
                // (single data source via ListServers), so skip them here.
                for peer in &self.snapshot.incompatible.peers {
                    if is_foreign_incompatible_peer(peer) {
                        continue;
                    }
                    let already_listed = self.snapshot.servers.iter().any(|s| {
                        s.node_id.as_deref() == Some(peer.node_id.as_str())
                            || s.id == peer.server_id
                            || (!peer.mesh_addr.is_empty()
                                && s.mesh_addr.as_deref() == Some(peer.mesh_addr.as_str()))
                    });
                    if already_listed {
                        continue;
                    }
                    let peer_label = if !peer.display_name.is_empty()
                        && !peer.display_name.starts_with("node-")
                    {
                        peer.display_name.clone()
                    } else if !peer.server_id.is_empty() && !peer.server_id.starts_with("node-") {
                        peer.server_id.clone()
                    } else {
                        "remote".to_string()
                    };
                    let peer_target = peer.server_id.clone();
                    let peer_status = self.node_update_status.get(&peer_target);
                    let is_rel_updating =
                        matches!(peer_status, Some(crate::NodeUpdateUiStatus::Updating(_)));
                    let is_restarting =
                        matches!(peer_status, Some(crate::NodeUpdateUiStatus::Restarting));
                    let is_busy = is_rel_updating || is_restarting;
                    let report = &self.snapshot.incompatible;
                    let proto_ver = if report.local_protocol_version > 0 {
                        report.local_protocol_version
                    } else {
                        tmate_protocol::PROTOCOL_VERSION
                    };
                    let min_proto = if report.min_supported_protocol > 0 {
                        report.min_supported_protocol
                    } else {
                        tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION
                    };
                    let peer_is_newer = peer_version_direction_is_newer(
                        Some(peer.app_version.as_str()),
                        env!("CARGO_PKG_VERSION"),
                    );
                    let detail =
                        format_incompatible_peer_row_detail(peer, min_proto, proto_ver, loc);
                    let raw_reason = (!peer.reason.trim().is_empty()).then(|| peer.reason.clone());
                    let rel_tag = latest_release_tag.clone();
                    let peer_ctx_target = peer_target.clone();
                    let peer_ctx_nid = peer.node_id.clone();
                    let peer_menu_target = peer_target.clone();
                    let peer_menu_nid = peer.node_id.clone();
                    let is_highlighted = self.highlighted_incompatible_node_id.as_deref()
                        == Some(peer.node_id.as_str());
                    if is_highlighted && highlighted_child_idx.is_none() {
                        highlighted_child_idx = Some(child_idx);
                    }
                    col = col.child(
                        h_flex()
                            .id(SharedString::from(format!(
                                "srv-incompat-row-{}",
                                peer.node_id
                            )))
                            .px_3()
                            .py_2p5()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .border_1()
                            .border_color(if is_highlighted {
                                cx.theme().warning
                            } else {
                                cx.theme().border
                            })
                            .rounded(cx.theme().radius)
                            .bg(if is_highlighted {
                                cx.theme().warning.opacity(0.08)
                            } else {
                                cx.theme().secondary
                            })
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                        target: crate::RowOverflowTarget::ServerActions {
                                            server_id: peer_ctx_target.clone(),
                                            removable: true,
                                            incompatible_node_id: Some(peer_ctx_nid.clone()),
                                            allow_restart: true,
                                            env_action: None,
                                            can_rename: false,
                                        },
                                        position: ev.position,
                                        align_right: false,
                                        confirming: false,
                                    });
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().size_2().rounded_full().bg(cx.theme().warning))
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div().text_sm().font_semibold().child(peer_label),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "srv-incompat-detail-{}",
                                                        peer.node_id
                                                    )))
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .when_some(raw_reason, |el, tip| {
                                                        el.tooltip(move |window, cx| {
                                                            gpui_kit::component::tooltip::Tooltip::new(
                                                                tip.clone(),
                                                            )
                                                            .build(window, cx)
                                                        })
                                                    })
                                                    .child(detail),
                                            ),
                                    ),
                            )
                            .child({
                                let mut row_actions =
                                    h_flex().gap_2().items_center().flex_shrink_0();
                                for slot in incompatible_peer_action_slots(!peer_is_newer) {
                                    match slot {
                                        IncompatiblePeerActionSlot::Update => {
                                            let peer_target = peer_target.clone();
                                            let rel_tag = rel_tag.clone();
                                            row_actions = row_actions.child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "srv-incompat-upd-wrap-{}",
                                                        peer.node_id
                                                    )))
                                                    .when_some(
                                                        incompat_release_tooltip.clone(),
                                                        |w, tip| {
                                                            w.tooltip(move |window, cx| {
                                                                gpui_kit::component::tooltip::Tooltip::new(
                                                                    tip.clone(),
                                                                )
                                                                .build(window, cx)
                                                            })
                                                        },
                                                    )
                                                    .child(
                                                        row_action_button(SharedString::from(
                                                            format!(
                                                                "srv-incompat-upd-{}",
                                                                peer.node_id
                                                            ),
                                                        ))
                                                        .primary()
                                                        .min_w(px(88.0))
                                                        .loading(is_rel_updating)
                                                        .disabled(
                                                            is_busy || !latest_release_compatible,
                                                        )
                                                        .label(if is_rel_updating {
                                                            t(loc, TextKey::UpdateStatusUpdating)
                                                        } else {
                                                            t(loc, TextKey::UpdateNodeAction)
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.trigger_upgrade_node(
                                                                    peer_target.clone(),
                                                                    tmate_protocol::UpdateSource::GithubRelease,
                                                                    None,
                                                                    rel_tag.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    ),
                                            );
                                        }
                                        IncompatiblePeerActionSlot::RestartDaemon => {
                                            let peer_restart_target = peer_target.clone();
                                            row_actions = row_actions.child(
                                                row_action_button(SharedString::from(format!(
                                                    "srv-incompat-restart-{}",
                                                    peer.node_id
                                                )))
                                                .outline()
                                                .loading(is_restarting)
                                                .disabled(is_busy)
                                                .label(if is_restarting {
                                                    t(loc, TextKey::RestartStatusRestarting)
                                                } else {
                                                    t(loc, TextKey::ProtocolMismatchRestartDaemon)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.restart_server_daemon(
                                                        peer_restart_target.clone(),
                                                        cx,
                                                    );
                                                })),
                                            );
                                        }
                                        IncompatiblePeerActionSlot::Overflow => {
                                            let peer_menu_target = peer_menu_target.clone();
                                            let peer_menu_nid = peer_menu_nid.clone();
                                            row_actions = row_actions.child(
                                                Button::new(SharedString::from(format!(
                                                    "srv-incompat-overflow-{}",
                                                    peer.node_id
                                                )))
                                                .ghost()
                                                .small()
                                                .icon(IconName::Ellipsis)
                                                .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                                .on_click(cx.listener(
                                                    move |this, ev: &gpui::ClickEvent, _, cx| {
                                                        this.row_overflow_menu =
                                                            Some(crate::RowOverflowMenu {
                                                                target:
                                                                    crate::RowOverflowTarget::ServerActions {
                                                                        server_id: peer_menu_target.clone(),
                                                                        removable: true,
                                                                        incompatible_node_id: Some(
                                                                            peer_menu_nid.clone(),
                                                                        ),
                                                                        allow_restart: true,
                                                                        env_action: None,
                                                                        can_rename: false,
                                                                    },
                                                                position: ev.position(),
                                                                align_right: true,
                                                                confirming: false,
                                                            });
                                                        cx.notify();
                                                    },
                                                )),
                                            );
                                        }
                                    }
                                }
                                row_actions
                            }),
                    );
                    child_idx += 1;
                }

                col = col.child(
                    h_flex().pt_2().child(
                        row_action_button("srv-add-bottom")
                            .outline()
                            .label(t(loc, TextKey::AddServer))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_add_machine_modal(cx);
                            })),
                    ),
                );

                if local_dev_newer {
                    let (dev_local_needs, dev_remotes) = self.outdated_dev_sync_targets();
                    if dev_local_needs || !dev_remotes.is_empty() {
                        let has_idle_dev_targets = (dev_local_needs
                            && !self.is_node_updating("local"))
                            || dev_remotes.iter().any(|id| !self.is_node_updating(id));
                        let dev_sub = format_dev_sync_subtitle(
                            &local_dev_ver,
                            std::env::consts::OS,
                            std::env::consts::ARCH,
                            local_dev_dir.as_deref(),
                        );
                        let dev_dir_tooltip = local_dev_dir
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        let dir_for_all = local_dev_dir.clone();
                        col = col.child(
                            h_flex()
                                .mt_2()
                                .px_3()
                                .py_2()
                                .justify_between()
                                .items_center()
                                .gap_3()
                                .border_1()
                                .border_color(cx.theme().border)
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().secondary)
                                .child(
                                    v_flex()
                                        .gap_0p5()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(cx.theme().foreground)
                                                .child(t(loc, TextKey::UpdatesDevSyncSectionTitle)),
                                        )
                                        .child(
                                            div()
                                                .id("dev-sync-subtitle")
                                                .text_xs()
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .text_color(cx.theme().muted_foreground)
                                                .truncate()
                                                .when_some(dev_dir_tooltip, |el, tip| {
                                                    el.tooltip(move |window, cx| {
                                                        gpui_kit::component::tooltip::Tooltip::new(
                                                            tip.clone(),
                                                        )
                                                        .build(window, cx)
                                                    })
                                                })
                                                .child(dev_sub),
                                        ),
                                )
                                .child(
                                    row_action_button("dev-sync-all-btn")
                                        .outline()
                                        .disabled(!has_idle_dev_targets)
                                        .label(t(loc, TextKey::UpdatesDevSyncAllAction))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let (local_needs, remotes) =
                                                this.outdated_dev_sync_targets();
                                            this.trigger_upgrade_all_nodes(
                                                tmate_protocol::UpdateSource::LocalCopy,
                                                local_needs,
                                                remotes,
                                                dir_for_all.clone(),
                                                None,
                                                cx,
                                            );
                                        })),
                                ),
                        );
                    }
                }

                if !self.snapshot.incompatible.runners.is_empty() {
                    col = col.child(self.render_compatibility_cleanup_card(cx));
                }
            }
        }

        if self.pending_scroll_to_incompat_row {
            self.pending_scroll_to_incompat_row = false;
            if let Some(target_idx) = highlighted_child_idx {
                self.servers_scroll_handle.scroll_to_item(target_idx);
            }
        }

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(tab_bar)
            .child(col)
    }

    fn render_compatibility_cleanup_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let report = &self.snapshot.incompatible;
        let proto_ver = if report.local_protocol_version > 0 {
            report.local_protocol_version
        } else {
            tmate_protocol::PROTOCOL_VERSION
        };
        let min_proto = if report.min_supported_protocol > 0 {
            report.min_supported_protocol
        } else {
            tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION
        };

        let mut card = v_flex()
            .p_3()
            .gap_2p5()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t(loc, TextKey::CompatSectionTitle)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "{} v{proto_ver} ({} v{min_proto}..=v{proto_ver})",
                                t(loc, TextKey::ProtocolLabel),
                                t(loc, TextKey::DebugSupportedLabel),
                            )),
                    ),
            );

        if report.runners.is_empty() {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::CompatAllClear)),
            );
            return card;
        }

        if report.ignore_incompatible {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().yellow)
                    .child(t(loc, TextKey::CompatPolicyIgnored)),
            );
        }

        if !report.runners.is_empty() {
            let mut runners_col = v_flex().gap_1p5().child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::CompatRunnersHeading)),
            );
            for (idx, runner) in report.runners.iter().enumerate() {
                let sid = runner.pane_id.clone();
                runners_col = runners_col.child(
                    h_flex()
                        .px_2p5()
                        .py_1p5()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().secondary)
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .text_color(cx.theme().foreground)
                                        .child(format!(
                                            "{} · PID {} · {} v{}",
                                            runner.runner_id,
                                            runner.pid,
                                            t(loc, TextKey::ProtocolLabel),
                                            runner.protocol_version
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(runner.reason.clone()),
                                ),
                        )
                        .child(
                            row_action_button(("compat-term-runner", idx))
                                .danger()
                                .label(t(loc, TextKey::CompatTerminateRunner))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cleanup_incompatible_runner_action(sid.clone(), cx);
                                })),
                        ),
                );
            }
            card = card.child(runners_col);
        }

        card
    }
}

pub(crate) fn is_foreign_incompatible_peer(peer: &tmate_protocol::IncompatiblePeerInfo) -> bool {
    peer.foreign || peer.protocol_version == 0 || peer.app_version.trim().is_empty()
}

pub(crate) fn peer_version_direction_is_newer(
    peer_version: Option<&str>,
    local_version: &str,
) -> bool {
    let Some(raw) = peer_version.map(str::trim).filter(|v| !v.is_empty()) else {
        return false;
    };
    let peer_clean = raw.trim_start_matches(['v', 'V']);
    let local_clean = local_version.trim().trim_start_matches(['v', 'V']);
    tmate_protocol::is_version_newer(peer_clean, local_clean)
}

pub(crate) fn format_incompatible_peer_title(
    peer: &tmate_protocol::IncompatiblePeerInfo,
) -> String {
    let ver = peer.app_version.trim();
    if ver.is_empty() {
        peer.display_name.clone()
    } else {
        format!(
            "{} · v{}",
            peer.display_name,
            format_version_for_display(ver)
        )
    }
}

pub(crate) fn format_incompatible_peer_summary(
    peer: &tmate_protocol::IncompatiblePeerInfo,
    _min_proto: u32,
    _max_proto: u32,
    loc: tmate_i18n::Locale,
) -> String {
    format_incompatible_peer_summary_for_version(peer, env!("CARGO_PKG_VERSION"), loc)
}

pub(crate) fn format_incompatible_peer_summary_for_version(
    peer: &tmate_protocol::IncompatiblePeerInfo,
    local_version: &str,
    loc: tmate_i18n::Locale,
) -> String {
    if peer_version_direction_is_newer(Some(peer.app_version.as_str()), local_version) {
        return t(loc, TextKey::ServerStatusNewerVersion).to_string();
    }
    t(loc, TextKey::ServerStatusIncompatibleVersion).to_string()
}

pub(crate) fn format_incompatible_peer_row_detail(
    peer: &tmate_protocol::IncompatiblePeerInfo,
    min_proto: u32,
    max_proto: u32,
    loc: tmate_i18n::Locale,
) -> String {
    let mut parts = Vec::with_capacity(3);
    let ver = peer.app_version.trim();
    if !ver.is_empty() {
        parts.push(format!("v{}", format_version_for_display(ver)));
    }
    parts.push(format_incompatible_peer_summary(
        peer, min_proto, max_proto, loc,
    ));
    let addr = peer.mesh_addr.trim();
    if !addr.is_empty() {
        parts.push(addr.to_string());
    }
    parts.join(" · ")
}

fn is_update_check_rate_limited(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("403")
        || lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("forbidden")
}

pub(crate) fn extract_dev_build_profile_label(dir: Option<&str>) -> Option<&str> {
    let trimmed = dir?.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    let last = trimmed.rsplit(['/', '\\']).next()?;
    (!last.is_empty()).then_some(last)
}

pub(crate) fn format_dev_sync_subtitle(
    version: &str,
    os: &str,
    arch: &str,
    build_dir: Option<&str>,
) -> String {
    let dev_disp = format_version_for_display(version);
    match extract_dev_build_profile_label(build_dir) {
        Some(profile) => format!("v{dev_disp} ({os}/{arch}) · {profile}"),
        None => format!("v{dev_disp} ({os}/{arch})"),
    }
}

fn parse_major_minor(version: &str) -> Option<(u64, u64)> {
    let clean = version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+', ' '])
        .next()?;
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    Some((major, minor))
}

/// Pre-1.0 release compatibility rule: the latest GitHub Release is only compatible with the
/// local daemon when its `(major, minor)` is at least the local daemon's `(major, minor)`.
pub(crate) fn is_release_compatible_with_local(
    latest_release_version: Option<&str>,
    local_daemon_version: &str,
) -> bool {
    let Some(rel) = latest_release_version.and_then(parse_major_minor) else {
        return false;
    };
    let Some(local) = parse_major_minor(local_daemon_version) else {
        return false;
    };
    rel >= local
}

pub(crate) fn format_no_compatible_release_tooltip(
    latest_release_tag: Option<&str>,
    loc: tmate_i18n::Locale,
) -> String {
    match latest_release_tag.map(str::trim).filter(|s| !s.is_empty()) {
        Some(tag) => t(loc, TextKey::UpdatesNoCompatibleReleaseWithTag).replace("{tag}", tag),
        None => t(loc, TextKey::UpdatesNoCompatibleRelease).to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateCheckFailureKind {
    RateLimited,
    Network,
    Other,
}

pub(crate) fn classify_update_check_failure(err: &str) -> UpdateCheckFailureKind {
    if is_update_check_rate_limited(err) {
        return UpdateCheckFailureKind::RateLimited;
    }
    let lower = err.to_ascii_lowercase();
    if [
        "timed out",
        "timeout",
        "dns",
        "lookup",
        "connect",
        "network",
        "unreachable",
        "reset by peer",
        "broken pipe",
        "tls",
        "ssl",
        "certificate",
        "proxy",
        "name resolution",
        "failed to resolve",
        "no such host",
        "eof",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        UpdateCheckFailureKind::Network
    } else {
        UpdateCheckFailureKind::Other
    }
}

pub(crate) fn format_update_check_failure_notice(err: &str, loc: tmate_i18n::Locale) -> String {
    match classify_update_check_failure(err) {
        UpdateCheckFailureKind::RateLimited => {
            t(loc, TextKey::UpdatesCheckFailedRateLimitNotice).to_string()
        }
        UpdateCheckFailureKind::Network => {
            t(loc, TextKey::UpdatesCheckFailedNetworkNotice).to_string()
        }
        UpdateCheckFailureKind::Other => t(loc, TextKey::UpdatesCheckFailedOtherNotice).to_string(),
    }
}

/// Decides whether an update-check outcome should emit a bottom-right notification:
/// - Success (`kind = None`): resets session failure tracking and stays silent.
/// - Manual check (`manual = true`): notifies on every failure.
/// - Background/automatic check (`manual = false`): stays silent.
pub(crate) fn should_notify_update_check_failure(
    manual: bool,
    kind: Option<UpdateCheckFailureKind>,
    last_notified_kind: &mut Option<UpdateCheckFailureKind>,
) -> bool {
    let Some(k) = kind else {
        *last_notified_kind = None;
        return false;
    };
    if manual {
        *last_notified_kind = Some(k);
        true
    } else {
        false
    }
}

pub(crate) fn format_release_summary(
    checking_updates: bool,
    latest_release_tag: Option<&str>,
    _check_error: Option<&str>,
    loc: tmate_i18n::Locale,
) -> String {
    if checking_updates {
        String::new()
    } else if let Some(tag) = latest_release_tag {
        format!("{}: {tag}", t(loc, TextKey::UpdatesLatestReleaseLabel))
    } else {
        String::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServersHeaderActionSlot {
    ReleaseSummary,
    UpdateAll,
    CheckUpdates,
}

/// Ordered right-edge action slots for the Servers page header.
/// Stable `CheckUpdates` stays anchored on the far right while conditional `ReleaseSummary`
/// and `UpdateAll` sit to its left so the stable button never shifts under the cursor.
pub(crate) fn servers_header_action_slots(
    has_release_summary: bool,
    has_outdated_node: bool,
) -> Vec<ServersHeaderActionSlot> {
    let mut slots = Vec::with_capacity(3);
    if has_release_summary {
        slots.push(ServersHeaderActionSlot::ReleaseSummary);
    }
    if has_outdated_node {
        slots.push(ServersHeaderActionSlot::UpdateAll);
    }
    slots.push(ServersHeaderActionSlot::CheckUpdates);
    slots
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IncompatiblePeerActionSlot {
    Update,
    RestartDaemon,
    Overflow,
}

/// Ordered right-edge action slots for an incompatible peer row.
/// Stable `RestartDaemon` and `Overflow` stay contiguous on the far right while conditional
/// `Update` sits to their left.
pub(crate) fn incompatible_peer_action_slots(show_update: bool) -> Vec<IncompatiblePeerActionSlot> {
    let mut slots = Vec::with_capacity(3);
    if show_update {
        slots.push(IncompatiblePeerActionSlot::Update);
    }
    slots.push(IncompatiblePeerActionSlot::RestartDaemon);
    slots.push(IncompatiblePeerActionSlot::Overflow);
    slots
}

#[cfg(test)]
mod tests {
    use super::{
        IncompatiblePeerActionSlot, ServersHeaderActionSlot, incompatible_peer_action_slots,
        servers_header_action_slots,
    };

    #[test]
    fn servers_header_and_incompatible_peer_actions_anchor_stable_buttons_on_right() {
        assert_eq!(
            servers_header_action_slots(false, false),
            vec![ServersHeaderActionSlot::CheckUpdates]
        );
        assert_eq!(
            servers_header_action_slots(true, false),
            vec![
                ServersHeaderActionSlot::ReleaseSummary,
                ServersHeaderActionSlot::CheckUpdates,
            ]
        );
        assert_eq!(
            servers_header_action_slots(true, true),
            vec![
                ServersHeaderActionSlot::ReleaseSummary,
                ServersHeaderActionSlot::UpdateAll,
                ServersHeaderActionSlot::CheckUpdates,
            ]
        );

        assert_eq!(
            incompatible_peer_action_slots(false),
            vec![
                IncompatiblePeerActionSlot::RestartDaemon,
                IncompatiblePeerActionSlot::Overflow,
            ]
        );
        assert_eq!(
            incompatible_peer_action_slots(true),
            vec![
                IncompatiblePeerActionSlot::Update,
                IncompatiblePeerActionSlot::RestartDaemon,
                IncompatiblePeerActionSlot::Overflow,
            ]
        );
    }
}
