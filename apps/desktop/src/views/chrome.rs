use super::*;
use crate::agent_icon;

impl TmateApp {
    /// Compact unified TitleBar (Herdr / Chrome style): combines window dragging &
    /// native minimize/maximize/close controls with the active session's terminal tab strip
    /// on a single 36px top row.
    pub(crate) fn render_pane_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.session_context_menu.clone()?;
        let loc = self.locale;
        let rename_gid = menu.group_id.clone();
        let reset_gid = menu.group_id.clone();
        let close_gid = menu.group_id.clone();
        let is_locked = self.is_workspace_name_locked(&menu.group_id);

        Some(
            div()
                .id("session-ctx-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.session_context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.session_context_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("session-ctx-menu")
                        .absolute()
                        .left(menu.position.x)
                        .top(menu.position.y)
                        .w(px(204.0))
                        .p_1()
                        .gap(px(2.0))
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().popover_foreground)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .shadow_md()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Right, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .id("ctx-pane-rename")
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .rounded_sm()
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .hover(|h| h.bg(cx.theme().list_hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_rename_pane_modal(rename_gid.clone(), window, cx);
                                }))
                                .child(
                                    Icon::new(IconName::FileText)
                                        .size(px(13.0))
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(t(loc, TextKey::RenamePane)),
                        )
                        .when(is_locked, |el| {
                            el.child(
                                h_flex()
                                    .id("ctx-pane-reset-name")
                                    .w_full()
                                    .px_2()
                                    .py_1()
                                    .gap_2()
                                    .items_center()
                                    .rounded_sm()
                                    .text_xs()
                                    .text_color(cx.theme().foreground)
                                    .hover(|h| h.bg(cx.theme().list_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.reset_workspace_auto_name(reset_gid.clone(), cx);
                                    }))
                                    .child(
                                        Icon::new(gpui_kit::assets::IconName::RotateCcw)
                                            .size(px(13.0))
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .child(t(loc, TextKey::ResetWorkspaceAutoName)),
                            )
                        })
                        .child(div().h(px(1.0)).w_full().my_0p5().bg(cx.theme().border))
                        .child(
                            h_flex()
                                .id("ctx-pane-close")
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .rounded_sm()
                                .text_xs()
                                .text_color(cx.theme().danger)
                                .hover(|h| h.bg(cx.theme().list_hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.close_pane_group(close_gid.clone(), cx);
                                }))
                                .child(
                                    Icon::new(IconName::Close)
                                        .size(px(13.0))
                                        .text_color(cx.theme().danger),
                                )
                                .child(t(loc, TextKey::CloseWorkspace)),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_terminal_pane_context_menu(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.terminal_pane_context_menu.clone()?;
        let loc = self.locale;
        let pane_id = menu.pane_id.clone();
        let is_zoomed = self.zoomed_pane_id.as_deref() == Some(pane_id.as_str());
        let can_zoom = is_zoomed || self.tab_live_pane_ids(&pane_id).len() > 1;
        let has_selection = self
            .terminal_buffers
            .get(&pane_id)
            .and_then(|b| b.selection.as_ref())
            .is_some();

        let split_right_hint = self
            .keymap
            .hint_for(crate::keymap::ActionId::PaneSplitRight);
        let split_down_hint = self.keymap.hint_for(crate::keymap::ActionId::PaneSplitDown);
        let zoom_hint = self.keymap.hint_for(crate::keymap::ActionId::PaneZoom);
        let close_hint = self.keymap.hint_for(crate::keymap::ActionId::TabClose);

        let copy_pid = pane_id.clone();
        let paste_pid = pane_id.clone();
        let close_pid = pane_id.clone();
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let danger = cx.theme().danger;
        let hover_bg = cx.theme().list_hover;

        Some(
            div()
                .id("term-pane-ctx-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.terminal_pane_context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.terminal_pane_context_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("term-pane-ctx-menu")
                        .absolute()
                        .left(menu.position.x)
                        .top(menu.position.y)
                        .w(px(236.0))
                        .p_1()
                        .gap(px(2.0))
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().popover_foreground)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .shadow_md()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Right, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .id("ctx-term-split-right")
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded_sm()
                                .text_xs()
                                .text_color(fg)
                                .hover(move |h| h.bg(hover_bg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.terminal_pane_context_menu = None;
                                    this.split_selected_pane(tmate_domain::SplitDirection::Row, cx);
                                    window.focus(&this.term_focus_handle, cx);
                                }))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(
                                                gpui_kit::assets::IconName::SquareSplitHorizontal,
                                            )
                                            .size(px(13.0))
                                            .text_color(muted),
                                        )
                                        .child(t(loc, TextKey::SplitPaneRight)),
                                )
                                .when(!split_right_hint.is_empty(), |el| {
                                    el.child(
                                        div().text_xs().text_color(muted).child(split_right_hint),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .id("ctx-term-split-down")
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded_sm()
                                .text_xs()
                                .text_color(fg)
                                .hover(move |h| h.bg(hover_bg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.terminal_pane_context_menu = None;
                                    this.split_selected_pane(
                                        tmate_domain::SplitDirection::Column,
                                        cx,
                                    );
                                    window.focus(&this.term_focus_handle, cx);
                                }))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(
                                                gpui_kit::assets::IconName::SquareSplitVertical,
                                            )
                                            .size(px(13.0))
                                            .text_color(muted),
                                        )
                                        .child(t(loc, TextKey::SplitPaneDown)),
                                )
                                .when(!split_down_hint.is_empty(), |el| {
                                    el.child(
                                        div().text_xs().text_color(muted).child(split_down_hint),
                                    )
                                }),
                        )
                        .when(can_zoom, |el| {
                            let label = if is_zoomed {
                                t(loc, TextKey::PaneZoomRestore)
                            } else {
                                t(loc, TextKey::PaneZoomToggle)
                            };
                            let icon = if is_zoomed {
                                IconName::Minimize
                            } else {
                                IconName::Maximize
                            };
                            el.child(div().h(px(1.0)).w_full().my_0p5().bg(cx.theme().border))
                                .child(
                                    h_flex()
                                        .id("ctx-term-zoom")
                                        .w_full()
                                        .px_2()
                                        .py_1()
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .rounded_sm()
                                        .text_xs()
                                        .text_color(fg)
                                        .hover(move |h| h.bg(hover_bg))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.terminal_pane_context_menu = None;
                                            let _ = this.toggle_zoom_selected_pane(cx);
                                            window.focus(&this.term_focus_handle, cx);
                                        }))
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    Icon::new(icon)
                                                        .size(px(13.0))
                                                        .text_color(muted),
                                                )
                                                .child(label),
                                        )
                                        .when(!zoom_hint.is_empty(), |el| {
                                            el.child(
                                                div().text_xs().text_color(muted).child(zoom_hint),
                                            )
                                        }),
                                )
                        })
                        .child(div().h(px(1.0)).w_full().my_0p5().bg(cx.theme().border))
                        .child(
                            h_flex()
                                .id("ctx-term-copy")
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded_sm()
                                .text_xs()
                                .text_color(if has_selection { fg } else { muted })
                                .when(has_selection, |el| el.hover(move |h| h.bg(hover_bg)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.terminal_pane_context_menu = None;
                                    let _ = this.copy_terminal_selection(&copy_pid, cx);
                                    window.focus(&this.term_focus_handle, cx);
                                    cx.notify();
                                }))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::Copy)
                                                .size(px(13.0))
                                                .text_color(muted),
                                        )
                                        .child(t(loc, TextKey::ActionCopy)),
                                ),
                        )
                        .child(
                            h_flex()
                                .id("ctx-term-paste")
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded_sm()
                                .text_xs()
                                .text_color(fg)
                                .hover(move |h| h.bg(hover_bg))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.terminal_pane_context_menu = None;
                                    this.scroll_terminal_to_bottom(&paste_pid, true, cx);
                                    this.paste_clipboard_to_terminal(&paste_pid, cx);
                                    window.focus(&this.term_focus_handle, cx);
                                    cx.notify();
                                }))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::FileText)
                                                .size(px(13.0))
                                                .text_color(muted),
                                        )
                                        .child(t(loc, TextKey::ActionPaste)),
                                ),
                        )
                        .child(div().h(px(1.0)).w_full().my_0p5().bg(cx.theme().border))
                        .child(
                            h_flex()
                                .id("ctx-term-close-pane")
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded_sm()
                                .text_xs()
                                .text_color(danger)
                                .hover(move |h| h.bg(hover_bg))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.close_terminal_tab(close_pid.clone(), cx);
                                }))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::Close)
                                                .size(px(13.0))
                                                .text_color(danger),
                                        )
                                        .child(t(loc, TextKey::ClosePane)),
                                )
                                .when(!close_hint.is_empty(), |el| {
                                    el.child(div().text_xs().text_color(muted).child(close_hint))
                                }),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_title_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let title_bar_left_pad = if cfg!(target_os = "macos") {
            80.0
        } else {
            12.0
        };
        // Activity bar (`w_12` = 48px) + Sessions sidebar (`w_64` = 256px) = 304px.
        let sessions_left_offset = (48.0 + 256.0) - title_bar_left_pad;

        let brand_logo = || {
            img("icons/teammate.png")
                .size(px(18.0))
                .rounded(px(4.0))
                .flex_shrink_0()
        };
        let brand_slot = if self.active_view == ActiveView::Sessions {
            h_flex()
                .flex_shrink_0()
                .w(px(sessions_left_offset))
                .h_full()
                .gap(px(6.0))
                .items_center()
                .border_r_1()
                .border_color(cx.theme().border)
                .text_xs()
                .font_semibold()
                .text_color(cx.theme().foreground)
                .child(brand_logo())
                .child("Teammate")
        } else {
            h_flex()
                .flex_shrink_0()
                .h_full()
                .pr(px(10.0))
                .gap(px(6.0))
                .items_center()
                .text_xs()
                .font_semibold()
                .text_color(cx.theme().foreground)
                .child(brand_logo())
                .child("Teammate")
        };

        let mut bar = TitleBar::new().h(px(36.0)).child(brand_slot);

        if self.active_view == ActiveView::Sessions {
            let active_pane_count = self
                .selected_pane_id
                .as_deref()
                .map(|sid| self.tab_live_pane_ids(sid).len())
                .unwrap_or(0);
            let header_action_spec = TitlebarHeaderActions::for_sessions(
                self.selected_pane_id.is_some(),
                active_pane_count,
            );

            // Compute an explicit pixel ceiling for the tab region because `gpui-component`'s
            // `TitleBar` wraps its children in a `flex_shrink_0()` container without `min_w_0()`.
            // Reserving brand slot + exact rendered header_actions width + OS window controls
            // + draggable breathing room guarantees Minimize/Maximize/Close stay visible.
            let viewport_w = f32::from(window.viewport_size().width);
            let os_controls_w = if cfg!(target_os = "macos") {
                0.0
            } else {
                OS_WINDOW_CONTROLS_W
            };
            let avail_tabs_w =
                compute_sessions_tabs_width(viewport_w, os_controls_w, header_action_spec);

            let max_scroll_x = f32::from(self.tab_scroll_handle.max_offset().x).max(0.0);
            let cur_scroll_x = f32::from(self.tab_scroll_handle.offset().x);
            let is_tabs_overflowing = max_scroll_x > 1.0;
            let can_scroll_left = cur_scroll_x < -1.0;
            let can_scroll_right = -cur_scroll_x < max_scroll_x - 1.0;
            let scroll_btns_w = if is_tabs_overflowing { 52.0 } else { 0.0 };
            let max_strip_w = (avail_tabs_w - 36.0 - scroll_btns_w).max(0.0);

            let mut terminal_tabs = h_flex()
                .id("term-tabs-strip")
                .min_w_0()
                .max_w(px(max_strip_w))
                .flex_shrink(1.0)
                .h_full()
                .overflow_x_scroll()
                .track_scroll(&self.tab_scroll_handle)
                .gap(px(2.0))
                .items_end()
                .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                    let dy = match ev.delta {
                        ScrollDelta::Lines(p) => p.y,
                        ScrollDelta::Pixels(p) => f32::from(p.y),
                    };
                    if dy > 0.0 {
                        this.cycle_terminal_tab(-1, cx);
                        window.focus(&this.term_focus_handle, cx);
                    } else if dy < 0.0 {
                        this.cycle_terminal_tab(1, cx);
                        window.focus(&this.term_focus_handle, cx);
                    }
                }));

            let active_group_id = self.active_pane_group_id();
            let active_tab_key = self.selected_pane_id.as_deref().and_then(|sid| {
                self.snapshot
                    .sessions
                    .iter()
                    .find(|s| s.id == sid)
                    .map(|s| (s.workspace_id.clone(), s.tab_num))
            });
            let mut seen_tab_keys: std::collections::HashSet<(String, u32)> =
                std::collections::HashSet::new();
            for (idx, tab_sid) in self.open_terminal_tabs.iter().enumerate() {
                let Some(sess) = self
                    .snapshot
                    .sessions
                    .iter()
                    .find(|s| &s.id == tab_sid && !Self::is_self_evolve_pane(s))
                else {
                    continue;
                };
                if let Some(ref cur_group) = active_group_id
                    && sess.workspace_key() != cur_group
                {
                    continue;
                }
                let tab_key = (sess.workspace_id.clone(), sess.tab_num);
                if !seen_tab_keys.insert(tab_key.clone()) {
                    continue;
                }
                let is_active = active_tab_key.as_ref() == Some(&tab_key);
                let select_sid = tab_sid.clone();
                let close_sid = tab_sid.clone();
                let tab_agent = self.pane_detected_agent(sess);
                // A split Tab shows the most urgent state of any of its panes, not only the pane
                // that happens to own the tab button (exited leftovers of a reused tab number are
                // ignored).
                let mut tab_panes: Vec<&tmate_domain::PaneRecord> = self
                    .snapshot
                    .sessions
                    .iter()
                    .filter(|s| {
                        s.id != sess.id
                            && s.workspace_id == sess.workspace_id
                            && s.tab_num == sess.tab_num
                            && s.status.is_live()
                            && !Self::is_self_evolve_pane(s)
                    })
                    .collect();
                tab_panes
                    .sort_by(|a, b| (a.pane_num, a.id.as_str()).cmp(&(b.pane_num, b.id.as_str())));
                tab_panes.insert(0, sess);
                let tab_attention = crate::tab_attention_dot(
                    tab_panes.iter().map(|s| (*s, self.pane_owner_online(s))),
                );
                let tab_waits_on_user = matches!(
                    tab_attention,
                    Some((_, _, crate::AttentionDotKind::NeedsApproval))
                );
                let tab_icon_color = match sess.status {
                    PaneStatus::NeedsApproval | PaneStatus::WaitingCredential => cx.theme().warning,
                    _ if tab_waits_on_user => cx.theme().warning,
                    PaneStatus::Failed => cx.theme().danger,
                    _ if is_active => cx.theme().foreground,
                    _ => cx.theme().muted_foreground,
                };
                let tab_agent_icon = tab_agent.as_deref().map(|agent| {
                    agent_icon(Some(agent))
                        .size(px(13.0))
                        .text_color(tab_icon_color)
                        .into_any_element()
                });
                let is_lead_tab = self.is_workspace_lead_pane(sess.workspace_key(), &sess.id);
                let dir_label = self.pane_display_title(sess);
                let osc_title = self.pane_osc_title(sess);
                let full_cwd = self.pane_display_cwd(sess);
                let full_addr = self.pane_tab_addr_label(sess);
                let team_memberships = pane_team_memberships(&self.snapshot.teams, sess);

                let attention_indicator =
                    tab_attention.map(|(dot_sess, dot_online, kind)| match kind {
                        crate::AttentionDotKind::NeedsApproval => (
                            cx.theme().warning,
                            t(
                                self.locale,
                                if dot_sess.status == PaneStatus::WaitingCredential {
                                    TextKey::PaneStatusWaitingCredential
                                } else {
                                    TextKey::AgentWaitingApproval
                                },
                            )
                            .to_string(),
                            false,
                        ),
                        crate::AttentionDotKind::UnreadCompleted => (
                            cx.theme().primary,
                            t(self.locale, TextKey::AgentCompletedUnread).to_string(),
                            false,
                        ),
                        crate::AttentionDotKind::Working => (
                            cx.theme().info,
                            match crate::views::agent_activity::working_tool_label(
                                dot_sess, dot_online,
                            ) {
                                Some(tool) => {
                                    format!("{} {tool}", t(self.locale, TextKey::AgentRunningTool))
                                }
                                None => t(self.locale, TextKey::AgentWorkingTooltip).to_string(),
                            },
                            true,
                        ),
                    });
                let status_text = attention_indicator
                    .as_ref()
                    .map(|(_, tip, _)| tip.clone())
                    .unwrap_or_else(|| {
                        let key = match sess.status {
                            PaneStatus::Starting => TextKey::PaneStatusStarting,
                            PaneStatus::Running => TextKey::PaneStatusRunning,
                            PaneStatus::Idle => TextKey::PaneStatusIdle,
                            PaneStatus::NeedsApproval => TextKey::AgentWaitingApproval,
                            PaneStatus::WaitingCredential => TextKey::PaneStatusWaitingCredential,
                            PaneStatus::Completed => TextKey::PaneStatusCompleted,
                            PaneStatus::Failed => TextKey::PaneStatusFailed,
                            PaneStatus::UnknownOffline => TextKey::PaneStatusOffline,
                        };
                        t(self.locale, key).to_string()
                    });

                let tip_title = dir_label.clone();
                let tip_osc = osc_title.filter(|o| o != &dir_label);
                let tip_agent = tab_agent.clone();
                let tip_teams = team_memberships;
                let tip_addr = full_addr;
                let tip_cwd = (!full_cwd.trim().is_empty()).then_some(full_cwd);
                let tip_status = status_text;
                let tip_lead = is_lead_tab.then(|| t(self.locale, TextKey::LeadTabTooltip));
                let lbl_osc = t(self.locale, TextKey::TabTooltipOscTitle);
                let lbl_agent = t(self.locale, TextKey::TabTooltipAgent);
                let lbl_team = t(self.locale, TextKey::TabTooltipTeam);
                let lbl_addr = t(self.locale, TextKey::TabTooltipAddress);
                let lbl_dir = t(self.locale, TextKey::TabTooltipDirectory);
                let lbl_status = t(self.locale, TextKey::TabTooltipStatus);

                let mut tab = h_flex()
                    .id(("term-tab", idx))
                    .flex_shrink(1.0)
                    .min_w(px(112.0))
                    .max_w(px(280.0))
                    .pl(px(10.0))
                    .pr(px(6.0))
                    .gap(px(6.0))
                    .items_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_pane(select_sid.clone(), cx);
                        window.focus(&this.term_focus_handle, cx);
                    }))
                    .tooltip(move |window, cx| {
                        let title = tip_title.clone();
                        let osc = tip_osc.clone();
                        let agent = tip_agent.clone();
                        let teams = tip_teams.clone();
                        let addr = tip_addr.clone();
                        let cwd = tip_cwd.clone();
                        let status = tip_status.clone();
                        gpui_kit::component::tooltip::Tooltip::element(move |_window, cx| {
                            let fg = cx.theme().popover_foreground;
                            let muted = cx.theme().muted_foreground;
                            let mono = cx.theme().mono_font_family.clone();
                            let row = |label: &'static str,
                                       value: String,
                                       val_color: Hsla,
                                       use_mono: bool| {
                                let mut val = div()
                                    .min_w_0()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(val_color)
                                    .child(value);
                                if use_mono {
                                    val = val.font_family(mono.clone());
                                }
                                h_flex()
                                    .items_start()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(label),
                                    )
                                    .child(val)
                            };
                            let mut content = v_flex()
                                .gap(px(3.0))
                                .py(px(2.0))
                                .max_w(px(360.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(fg)
                                        .child(title.clone()),
                                )
                                .when_some(osc.clone(), |el, osc_val| {
                                    el.child(row(lbl_osc, osc_val, muted, false))
                                })
                                .when_some(agent.clone(), |el, agent_val| {
                                    el.child(row(lbl_agent, agent_val, fg, false))
                                });
                            for team_line in &teams {
                                content =
                                    content.child(row(lbl_team, team_line.clone(), fg, false));
                            }
                            content
                                .child(row(lbl_addr, addr.clone(), fg, true))
                                .when_some(cwd.clone(), |el, cwd_val| {
                                    el.child(row(lbl_dir, cwd_val, muted, true))
                                })
                                .child(row(lbl_status, status.clone(), fg, false))
                                .when_some(tip_lead, |el, lead_note| {
                                    el.child(
                                        div()
                                            .pt(px(2.0))
                                            .text_xs()
                                            .text_color(muted)
                                            .child(lead_note),
                                    )
                                })
                        })
                        .build(window, cx)
                    });

                tab = if is_active {
                    tab.h(px(30.0))
                        .mb(px(-1.0))
                        .rounded_t(px(7.0))
                        .border_t_1()
                        .border_l_1()
                        .border_r_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().background)
                        .text_color(cx.theme().foreground)
                } else {
                    tab.h(px(27.0))
                        .mb(px(2.0))
                        .rounded(px(6.0))
                        .text_color(cx.theme().muted_foreground)
                        .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
                };

                let title_el = div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .font_medium()
                    .truncate()
                    .child(dir_label)
                    .into_any_element();

                let tab_num_label = sess.tab_label();
                let tab_chip_tint = if is_active {
                    cx.theme().cyan
                } else {
                    cx.theme().muted_foreground
                };
                tab = tab
                    .when(is_lead_tab, |el| {
                        el.child(
                            div()
                                .id(("term-tab-lead-icon", idx))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .child(
                                    Icon::new(gpui_kit::assets::IconName::House)
                                        .size(px(12.0))
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        )
                    })
                    .when_some(tab_agent_icon, |el, icon| el.child(icon))
                    .child(render_addr_chip(
                        tab_num_label,
                        tab_chip_tint,
                        cx.theme().mono_font_family.clone(),
                    ))
                    .child(title_el)
                    .when_some(attention_indicator, |el, (dot_color, _, working)| {
                        el.child(if working {
                            crate::views::render_agent_working_glyph(
                                ("term-tab-working", idx),
                                dot_color,
                                self.locale,
                            )
                        } else {
                            div()
                                .id(("term-tab-attn-dot", idx))
                                .flex_shrink_0()
                                .size(px(6.0))
                                .rounded_full()
                                .bg(dot_color)
                                .into_any_element()
                        })
                    })
                    .child(
                        div()
                            .id(("term-tab-close", idx))
                            .size(px(18.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .text_color(cx.theme().muted_foreground)
                            .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_terminal_tab(close_sid.clone(), cx);
                            }))
                            .child(Icon::new(IconName::Close).size(px(11.0))),
                    );

                terminal_tabs = terminal_tabs.child(tab);
            }

            let new_tab_btn = div()
                .id("btn-new-terminal")
                .size(px(26.0))
                .mb(px(3.0))
                .ml(px(2.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .text_color(cx.theme().muted_foreground)
                .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.quick_new_terminal(cx);
                    window.focus(&this.term_focus_handle, cx);
                }))
                .child(Icon::new(IconName::Plus).size(px(13.0)));

            let tabs_area = h_flex()
                .w(px(avail_tabs_w))
                .max_w(px(avail_tabs_w))
                .flex_shrink(1.0)
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .pl(px(6.0))
                .pr(px(4.0))
                .pt(px(4.0))
                .gap(px(2.0))
                .items_end()
                .when(is_tabs_overflowing, |el| {
                    el.child(
                        div()
                            .id("btn-tabs-scroll-left")
                            .size(px(22.0))
                            .mb(px(5.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .text_color(if can_scroll_left {
                                cx.theme().foreground
                            } else {
                                cx.theme().muted_foreground.opacity(0.35)
                            })
                            .when(can_scroll_left, |b| b.hover(|s| s.bg(cx.theme().secondary)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if can_scroll_left {
                                    let cur = f32::from(this.tab_scroll_handle.offset().x);
                                    let next = (cur + 160.0).min(0.0);
                                    this.tab_scroll_handle.set_offset(point(px(next), px(0.0)));
                                    cx.notify();
                                }
                            }))
                            .child(Icon::new(IconName::ChevronLeft).size(px(12.0))),
                    )
                })
                .child(terminal_tabs)
                .when(is_tabs_overflowing, |el| {
                    el.child(
                        div()
                            .id("btn-tabs-scroll-right")
                            .size(px(22.0))
                            .mb(px(5.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .text_color(if can_scroll_right {
                                cx.theme().foreground
                            } else {
                                cx.theme().muted_foreground.opacity(0.35)
                            })
                            .when(can_scroll_right, |b| {
                                b.hover(|s| s.bg(cx.theme().secondary))
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if can_scroll_right {
                                    let cur = f32::from(this.tab_scroll_handle.offset().x);
                                    let max_x =
                                        f32::from(this.tab_scroll_handle.max_offset().x).max(0.0);
                                    let next = (cur - 160.0).max(-max_x);
                                    this.tab_scroll_handle.set_offset(point(px(next), px(0.0)));
                                    cx.notify();
                                }
                            }))
                            .child(Icon::new(IconName::ChevronRight).size(px(12.0))),
                    )
                })
                .child(new_tab_btn)
                .child(div().flex_1().min_w_0());

            let is_zoomed =
                self.selected_pane_id.is_some() && self.zoomed_pane_id == self.selected_pane_id;

            let tooltip_with_hint = |label: &str, action: crate::keymap::ActionId| -> String {
                let hint = self.keymap.hint_for(action);
                if hint.is_empty() {
                    label.to_string()
                } else {
                    format!("{label} ({hint})")
                }
            };
            let split_right_tooltip = tooltip_with_hint(
                t(loc, TextKey::SplitPaneRight),
                crate::keymap::ActionId::PaneSplitRight,
            );
            let split_down_tooltip = tooltip_with_hint(
                t(loc, TextKey::SplitPaneDown),
                crate::keymap::ActionId::PaneSplitDown,
            );
            let zoom_tooltip = tooltip_with_hint(
                t(loc, TextKey::PaneZoomToggle),
                crate::keymap::ActionId::PaneZoom,
            );

            let mut header_actions = h_flex()
                .flex_shrink_0()
                .pr(px(TitlebarHeaderActions::RIGHT_PAD))
                .gap(px(TitlebarHeaderActions::BUTTON_GAP))
                .items_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                });

            for slot in header_action_spec.ordered_slots() {
                header_actions = match slot {
                    TitlebarHeaderSlot::Zoom => header_actions.child(
                        Button::new("btn-pane-zoom")
                            .ghost()
                            .xsmall()
                            .selected(is_zoomed)
                            .icon(if is_zoomed {
                                IconName::Minimize
                            } else {
                                IconName::Maximize
                            })
                            .tooltip(zoom_tooltip.clone())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_zoom_selected_pane(cx);
                                window.focus(&this.term_focus_handle, cx);
                            })),
                    ),
                    TitlebarHeaderSlot::SplitRow => header_actions.child(
                        Button::new("btn-split-row")
                            .ghost()
                            .xsmall()
                            .icon(gpui_kit::assets::IconName::SquareSplitHorizontal)
                            .tooltip(split_right_tooltip.clone())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.split_selected_pane(tmate_domain::SplitDirection::Row, cx);
                                window.focus(&this.term_focus_handle, cx);
                            })),
                    ),
                    TitlebarHeaderSlot::SplitCol => header_actions.child(
                        Button::new("btn-split-col")
                            .ghost()
                            .xsmall()
                            .icon(gpui_kit::assets::IconName::SquareSplitVertical)
                            .tooltip(split_down_tooltip.clone())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.split_selected_pane(tmate_domain::SplitDirection::Column, cx);
                                window.focus(&this.term_focus_handle, cx);
                            })),
                    ),
                    TitlebarHeaderSlot::Inspector => header_actions.child(
                        Button::new("btn-toggle-inspector")
                            .ghost()
                            .xsmall()
                            .selected(self.right_panel_open)
                            .icon(IconName::PanelRight)
                            .tooltip(t(loc, TextKey::ToggleInspector))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.right_panel_open = !this.right_panel_open;
                                if this.right_panel_open {
                                    this.refresh_workspace_inspector(cx);
                                } else {
                                    this.preview = None;
                                }
                                cx.notify();
                            })),
                    ),
                };
            }

            bar = bar.child(tabs_area).child(header_actions);
        } else {
            bar = bar.child(div().flex_1());
        }

        bar
    }

    pub(crate) fn render_notifications_popover(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.notifications_open {
            return None;
        }
        let loc = self.locale;
        let pending_count = self.global_pending_approval_count();
        let global_approvals: Vec<&tmate_domain::ApprovalItem> = self
            .snapshot
            .approvals
            .iter()
            .filter(|a| self.approval_is_global(a))
            .collect();
        let has_error = self.snapshot.last_error.is_some();
        let pending_banner = self
            .banner_message
            .as_ref()
            .filter(|_| self.banner_message != self.last_recorded_banner)
            .cloned();
        let has_history = !self.notification_history.is_empty() || pending_banner.is_some();
        let total_badge = pending_count
            + usize::from(has_error)
            + self.notification_history.len()
            + usize::from(pending_banner.is_some());

        let is_empty = global_approvals.is_empty() && !has_error && !has_history;

        let body = if is_empty {
            div()
                .px_4()
                .py_4()
                .text_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(t(loc, TextKey::EmptyNoApprovals))
                .into_any_element()
        } else {
            let mut list = v_flex()
                .max_h(px(276.0))
                .p_3()
                .pr_4()
                .gap_2()
                .overflow_y_scrollbar();

            if let Some(err) = &self.snapshot.last_error {
                list = list.child(
                    h_flex()
                        .p_2p5()
                        .gap_2()
                        .justify_between()
                        .items_start()
                        .border_1()
                        .border_color(cx.theme().red)
                        .rounded(cx.theme().radius)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(cx.theme().red)
                                .child(err.clone()),
                        )
                        .child(
                            Button::new("notif-clear-err")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.snapshot.last_error = None;
                                    this.status_notice_last = None;
                                    this.status_notice_shown_at = None;
                                    cx.notify();
                                })),
                        ),
                );
            }

            if let Some(msg) = pending_banner {
                list = list.child(
                    h_flex()
                        .p_2p5()
                        .gap_2()
                        .justify_between()
                        .items_start()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .child(msg),
                        )
                        .child(
                            Button::new("notif-clear-pending-banner")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.banner_message = None;
                                    this.last_recorded_banner = None;
                                    this.status_notice_shown_at = None;
                                    cx.notify();
                                })),
                        ),
                );
            }

            for (notif_id, msg) in self.notification_history.clone() {
                list = list.child(
                    h_flex()
                        .p_2p5()
                        .gap_2()
                        .justify_between()
                        .items_start()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .child(msg.clone()),
                        )
                        .child(
                            Button::new(("notif-clear-item", notif_id))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.notification_history.retain(|(id, _)| *id != notif_id);
                                    if this.banner_message.as_deref() == Some(msg.as_str()) {
                                        this.banner_message = None;
                                        this.last_recorded_banner = None;
                                        this.status_notice_shown_at = None;
                                    }
                                    cx.notify();
                                })),
                        ),
                );
            }

            for (idx, item) in global_approvals.into_iter().enumerate() {
                let id_ok = item.id.clone();
                let id_no = item.id.clone();
                let ver = item.version;
                let pending = item.status == ApprovalStatus::Pending;
                let srv_label = if self.is_local_server_id(&item.server_id) {
                    "Local".to_string()
                } else {
                    self.server_display_label(&item.server_id)
                };

                let mut row = v_flex()
                    .p_2p5()
                    .gap_2()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                // Decision questions carry their full text; keep the
                                // popover compact and let long ones scroll in place.
                                div()
                                    .id(SharedString::from(format!("approval-summary-{}", item.id)))
                                    .max_h(px(120.0))
                                    .overflow_y_scroll()
                                    .pr_3()
                                    .text_xs()
                                    .font_semibold()
                                    .child(item.summary.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "{srv_label} · {} · {:?} (v{})",
                                        item.kind, item.status, item.version
                                    )),
                            ),
                    );

                if pending {
                    row = row.child(
                        h_flex()
                            .justify_end()
                            .gap_1p5()
                            .child(
                                row_action_button(("apr-no", idx))
                                    .danger()
                                    .label(t(loc, TextKey::ActionReject))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resolve_approval_item(
                                            id_no.clone(),
                                            false,
                                            ver,
                                            false,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                row_action_button(("apr-ok", idx))
                                    .primary()
                                    .label(t(loc, TextKey::ActionApprove))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resolve_approval_item(
                                            id_ok.clone(),
                                            true,
                                            ver,
                                            false,
                                            cx,
                                        );
                                    })),
                            ),
                    );
                }
                list = list.child(row);
            }
            list.into_any_element()
        };

        let header = h_flex()
            .px_3()
            .py_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Bell)
                            .xsmall()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .child(t(loc, TextKey::NavNeedsYou)),
                    )
                    .when(total_badge > 0, |el| {
                        el.child(
                            div()
                                .px_1p5()
                                .py(px(1.0))
                                .rounded_full()
                                .bg(if has_error {
                                    cx.theme().red
                                } else {
                                    cx.theme().primary
                                })
                                .text_color(cx.theme().primary_foreground)
                                .text_xs()
                                .child(format!("{total_badge}")),
                        )
                    }),
            )
            .child(
                Button::new("notif-popover-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notifications_open = false;
                        cx.notify();
                    })),
            );

        Some(
            div()
                .id("notifications-popover-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.notifications_open = false;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("notifications-popover-card")
                        .absolute()
                        .bottom(px(34.0))
                        .right(px(12.0))
                        .w(px(380.0))
                        .max_h(px(320.0))
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().popover_foreground)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(header)
                        .child(body),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_row_overflow_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.row_overflow_menu.as_ref()?;
        let loc = self.locale;
        let target = menu.target.clone();
        let confirming = menu.confirming;
        let pos = menu.position;
        let menu_w = if matches!(&target, crate::RowOverflowTarget::ServerActions { .. }) {
            px(210.0)
        } else {
            px(180.0)
        };
        let left_x = if menu.align_right {
            (pos.x - menu_w + px(12.0)).max(px(8.0))
        } else {
            pos.x
        };

        let env_server_item = match &target {
            crate::RowOverflowTarget::ServerActions {
                server_id,
                env_action: Some((srv_label, env_on)),
                ..
            } => {
                let sid = server_id.clone();
                let label_arg = srv_label.clone();
                let env_on = *env_on;
                Some(
                    h_flex()
                        .id("row-overflow-server-env")
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .rounded_sm()
                        .text_xs()
                        .text_color(if env_on {
                            cx.theme().primary
                        } else {
                            cx.theme().foreground
                        })
                        .hover(|h| h.bg(cx.theme().list_hover))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.row_overflow_menu = None;
                            this.open_server_env_modal(sid.clone(), label_arg.clone(), window, cx);
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::Settings)
                                .size(px(12.0))
                                .text_color(if env_on {
                                    cx.theme().primary
                                } else {
                                    cx.theme().muted_foreground
                                }),
                        )
                        .child(if env_on {
                            t(loc, TextKey::EnvVariablesMenuActionEnabled)
                        } else {
                            t(loc, TextKey::EnvVariablesMenuAction)
                        }),
                )
            }
            _ => None,
        };

        let rename_team_member_item = match &target {
            crate::RowOverflowTarget::RemoveTeamMember {
                workspace_id,
                pane_id,
            } => {
                let ws_id = workspace_id.clone();
                let pid = pane_id.clone();
                Some(
                    h_flex()
                        .id("row-overflow-rename-team-member-alias")
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .rounded_sm()
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .hover(|h| h.bg(cx.theme().list_hover))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.row_overflow_menu = None;
                            this.open_rename_team_member_alias_modal(
                                ws_id.clone(),
                                pid.clone(),
                                window,
                                cx,
                            );
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::FileText)
                                .size(px(12.0))
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(t(loc, TextKey::TeamRenameMemberAlias)),
                )
            }
            _ => None,
        };

        let rename_server_item = match &target {
            crate::RowOverflowTarget::ServerActions {
                server_id,
                can_rename: true,
                ..
            } => {
                let sid = server_id.clone();
                Some(
                    h_flex()
                        .id("row-overflow-server-rename")
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .rounded_sm()
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .hover(|h| h.bg(cx.theme().list_hover))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.row_overflow_menu = None;
                            this.open_rename_server_modal(sid.clone(), window, cx);
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::FileText)
                                .size(px(12.0))
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(t(loc, TextKey::RenamePane)),
                )
            }
            _ => None,
        };

        let restart_server_item = match &target {
            crate::RowOverflowTarget::ServerActions {
                server_id,
                allow_restart: true,
                ..
            } => {
                let sid = server_id.clone();
                let busy = self.is_node_updating(&sid);
                Some(
                    h_flex()
                        .id("row-overflow-restart-daemon")
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .rounded_sm()
                        .text_xs()
                        .text_color(if busy {
                            cx.theme().muted_foreground
                        } else {
                            cx.theme().foreground
                        })
                        .when(!busy, |s| s.hover(|h| h.bg(cx.theme().list_hover)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.row_overflow_menu = None;
                            if !this.is_node_updating(&sid) {
                                this.restart_server_daemon(sid.clone(), cx);
                            }
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::RefreshCw)
                                .size(px(12.0))
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(t(loc, TextKey::ProtocolMismatchRestartDaemon)),
                )
            }
            _ => None,
        };

        let show_destructive = !matches!(
            &target,
            crate::RowOverflowTarget::ServerActions {
                removable: false,
                ..
            }
        );

        let label = match (&target, confirming) {
            (crate::RowOverflowTarget::ServerActions { .. }, false) => {
                t(loc, TextKey::ActionRemoveServer)
            }
            (crate::RowOverflowTarget::ServerActions { .. }, true) => {
                t(loc, TextKey::ConfirmRemoveAction)
            }
            (crate::RowOverflowTarget::DeleteBotRule(_), false) => t(loc, TextKey::ActionDelete),
            (crate::RowOverflowTarget::DeleteBotRule(_), true) => {
                t(loc, TextKey::ConfirmDeleteAction)
            }
            (crate::RowOverflowTarget::RemoveGlobalEnv(_), false) => t(loc, TextKey::ActionRemove),
            (crate::RowOverflowTarget::RemoveGlobalEnv(_), true) => {
                t(loc, TextKey::ConfirmRemoveAction)
            }
            (crate::RowOverflowTarget::RemoveTeamMember { .. }, false) => {
                t(loc, TextKey::ActionRemove)
            }
            (crate::RowOverflowTarget::RemoveTeamMember { .. }, true) => {
                t(loc, TextKey::ConfirmRemoveAction)
            }
            (crate::RowOverflowTarget::StopDebugPane(_), false) => t(loc, TextKey::ActionStop),
            (crate::RowOverflowTarget::StopDebugPane(_), true) => {
                t(loc, TextKey::ConfirmStopAction)
            }
            (crate::RowOverflowTarget::DeleteTeam(_), false) => t(loc, TextKey::TeamDelete),
            (crate::RowOverflowTarget::DeleteTeam(_), true) => t(loc, TextKey::TeamConfirmDelete),
        };

        let destructive_item = show_destructive.then(|| {
            h_flex()
                .id("row-overflow-destructive")
                .w_full()
                .px_2()
                .py_1()
                .gap_2()
                .items_center()
                .rounded_sm()
                .text_xs()
                .text_color(if confirming {
                    cx.theme().danger_foreground
                } else {
                    cx.theme().danger
                })
                .when(confirming, |s| s.bg(cx.theme().danger))
                .when(!confirming, |s| s.hover(|h| h.bg(cx.theme().list_hover)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if confirming {
                        this.row_overflow_menu = None;
                        match &target {
                            crate::RowOverflowTarget::ServerActions {
                                server_id,
                                incompatible_node_id,
                                ..
                            } => {
                                if let Some(nid) = incompatible_node_id {
                                    this.forget_incompatible_peer_action(nid.clone(), cx);
                                } else {
                                    this.remove_server(server_id.clone(), cx);
                                }
                            }
                            crate::RowOverflowTarget::DeleteBotRule(rid) => {
                                this.delete_bot_rule_by_id(rid.clone(), cx);
                            }
                            crate::RowOverflowTarget::RemoveGlobalEnv(key) => {
                                this.remove_global_env_var(key.clone(), cx);
                            }
                            crate::RowOverflowTarget::RemoveTeamMember {
                                workspace_id,
                                pane_id,
                            } => {
                                this.remove_member_from_active_team(
                                    workspace_id.clone(),
                                    pane_id.clone(),
                                    cx,
                                );
                            }
                            crate::RowOverflowTarget::StopDebugPane(sid) => {
                                this.close_terminal_tab(sid.clone(), cx);
                            }
                            crate::RowOverflowTarget::DeleteTeam(tid) => {
                                this.delete_team_by_id(tid.clone(), cx);
                            }
                        }
                    } else if let Some(m) = this.row_overflow_menu.as_mut() {
                        m.confirming = true;
                    }
                    cx.notify();
                }))
                .child(
                    Icon::new(IconName::Close)
                        .size(px(12.0))
                        .text_color(if confirming {
                            cx.theme().danger_foreground
                        } else {
                            cx.theme().danger
                        }),
                )
                .child(label)
        });

        Some(
            div()
                .id("row-overflow-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.row_overflow_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.row_overflow_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .absolute()
                        .left(left_x)
                        .top(pos.y)
                        .w(menu_w)
                        .p_1()
                        .gap_0p5()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().popover)
                        .border_1()
                        .border_color(cx.theme().border)
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .children(env_server_item)
                        .children(rename_team_member_item)
                        .children(rename_server_item)
                        .children(restart_server_item)
                        .children(destructive_item),
                )
                .into_any_element(),
        )
    }
}

/// Total width reserved by the left activity bar (48px) + Sessions sidebar (256px),
/// matching `TitleBar`'s left padding + `brand_slot` width.
pub(crate) const SESSIONS_BRAND_TOTAL_W: f32 = 48.0 + 256.0;
/// Draggable breathing room between the tabs strip and right-side header actions.
pub(crate) const TITLEBAR_DRAG_BREATHING_W: f32 = 16.0;
/// Width of the 3 OS window controls (3 * 34px = 102px + 6px buffer) on Linux/Windows.
pub(crate) const OS_WINDOW_CONTROLS_W: f32 = 108.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TitlebarHeaderSlot {
    Zoom,
    SplitRow,
    SplitCol,
    Inspector,
}

/// Exact set of right-side header buttons rendered in the Sessions titlebar.
/// Shared by both the width budget (`compute_sessions_tabs_width`) and the
/// element renderer so the two cannot drift and push OS window controls off-screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TitlebarHeaderActions {
    pub(crate) show_split_buttons: bool,
    pub(crate) show_zoom_button: bool,
}

impl TitlebarHeaderActions {
    pub(crate) const BUTTON_W: f32 = 24.0;
    pub(crate) const BUTTON_GAP: f32 = 4.0;
    pub(crate) const RIGHT_PAD: f32 = 6.0;
    pub(crate) const SAFETY_MARGIN: f32 = 8.0;

    pub(crate) fn for_sessions(has_selected_pane: bool, active_pane_count: usize) -> Self {
        Self {
            show_split_buttons: has_selected_pane,
            show_zoom_button: has_selected_pane && active_pane_count > 1,
        }
    }

    /// Left-to-right button order: conditional zoom sits on the outer (left) edge
    /// while always-present controls (`SplitRow`, `SplitCol`, `Inspector`) stay
    /// contiguous and anchored to the right so split buttons never shift when a
    /// tab transitions between 1 pane and >1 panes.
    pub(crate) fn ordered_slots(self) -> Vec<TitlebarHeaderSlot> {
        let mut slots = Vec::with_capacity(4);
        if self.show_zoom_button {
            slots.push(TitlebarHeaderSlot::Zoom);
        }
        if self.show_split_buttons {
            slots.push(TitlebarHeaderSlot::SplitRow);
            slots.push(TitlebarHeaderSlot::SplitCol);
        }
        slots.push(TitlebarHeaderSlot::Inspector);
        slots
    }

    pub(crate) fn button_count(self) -> usize {
        self.ordered_slots().len()
    }

    pub(crate) fn reserved_width(self) -> f32 {
        let count = self.button_count() as f32;
        let gaps = (count - 1.0).max(0.0) * Self::BUTTON_GAP;
        count * Self::BUTTON_W + gaps + Self::RIGHT_PAD + Self::SAFETY_MARGIN
    }
}

pub(crate) fn compute_sessions_tabs_width(
    viewport_w: f32,
    os_controls_w: f32,
    actions: TitlebarHeaderActions,
) -> f32 {
    let remaining = viewport_w
        - SESSIONS_BRAND_TOTAL_W
        - actions.reserved_width()
        - os_controls_w
        - TITLEBAR_DRAG_BREATHING_W;
    remaining.max(0.0)
}

/// Format all Team memberships for a pane as display lines (`"TeamName · @alias"` or `"TeamName"`).
pub(crate) fn pane_team_memberships(
    teams: &[tmate_domain::Team],
    sess: &tmate_domain::PaneRecord,
) -> Vec<String> {
    let ws_key = sess.workspace_key();
    let mut lines = Vec::new();
    for team in teams {
        for member in &team.members {
            let matches_pane =
                if let Some(sid) = member.pane_id.as_deref().filter(|id| !id.is_empty()) {
                    sid == sess.id
                } else {
                    !ws_key.is_empty() && member.workspace_id == ws_key
                };
            if !matches_pane {
                continue;
            }
            let team_name = team.name.trim();
            let team_label = if team_name.is_empty() {
                team.id.as_str()
            } else {
                team_name
            };
            let alias = member.alias.trim().trim_start_matches('@');
            let line = if alias.is_empty() || alias.starts_with("pane-") || alias.starts_with("ws-")
            {
                team_label.to_string()
            } else {
                format!("{team_label} · @{alias}")
            };
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{
        OS_WINDOW_CONTROLS_W, SESSIONS_BRAND_TOTAL_W, TitlebarHeaderActions, TitlebarHeaderSlot,
        compute_sessions_tabs_width,
    };

    #[test]
    fn titlebar_header_action_order_anchors_stable_buttons_and_places_zoom_outside() {
        let none = TitlebarHeaderActions::for_sessions(false, 0).ordered_slots();
        let one_pane = TitlebarHeaderActions::for_sessions(true, 1).ordered_slots();
        let two_panes = TitlebarHeaderActions::for_sessions(true, 2).ordered_slots();

        assert_eq!(none, vec![TitlebarHeaderSlot::Inspector]);
        assert_eq!(
            one_pane,
            vec![
                TitlebarHeaderSlot::SplitRow,
                TitlebarHeaderSlot::SplitCol,
                TitlebarHeaderSlot::Inspector,
            ]
        );
        assert_eq!(
            two_panes,
            vec![
                TitlebarHeaderSlot::Zoom,
                TitlebarHeaderSlot::SplitRow,
                TitlebarHeaderSlot::SplitCol,
                TitlebarHeaderSlot::Inspector,
            ]
        );
        // Right-anchored suffix must remain identical across 1 -> 2 pane transitions
        // so consecutive clicks at the split button coordinates never hit Zoom.
        assert_eq!(
            &two_panes[two_panes.len() - one_pane.len()..],
            one_pane.as_slice()
        );
    }

    #[test]
    fn titlebar_width_budget_keeps_os_controls_visible_for_all_button_combos() {
        let combos = [
            TitlebarHeaderActions::for_sessions(false, 0), // 1 button (inspector only)
            TitlebarHeaderActions::for_sessions(true, 1),  // 3 buttons (split x2 + inspector)
            TitlebarHeaderActions::for_sessions(true, 2), // 4 buttons (split x2 + zoom + inspector)
            TitlebarHeaderActions::for_sessions(false, 3), // defensive: no selected pane => 1 button
        ];
        assert_eq!(combos[0].button_count(), 1);
        assert_eq!(combos[1].button_count(), 3);
        assert_eq!(combos[2].button_count(), 4);
        assert_eq!(combos[3].button_count(), 1);

        // Wide, default, minimum supported width, and ultra-narrow windows on Linux/Windows.
        let widths = [
            1920.0,
            crate::window_state::DEFAULT_WINDOW_WIDTH,
            crate::window_state::MIN_WINDOW_WIDTH,
            600.0,
            400.0,
        ];
        for actions in combos {
            for &viewport_w in &widths {
                let tabs_w = compute_sessions_tabs_width(viewport_w, OS_WINDOW_CONTROLS_W, actions);
                let total_used = SESSIONS_BRAND_TOTAL_W
                    + tabs_w
                    + actions.reserved_width()
                    + OS_WINDOW_CONTROLS_W;
                if viewport_w >= crate::window_state::MIN_WINDOW_WIDTH {
                    assert!(
                        tabs_w > 0.0,
                        "expected positive tab width at viewport_w={viewport_w}, actions={actions:?}"
                    );
                    assert!(
                        total_used <= viewport_w,
                        "titlebar overflow at viewport_w={viewport_w}, actions={actions:?}: total_used={total_used}"
                    );
                } else {
                    // Below the minimum window width, tabs_w must shrink all the way to 0 rather
                    // than clamping at a fixed floor that pushes OS window controls off-screen.
                    let overflow = total_used - viewport_w;
                    assert!(
                        tabs_w == 0.0 || overflow <= 0.0,
                        "tabs_w ({tabs_w}) must not inflate total_used ({total_used}) past viewport_w ({viewport_w})"
                    );
                }
            }
        }
    }

    #[test]
    fn pane_display_title_prefers_user_title_over_osc() {
        let mut sess = tmate_domain::PaneRecord {
            title: "lead".to_string(),
            agent_label: "copilot-cli".to_string(),
            workspace_name: "teammate".to_string(),
            detected_agent: Some("Copilot".to_string()),
            ..Default::default()
        };
        assert_eq!(
            crate::app::panes::resolve_pane_display_title(
                &sess,
                Some("Copilot - fixing auth middleware"),
                "/home/majian/teammate",
                Some("/bin/zsh"),
            ),
            "lead"
        );

        sess.title = "Copilot: review".to_string();
        assert_eq!(
            crate::app::panes::resolve_pane_display_title(
                &sess,
                Some("Copilot - running cargo test"),
                "/home/majian/teammate",
                Some("/bin/zsh"),
            ),
            "Copilot: review"
        );
    }

    #[test]
    fn pane_display_title_uses_osc_for_generic_and_default_titles() {
        for (title, agent_label, ws_name) in [
            ("Login Shell", "Login Shell", "teammate"),
            ("Login Shell · teammate", "Login Shell", "teammate"),
            ("copilot", "copilot-cli", "teammate"),
            ("Copilot", "copilot-cli", "teammate"),
            ("copilot-cli · teammate", "copilot-cli", "teammate"),
            ("claude", "claude-code", "teammate"),
            ("zsh", "Login Shell", "teammate"),
        ] {
            let sess = tmate_domain::PaneRecord {
                title: title.to_string(),
                agent_label: agent_label.to_string(),
                workspace_name: ws_name.to_string(),
                ..Default::default()
            };
            assert_eq!(
                crate::app::panes::resolve_pane_display_title(
                    &sess,
                    Some("Copilot - fixing bug"),
                    "/home/majian/teammate",
                    Some("/bin/zsh"),
                ),
                "Copilot - fixing bug",
                "title={title:?} should yield to OSC title"
            );
        }
    }

    #[test]
    fn pane_display_title_falls_back_to_cwd_basename_then_shell() {
        let sess = tmate_domain::PaneRecord {
            title: "Login Shell".to_string(),
            agent_label: "Login Shell".to_string(),
            workspace_name: "teammate".to_string(),
            ..Default::default()
        };
        assert_eq!(
            crate::app::panes::resolve_pane_display_title(
                &sess,
                None,
                "/home/majian/teammate/",
                Some("/bin/zsh"),
            ),
            "teammate"
        );
        assert_eq!(
            crate::app::panes::resolve_pane_display_title(&sess, None, "", Some("/bin/zsh")),
            "zsh"
        );
        assert_eq!(
            crate::app::panes::resolve_pane_display_title(&sess, None, "", None),
            "shell"
        );
    }

    #[test]
    fn pane_team_memberships_lists_all_matching_teams_and_aliases() {
        let pane = tmate_domain::PaneRecord {
            id: "pane-lead".to_string(),
            workspace_id: "ws-1".to_string(),
            ..Default::default()
        };
        let other_pane = tmate_domain::PaneRecord {
            id: "pane-other".to_string(),
            workspace_id: "ws-2".to_string(),
            ..Default::default()
        };
        let teams = vec![
            tmate_domain::Team {
                id: "team-1".to_string(),
                name: "Core Dev".to_string(),
                members: vec![tmate_domain::TeamMember {
                    id: "m1".to_string(),
                    server_id: "local".to_string(),
                    workspace_id: "ws-1".to_string(),
                    pane_id: Some("pane-lead".to_string()),
                    alias: "lead".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            tmate_domain::Team {
                id: "team-2".to_string(),
                name: "Release".to_string(),
                members: vec![tmate_domain::TeamMember {
                    id: "m2".to_string(),
                    server_id: "local".to_string(),
                    workspace_id: "ws-1".to_string(),
                    pane_id: None,
                    alias: "@coord".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            tmate_domain::Team {
                id: "team-3".to_string(),
                name: "Unrelated".to_string(),
                members: vec![tmate_domain::TeamMember {
                    id: "m3".to_string(),
                    server_id: "local".to_string(),
                    workspace_id: "ws-2".to_string(),
                    pane_id: Some("pane-other".to_string()),
                    alias: "qa".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ];

        assert_eq!(
            super::pane_team_memberships(&teams, &pane),
            vec![
                "Core Dev · @lead".to_string(),
                "Release · @coord".to_string(),
            ]
        );
        assert_eq!(
            super::pane_team_memberships(&teams, &other_pane),
            vec!["Unrelated · @qa".to_string()]
        );
        let orphan = tmate_domain::PaneRecord {
            id: "pane-solo".to_string(),
            workspace_id: "ws-solo".to_string(),
            ..Default::default()
        };
        assert!(super::pane_team_memberships(&teams, &orphan).is_empty());
    }
}
