use crate::*;

/// Records a notification message at the top of `history`, deduplicating by content across
/// the entire list so repeated notices never pile up even when other notices occur in between.
pub(crate) fn record_notification_dedup(
    history: &mut Vec<(u64, String)>,
    next_id: &mut u64,
    msg: String,
) {
    if msg.trim().is_empty() {
        return;
    }
    history.retain(|(_, prev)| prev != &msg);
    let id = *next_id;
    *next_id = next_id.wrapping_add(1);
    history.insert(0, (id, msg));
    if history.len() > 50 {
        history.truncate(50);
    }
}

impl TmateApp {
    pub(crate) fn render_activity_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        // Core navigation order is always fixed; optional Labs views append in a
        // fixed canonical order below so toggling them never shifts core icons.
        let mut items = vec![
            (
                "nav-sessions",
                ActiveView::Sessions,
                IconName::SquareTerminal,
                t(loc, TextKey::NavWorkspaces),
            ),
            (
                "nav-teams",
                ActiveView::TeamChat,
                IconName::LayoutDashboard,
                t(loc, TextKey::NavTeams),
            ),
        ];
        items.push((
            "nav-servers",
            ActiveView::Servers,
            IconName::Network,
            t(loc, TextKey::NavServers),
        ));
        if self.labs_bots_enabled {
            items.push((
                "nav-bots",
                ActiveView::Bots,
                IconName::Bot,
                t(loc, TextKey::NavBots),
            ));
        }

        let mut bar = v_flex()
            .w_12()
            .min_w_12()
            .flex_shrink_0()
            .h_full()
            .py_2()
            .gap_2()
            .items_center()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border);

        for (id, view, icon, label) in items {
            let active = self.active_view == view;
            let btn = Button::new(id)
                .ghost()
                .w_8()
                .h_8()
                .flex_shrink_0()
                .icon(Icon::new(icon).small())
                .tooltip(label)
                .selected(active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.active_view = view;
                    if view == ActiveView::TeamChat {
                        this.ensure_active_team_selected(cx);
                    } else if view == ActiveView::Servers {
                        if this.server_sub_tab == ServerSubTab::Environment {
                            this.reprobe_dynamic_credentials(cx);
                        } else if this.update_check.is_none() && !this.checking_updates {
                            this.trigger_check_updates(false, cx);
                        }
                    }
                    cx.notify();
                }));
            bar = bar.child(btn);
        }

        // Pin Self-Improve & Debug and Settings at the bottom of the Activity Bar.
        let debug_active = self.active_view == ActiveView::SelfImproveDebug;
        let settings_active = self.active_view == ActiveView::Settings;
        // Self-Improve panes never appear in the Workspaces sidebar, so their approvals and
        // unread completions surface on this existing entry instead (one marker, no count).
        let evolve_attention =
            crate::views::agent_activity::workspace_attention(&self.self_evolve_attention_inputs());
        let evolve_marker = evolve_attention.map(|(kind, _)| {
            use crate::views::agent_activity::AttentionKind;
            let dot = div()
                .absolute()
                .top(px(3.0))
                .right(px(3.0))
                .size(px(8.0))
                .rounded_full()
                .border_1();
            match kind {
                AttentionKind::Approval => {
                    dot.bg(cx.theme().warning).border_color(cx.theme().sidebar)
                }
                AttentionKind::Unread => {
                    dot.bg(cx.theme().sidebar).border_color(cx.theme().primary)
                }
            }
        });
        let evolve_tip: SharedString = match evolve_attention {
            Some((crate::views::agent_activity::AttentionKind::Approval, n)) => {
                t(loc, TextKey::SelfImproveApprovalHintTooltip)
                    .replace("{n}", &n.to_string())
                    .into()
            }
            Some((crate::views::agent_activity::AttentionKind::Unread, n)) => {
                t(loc, TextKey::SelfImproveUnreadHintTooltip)
                    .replace("{n}", &n.to_string())
                    .into()
            }
            None => t(loc, TextKey::NavSelfImproveDebug).into(),
        };
        bar = bar
            .child(div().flex_1())
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(
                        Button::new("nav-self-improve-debug")
                            .ghost()
                            .w_8()
                            .h_8()
                            .flex_shrink_0()
                            .icon(Icon::new(gpui_kit::assets::IconName::Cpu).small())
                            .tooltip(evolve_tip)
                            .selected(debug_active)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let was_open = this.active_view == ActiveView::SelfImproveDebug;
                                this.active_view = ActiveView::SelfImproveDebug;
                                this.open_self_evolve_attention(was_open);
                                if this.self_improve_tab == SelfImproveSubTab::SelfImprove {
                                    this.maybe_auto_launch_self_evolve(window, cx);
                                } else {
                                    this.refresh_async(cx);
                                    this.refresh_agent_diagnostics(cx);
                                }
                                cx.notify();
                            })),
                    )
                    .children(evolve_marker),
            )
            .child(
                Button::new("nav-settings")
                    .ghost()
                    .w_8()
                    .h_8()
                    .flex_shrink_0()
                    .icon(Icon::new(IconName::Settings).small())
                    .tooltip(t(loc, TextKey::NavSettings))
                    .selected(settings_active)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_view = ActiveView::Settings;
                        cx.notify();
                    })),
            );

        bar
    }

    pub(crate) fn render_connect_toast(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ServerConnectNotice::Failed {
            server_id,
            detail,
            raw_detail,
            details_expanded,
            copied,
            is_update,
        } = self.connect_notice.as_ref()?
        else {
            return None;
        };
        // Single Representation Rule: when the user is already viewing the Servers list and the
        // failed server has an inline placeholder card, do not duplicate the error as a toast.
        if self.active_view == ActiveView::Servers
            && self.server_sub_tab == ServerSubTab::Nodes
            && self.pending_connect_servers.contains_key(server_id)
        {
            return None;
        }
        let loc = self.locale;
        let label = self.server_display_label(server_id);
        let title_prefix = if *is_update {
            t(loc, TextKey::UpdateFailed)
        } else {
            t(loc, TextKey::ConnectFailed)
        };
        let sid_retry = server_id.clone();
        let sid_manual = server_id.clone();
        let has_raw = !raw_detail.trim().is_empty();
        let raw_for_copy = raw_detail.clone();
        let expanded = *details_expanded;
        let is_copied = *copied;
        let mut card = v_flex()
            .gap_2()
            .px_3()
            .py_2p5()
            .w(px(380.0))
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().red)
            .rounded(cx.theme().radius_lg)
            .shadow_md()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .small()
                                    .text_color(cx.theme().red),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().foreground)
                                    .truncate()
                                    .child(match loc {
                                        Locale::ZhCn => format!("{title_prefix}：{label}"),
                                        Locale::En => format!("{title_prefix}: {label}"),
                                    }),
                            ),
                    )
                    .child(
                        Button::new("toast-connect-err-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.connect_notice = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(detail.clone()),
            );

        if has_raw && expanded {
            card = card.child(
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
                    .child(raw_detail.clone()),
            );
        }

        let mut actions = h_flex().items_center().justify_between().gap_1p5();
        let mut left_actions = h_flex().items_center().gap_1p5();
        if has_raw {
            left_actions = left_actions.child(
                views::row_action_button("toast-connect-toggle-details")
                    .outline()
                    .label(if expanded {
                        t(loc, TextKey::HideDetails)
                    } else {
                        t(loc, TextKey::ShowDetails)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(ServerConnectNotice::Failed {
                            details_expanded, ..
                        }) = &mut this.connect_notice
                        {
                            *details_expanded = !*details_expanded;
                            cx.notify();
                        }
                    })),
            );
            if expanded {
                left_actions = left_actions.child(
                    views::row_action_button("toast-connect-copy-details")
                        .outline()
                        .label(if is_copied {
                            t(loc, TextKey::CopiedDetails)
                        } else {
                            t(loc, TextKey::CopyDetails)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(raw_for_copy.clone()));
                            if let Some(ServerConnectNotice::Failed { copied, .. }) =
                                &mut this.connect_notice
                            {
                                *copied = true;
                                cx.notify();
                            }
                        })),
                );
            }
        }
        actions = actions.child(left_actions).child(
            h_flex()
                .items_center()
                .gap_1p5()
                .child(
                    views::row_action_button("toast-connect-retry")
                        .outline()
                        .label(t(loc, TextKey::RetryAction))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connect_server(sid_retry.clone(), cx);
                        })),
                )
                .child(
                    views::row_action_button("toast-connect-manual")
                        .primary()
                        .label(t(loc, TextKey::ManualSetupAction))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connect_notice = None;
                            this.open_setup_server_modal(sid_manual.clone(), cx);
                        })),
                ),
        );

        let card = card.child(actions).into_any_element();

        Some(
            div()
                .absolute()
                .right_4()
                .bottom_10()
                .child(card)
                .into_any_element(),
        )
    }

    pub(crate) fn sync_status_notice_timer(&mut self, cx: &mut Context<Self>) {
        // Record any newly set `banner_message` into persistent `notification_history` so it
        // remains in the notification popover until the user explicitly deletes it, deduplicating
        // by message content across the entire history list.
        if self.banner_message != self.last_recorded_banner {
            self.last_recorded_banner = self.banner_message.clone();
            if let Some(msg) = self.banner_message.clone() {
                record_notification_dedup(
                    &mut self.notification_history,
                    &mut self.next_notification_id,
                    msg,
                );
            }
        }

        let current_notice = self
            .snapshot
            .last_error
            .clone()
            .or_else(|| self.banner_message.clone());

        if current_notice != self.status_notice_last {
            self.status_notice_last = current_notice.clone();
            self.status_notice_shown_at =
                current_notice.as_ref().map(|_| std::time::Instant::now());
            return;
        }

        if let Some(shown_at) = self.status_notice_shown_at
            && shown_at.elapsed() >= Duration::from_secs(30)
        {
            self.status_notice_shown_at = None;
            cx.notify();
        }
    }

    pub(crate) fn status_bar_visible_notice(&self) -> Option<(&str, bool)> {
        let is_error = self.snapshot.last_error.is_some();
        let notice = self
            .snapshot
            .last_error
            .as_deref()
            .or(self.banner_message.as_deref())?;
        // Show immediately if it's a brand-new message not yet stamped by the 350ms tick,
        // otherwise keep visible for 30 seconds before auto-hiding from the bottom-right bar.
        let is_new = self.status_notice_last.as_deref() != Some(notice);
        let within_window = self
            .status_notice_shown_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(30));
        if is_new || within_window {
            Some((notice, is_error))
        } else {
            None
        }
    }

    pub(crate) fn local_server_slug(&self) -> String {
        if let Some(slug) = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.server_slug.trim())
            .filter(|s| !s.is_empty())
        {
            return tmate_domain::sanitize_server_slug(slug);
        }
        if let Some(host) = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == "local")
            .map(|s| s.capabilities.hostname.trim())
            .filter(|h| !h.is_empty())
        {
            return tmate_domain::default_local_server_slug(host);
        }
        "local".to_string()
    }

    pub(crate) fn pane_tab_addr_label(&self, sess: &PaneRecord) -> String {
        let local_slug = self.local_server_slug();
        let local_node_id = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.node_id.as_str())
            .unwrap_or("");
        let display_srv = tmate_domain::format_display_server_id(
            &sess.server_id,
            &local_slug,
            local_node_id,
            &self.snapshot.servers,
        );
        sess.display_addr_with_server(&display_srv, false)
            .to_string()
    }

    pub(crate) fn active_pane_addr_label(&self) -> Option<String> {
        let local_slug = self.local_server_slug();
        let local_node_id = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.node_id.as_str())
            .unwrap_or("");
        self.active_pane().map(|s| {
            let is_split = self
                .snapshot
                .sessions
                .iter()
                .filter(|other| {
                    other.status.is_live()
                        && other.workspace_key() == s.workspace_key()
                        && other.tab_num == s.tab_num
                })
                .count()
                > 1;
            let display_srv = tmate_domain::format_display_server_id(
                &s.server_id,
                &local_slug,
                local_node_id,
                &self.snapshot.servers,
            );
            s.display_addr_with_server(&display_srv, is_split)
                .to_string()
        })
    }

    pub(crate) fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let left_is_addr =
            self.snapshot.status.is_some() && self.active_view == ActiveView::Sessions;
        let loc = self.locale;
        let left = if self.daemon_reconnecting {
            t(loc, TextKey::StatusReconnecting).to_string()
        } else if self.snapshot.status.is_none() {
            "Connecting".to_string()
        } else if left_is_addr {
            self.active_pane_addr_label().unwrap_or_default()
        } else {
            String::new()
        };
        let visible_notice = self.status_bar_visible_notice();
        let has_error = self.snapshot.last_error.is_some();

        let pending_approvals = self
            .snapshot
            .approvals
            .iter()
            .filter(|a| a.status == tmate_domain::ApprovalStatus::Pending)
            .count();
        let unrecorded_banner = usize::from(
            self.banner_message.is_some() && self.banner_message != self.last_recorded_banner,
        );
        let notif_count = pending_approvals
            + usize::from(has_error)
            + self.notification_history.len()
            + unrecorded_banner;

        let mut right = h_flex().items_center().gap_2();
        if let Some((msg, is_error)) = visible_notice {
            right = right.child(
                div()
                    .id("status-bar-notice")
                    .text_xs()
                    .truncate()
                    .text_color(if is_error {
                        cx.theme().red
                    } else {
                        cx.theme().muted_foreground
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.notifications_open = true;
                            cx.notify();
                        }),
                    )
                    .child(msg.to_string()),
            );
        }
        let bell_color = if has_error {
            cx.theme().red
        } else if pending_approvals > 0 || !self.notification_history.is_empty() {
            cx.theme().primary
        } else {
            cx.theme().muted_foreground
        };
        let mut bell_content = h_flex()
            .items_center()
            .gap_1()
            .child(Icon::new(IconName::Bell).xsmall().text_color(bell_color));
        if notif_count > 0 {
            bell_content = bell_content.child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(bell_color)
                    .child(format!("{notif_count}")),
            );
        }

        right = right
            .child(
                Button::new("btn-notifications")
                    .ghost()
                    .xsmall()
                    .selected(self.notifications_open)
                    .tooltip(t(loc, TextKey::NavNeedsYou))
                    .child(bell_content)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notifications_open = !this.notifications_open;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("window-resize-grip")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w_5()
                    .h_5()
                    .cursor(CursorStyle::ResizeUpLeftDownRight)
                    .text_color(cx.theme().muted_foreground)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        window.start_window_resize(ResizeEdge::BottomRight);
                    })
                    .child(Icon::new(IconName::ResizeCorner).xsmall()),
            );

        let mut left_el = div()
            .text_xs()
            .truncate()
            .text_color(cx.theme().muted_foreground)
            .child(left);
        if left_is_addr {
            left_el = left_el.font_family(cx.theme().mono_font_family.clone());
        }

        h_flex()
            .h_7()
            .flex_shrink_0()
            .pl_3()
            .pr_1()
            .items_center()
            .justify_between()
            .gap_3()
            .bg(cx.theme().sidebar)
            .border_t_1()
            .border_color(cx.theme().border)
            .child(left_el)
            .child(right)
    }

    pub(crate) fn render_local_protocol_mismatch_screen(
        &self,
        mismatch: LocalProtocolMismatch,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use gpui_kit::component::{Disableable as _, StyledExt as _};
        let loc = self.locale;
        let desktop_ver = env!("CARGO_PKG_VERSION");
        let desktop_proto = tmate_protocol::PROTOCOL_VERSION;
        let daemon_older = !mismatch.foreign && mismatch.protocol_version < desktop_proto;
        let pid_part = if mismatch.pid > 0 {
            format!(" (pid {})", mismatch.pid)
        } else {
            String::new()
        };

        let daemon_ver_disp = views::format_version_for_display(&mismatch.daemon_version);
        let detail = if mismatch.foreign {
            format!(
                "Unrecognized local tmated{pid_part} — reinstall or restart tmated (Desktop v{desktop_ver}, epoch {}, protocol v{desktop_proto})",
                tmate_protocol::EPOCH
            )
        } else if !mismatch.l0_overlap {
            format!(
                "Desktop v{desktop_ver} (protocol v{desktop_proto}) · tmated v{daemon_ver_disp}{pid_part} (protocol v{})",
                mismatch.protocol_version
            )
        } else if daemon_older {
            format!(
                "tmated v{daemon_ver_disp}{pid_part} (protocol v{}) → Desktop v{desktop_ver} (protocol v{desktop_proto})",
                mismatch.protocol_version
            )
        } else {
            format!(
                "Desktop v{desktop_ver} (protocol v{desktop_proto}) → tmated v{daemon_ver_disp} (protocol v{}, min v{})",
                mismatch.protocol_version, mismatch.min_compat_version
            )
        };

        let mut card = v_flex()
            .max_w(px(420.0))
            .w_full()
            .p_6()
            .gap_3()
            .items_center()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .text_color(cx.theme().foreground)
                    .child(t(loc, TextKey::ProtocolMismatchTitle)),
            )
            .child(
                div()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(detail),
            );

        if let Some(err) = mismatch.error.as_deref() {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().danger)
                    .child(err.to_string()),
            );
        }

        match classify_local_protocol_mismatch_action(&mismatch, desktop_proto) {
            LocalMismatchAction::RestartDaemon => {
                card = card.child(
                    Button::new("mismatch-restart-daemon-btn")
                        .primary()
                        .mt_2()
                        .loading(mismatch.busy)
                        .disabled(mismatch.busy)
                        .label(t(loc, TextKey::ProtocolMismatchRestartDaemon))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(m) = this.local_protocol_mismatch.as_mut() {
                                m.busy = true;
                                m.error = None;
                            }
                            cx.notify();
                            let client = Arc::clone(&this.client);
                            let rt = Arc::clone(&this.runtime);
                            cx.spawn(async move |weak, cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move {
                                        rt.block_on(async move {
                                            client.restart_local_daemon().await?;
                                            fetch_snapshot(client).await
                                        })
                                    })
                                    .await;
                                let _ = weak.update(cx, |this, cx| {
                                    match res {
                                        Ok(snap) => {
                                            this.local_protocol_mismatch = None;
                                            this.apply_snapshot(snap, cx);
                                            this.start_l1_subscription(cx);
                                        }
                                        Err(e) => {
                                            if let Some(m) = this.local_protocol_mismatch.as_mut() {
                                                m.busy = false;
                                                m.restart_failed = true;
                                                m.error = Some(e.to_string());
                                            }
                                        }
                                    }
                                    cx.notify();
                                });
                            })
                            .detach();
                        })),
                );
            }
            LocalMismatchAction::ManualReinstall => {
                card = card.child(
                    div()
                        .pt_2()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().warning)
                        .child(t(loc, TextKey::ProtocolMismatchManualReinstall)),
                );
            }
            LocalMismatchAction::UpgradeDesktop => {
                // F4: Desktop is older than the local daemon — NEVER touch or downgrade `tmated`.
                // Open the GitHub Releases page for the matching version and show the URL.
                let target_tag = mismatch
                    .daemon_version
                    .split_whitespace()
                    .next()
                    .filter(|v| !v.is_empty() && *v != "unknown")
                    .map(tmate_domain::normalize_release_tag);
                let release_url = match target_tag.as_deref() {
                    Some(tag) if tag != "latest" => format!(
                        "https://github.com/{}/releases/tag/{tag}",
                        tmate_domain::DEFAULT_GITHUB_REPO
                    ),
                    _ => format!(
                        "https://github.com/{}/releases/latest",
                        tmate_domain::DEFAULT_GITHUB_REPO
                    ),
                };
                let open_url = release_url.clone();
                card = card
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(release_url),
                    )
                    .child(
                        Button::new("mismatch-update-desktop-btn")
                            .primary()
                            .mt_2()
                            .label(t(loc, TextKey::ProtocolMismatchUpdateDesktop))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                open_external_url(&open_url);
                                cx.write_to_clipboard(ClipboardItem::new_string(open_url.clone()));
                                if let Some(m) = this.local_protocol_mismatch.as_mut() {
                                    m.error = None;
                                }
                                cx.notify();
                            })),
                    );
            }
        }

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(card)
    }
}
