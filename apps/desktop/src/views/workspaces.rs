use super::*;
use crate::agent_icon;

impl TmateApp {
    /// `input_target`: this pane owns keyboard/IME input (the selected pane, or a lone pane).
    pub(crate) fn render_pane_terminal(
        &self,
        sid: &str,
        input_target: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(buf) = self.terminal_buffers.get(sid) else {
            return v_flex().flex_1().size_full();
        };
        let negotiated_size = (buf.negotiated_cols as usize, buf.negotiated_rows as usize);
        let key_sid = sid.to_string();
        let down_sid = sid.to_string();
        let up_sid = sid.to_string();
        let move_sid = sid.to_string();
        let scroll_sid = sid.to_string();
        let resize_sid = sid.to_string();
        let text_sid = sid.to_string();
        let drop_sid = sid.to_string();

        // Search state belongs to exactly one pane; other split panes get no bar or highlights.
        let search_here = self.terminal_search_pane() == Some(sid);
        let search_matches = if search_here {
            self.term_search_matches.clone()
        } else {
            Vec::new()
        };
        let active_search_match = if search_here && !self.term_search_matches.is_empty() {
            Some(self.term_search_active_idx)
        } else {
            None
        };

        let opts = tmate_term::TerminalRenderOptions {
            font: self.terminal_font.clone(),
            font_size: px(self.terminal_font_size),
            bg: cx.theme().background,
            accent: cx.theme().primary,
            cursor: cx.theme().foreground,
            negotiated_size,
            layout: std::rc::Rc::clone(&buf.layout),
            selection: buf.selection,
            search_matches,
            active_search_match,
            hovered_link: buf.hovered_link.clone(),
            rows_override: buf.compose_paginated_rows(),
            ime: std::rc::Rc::clone(&buf.ime),
            input_target,
        };

        let callbacks = tmate_term::TerminalCallbacks {
            on_key_down: Box::new(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                this.handle_terminal_key_down(&key_sid, ev, window, cx);
            })),
            on_mouse_down: Box::new(cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                this.handle_terminal_mouse_down(&down_sid, ev, window, cx);
            })),
            on_mouse_up: Box::new(cx.listener(move |this, ev: &MouseUpEvent, _, cx| {
                this.handle_terminal_mouse_up(&up_sid, ev, cx);
            })),
            on_mouse_move: Box::new(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                this.handle_terminal_mouse_move(&move_sid, ev, cx);
            })),
            on_scroll: Box::new(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                this.handle_terminal_scroll(&scroll_sid, ev, cx);
            })),
            on_measured: Box::new(cx.processor(move |this, (cols, rows), _, cx| {
                this.handle_terminal_resize(&resize_sid, cols, rows, cx);
            })),
            on_text_input: Box::new(cx.listener(move |this, text: &str, _, cx| {
                this.handle_terminal_text_input(&text_sid, text, cx);
            })),
        };

        let mut container = v_flex()
            .relative()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .on_drop::<ExternalPaths>(cx.listener(
                move |this, paths: &ExternalPaths, window, cx| {
                    this.handle_terminal_external_paths_drop(&drop_sid, paths, window, cx);
                },
            ))
            .child(tmate_term::render_terminal(
                &buf.grid,
                opts,
                self.term_focus_handle.clone(),
                callbacks,
            ));

        if let Some(card) = self.render_pane_needs_you(sid, cx) {
            container = container.child(card);
        }

        if self.has_running_dispatch_for_pane(sid) {
            let alpha = self.pane_breathing_opacity();
            container = container.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(2.0))
                    .bg(cx.theme().primary.opacity(alpha)),
            );
        }

        if let Some(sb_metrics) = buf.scrollbar_metrics() {
            let sb_down_sid = sid.to_string();
            let sb_move_sid = sid.to_string();
            let sb_up_sid = sid.to_string();
            let sb_up_out_sid = sid.to_string();
            let sb_opacity = buf.scrollbar.opacity;
            let sb_visible = buf.scrollbar.is_visible();
            let sb_active = buf.scrollbar.hovered || buf.scrollbar.dragging;
            let thumb_alpha = if buf.scrollbar.dragging {
                0.88 * sb_opacity
            } else if buf.scrollbar.hovered {
                0.68 * sb_opacity
            } else {
                0.44 * sb_opacity
            };
            let hit_width =
                tmate_term::SCROLLBAR_HOVER_ZONE_PX + tmate_term::SCROLLBAR_MARGIN_RIGHT;

            let sb_hover_sid = sid.to_string();
            let mut overlay = div()
                .id(SharedString::from(format!("term-scrollbar-{sid}")))
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .w(px(hit_width))
                .cursor_default()
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.set_terminal_scrollbar_hovered(&sb_hover_sid, *hovered, cx);
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                        this.handle_scrollbar_mouse_down(&sb_down_sid, ev, window, cx);
                    }),
                )
                .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                    this.handle_scrollbar_mouse_move(&sb_move_sid, ev, cx);
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseUpEvent, _, cx| {
                        this.handle_scrollbar_mouse_up(&sb_up_sid, ev, cx);
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseUpEvent, _, cx| {
                        this.handle_scrollbar_mouse_up(&sb_up_out_sid, ev, cx);
                    }),
                );

            if sb_visible {
                if sb_active {
                    overlay = overlay.child(
                        div()
                            .absolute()
                            .top(px(tmate_term::SCROLLBAR_MARGIN_Y))
                            .bottom(px(tmate_term::SCROLLBAR_MARGIN_Y))
                            .right(px(tmate_term::SCROLLBAR_MARGIN_RIGHT))
                            .w(px(tmate_term::SCROLLBAR_ACTIVE_WIDTH))
                            .rounded_full()
                            .bg(cx.theme().muted.opacity(0.16 * sb_opacity)),
                    );
                }
                overlay = overlay.child(
                    div()
                        .absolute()
                        .top(px(tmate_term::SCROLLBAR_MARGIN_Y + sb_metrics.thumb_top))
                        .right(px(tmate_term::SCROLLBAR_MARGIN_RIGHT))
                        .w(px(buf.scrollbar.thumb_width()))
                        .h(px(sb_metrics.thumb_height))
                        .rounded_full()
                        .bg(cx.theme().muted_foreground.opacity(thumb_alpha)),
                );
            }

            container = container.child(overlay);
        }
        if search_here {
            let total = self.term_search_matches.len();
            let count_label = if total == 0 {
                let q = self.term_search_input.read(cx).value();
                if q.trim().is_empty() {
                    String::new()
                } else {
                    t(self.locale, TextKey::NoMatches).to_string()
                }
            } else {
                format!("{}/{}", self.term_search_active_idx + 1, total)
            };

            container = container.child(
                h_flex()
                    .absolute()
                    .top_2()
                    .right_3()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(cx.theme().popover)
                    .border_1()
                    .border_color(cx.theme().border)
                    .shadow_md()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .w(px(200.0))
                            .child(Input::new(&self.term_search_input).small()),
                    )
                    .when(!count_label.is_empty(), |el| {
                        el.child(
                            div()
                                .px_1()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(count_label),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("term-search-prev-{sid}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronUp)
                            .tooltip(t(self.locale, TextKey::PreviousMatch))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.step_terminal_search(-1, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("term-search-next-{sid}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronDown)
                            .tooltip(t(self.locale, TextKey::NextMatch))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.step_terminal_search(1, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("term-search-close-{sid}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_terminal_search(window, cx);
                            })),
                    ),
            );
        }

        container
    }

    pub(crate) fn render_panes_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let needs_you = self.needs_you_pane_ids();

        // 1. Left Session Sidebar — shows active sessions aligned with the top terminal tabs.
        let active_panes: Vec<(usize, &tmate_domain::PaneRecord)> = self
            .snapshot
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
                    && !Self::is_self_evolve_pane(s)
            })
            .collect();
        let live_panes: Vec<&tmate_domain::PaneRecord> =
            active_panes.iter().map(|&(_, s)| s).collect();

        let mut session_list = v_flex()
            .flex_1()
            .min_h_0()
            .pr_3()
            .gap_1()
            .overflow_y_scrollbar();

        // Build per-server workspace rows (Teams live in their own dedicated Teams view).
        {
            // Layer 1: Servers (local pinned at top, online servers next, then offline/needs-update peers).
            let mut server_ids: Vec<String> = self
                .snapshot
                .servers
                .iter()
                .filter(|s| {
                    s.status == ServerStatus::Online
                        || s.status == ServerStatus::Foreign
                        || (s.source == tmate_domain::ServerSource::MeshPeer
                            && s.status == ServerStatus::Offline)
                })
                .map(|s| s.id.clone())
                .collect();
            let pane_buckets = super::pane_server_buckets(
                active_panes.iter().map(|&(_, s)| s),
                &self.snapshot.servers,
                |id| self.is_local_server_id(id),
            );
            for bucket_id in &pane_buckets {
                if !server_ids.contains(bucket_id) {
                    server_ids.push(bucket_id.clone());
                }
            }
            server_ids.sort_by(|a, b| {
                let a_rec = self.snapshot.servers.iter().find(|s| &s.id == a);
                let b_rec = self.snapshot.servers.iter().find(|s| &s.id == b);
                super::cmp_server_entries_stable(a, a_rec, b, b_rec)
            });

            let active_group_id = self.active_pane_group_id();

            for (srv_idx, server_id) in server_ids.into_iter().enumerate() {
                let srv_rec = super::bucket_server_record(&server_id, &self.snapshot.servers);
                let is_local = self.is_local_server_id(&server_id)
                    || srv_rec.map(|s| s.is_local_alias).unwrap_or(false);
                let srv_foreign = srv_rec
                    .map(|s| s.status == ServerStatus::Foreign)
                    .unwrap_or(false);
                let srv_online = srv_rec
                    .map(|s| s.status == ServerStatus::Online)
                    .unwrap_or(is_local);
                let srv_label = self.server_display_label(&server_id);
                let srv_icon = if is_local {
                    gpui_kit::assets::IconName::Laptop
                } else {
                    gpui_kit::assets::IconName::Server
                };
                let add_server_id = server_id.clone();
                let reconnect_server_id = server_id.clone();
                let is_reconnecting = matches!(
                    &self.connect_notice,
                    Some(crate::ServerConnectNotice::Connecting { server_id: cur, .. })
                        if cur == &server_id
                );

                if srv_foreign {
                    let foreign_ver = srv_rec
                        .and_then(|s| s.daemon_version.as_deref())
                        .filter(|v| !v.trim().is_empty())
                        .or_else(|| {
                            self.snapshot
                                .incompatible
                                .peers
                                .iter()
                                .find(|p| {
                                    srv_rec
                                        .and_then(|s| s.node_id.as_deref())
                                        .is_some_and(|nid| nid == p.node_id)
                                        || p.server_id == server_id
                                })
                                .map(|p| p.app_version.as_str())
                                .filter(|v| !v.trim().is_empty())
                        });
                    let peer_is_newer =
                        peer_version_direction_is_newer(foreign_ver, env!("CARGO_PKG_VERSION"));
                    let tip_text: SharedString = if peer_is_newer {
                        t(loc, TextKey::ServerStatusNewerVersion).into()
                    } else {
                        t(loc, TextKey::ServerStatusIncompatibleVersion).into()
                    };
                    let nav_server_id = server_id.clone();
                    let ax_label: SharedString = format!("{srv_label} · {tip_text}").into();
                    session_list = session_list.child(
                        Button::new(("srv-group-needs-update", srv_idx))
                            .ghost()
                            .w_full()
                            .h_auto()
                            .px_2()
                            .py_1()
                            .mt_1()
                            .accessibility_label(ax_label)
                            .tooltip(tip_text)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.navigate_to_server_card(nav_server_id.clone(), cx);
                            }))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .items_center()
                                            .gap_1p5()
                                            .overflow_hidden()
                                            .child(
                                                Icon::new(srv_icon)
                                                    .size(px(13.0))
                                                    .text_color(cx.theme().muted_foreground),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .truncate()
                                                    .child(srv_label.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .size(px(6.0))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(cx.theme().warning),
                                    ),
                            ),
                    );
                    continue;
                }

                session_list = session_list.child(
                    h_flex()
                        .px_2()
                        .pt_2()
                        .pb_0p5()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_1p5()
                                .overflow_hidden()
                                .child(
                                    Icon::new(srv_icon)
                                        .size(px(13.0))
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(if srv_online {
                                            cx.theme().foreground
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .truncate()
                                        .child(srv_label.clone()),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_1p5()
                                .child(if srv_online {
                                    Button::new(("srv-group-add", srv_idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Plus)
                                        .tooltip(format!(
                                            "{} ({srv_label})",
                                            t(loc, TextKey::NewWorkspace)
                                        ))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.create_new_pane_on_server(
                                                add_server_id.clone(),
                                                cx,
                                            );
                                            window.focus(&this.term_focus_handle, cx);
                                        }))
                                        .into_any_element()
                                } else if is_reconnecting {
                                    gpui_kit::component::spinner::Spinner::new()
                                        .xsmall()
                                        .color(cx.theme().primary)
                                        .into_any_element()
                                } else {
                                    Button::new(("srv-group-reconnect", srv_idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::RefreshCw)
                                        .tooltip(format!(
                                            "{} ({srv_label})",
                                            t(loc, TextKey::ActionReconnectServer)
                                        ))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.connect_server(reconnect_server_id.clone(), cx);
                                        }))
                                        .into_any_element()
                                })
                                .child(div().size(px(6.0)).flex_shrink_0().rounded_full().bg(
                                    if srv_online {
                                        cx.theme().green
                                    } else {
                                        cx.theme().red
                                    },
                                )),
                        ),
                );

                // Layer 2: Workspaces under this Server (grouped by `workspace_id`).
                // Every workspace always stays visible under its Server even when linked across servers.
                let grouped = group_sidebar_workspaces(
                    active_panes
                        .iter()
                        .copied()
                        .zip(&pane_buckets)
                        .filter(|(_, bucket)| {
                            if is_local {
                                *bucket == "local"
                            } else {
                                **bucket == server_id
                            }
                        })
                        .map(|(item, _)| item),
                    |gid| self.workspace_owner_num(gid),
                );

                for (gid, tabs) in grouped {
                    let (first_idx, first_tab) = tabs[0];
                    let selected = active_group_id.as_deref() == Some(gid.as_str());
                    let target_sid = if selected {
                        self.selected_pane_id
                            .clone()
                            .unwrap_or_else(|| first_tab.id.clone())
                    } else {
                        first_tab.id.clone()
                    };
                    let has_agents = tabs
                        .iter()
                        .any(|(_, s)| self.pane_detected_agent(s).is_some());
                    let term_icon_color = if tabs.iter().any(|(_, s)| {
                        matches!(
                            s.status,
                            PaneStatus::NeedsApproval | PaneStatus::WaitingCredential
                        )
                    }) {
                        cx.theme().yellow
                    } else if tabs.iter().any(|(_, s)| s.status == PaneStatus::Failed) {
                        cx.theme().red
                    } else if has_agents {
                        cx.theme().primary
                    } else if selected {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    };
                    let session_name = self.pane_group_display_name(first_tab);
                    let is_name_locked = self.is_workspace_name_locked(first_tab.workspace_key());
                    let ws_root_path =
                        self.workspace_root_dir(first_tab.workspace_key(), first_tab);
                    let ws_row_tooltip =
                        format_workspace_row_tooltip(is_name_locked, &ws_root_path, loc);
                    let ws_num_label = workspace_num_label(resolve_workspace_num(
                        self.workspace_owner_num(&gid),
                        tabs.iter().map(|(_, s)| s.workspace_num),
                    ));
                    let ws_pane_ids: Vec<&str> = tabs.iter().map(|(_, s)| s.id.as_str()).collect();
                    let ws_dispatch_dot = self.sidebar_dispatch_dot_for_workspace(&ws_pane_ids);
                    let ws_working = self.agent_activity_of(tabs.iter().map(|(_, s)| *s))
                        == crate::views::agent_activity::AgentActivity::Working;
                    let ws_panes_online: Vec<(&tmate_domain::PaneRecord, bool)> = tabs
                        .iter()
                        .map(|(_, s)| (*s, self.pane_owner_online(s)))
                        .collect();
                    // Clickable hint: approval outranks unread, counted within this workspace.
                    let ws_attention = crate::views::agent_activity::workspace_attention(
                        &ws_panes_online,
                        &needs_you,
                    );
                    let has_approval = matches!(
                        ws_attention,
                        Some((crate::views::agent_activity::AttentionKind::Approval, _))
                    );
                    // Passive activity hint (kind, micro label); hidden while an approval is shown
                    // so the row keeps a single warning-led hint.
                    use crate::views::agent_activity::RowActivity;
                    let ws_activity_badge: Option<(RowActivity, Option<String>)> = if has_approval {
                        None
                    } else if let Some(tool) = tabs.iter().find_map(|(_, s)| {
                        crate::views::agent_activity::working_tool_label(
                            s,
                            self.pane_owner_online(s),
                        )
                    }) {
                        Some((
                            RowActivity::Working,
                            Some(crate::format_short_tool_label(tool)),
                        ))
                    } else if ws_working {
                        Some((RowActivity::Working, None))
                    } else if let Some(n) = crate::team_chat::pending_reports_for_panes(
                        &self.pending_team_reports,
                        &ws_pane_ids,
                    ) {
                        let label = t(loc, TextKey::TeamReportBadge);
                        Some((
                            RowActivity::Report,
                            Some(if n > 1 {
                                format!("{label} {n}")
                            } else {
                                label.to_string()
                            }),
                        ))
                    } else {
                        None
                    };
                    let attn_ws_key = first_tab.workspace_key().to_string();
                    let ctx_group_id = first_tab.workspace_key().to_string();
                    let ws_panes: Vec<&tmate_domain::PaneRecord> =
                        tabs.iter().map(|(_, s)| *s).collect();
                    let deleg_rows = self.render_delegation_rows(&ws_panes, &live_panes, cx);

                    let session_block = v_flex().pl_3().gap(px(2.0)).child(
                        div()
                            .relative()
                            .w_full()
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.session_context_menu = Some(crate::PaneContextMenu {
                                        group_id: ctx_group_id.clone(),
                                        position: ev.position,
                                    });
                                    cx.notify();
                                }),
                            )
                            .child(
                                Button::new(("pane-row", first_idx))
                                    .ghost()
                                    .small()
                                    .w_full()
                                    .selected(selected)
                                    .when(selected, |b| b.bg(cx.theme().list_active))
                                    .tooltip(ws_row_tooltip)
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_1p5()
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .overflow_hidden()
                                                    .child(if has_agents {
                                                        let detected_agents: Vec<String> = tabs
                                                            .iter()
                                                            .filter_map(|(_, s)| {
                                                                self.pane_detected_agent(s)
                                                            })
                                                            .collect();
                                                        let single_agent = detected_agents
                                                            .first()
                                                            .filter(|first| {
                                                                detected_agents
                                                                    .iter()
                                                                    .all(|a| a == *first)
                                                            })
                                                            .map(String::as_str);
                                                        agent_icon(single_agent)
                                                            .size(px(12.0))
                                                            .text_color(term_icon_color)
                                                            .into_any_element()
                                                    } else {
                                                        Icon::new(
                                                            gpui_kit::assets::IconName::Terminal,
                                                        )
                                                        .size(px(12.0))
                                                        .text_color(term_icon_color)
                                                        .into_any_element()
                                                    })
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .truncate()
                                                            .child(session_name),
                                                    )
                                                    .when(is_name_locked, |el| {
                                                        el.child(
                                                            Icon::new(
                                                                gpui_kit::assets::IconName::Lock,
                                                            )
                                                            .size(px(10.0))
                                                            .text_color(
                                                                cx.theme().muted_foreground,
                                                            ),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap_1()
                                                    .when_some(
                                                        ws_dispatch_dot,
                                                        |el, dot_info| {
                                                            let dot_tip = dot_info.tooltip;
                                                            let (_, tone) = crate::views::agent_activity::dispatch_row_mark(dot_info.undelivered);
                                                            // A `Send` icon, not a dot, so it never pairs with a
                                                            // same-colored approval/unread/report dot.
                                                            let mut dot = div()
                                                                .id(gpui::SharedString::from(
                                                                    format!(
                                                                        "ws-dsp-dot-{first_idx}"
                                                                    ),
                                                                ))
                                                                .flex_shrink_0()
                                                                .size(px(10.0))
                                                                .flex()
                                                                .items_center()
                                                                .justify_center()
                                                                .child(
                                                                    Icon::new(gpui_kit::assets::IconName::Send)
                                                                        .size(px(10.0))
                                                                        .text_color(row_mark_color(tone, cx)),
                                                                )
                                                                .tooltip(move |window, cx| {
                                                                    gpui_kit::component::tooltip::Tooltip::new(
                                                                        dot_tip.clone(),
                                                                    )
                                                                    .build(window, cx)
                                                                });
                                                            if let Some((tid, mid)) =
                                                                dot_info.jump_target
                                                            {
                                                                dot = dot.on_mouse_down(
                                                                    MouseButton::Left,
                                                                    cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.jump_to_team_dispatch(
                                                                                tid.clone(),
                                                                                mid.clone(),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ),
                                                                );
                                                            }
                                                            el.child(dot)
                                                        },
                                                    )
                                                    .when_some(
                                                        ws_activity_badge,
                                                        |el, (activity, micro_label)| {
                                                            let (shape, tone) = crate::views::agent_activity::activity_row_mark(activity);
                                                            let tint = row_mark_color(tone, cx);
                                                            // Working: loader glyph; Report: label only (a dot
                                                            // would repeat the label and pair with the unread ring).
                                                            el.child(
                                                                h_flex()
                                                                    .items_center()
                                                                    .gap(px(3.0))
                                                                    .when(
                                                                        shape == crate::views::agent_activity::RowMarkShape::WorkingGlyph,
                                                                        |inner| {
                                                                            inner.child(render_agent_working_glyph(
                                                                                ("ws-working", first_idx),
                                                                                tint,
                                                                                loc,
                                                                            ))
                                                                        },
                                                                    )
                                                                    .when_some(
                                                                        micro_label,
                                                                        |inner, lbl| {
                                                                            inner.child(
                                                                                div()
                                                                                    .text_size(px(
                                                                                        10.0,
                                                                                    ))
                                                                                    .text_color(tint)
                                                                                    .child(lbl),
                                                                            )
                                                                        },
                                                                    ),
                                                            )
                                                        },
                                                    )
                                                    .when_some(ws_attention, |el, (kind, n)| {
                                                        el.child(self.render_workspace_attention_hint(
                                                            first_idx,
                                                            kind,
                                                            n,
                                                            attn_ws_key.clone(),
                                                            cx,
                                                        ))
                                                    })
                                                    .child(render_addr_chip(
                                                        ws_num_label,
                                                        cx.theme().blue,
                                                        cx.theme().mono_font_family.clone(),
                                                    )),
                                            ),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.session_context_menu = None;
                                        this.select_pane(target_sid.clone(), cx);
                                        window.focus(&this.term_focus_handle, cx);
                                    })),
                            )
                            .when(selected, |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top(px(4.0))
                                        .bottom(px(4.0))
                                        .w(px(2.0))
                                        .rounded_full()
                                        .bg(cx.theme().list_active_border),
                                )
                            }),
                    );

                    session_list = session_list.child(session_block.children(deleg_rows));
                }
            }
        }

        let sidebar = v_flex()
            .w_64()
            .min_w_64()
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h(px(38.0))
                    .px_3()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::SidebarWorkspaces)),
                    )
                    .child(
                        Button::new("sidebar-add-machine")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip(t(loc, TextKey::AddWorkspace))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_add_machine_modal(cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .gap_1()
                    .child(session_list),
            );

        // 2. Center Workbench: Terminal Tab Strip + Primary Session Stream + Optional Preview Split
        let stream_placeholder = t(loc, TextKey::WorkspaceNoneSelectedHint);

        // The center pane *is* the terminal: a real VT100 grid (`crate::term`) rendered with
        // colors/cursor and real-time keyboard capture — no separate bordered input box or
        // "Send" button; typing goes straight to the PTY like any native terminal emulator.
        let primary_pane: AnyElement = match self
            .selected_pane_id
            .clone()
            .and_then(|sid| self.terminal_buffers.get(&sid).map(|_| sid))
        {
            Some(sid) => {
                if self.zoomed_pane_id.as_deref() == Some(sid.as_str()) {
                    self.render_pane_terminal(&sid, true, cx).into_any_element()
                } else if let Some((ws_id, tab_num, rev, root)) = self.active_tab_layout_root(&sid)
                {
                    let has_multiple = matches!(root, tmate_domain::LayoutNode::Split { .. });
                    self.render_layout_node(
                        &ws_id,
                        tab_num,
                        rev,
                        &root,
                        &root,
                        Vec::new(),
                        has_multiple,
                        cx,
                    )
                } else {
                    self.render_pane_terminal(&sid, true, cx).into_any_element()
                }
            }
            None => v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .font_family(cx.theme().mono_font_family.clone())
                .child(
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(stream_placeholder),
                )
                .into_any_element(),
        };

        let preview_split = self.render_preview_split(cx);
        let is_dragging_split = self.active_split_drag.is_some();

        let center = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .bg(cx.theme().background)
            .when(is_dragging_split, |el| {
                el.on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                    if let Some(drag) = this.active_split_drag.as_mut() {
                        let delta_px = match drag.direction {
                            tmate_domain::SplitDirection::Row => {
                                f32::from(ev.position.x) - f32::from(drag.start_pos.x)
                            }
                            tmate_domain::SplitDirection::Column => {
                                f32::from(ev.position.y) - f32::from(drag.start_pos.y)
                            }
                        };
                        let delta_milli = ((delta_px / drag.container_extent_px.max(200.0))
                            * 1000.0)
                            .round() as i32;
                        let next_ratio = tmate_domain::clamp_ratio_milli(
                            (drag.start_ratio_milli as i32 + delta_milli).clamp(0, 1000) as u16,
                        );
                        if next_ratio != drag.current_ratio_milli {
                            drag.current_ratio_milli = next_ratio;
                            let mut preview_root = drag.base_root.clone();
                            preview_root.update_ratio_at_path(&drag.path, next_ratio);
                            this.pending_split_wait_pane_id = None;
                            this.pending_split_root =
                                Some((drag.workspace_id.clone(), drag.tab_num, preview_root));
                            cx.notify();
                        }
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        if let Some(drag) = this.active_split_drag.take() {
                            if drag.current_ratio_milli != drag.start_ratio_milli {
                                let mut final_root = drag.base_root;
                                final_root
                                    .update_ratio_at_path(&drag.path, drag.current_ratio_milli);
                                this.commit_tab_layout(
                                    drag.workspace_id,
                                    drag.tab_num,
                                    final_root,
                                    drag.expected_revision,
                                    cx,
                                );
                            } else {
                                this.pending_split_root = None;
                                cx.notify();
                            }
                        }
                    }),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .items_stretch()
                    .overflow_hidden()
                    .child(primary_pane)
                    .children(preview_split),
            );

        // 3. Right Unified Workspace Inspector (`Files` / `Changes` / `Env`) — collapsed by default,
        // toggled via the `btn-toggle-inspector` button in the unified title bar.
        let right_panel = self
            .right_panel_open
            .then(|| self.render_right_inspector(cx).into_any_element());

        h_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(sidebar)
            .child(center)
            .children(right_panel)
    }

    /// Clickable Workspace hint left of `wN`: a filled warning dot + "Needs You" for approvals, or
    /// a hollow accent ring for unread completions (never the same filled dot as a dispatch or
    /// report hint). Clicking cycles through this Workspace's matching panes only; it stops the
    /// mouse-down so the row's own select action never fires.
    fn render_workspace_attention_hint(
        &self,
        row_idx: usize,
        kind: crate::views::agent_activity::AttentionKind,
        count: usize,
        ws_key: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::views::agent_activity::AttentionKind;
        let loc = self.locale;
        let color = row_mark_color(crate::views::agent_activity::attention_row_mark(kind).1, cx);
        let (marker, label, tip_key) = match kind {
            AttentionKind::Approval => {
                let base = t(loc, TextKey::NeedsYouJump);
                (
                    div().flex_shrink_0().size(px(6.0)).rounded_full().bg(color),
                    Some(if count > 1 {
                        format!("{base} {count}")
                    } else {
                        base.to_string()
                    }),
                    TextKey::SidebarApprovalHintTooltip,
                )
            }
            AttentionKind::Unread => (
                div()
                    .flex_shrink_0()
                    .size(px(8.0))
                    .rounded_full()
                    .border_1()
                    .border_color(color),
                (count > 1).then(|| count.to_string()),
                TextKey::SidebarUnreadHintTooltip,
            ),
        };
        let tip: SharedString = t(loc, tip_key).replace("{n}", &count.to_string()).into();
        // A fixed 18px hit target (not just the 8px ring) so a slightly-off click still jumps
        // to the pane instead of falling through to the row; it fits the row's fixed height.
        h_flex()
            .id(("ws-attn-hint", row_idx))
            .flex_shrink_0()
            .h(px(18.0))
            .min_w(px(18.0))
            .px(px(5.0))
            .justify_center()
            .items_center()
            .gap(px(3.0))
            .rounded(px(4.0))
            .hover(|s| s.bg(color.opacity(0.18)))
            .child(marker)
            .when_some(label, |el, lbl| {
                el.child(div().text_size(px(10.0)).text_color(color).child(lbl))
            })
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    let panes: Vec<(&tmate_domain::PaneRecord, bool)> = this
                        .snapshot
                        .sessions
                        .iter()
                        .filter(|s| {
                            s.workspace_key() == ws_key
                                && !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
                                && !Self::is_self_evolve_pane(s)
                        })
                        .map(|s| (s, this.pane_owner_online(s)))
                        .collect();
                    let needs_you = this.needs_you_pane_ids();
                    if let Some(sid) = crate::views::agent_activity::next_workspace_attention_pane(
                        &panes,
                        &needs_you,
                        this.selected_pane_id.as_deref(),
                    ) {
                        this.session_context_menu = None;
                        let focus = crate::views::pane_needs_you::attention_jump_focus(
                            needs_you.contains(&sid),
                            this.term_focus_handle.is_focused(window),
                        );
                        this.select_pane(sid, cx);
                        match focus {
                            crate::views::pane_needs_you::JumpFocus::Terminal => {
                                window.focus(&this.term_focus_handle, cx)
                            }
                            crate::views::pane_needs_you::JumpFocus::Release => window.blur(cx),
                            crate::views::pane_needs_you::JumpFocus::Keep => {}
                        }
                    }
                }),
            )
            .into_any_element()
    }

    fn active_tab_layout_root(
        &self,
        sid: &str,
    ) -> Option<(String, u32, Option<u64>, tmate_domain::LayoutNode)> {
        let pane = self.snapshot.sessions.iter().find(|s| s.id == sid)?;
        let ws_id = pane.workspace_id.clone();
        let tab_num = pane.tab_num;
        let live_ids = self.tab_live_pane_ids(sid);
        let (rev, reconciled) = Self::resolve_tab_layout_for_render(
            &self.snapshot.workspaces,
            self.pending_split_root.as_ref(),
            &ws_id,
            tab_num,
            &live_ids,
        )?;
        Some((ws_id, tab_num, rev, reconciled))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_layout_node(
        &self,
        workspace_id: &str,
        tab_num: u32,
        revision: Option<u64>,
        full_root: &tmate_domain::LayoutNode,
        node: &tmate_domain::LayoutNode,
        path: Vec<bool>,
        has_multiple: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            tmate_domain::LayoutNode::Leaf { pane_id } => {
                let is_focused = self.selected_pane_id.as_deref() == Some(pane_id.as_str());
                // All split leaves share one focus handle; only the selected one may own input.
                let term = self.render_pane_terminal(pane_id, !has_multiple || is_focused, cx);
                if !has_multiple {
                    return term.into_any_element();
                }
                let focus_pid = pane_id.clone();
                div()
                    .flex_1()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .border_1()
                    .border_color(if is_focused {
                        cx.theme().primary
                    } else {
                        cx.theme().border
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if this.selected_pane_id.as_deref() != Some(focus_pid.as_str()) {
                                this.select_pane(focus_pid.clone(), cx);
                            }
                            window.focus(&this.term_focus_handle, cx);
                        }),
                    )
                    .child(term)
                    .into_any_element()
            }
            tmate_domain::LayoutNode::Split {
                direction,
                ratio_milli,
                first,
                second,
            } => {
                let ratio_milli = tmate_domain::clamp_ratio_milli(*ratio_milli);
                let ratio = ratio_milli as f32 / 1000.0;
                let mut left_path = path.clone();
                left_path.push(false);
                let mut right_path = path.clone();
                right_path.push(true);

                let first_el = self.render_layout_node(
                    workspace_id,
                    tab_num,
                    revision,
                    full_root,
                    first,
                    left_path,
                    has_multiple,
                    cx,
                );
                let second_el = self.render_layout_node(
                    workspace_id,
                    tab_num,
                    revision,
                    full_root,
                    second,
                    right_path,
                    has_multiple,
                    cx,
                );

                let drag_ws_id = workspace_id.to_string();
                let drag_path = path.clone();
                let drag_dir = *direction;
                let drag_root = full_root.clone();
                let divider_id = SharedString::from(format!(
                    "split-divider-{workspace_id}-{tab_num}-{}",
                    path.iter()
                        .map(|b| if *b { '1' } else { '0' })
                        .collect::<String>()
                ));

                match direction {
                    tmate_domain::SplitDirection::Row => h_flex()
                        .flex_1()
                        .size_full()
                        .min_w_0()
                        .min_h_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .w(relative(ratio))
                                .h_full()
                                .min_w_0()
                                .min_h_0()
                                .overflow_hidden()
                                .child(first_el),
                        )
                        .child(
                            div()
                                .id(divider_id)
                                .w(px(4.0))
                                .h_full()
                                .flex_shrink_0()
                                .cursor_col_resize()
                                .bg(cx.theme().border)
                                .hover(|s| s.bg(cx.theme().primary))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        let vw = f32::from(window.viewport_size().width);
                                        let sidebar_w =
                                            256.0 + if this.right_panel_open { 280.0 } else { 0.0 };
                                        let extent = (vw - sidebar_w).max(320.0);
                                        this.active_split_drag = Some(crate::SplitDragState {
                                            workspace_id: drag_ws_id.clone(),
                                            tab_num,
                                            path: drag_path.clone(),
                                            direction: drag_dir,
                                            start_pos: ev.position,
                                            start_ratio_milli: ratio_milli,
                                            current_ratio_milli: ratio_milli,
                                            container_extent_px: extent,
                                            base_root: drag_root.clone(),
                                            expected_revision: revision,
                                        });
                                        cx.notify();
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .h_full()
                                .min_w_0()
                                .min_h_0()
                                .overflow_hidden()
                                .child(second_el),
                        )
                        .into_any_element(),
                    tmate_domain::SplitDirection::Column => v_flex()
                        .flex_1()
                        .size_full()
                        .min_w_0()
                        .min_h_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .h(relative(ratio))
                                .w_full()
                                .min_w_0()
                                .min_h_0()
                                .overflow_hidden()
                                .child(first_el),
                        )
                        .child(
                            div()
                                .id(divider_id)
                                .h(px(4.0))
                                .w_full()
                                .flex_shrink_0()
                                .cursor_row_resize()
                                .bg(cx.theme().border)
                                .hover(|s| s.bg(cx.theme().primary))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        let vh = f32::from(window.viewport_size().height);
                                        let extent = (vh - 64.0).max(240.0);
                                        this.active_split_drag = Some(crate::SplitDragState {
                                            workspace_id: drag_ws_id.clone(),
                                            tab_num,
                                            path: drag_path.clone(),
                                            direction: drag_dir,
                                            start_pos: ev.position,
                                            start_ratio_milli: ratio_milli,
                                            current_ratio_milli: ratio_milli,
                                            container_extent_px: extent,
                                            base_root: drag_root.clone(),
                                            expected_revision: revision,
                                        });
                                        cx.notify();
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .w_full()
                                .min_w_0()
                                .min_h_0()
                                .overflow_hidden()
                                .child(second_el),
                        )
                        .into_any_element(),
                }
            }
        }
    }

    fn render_preview_split(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let loc = self.locale;
        let preview = self.preview.as_ref()?;

        let (title, body_el): (String, AnyElement) = match preview {
            PreviewContent::Markdown { path, content, .. } => {
                let view_id = SharedString::from(format!("preview-md-{path}"));
                (
                    format!("Markdown · {path}"),
                    div()
                        .flex_1()
                        .w_full()
                        .min_w_0()
                        .min_h_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .id("preview-md-scroll")
                                .size_full()
                                .p_3()
                                .pr_4()
                                .overflow_x_hidden()
                                .overflow_y_scrollbar()
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .child(TextView::markdown(view_id, content.clone())),
                                ),
                        )
                        .into_any_element(),
                )
            }
            PreviewContent::Html { path, content, .. } => {
                let view_id = SharedString::from(format!("preview-html-{path}"));
                (
                    format!("HTML · {path}"),
                    div()
                        .flex_1()
                        .w_full()
                        .min_w_0()
                        .min_h_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .id("preview-html-scroll")
                                .size_full()
                                .p_3()
                                .pr_4()
                                .overflow_x_hidden()
                                .overflow_y_scrollbar()
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .child(TextView::html(view_id, content.clone())),
                                ),
                        )
                        .into_any_element(),
                )
            }
            PreviewContent::Code {
                path,
                content,
                truncated,
            } => {
                let mut lines_col = v_flex().gap_0p5();
                for (i, line) in content.lines().take(500).enumerate() {
                    lines_col = lines_col.child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .w_8()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{:>4}", i + 1)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .whitespace_nowrap()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().foreground)
                                    .child(line.to_string()),
                            ),
                    );
                }
                if *truncated {
                    lines_col = lines_col.child(
                        div()
                            .pt_2()
                            .text_xs()
                            .text_color(cx.theme().yellow)
                            .child(t(loc, TextKey::PreviewTruncatedNotice)),
                    );
                }
                (
                    format!("File · {path}"),
                    div()
                        .flex_1()
                        .w_full()
                        .min_w_0()
                        .min_h_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .id("preview-code-scroll")
                                .size_full()
                                .p_3()
                                .overflow_scrollbar()
                                .child(lines_col),
                        )
                        .into_any_element(),
                )
            }
            PreviewContent::Diff {
                repo,
                path,
                diff_text,
            } => {
                let mut diff_col = v_flex().gap_0p5();
                for line in diff_text.lines().take(500) {
                    let color = if line.starts_with('+') && !line.starts_with("+++") {
                        cx.theme().green
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        cx.theme().red
                    } else if line.starts_with("@@") {
                        cx.theme().accent_foreground
                    } else {
                        cx.theme().foreground
                    };
                    diff_col = diff_col.child(
                        div()
                            .text_xs()
                            .whitespace_nowrap()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(color)
                            .child(line.to_string()),
                    );
                }

                let repo_clone = repo.clone();
                let path_clone = path.clone();

                (
                    format!("Diff · {repo}/{path}"),
                    v_flex()
                        .flex_1()
                        .w_full()
                        .min_w_0()
                        .min_h_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_1()
                                .w_full()
                                .min_w_0()
                                .min_h_0()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .id("preview-diff-scroll")
                                        .size_full()
                                        .p_3()
                                        .overflow_scrollbar()
                                        .child(diff_col),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .p_2()
                                .gap_1()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&self.diff_comment_input).xsmall()),
                                )
                                .child(
                                    row_action_button("diff-comment-send")
                                        .primary()
                                        .label(t(loc, TextKey::SendReviewNote))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.send_diff_comment(
                                                &repo_clone,
                                                &path_clone,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                        .into_any_element(),
                )
            }
        };

        Some(
            v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .border_l_1()
                .border_color(cx.theme().border)
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .justify_between()
                        .items_center()
                        .bg(cx.theme().secondary)
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_semibold()
                                .truncate()
                                .child(title),
                        )
                        .child(
                            Button::new("preview-close")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip(t(loc, TextKey::ActionClose))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.preview = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(body_el)
                .into_any_element(),
        )
    }

    fn render_right_inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let changes_count = self.workspace_diffs.len();
        let changes_label = if changes_count > 0 {
            format!("{} ({changes_count})", t(loc, TextKey::TabChanges))
        } else {
            t(loc, TextKey::TabChanges).to_string()
        };

        let active_preview_path = match &self.preview {
            Some(
                PreviewContent::Markdown { path, .. }
                | PreviewContent::Html { path, .. }
                | PreviewContent::Code { path, .. },
            ) => Some(path.as_str()),
            _ => None,
        };

        let body = match self.right_tab {
            RightInspectorTab::Files => {
                let filter_query = self.files_filter_input.read(cx).value().to_string();
                let filter_active = !filter_query.trim().is_empty();

                let filter_bar = h_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.files_filter_input).xsmall()),
                    )
                    .when(filter_active, |el| {
                        el.child(
                            Button::new("ws-files-filter-clear")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.files_filter_input.update(cx, |inp, cx| {
                                        inp.set_value(String::new(), window, cx);
                                    });
                                    cx.notify();
                                })),
                        )
                    });

                // Only show breadcrumb bar when inside a subdirectory (no lone `/` at root, no `//`).
                let crumbs = if self.current_files_dir.is_empty() {
                    None
                } else {
                    let mut bar = h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_0p5()
                        .px_1()
                        .py_0p5()
                        .bg(cx.theme().secondary)
                        .rounded(cx.theme().radius)
                        .child(
                            Button::new("ws-crumb-root")
                                .ghost()
                                .xsmall()
                                .label("~")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.enter_workspace_dir_clearing_filter(
                                        String::new(),
                                        window,
                                        cx,
                                    );
                                })),
                        );
                    let mut accum = String::new();
                    for (seg_idx, seg) in self.current_files_dir.split('/').enumerate() {
                        if !accum.is_empty() {
                            accum.push('/');
                        }
                        accum.push_str(seg);
                        let target_dir = accum.clone();
                        let is_last = target_dir == self.current_files_dir;
                        bar = bar
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("/"),
                            )
                            .child(
                                Button::new(("ws-crumb", seg_idx))
                                    .ghost()
                                    .xsmall()
                                    .selected(is_last)
                                    .label(seg.to_string())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.enter_workspace_dir_clearing_filter(
                                            target_dir.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            );
                    }
                    Some(bar)
                };

                let mut list = v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .pr_3()
                    .gap_0p5()
                    .overflow_y_scrollbar();

                if !self.current_files_dir.is_empty() && !filter_active {
                    list = list.child(
                        Button::new("ws-dir-up")
                            .ghost()
                            .xsmall()
                            .w_full()
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap_1p5()
                                    .child(Icon::new(IconName::ArrowLeft).xsmall())
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(".."),
                                    ),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.navigate_workspace_dir_up(window, cx);
                            })),
                    );
                }

                let visible_entries = self.filtered_workspace_files(cx);
                if self.workspace_files.is_empty() {
                    list = list.child(
                        div()
                            .p_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::EmptyNoFiles)),
                    );
                } else if visible_entries.is_empty() {
                    list = list.child(
                        div()
                            .p_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::EmptyNoMatchingFiles)),
                    );
                } else {
                    for (idx, entry) in visible_entries.into_iter().enumerate() {
                        let display_name = entry
                            .relative_path
                            .rsplit('/')
                            .next()
                            .unwrap_or(&entry.relative_path)
                            .to_string();
                        let is_top_match = filter_active && idx == 0;

                        if entry.is_dir {
                            let target_dir = entry.relative_path.clone();
                            list = list.child(
                                Button::new(("ws-dir", idx))
                                    .ghost()
                                    .xsmall()
                                    .w_full()
                                    .selected(is_top_match)
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .items_center()
                                            .justify_between()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(Icon::new(IconName::Folder).xsmall())
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .truncate()
                                                            .child(display_name),
                                                    ),
                                            )
                                            .child(
                                                Icon::new(IconName::ChevronRight)
                                                    .xsmall()
                                                    .text_color(cx.theme().muted_foreground),
                                            ),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.enter_workspace_dir_clearing_filter(
                                            target_dir.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            );
                        } else {
                            let rel = entry.relative_path.clone();
                            let is_open = active_preview_path == Some(entry.relative_path.as_str());
                            list = list.child(
                                Button::new(("ws-file", idx))
                                    .ghost()
                                    .xsmall()
                                    .w_full()
                                    .selected(is_open || is_top_match)
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .items_center()
                                            .gap_1p5()
                                            .child(Icon::new(IconName::FileText).xsmall())
                                            .child(div().text_xs().truncate().child(display_name)),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_workspace_file_preview(rel.clone(), cx);
                                    })),
                            );
                        }
                    }
                }

                v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .gap_1p5()
                    .overflow_hidden()
                    .child(filter_bar)
                    .when_some(crumbs, |el, bar| el.child(bar))
                    .child(list)
                    .into_any_element()
            }
            RightInspectorTab::Changes => {
                let mut col = v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .pr_3()
                    .gap_1()
                    .overflow_y_scrollbar();
                if self.workspace_diffs.is_empty() {
                    col = col.child(
                        div()
                            .p_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::EmptyNoChanges)),
                    );
                } else {
                    let active_diff = match &self.preview {
                        Some(PreviewContent::Diff { repo, path, .. }) => {
                            Some((repo.as_str(), path.as_str()))
                        }
                        _ => None,
                    };
                    for (idx, diff) in self.workspace_diffs.iter().enumerate() {
                        let d = diff.clone();
                        let is_open =
                            active_diff == Some((diff.repo.as_str(), diff.relative_path.as_str()));
                        col = col.child(
                            Button::new(("ws-diff", idx))
                                .ghost()
                                .xsmall()
                                .w_full()
                                .selected(is_open)
                                .child(h_flex().w_full().min_w_0().child(
                                    div().text_xs().truncate().child(format!(
                                        "[{}] {}/{}",
                                        diff.status, diff.repo, diff.relative_path
                                    )),
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.preview = Some(PreviewContent::Diff {
                                        repo: d.repo.clone(),
                                        path: d.relative_path.clone(),
                                        diff_text: d.diff_text.clone(),
                                    });
                                    cx.notify();
                                })),
                        );
                    }
                }
                col.into_any_element()
            }
        };

        let is_files = self.right_tab == RightInspectorTab::Files;
        let is_changes = self.right_tab == RightInspectorTab::Changes;

        v_flex()
            .w_72()
            .min_w_72()
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(cx.theme().sidebar)
            .border_l_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h(px(38.0))
                    .pr_2()
                    .justify_between()
                    .items_center()
                    .bg(cx.theme().tab_bar)
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .h_full()
                            .items_center()
                            .child(
                                h_flex()
                                    .id("rp-files")
                                    .h_full()
                                    .px_3()
                                    .items_center()
                                    .text_xs()
                                    .border_b_2()
                                    .when(is_files, |el| {
                                        el.bg(cx.theme().sidebar)
                                            .border_color(cx.theme().primary)
                                            .text_color(cx.theme().foreground)
                                            .font_semibold()
                                    })
                                    .when(!is_files, |el| {
                                        el.border_color(gpui::transparent_black())
                                            .text_color(cx.theme().muted_foreground)
                                            .hover(|s| {
                                                s.bg(cx.theme().secondary)
                                                    .text_color(cx.theme().foreground)
                                            })
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            if this.right_tab != RightInspectorTab::Files {
                                                this.right_tab = RightInspectorTab::Files;
                                                this.preview = None;
                                                this.current_files_dir.clear();
                                                this.files_filter_input.update(cx, |inp, cx| {
                                                    if !inp.value().is_empty() {
                                                        inp.set_value(String::new(), window, cx);
                                                    }
                                                });
                                            }
                                            this.refresh_workspace_inspector(cx);
                                            cx.notify();
                                        }),
                                    )
                                    .child(t(loc, TextKey::TabFiles)),
                            )
                            .child(
                                h_flex()
                                    .id("rp-changes")
                                    .h_full()
                                    .px_3()
                                    .items_center()
                                    .text_xs()
                                    .border_b_2()
                                    .when(is_changes, |el| {
                                        el.bg(cx.theme().sidebar)
                                            .border_color(cx.theme().primary)
                                            .text_color(cx.theme().foreground)
                                            .font_semibold()
                                    })
                                    .when(!is_changes, |el| {
                                        el.border_color(gpui::transparent_black())
                                            .text_color(cx.theme().muted_foreground)
                                            .hover(|s| {
                                                s.bg(cx.theme().secondary)
                                                    .text_color(cx.theme().foreground)
                                            })
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            if this.right_tab != RightInspectorTab::Changes {
                                                this.right_tab = RightInspectorTab::Changes;
                                                this.preview = None;
                                                this.current_files_dir.clear();
                                                this.files_filter_input.update(cx, |inp, cx| {
                                                    if !inp.value().is_empty() {
                                                        inp.set_value(String::new(), window, cx);
                                                    }
                                                });
                                            }
                                            this.refresh_workspace_inspector(cx);
                                            cx.notify();
                                        }),
                                    )
                                    .child(changes_label),
                            ),
                    )
                    .child(
                        Button::new("rp-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip(t(loc, TextKey::ActionRefresh))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_workspace_inspector(cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .p_2()
                    .gap_2()
                    .overflow_hidden()
                    .child(body),
            )
    }
}

pub(crate) fn format_workspace_row_tooltip(
    is_name_locked: bool,
    root_path: &str,
    loc: tmate_i18n::Locale,
) -> String {
    let trimmed = root_path.trim();
    if is_name_locked {
        if trimmed.is_empty() {
            t(loc, TextKey::WorkspaceNameLockedTooltip).to_string()
        } else {
            format!(
                "{} · {trimmed}",
                t(loc, TextKey::WorkspaceNameLockedTooltip)
            )
        }
    } else {
        trimmed.to_string()
    }
}

/// Single source of a Workspace's `wN` for sidebar order/label and the Quick Switcher: the owner's
/// authoritative `WorkspaceRecord.workspace_num` when non-zero, else the smallest non-zero number
/// mirrored on its visible panes (which may lag or go stale after a pane closes).
pub(crate) fn resolve_workspace_num(
    owner_num: u32,
    pane_nums: impl IntoIterator<Item = u32>,
) -> Option<u32> {
    Some(owner_num)
        .filter(|n| *n > 0)
        .or_else(|| pane_nums.into_iter().filter(|n| *n > 0).min())
}

/// Display label for [`resolve_workspace_num`]; unnumbered (legacy) Workspaces show `w1`, matching
/// `PaneRecord::workspace_label`.
pub(crate) fn workspace_num_label(num: Option<u32>) -> String {
    format!("w{}", num.unwrap_or(1).max(1))
}

/// Full `server/wN/tY/pZ` address searched in the Quick Switcher, built from the resolved `wN`
/// ([`resolve_workspace_num`]) so it never disagrees with the labels and order.
pub(crate) fn quick_switcher_pane_full_addr(
    sess: &tmate_domain::PaneRecord,
    ws_num: Option<u32>,
) -> String {
    tmate_domain::TargetAddr::pane(
        sess.server_id.clone(),
        ws_num.unwrap_or(1).max(1),
        sess.tab_num.max(1),
        sess.pane_num.max(1),
    )
    .to_string()
}

/// Fuzzy-searchable text of a Quick Switcher pane row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn quick_switcher_pane_search_text(
    ws_name: &str,
    tab_title: &str,
    srv_label: &str,
    server_id: &str,
    addr: &str,
    short_addr: &str,
    live_cwd: &str,
    agent: Option<&str>,
) -> String {
    format!(
        "{ws_name} {tab_title} {srv_label} {server_id} {addr} {short_addr} {live_cwd} {}",
        agent.unwrap_or("")
    )
}

/// Sidebar Workspace rows under one Server, keyed by `workspace_id`.
///
/// Rows are ordered by the owner-assigned `wN` (held for the Workspace's lifetime), then by the
/// stable `ws-*` id, so the list never reorders on rename, `cd`, activity changes, pane close, or
/// Mesh snapshot arrival order. Panes inside a row stay oldest-first with an id tie-break.
///
/// `owner_num` returns the owner's authoritative `WorkspaceRecord.workspace_num` for a
/// `workspace_id` (0 when the record has not arrived yet); pane mirrors are only a fallback.
pub(crate) fn group_sidebar_workspaces<'a>(
    panes: impl IntoIterator<Item = (usize, &'a tmate_domain::PaneRecord)>,
    owner_num: impl Fn(&str) -> u32,
) -> Vec<(String, Vec<(usize, &'a tmate_domain::PaneRecord)>)> {
    let mut grouped: Vec<(String, Vec<(usize, &tmate_domain::PaneRecord)>)> = Vec::new();
    for (idx, sess) in panes {
        let gid = sess.workspace_key();
        if let Some((_, list)) = grouped.iter_mut().find(|(k, _)| k == gid) {
            list.push((idx, sess));
        } else {
            grouped.push((gid.to_string(), vec![(idx, sess)]));
        }
    }
    for (_, tabs) in &mut grouped {
        tabs.sort_by(|(_, a), (_, b)| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
    }
    // Unnumbered (legacy) Workspaces go last.
    let num_of = |gid: &str, tabs: &[(usize, &tmate_domain::PaneRecord)]| {
        resolve_workspace_num(owner_num(gid), tabs.iter().map(|(_, s)| s.workspace_num))
            .unwrap_or(u32::MAX)
    };
    let mut keyed: Vec<_> = grouped
        .into_iter()
        .map(|(gid, tabs)| (num_of(&gid, &tabs), gid, tabs))
        .collect();
    keyed.sort_by(|(a_num, a_id, _), (b_num, b_id, _)| {
        a_num.cmp(b_num).then_with(|| a_id.cmp(b_id))
    });
    keyed
        .into_iter()
        .map(|(_, gid, tabs)| (gid, tabs))
        .collect()
}

impl TmateApp {
    /// Delegation tree rows under one Workspace row (`docs/design/DELEGATION.md` §7): children
    /// nest under a same-Workspace parent; a child whose parent lives in another Workspace or
    /// Server stays here with a `↳` mark that jumps to the parent. Empty for ordinary Workspaces.
    fn render_delegation_rows(
        &self,
        ws_panes: &[&tmate_domain::PaneRecord],
        live: &[&tmate_domain::PaneRecord],
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        use crate::views::delegation::{
            self as dg, BlockedReason, ChildTaskState, ParentLink, RowKind,
        };
        let loc = self.locale;
        let mono = cx.theme().mono_font_family.clone();
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let hover_bg = cx.theme().secondary;
        dg::workspace_delegation_rows(ws_panes, live)
            .into_iter()
            .map(|row| {
                let pane = row.pane;
                let key = pane.id.clone();
                let online = self.pane_owner_online(pane);
                let launch = pane
                    .spawn
                    .as_deref()
                    .and_then(|s| s.launch_dispatch_id.as_deref())
                    .and_then(|id| self.dispatches.iter().find(|d| d.id == id));
                let state = match &row.kind {
                    RowKind::Parent => None,
                    RowKind::Child(_) => Some(dg::child_task_state(pane, online, launch)),
                };
                let title = dg::child_row_title(pane, || self.pane_display_title(pane));
                let selected = self.selected_pane_id.as_deref() == Some(pane.id.as_str());
                let tab_label = if pane.pane_num > 1 {
                    format!("t{}/p{}", pane.tab_num, pane.pane_num)
                } else {
                    format!("t{}", pane.tab_num)
                };
                let row_tip: SharedString =
                    format!("{title} · {}", self.pane_tab_addr_label(pane)).into();
                let blocked_text = match &state {
                    Some(ChildTaskState::Blocked(reason)) => Some(match reason {
                        BlockedReason::Approval(Some(tool)) => {
                            format!("{} · {tool}", t(loc, TextKey::AgentWaitingApproval))
                        }
                        BlockedReason::Approval(None) => {
                            t(loc, TextKey::AgentWaitingApproval).to_string()
                        }
                        BlockedReason::Credential => {
                            t(loc, TextKey::PaneStatusWaitingCredential).to_string()
                        }
                        BlockedReason::Other(raw) => raw.clone(),
                    }),
                    _ => None,
                };

                // Status mark: the blocked reason is spelled out on its own line, so the dot
                // carries no tooltip there (single representation).
                let dot = |color: Hsla, ring: bool, tip: Option<SharedString>| {
                    let el = div()
                        .id(SharedString::from(format!("deleg-state-{key}")))
                        .flex_shrink_0()
                        .size(px(10.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().size(px(6.0)).rounded_full().map(|d| {
                            if ring {
                                d.border_1().border_color(color)
                            } else {
                                d.bg(color)
                            }
                        }));
                    match tip {
                        Some(tip) => el
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                    .build(window, cx)
                            })
                            .into_any_element(),
                        None => el.into_any_element(),
                    }
                };
                let label = |k: TextKey| -> Option<SharedString> { Some(t(loc, k).into()) };
                let mark: AnyElement = match &state {
                    Some(ChildTaskState::Working) => render_agent_working_glyph(
                        SharedString::from(format!("deleg-working-{key}")),
                        cx.theme().info,
                        loc,
                    ),
                    Some(ChildTaskState::Queued) => {
                        dot(muted, true, label(TextKey::TeamDispatchQueued))
                    }
                    Some(ChildTaskState::Blocked(_)) => dot(cx.theme().warning, false, None),
                    Some(ChildTaskState::Done) => {
                        dot(cx.theme().success, false, label(TextKey::TeamDispatchDone))
                    }
                    Some(ChildTaskState::Failed) => {
                        dot(cx.theme().danger, false, label(TextKey::TeamDispatchFailed))
                    }
                    Some(ChildTaskState::Cancelled) => {
                        dot(muted, false, label(TextKey::TeamDispatchCancelled))
                    }
                    Some(ChildTaskState::Idle) | None => {
                        div().flex_shrink_0().size(px(10.0)).into_any_element()
                    }
                };

                let parent_mark = match &row.kind {
                    RowKind::Child(ParentLink::Elsewhere(parent_id)) => {
                        let parent_addr = live
                            .iter()
                            .find(|p| &p.id == parent_id)
                            .map(|p| self.pane_tab_addr_label(p))
                            .unwrap_or_default();
                        let tip: SharedString =
                            format!("{} {parent_addr}", t(loc, TextKey::DelegationParentTooltip))
                                .into();
                        let parent_id = parent_id.clone();
                        Some(
                            div()
                                .id(SharedString::from(format!("deleg-parent-{key}")))
                                .flex_shrink_0()
                                .px(px(2.0))
                                .text_size(px(11.0))
                                .text_color(muted)
                                .hover(|s| s.text_color(fg))
                                .child("↳")
                                .tooltip(move |window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                        .build(window, cx)
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.session_context_menu = None;
                                        this.select_pane(parent_id.clone(), cx);
                                        window.focus(&this.term_focus_handle, cx);
                                    }),
                                ),
                        )
                    }
                    _ => None,
                };

                let jump_id = pane.id.clone();
                v_flex()
                    .id(SharedString::from(format!("deleg-row-{key}")))
                    .w_full()
                    .pl(px(10.0 + 12.0 * f32::from(row.level)))
                    .pr_2()
                    .py(px(2.0))
                    .rounded(cx.theme().radius)
                    .hover(|s| s.bg(hover_bg))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(row_tip.clone())
                            .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.session_context_menu = None;
                        this.select_pane(jump_id.clone(), cx);
                        window.focus(&this.term_focus_handle, cx);
                    }))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(mark)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .truncate()
                                    .text_color(if selected { fg } else { muted })
                                    .when(selected, |d| d.font_medium())
                                    .child(title),
                            )
                            .children(parent_mark)
                            .child(render_addr_chip(tab_label, cx.theme().blue, mono.clone())),
                    )
                    .when_some(blocked_text, |el, txt| {
                        el.child(
                            div()
                                .pl(px(16.0))
                                .text_size(px(10.0))
                                .text_color(cx.theme().warning)
                                .truncate()
                                .child(txt),
                        )
                    })
                    .into_any_element()
            })
            .collect()
    }
}

/// Theme token for a Workspace row status mark (see `agent_activity::RowMarkTone`).
fn row_mark_color(tone: crate::views::agent_activity::RowMarkTone, cx: &App) -> Hsla {
    use crate::views::agent_activity::RowMarkTone;
    match tone {
        RowMarkTone::Primary => cx.theme().primary,
        RowMarkTone::Info => cx.theme().info,
        RowMarkTone::Warning => cx.theme().warning,
        RowMarkTone::Danger => cx.theme().danger,
    }
}

#[cfg(test)]
mod tests {
    use super::group_sidebar_workspaces;
    use tmate_domain::{PaneRecord, PaneStatus};

    fn pane(id: &str, ws: &str, num: u32, created_secs: i64) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            workspace_id: ws.into(),
            workspace_num: num,
            created_at: chrono::DateTime::from_timestamp(created_secs, 0).unwrap(),
            ..Default::default()
        }
    }

    fn order(panes: &[PaneRecord]) -> Vec<String> {
        order_with(panes, &[])
    }

    fn order_with(panes: &[PaneRecord], owner: &[(&str, u32)]) -> Vec<String> {
        group_sidebar_workspaces(panes.iter().enumerate(), |gid| {
            owner
                .iter()
                .find(|(id, _)| *id == gid)
                .map_or(0, |(_, n)| *n)
        })
        .into_iter()
        .map(|(gid, _)| gid)
        .collect()
    }

    #[test]
    fn sidebar_workspace_order_is_stable_across_state_changes_and_snapshot_order() {
        let base = vec![
            pane("pane-a1", "ws-a", 1, 100),
            pane("pane-b1", "ws-b", 2, 50),
            pane("pane-b2", "ws-b", 2, 300),
            pane("pane-c1", "ws-c", 3, 200),
            pane("pane-d1", "ws-d", 3, 200),
        ];
        let want = vec!["ws-a", "ws-b", "ws-c", "ws-d"];
        assert_eq!(order(&base), want);

        // Mesh snapshots arriving in any order.
        let mut rev = base.clone();
        rev.reverse();
        assert_eq!(order(&rev), want);
        let mut rot = base.clone();
        rot.rotate_left(2);
        assert_eq!(order(&rot), want);

        // Rename / cd / activity / status changes never move a row.
        let mut changed = base.clone();
        changed[0].workspace_name = "zzz".into();
        changed[0].working_dir = "/elsewhere".into();
        changed[0].status = PaneStatus::Running;
        changed[2].updated_at = chrono::Utc::now();
        changed[3].status = PaneStatus::NeedsApproval;
        assert_eq!(order(&changed), want);

        // Closing the oldest pane of a Workspace keeps the Workspace in place.
        let closed: Vec<PaneRecord> = base.iter().filter(|p| p.id != "pane-b1").cloned().collect();
        assert_eq!(order(&closed), want);

        // A pane record lagging behind its Workspace number does not move the row.
        let mut lagging = base.clone();
        lagging[2].workspace_num = 0;
        assert_eq!(order(&lagging), want);
    }

    #[test]
    fn sidebar_workspace_order_prefers_owner_record_number_over_pane_mirrors() {
        let owner = [("ws-a", 1), ("ws-b", 2), ("ws-c", 3)];
        let base = vec![
            pane("pane-a1", "ws-a", 1, 100),
            pane("pane-a2", "ws-a", 0, 150),
            pane("pane-b1", "ws-b", 2, 50),
            pane("pane-c1", "ws-c", 3, 200),
        ];
        let want = vec!["ws-a", "ws-b", "ws-c"];
        assert_eq!(order_with(&base, &owner), want);

        // w1 closes the only pane carrying the right number; the remaining mirror is missing.
        let closed: Vec<PaneRecord> = base.iter().filter(|p| p.id != "pane-a1").cloned().collect();
        assert_eq!(order_with(&closed, &owner), want);
        // ...or stale (pointing past w2).
        let mut stale = closed.clone();
        stale[0].workspace_num = 9;
        assert_eq!(order_with(&stale, &owner), want);
        // Without the owner record the stale mirror would move w1 behind w2.
        assert_ne!(order(&stale), want);

        // Owner record not arrived yet (or 0): fall back to pane mirrors.
        assert_eq!(order_with(&base, &[("ws-a", 0)]), want);
    }

    /// Sidebar order, sidebar `wN` label and the Quick Switcher must share one `wN` source, so a
    /// stale pane mirror (e.g. `w9` left after `w1` closed its numbered pane) never shows or sorts
    /// differently in one place than another.
    #[test]
    fn workspace_num_is_consistent_across_sidebar_order_label_and_quick_switcher() {
        use super::{resolve_workspace_num, workspace_num_label};
        let owner = [("ws-a", 1), ("ws-b", 2)];
        let owner_num = |gid: &str| {
            owner
                .iter()
                .find(|(id, _)| *id == gid)
                .map_or(0, |(_, n)| *n)
        };
        // w1's numbered pane closed; the survivor mirrors a stale `w9`.
        let panes = [
            pane("pane-a2", "ws-a", 9, 150),
            pane("pane-b1", "ws-b", 2, 50),
        ];

        let grouped = group_sidebar_workspaces(panes.iter().enumerate(), owner_num);
        let sidebar: Vec<(String, String)> = grouped
            .iter()
            .map(|(gid, tabs)| {
                let label = workspace_num_label(resolve_workspace_num(
                    owner_num(gid),
                    tabs.iter().map(|(_, s)| s.workspace_num),
                ));
                (gid.clone(), label)
            })
            .collect();
        let want = vec![
            ("ws-a".to_string(), "w1".to_string()),
            ("ws-b".to_string(), "w2".to_string()),
        ];
        assert_eq!(sidebar, want);

        // Quick Switcher: per-pane lookup over all live panes of the same Workspace.
        let qs_num = |p: &PaneRecord| {
            resolve_workspace_num(
                owner_num(&p.workspace_id),
                panes
                    .iter()
                    .filter(|q| q.workspace_id == p.workspace_id)
                    .map(|q| q.workspace_num),
            )
        };
        let mut qs: Vec<&PaneRecord> = panes.iter().collect();
        qs.sort_by_key(|p| qs_num(p).unwrap_or(u32::MAX));
        let quick: Vec<(String, String)> = qs
            .iter()
            .map(|p| (p.workspace_id.clone(), workspace_num_label(qs_num(p))))
            .collect();
        assert_eq!(quick, want);

        // Owner record missing / 0: every place falls back to the same pane mirror.
        assert_eq!(resolve_workspace_num(0, [0, 9, 4]), Some(4));
        assert_eq!(resolve_workspace_num(0, [0]), None);
        assert_eq!(workspace_num_label(None), "w1");

        // Production call sites use the shared resolver, never the raw pane mirror.
        let src = include_str!("workspaces.rs");
        let prod = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(!prod.contains("first_tab.workspace_label()"));
        assert!(prod.contains("let ws_num_label = workspace_num_label(resolve_workspace_num("));
        let app = include_str!("../app/workspaces.rs");
        assert!(app.contains("crate::views::workspaces::resolve_workspace_num("));
        assert!(app.contains("&crate::views::workspaces::workspace_num_label(ws_num(sess)),"));
        assert!(!app.contains(".then_with(|| a.workspace_num.cmp(&b.workspace_num))"));
    }

    /// Quick Switcher full-address search uses the resolved `wN`: a pane whose mirror still says
    /// `w9` while its owner record says `w1` is found by `worker/w1/t1/p1` and never outranks the
    /// real `w9` for `worker/w9/t1/p1`.
    #[test]
    fn quick_switcher_full_address_search_uses_resolved_workspace_num() {
        use super::{quick_switcher_pane_full_addr, resolve_workspace_num};
        use crate::{QuickSwitcherAction, QuickSwitcherItem, QuickSwitcherKind};
        let mut stale = pane("pane-stale", "ws-a", 9, 100);
        let mut real = pane("pane-real", "ws-z", 9, 200);
        for p in [&mut stale, &mut real] {
            p.server_id = "worker".into();
            p.tab_num = 1;
            p.pane_num = 1;
        }
        let owner = [("ws-a", 1u32), ("ws-z", 9)];
        let owner_num = |gid: &str| {
            owner
                .iter()
                .find(|(id, _)| *id == gid)
                .map_or(0, |(_, n)| *n)
        };
        let item = |p: &PaneRecord| {
            let addr = quick_switcher_pane_full_addr(
                p,
                resolve_workspace_num(owner_num(&p.workspace_id), [p.workspace_num]),
            );
            QuickSwitcherItem {
                id: format!("qs-pane-{}", p.id),
                kind: QuickSwitcherKind::Pane,
                group_label: String::new(),
                is_active: false,
                agent_name: None,
                title: String::new(),
                meta: String::new(),
                right_label: String::new(),
                search_text: addr.clone(),
                exact_keys: vec![addr],
                action: QuickSwitcherAction::SelectSession(p.id.clone()),
            }
        };
        let top = |q: &str| {
            crate::rank_quick_switcher_items(q, vec![item(&stale), item(&real)])
                .first()
                .map(|i| i.id.clone())
        };
        assert_eq!(item(&stale).search_text, "worker/w1/t1/p1");
        assert_eq!(
            top("worker/w1/t1/p1").as_deref(),
            Some("qs-pane-pane-stale")
        );
        assert_eq!(top("worker/w9/t1/p1").as_deref(), Some("qs-pane-pane-real"));

        let app = include_str!("../app/workspaces.rs");
        assert!(app.contains(
            "crate::views::workspaces::quick_switcher_pane_full_addr(sess, ws_num(sess));"
        ));
        assert!(!app.contains("let addr = sess.addr().to_string();"));
    }

    /// An exact full (or short) address beats a closer-looking fuzzy subsequence: with the real
    /// `worker/w9/t1/p1` next to `worker/w19/t1/p1` (pane mirror stuck at 8), `Enter` on the exact
    /// address must land on `w9`. Uses the production row text.
    #[test]
    fn quick_switcher_exact_address_outranks_fuzzy_subsequence() {
        use super::{
            quick_switcher_pane_full_addr, quick_switcher_pane_search_text, resolve_workspace_num,
            workspace_num_label,
        };
        use crate::{QuickSwitcherAction, QuickSwitcherItem, QuickSwitcherKind};
        let mut w19 = pane("pane-w19", "ws-19", 8, 100);
        let mut w9 = pane("pane-w9", "ws-9", 9, 200);
        for p in [&mut w19, &mut w9] {
            p.server_id = "worker".into();
            p.tab_num = 1;
            p.pane_num = 1;
        }
        let owner = [("ws-19", 19u32), ("ws-9", 9)];
        let owner_num = |gid: &str| {
            owner
                .iter()
                .find(|(id, _)| *id == gid)
                .map_or(0, |(_, n)| *n)
        };
        let item = |p: &PaneRecord| {
            let num = resolve_workspace_num(owner_num(&p.workspace_id), [p.workspace_num]);
            let addr = quick_switcher_pane_full_addr(p, num);
            let (title, short_addr) = crate::format_quick_switcher_pane_labels(
                "teammate",
                None,
                "",
                &workspace_num_label(num),
                &p.tab_label(),
            );
            QuickSwitcherItem {
                id: p.id.clone(),
                kind: QuickSwitcherKind::Pane,
                group_label: "worker".into(),
                is_active: false,
                agent_name: None,
                title,
                meta: "~/code/teammate".into(),
                right_label: short_addr.clone(),
                search_text: quick_switcher_pane_search_text(
                    "teammate",
                    "",
                    "worker",
                    &p.server_id,
                    &addr,
                    &short_addr,
                    "/home/me/code/teammate",
                    None,
                ),
                exact_keys: vec![addr, short_addr],
                action: QuickSwitcherAction::SelectSession(p.id.clone()),
            }
        };
        // The fuzzy score alone prefers the wrong pane, which is what the exact tier fixes.
        let fuzzy =
            |p: &PaneRecord| crate::fuzzy_match_score("worker/w9/t1/p1", &item(p).search_text);
        assert!(fuzzy(&w19) > fuzzy(&w9));

        let top = |q: &str| {
            crate::rank_quick_switcher_items(q, vec![item(&w19), item(&w9)])
                .first()
                .map(|i| i.id.clone())
        };
        assert_eq!(top("worker/w9/t1/p1").as_deref(), Some("pane-w9"));
        assert_eq!(top("WORKER/W9/T1/P1").as_deref(), Some("pane-w9"));
        assert_eq!(top("w9/t1").as_deref(), Some("pane-w9"));
        assert_eq!(top("worker/w19/t1/p1").as_deref(), Some("pane-w19"));

        let app = include_str!("../app/workspaces.rs");
        assert!(app.contains("crate::views::workspaces::quick_switcher_pane_search_text("));
        assert!(app.contains("exact_keys: vec![addr, short_addr],"));
    }

    #[test]
    fn sidebar_workspace_first_pane_is_deterministic_on_equal_created_at() {
        let a = pane("pane-y", "ws-a", 1, 100);
        let b = pane("pane-x", "ws-a", 1, 100);
        for panes in [vec![a.clone(), b.clone()], vec![b, a]] {
            let grouped = group_sidebar_workspaces(panes.iter().enumerate(), |_| 0);
            assert_eq!(grouped[0].1[0].1.id, "pane-x");
        }
    }

    /// Regression guard: split leaves share `term_focus_handle`, so only the selected leaf may
    /// own keyboard/IME input; otherwise the last-painted pane steals it.
    #[test]
    fn split_leaf_input_target_follows_selected_pane() {
        let src = include_str!("workspaces.rs");
        assert!(
            src.contains("self.render_pane_terminal(pane_id, !has_multiple || is_focused, cx)")
        );
    }

    /// Regression guard: in a split Tab, `Ctrl+Shift+F` used to render the search bar (sharing one
    /// input entity and fixed element IDs) in every pane — duplicate IDs panic in debug builds.
    #[test]
    fn split_terminal_search_bar_renders_in_exactly_one_pane() {
        use crate::TmateApp;
        let split = ["pane-a", "pane-b", "pane-c"];
        let shown = |bound: Option<&str>, active: Option<&str>| -> Vec<&str> {
            split
                .iter()
                .copied()
                .filter(|sid| TmateApp::terminal_search_target(bound, active) == Some(*sid))
                .collect()
        };
        // Opened on the focused pane: exactly one bar, on that pane.
        assert_eq!(shown(Some("pane-b"), Some("pane-b")), vec!["pane-b"]);
        // Focus moved to another split pane: no stale bar anywhere.
        assert!(shown(Some("pane-b"), Some("pane-a")).is_empty());
        // Bound pane closed, another pane now active: nothing shown.
        assert!(shown(Some("pane-gone"), Some("pane-a")).is_empty());
        // Closed / never opened.
        assert!(shown(None, Some("pane-a")).is_empty());
        assert!(shown(None, None).is_empty());

        let src = include_str!("workspaces.rs");
        let prod = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(prod.contains("let search_here = self.terminal_search_pane() == Some(sid);"));
        assert!(prod.contains("if search_here {"));
        for id in ["prev", "next", "close"] {
            assert!(prod.contains(&format!("format!(\"term-search-{id}-{{sid}}\")")));
            assert!(!prod.contains(&format!("Button::new(\"term-search-{id}\")")));
        }
    }

    /// Regression guard: leaving the terminal view (Team Chat, Settings, Debug, ...) must stale the
    /// hidden search, so its replies no longer scroll the old pane and `Esc` reaches that page.
    #[test]
    fn terminal_search_goes_stale_when_leaving_terminal_views() {
        use crate::{ActiveView, SelfImproveSubTab, TmateApp};
        let pane =
            |view, tab| TmateApp::terminal_view_pane(view, tab, Some("pane-a"), Some("pane-se"));
        let si = SelfImproveSubTab::SelfImprove;
        assert_eq!(pane(ActiveView::Sessions, si), Some("pane-a"));
        assert_eq!(pane(ActiveView::SelfImproveDebug, si), Some("pane-se"));
        assert_eq!(
            pane(ActiveView::SelfImproveDebug, SelfImproveSubTab::Debug),
            None
        );
        for view in [
            ActiveView::TeamChat,
            ActiveView::Bots,
            ActiveView::Servers,
            ActiveView::Settings,
        ] {
            let active = pane(view, si);
            assert_eq!(active, None, "{view:?}");
            assert_eq!(
                TmateApp::terminal_search_target(Some("pane-a"), active),
                None
            );
            assert!(TmateApp::terminal_search_binding_stale(
                Some("pane-a"),
                active,
                true
            ));
        }

        // Replies, `Esc`, and the render backstop all go through the view-aware pane rule.
        let panes = include_str!("../app/panes.rs");
        let active_fn = &panes[panes.find("fn active_terminal_pane_id(").unwrap()..];
        assert!(
            active_fn[..active_fn.find("\n    }\n").unwrap()].contains("Self::terminal_view_pane(")
        );
        assert!(panes.contains("this.terminal_search_pane(),"));
        let lib = include_str!("../lib.rs");
        assert!(lib.contains("} else if this.terminal_search_pane().is_some() {"));
        assert!(lib.contains(
            "self.reconcile_terminal_search();\n        self.sync_visible_panes_if_changed(cx);"
        ));
    }

    /// Every path that changes the selected/active pane or removes panes must funnel through
    /// `reconcile_terminal_search`, so the binding and matches never outlive their pane.
    #[test]
    fn terminal_search_binding_is_cleared_on_every_switch_and_close_entry() {
        use crate::TmateApp;
        let stale = TmateApp::terminal_search_binding_stale;
        // Split focus switch, Team Chat jump, workspace close or remote completion moving selection.
        assert!(stale(Some("pane-b"), Some("pane-a"), true));
        // Bound pane removed while the selection has not moved yet.
        assert!(stale(Some("pane-b"), Some("pane-b"), false));
        // Selection cleared (server removed) or view switched to a pane-less view.
        assert!(stale(Some("pane-b"), None, true));
        // Still bound to the live active pane, or nothing bound: keep as is.
        assert!(!stale(Some("pane-b"), Some("pane-b"), true));
        assert!(!stale(None, Some("pane-a"), true));

        fn body<'a>(src: &'a str, start: &str) -> &'a str {
            let b = &src[src.find(start).unwrap_or_else(|| panic!("{start}"))..];
            &b[..b.find("\n    }\n").unwrap()]
        }
        let panes = include_str!("../app/panes.rs");
        for entry in [
            "fn finish_select_pane(",
            "fn close_terminal_tab(",
            "pub(crate) fn close_pane_group(",
            "pub(crate) fn sync_tabs_with_snapshot(",
        ] {
            assert!(
                body(panes, entry).contains("self.reconcile_terminal_search();"),
                "{entry} must reconcile the terminal search binding"
            );
        }
        let jump = body(
            include_str!("../team_chat.rs"),
            "pub(crate) fn jump_to_pane(",
        );
        assert!(jump.contains("self.reconcile_terminal_search();"));
        let servers = include_str!("../app/servers.rs");
        assert!(servers.contains(
            "this.selected_pane_id = None;\n                            this.reconcile_terminal_search();"
        ));
        let lib = include_str!("../lib.rs");
        let render = &lib[lib.find("impl Render for TmateApp").unwrap()..];
        assert!(
            render[..render.find("sync_visible_panes_if_changed").unwrap()]
                .contains("self.reconcile_terminal_search();")
        );

        // refresh / step act on the bound pane via the binding helper, never the raw active pane.
        for entry in [
            "pub(crate) fn refresh_terminal_search(",
            "pub(crate) fn step_terminal_search(",
        ] {
            let b = body(panes, entry);
            assert!(b.contains("self.terminal_search_pane()"), "{entry}");
            assert!(!b.contains("active_terminal_pane_id()"), "{entry}");
        }
    }

    /// A late reply for the same pane + query from a closed (or superseded) search session must
    /// never overwrite the new session's matches or move its viewport.
    #[test]
    fn terminal_search_drops_stale_async_reply_after_close_and_reopen() {
        use crate::TmateApp;
        let current = TmateApp::terminal_search_reply_current;
        // Request sent with gen 3; search closed (gen 4), reopened on the same pane (gen 5) and
        // the same query requested again (gen 6). The gen-3 reply lands late.
        assert!(!current((3, "pane-a", "err"), (6, Some("pane-a"), "err")));
        assert!(current((6, "pane-a", "err"), (6, Some("pane-a"), "err")));
        // Same generation but the binding moved or the query changed.
        assert!(!current((6, "pane-a", "err"), (6, Some("pane-b"), "err")));
        assert!(!current((6, "pane-a", "err"), (6, None, "err")));
        assert!(!current((6, "pane-a", "err"), (6, Some("pane-a"), "error")));

        let panes = include_str!("../app/panes.rs");
        let reset = &panes[panes.find("pub(crate) fn reset_terminal_search(").unwrap()..];
        assert!(
            reset[..reset.find("\n    }\n").unwrap()]
                .contains("self.term_search_gen = self.term_search_gen.wrapping_add(1);")
        );
        let refresh = &panes[panes
            .find("pub(crate) fn refresh_terminal_search(")
            .unwrap()..];
        let refresh = &refresh[..refresh.find("\n    }\n").unwrap()];
        assert!(refresh.contains("let search_gen = self.term_search_gen;"));
        assert!(refresh.contains("Self::terminal_search_reply_current("));
        assert!(refresh.contains("this.term_search_gen,"));
    }
    #[test]
    fn sidebar_delegation_rows_come_from_the_shared_tree_and_cached_dispatches() {
        let src = include_str!("workspaces.rs");
        let prod = &src[..src.find("#[cfg(test)]").unwrap()];
        // Every Workspace row appends its delegation subtree, built from live panes only.
        assert!(prod.contains("session_block.children(deleg_rows)"));
        assert!(prod.contains("self.render_delegation_rows(&ws_panes, &live_panes, cx)"));
        let body = &prod[prod.find("fn render_delegation_rows(").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains("dg::workspace_delegation_rows(ws_panes, live)"));
        assert!(body.contains("dg::child_task_state(pane, online, launch)"));
        // Status comes from the Dispatch cache: no IPC or blocking call while rendering.
        assert!(body.contains("self.dispatches.iter()"));
        for banned in [
            "self.client",
            "block_on",
            "refresh_sync",
            "std::process::Command",
        ] {
            assert!(!body.contains(banned), "{banned}");
        }
    }
}
