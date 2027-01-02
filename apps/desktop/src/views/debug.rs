use super::*;

impl TmateApp {
    pub(crate) fn render_self_improve_debug_view(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let is_improve = self.self_improve_tab == SelfImproveSubTab::SelfImprove;
        let is_debug = self.self_improve_tab == SelfImproveSubTab::Debug;
        let evolve_panes = self.self_evolve_panes();
        let active_evolve = self.active_self_evolve_pane();

        let mut actions: Vec<AnyElement> = Vec::new();
        if is_improve {
            if !evolve_panes.is_empty() {
                let current_label = active_evolve
                    .or_else(|| evolve_panes.first().copied())
                    .map(|p| crate::format_self_evolve_session_meta(p).0)
                    .unwrap_or_default();
                let current_running = active_evolve
                    .or_else(|| evolve_panes.first().copied())
                    .map(|p| crate::format_self_evolve_session_meta(p).2)
                    .unwrap_or(false);
                actions.push(
                    h_flex()
                        .id("evolve-session-switcher-btn")
                        .h(px(24.0))
                        .px_2()
                        .gap_1p5()
                        .items_center()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(if self.self_improve_switcher_open {
                            cx.theme().primary
                        } else {
                            cx.theme().border
                        })
                        .bg(cx.theme().secondary)
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .hover(|s| s.bg(cx.theme().list_hover))
                        .when(!self.self_improve_switcher_open, |el| {
                            el.tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(t(
                                    loc,
                                    TextKey::SelfImproveSwitchSessionTooltip,
                                ))
                                .build(window, cx)
                            })
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.self_improve_confirm_delete_ws_id = None;
                            this.self_improve_switcher_open = !this.self_improve_switcher_open;
                            cx.notify();
                        }))
                        .child(div().size(px(6.0)).rounded_full().bg(if current_running {
                            cx.theme().green
                        } else {
                            cx.theme().muted_foreground
                        }))
                        .child(
                            div()
                                .max_w(px(180.0))
                                .truncate()
                                .font_medium()
                                .child(current_label),
                        )
                        .child(
                            Icon::new(IconName::ChevronDown)
                                .size(px(12.0))
                                .text_color(cx.theme().muted_foreground),
                        )
                        .into_any_element(),
                );
            }
            if self.self_improve_deleting_ws_id.is_some() {
                actions.push(
                    div()
                        .px_2()
                        .py_0p5()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::SelfImproveDeletingWorktreeStatus))
                        .into_any_element(),
                );
            }
            if active_evolve.is_some() {
                let is_deleting = self.self_improve_deleting_ws_id.is_some();
                actions.push(
                    header_action_button("evolve-new-worktree")
                        .outline()
                        .label(t(loc, TextKey::NewSelfImproveWorktree))
                        .disabled(is_deleting)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.self_improve_switcher_open = false;
                            this.self_improve_confirm_delete_ws_id = None;
                            this.launch_interactive_self_evolve(window, cx);
                        }))
                        .into_any_element(),
                );
            }
        } else {
            actions.push(
                header_action_button("debug-sync-mesh")
                    .outline()
                    .label(t(loc, TextKey::ActionSyncMesh))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sync_mesh_now(cx);
                    }))
                    .into_any_element(),
            );
            actions.push(
                header_action_button("debug-refresh")
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(t(loc, TextKey::ActionRefresh))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_async(cx);
                        this.refresh_agent_diagnostics(cx);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }

        let improve_tab = h_flex()
            .id("subtab-self-improve")
            .h_full()
            .px_4()
            .gap_1p5()
            .items_center()
            .text_xs()
            .border_b_2()
            .when(is_improve, |el| {
                el.bg(cx.theme().background)
                    .border_color(cx.theme().primary)
                    .text_color(cx.theme().foreground)
                    .font_semibold()
            })
            .when(!is_improve, |el| {
                el.border_color(gpui::transparent_black())
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.self_improve_tab = SelfImproveSubTab::SelfImprove;
                    this.self_improve_switcher_open = false;
                    this.self_improve_confirm_delete_ws_id = None;
                    this.maybe_auto_launch_self_evolve(window, cx);
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::TabSelfImprove))
            .into_any_element();

        let debug_tab = h_flex()
            .id("subtab-debug")
            .h_full()
            .px_4()
            .items_center()
            .text_xs()
            .border_b_2()
            .when(is_debug, |el| {
                el.bg(cx.theme().background)
                    .border_color(cx.theme().primary)
                    .text_color(cx.theme().foreground)
                    .font_semibold()
            })
            .when(!is_debug, |el| {
                el.border_color(gpui::transparent_black())
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.self_improve_tab = SelfImproveSubTab::Debug;
                    this.self_improve_switcher_open = false;
                    this.self_improve_confirm_delete_ws_id = None;
                    this.refresh_agent_diagnostics(cx);
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::TabDebug))
            .into_any_element();

        let top_bar = self.render_page_header(
            PageHeaderLeft::Tabs(vec![improve_tab, debug_tab]),
            actions,
            cx,
        );

        let body = if is_improve {
            self.render_self_improve_tab(cx).into_any_element()
        } else {
            self.render_debug_tab(cx).into_any_element()
        };

        let show_switcher_menu =
            is_improve && self.self_improve_switcher_open && !evolve_panes.is_empty();
        let active_evolve_id = active_evolve.map(|p| p.id.clone());
        let needs_you = self.needs_you_pane_ids();
        let switcher_items: Vec<(
            String,
            String,
            String,
            String,
            bool,
            Option<crate::views::agent_activity::AttentionKind>,
        )> = evolve_panes
            .iter()
            .map(|p| {
                let (slug, agent, is_running) = crate::format_self_evolve_session_meta(p);
                (
                    p.id.clone(),
                    p.workspace_id.clone(),
                    slug,
                    agent,
                    is_running,
                    crate::views::agent_activity::pane_attention(
                        p,
                        self.pane_owner_online(p),
                        &needs_you,
                    ),
                )
            })
            .collect();

        v_flex()
            .relative()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(top_bar)
            .child(body)
            .when(show_switcher_menu, |el| {
                let confirm_ws = self.self_improve_confirm_delete_ws_id.clone();
                let deleting_ws = self.self_improve_deleting_ws_id.clone();
                el.child(
                    div()
                        .id("evolve-switcher-backdrop")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.self_improve_switcher_open = false;
                                this.self_improve_confirm_delete_ws_id = None;
                                cx.notify();
                            }),
                        )
                        .child(
                            v_flex()
                                .id("evolve-switcher-popover")
                                .absolute()
                                .top(px(40.0))
                                .right(px(12.0))
                                .w(px(300.0))
                                .p_1()
                                .gap_0p5()
                                .bg(cx.theme().popover)
                                .text_color(cx.theme().popover_foreground)
                                .border_1()
                                .border_color(cx.theme().border)
                                .rounded(cx.theme().radius)
                                .shadow_md()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .children(switcher_items.into_iter().enumerate().map(
                                    |(idx, (pid, ws_id, slug, agent, is_running, attention))| {
                                        let is_selected =
                                            active_evolve_id.as_deref() == Some(pid.as_str());
                                        let is_confirming =
                                            confirm_ws.as_deref() == Some(ws_id.as_str());
                                        let is_deleting =
                                            deleting_ws.as_deref() == Some(ws_id.as_str());
                                        let any_deleting = deleting_ws.is_some();
                                        let ws_id_for_confirm = ws_id.clone();
                                        let ws_id_for_delete = ws_id.clone();
                                        h_flex()
                                            .id(("evolve-switcher-item", idx))
                                            .w_full()
                                            .px_2()
                                            .py_1p5()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .rounded_sm()
                                            .text_xs()
                                            .when(is_selected, |s| s.bg(cx.theme().list_active))
                                            .when(!is_selected && is_running, |s| {
                                                s.hover(|h| h.bg(cx.theme().list_hover))
                                            })
                                            .when(is_running, |s| {
                                                s.on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.show_self_evolve_pane(pid.clone());
                                                        this.self_improve_switcher_open = false;
                                                        this.self_improve_confirm_delete_ws_id =
                                                            None;
                                                        window.focus(&this.term_focus_handle, cx);
                                                        cx.notify();
                                                    },
                                                ))
                                            })
                                            .child(
                                                h_flex()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(div().size(px(6.0)).rounded_full().bg(
                                                        if is_running {
                                                            cx.theme().green
                                                        } else {
                                                            cx.theme().muted_foreground
                                                        },
                                                    ))
                                                    .child(
                                                        v_flex()
                                                            .min_w_0()
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .font_medium()
                                                                    .text_color(if is_running {
                                                                        cx.theme().foreground
                                                                    } else {
                                                                        cx.theme().muted_foreground
                                                                    })
                                                                    .child(slug),
                                                            )
                                                            .when(!agent.is_empty(), |col| {
                                                                col.child(
                                                                    div()
                                                                        .truncate()
                                                                        .text_xs()
                                                                        .text_color(
                                                                            cx.theme()
                                                                                .muted_foreground,
                                                                        )
                                                                        .child(agent),
                                                                )
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap_1()
                                                    .when_some(attention, |el, kind| {
                                                        use crate::views::agent_activity::AttentionKind;
                                                        let dot = div()
                                                            .flex_shrink_0()
                                                            .size(px(8.0))
                                                            .rounded_full();
                                                        el.child(match kind {
                                                            AttentionKind::Approval => {
                                                                dot.bg(cx.theme().warning)
                                                            }
                                                            AttentionKind::Unread => dot
                                                                .border_1()
                                                                .border_color(cx.theme().primary),
                                                        })
                                                    })
                                                    .when(
                                                        !is_running
                                                            && !is_confirming
                                                            && !is_deleting,
                                                        |el| {
                                                            el.child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(
                                                                        cx.theme()
                                                                            .muted_foreground,
                                                                    )
                                                                    .child(t(
                                                                        loc,
                                                                        TextKey::SelfImproveSessionStopped,
                                                                    )),
                                                            )
                                                        },
                                                    )
                                                    .when(is_deleting, |el| {
                                                        el.child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(
                                                                    cx.theme().muted_foreground,
                                                                )
                                                                .child(t(
                                                                    loc,
                                                                    TextKey::SelfImproveDeletingWorktreeStatus,
                                                                )),
                                                        )
                                                    })
                                                    .when(!is_deleting && is_confirming, |el| {
                                                        el.child(
                                                            h_flex()
                                                                .id((
                                                                    "evolve-row-confirm-delete",
                                                                    idx,
                                                                ))
                                                                .px_1p5()
                                                                .py_0p5()
                                                                .rounded_sm()
                                                                .bg(cx.theme().danger)
                                                                .text_color(
                                                                    cx.theme().danger_foreground,
                                                                )
                                                                .text_xs()
                                                                .font_semibold()
                                                                .hover(|h| {
                                                                    h.bg(cx.theme().danger_hover)
                                                                })
                                                                .on_mouse_down(
                                                                    MouseButton::Left,
                                                                    |_, _, cx| {
                                                                        cx.stop_propagation();
                                                                    },
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        this.delete_self_evolve_worktree(
                                                                            ws_id_for_delete.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                ))
                                                                .child(t(
                                                                    loc,
                                                                    TextKey::ConfirmDeleteAction,
                                                                )),
                                                        )
                                                    })
                                                    .when(
                                                        !is_deleting
                                                            && !is_confirming
                                                            && !any_deleting,
                                                        |el| {
                                                            el.child(
                                                                h_flex()
                                                                    .id(("evolve-row-delete", idx))
                                                                    .size(px(20.0))
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .rounded_sm()
                                                                    .text_color(
                                                                        cx.theme()
                                                                            .muted_foreground,
                                                                    )
                                                                    .hover(|h| {
                                                                        h.bg(cx.theme().secondary)
                                                                            .text_color(
                                                                                cx.theme().danger,
                                                                            )
                                                                    })
                                                                    .tooltip(move |window, cx| {
                                                                        gpui_kit::component::tooltip::Tooltip::new(
                                                                            t(
                                                                                loc,
                                                                                TextKey::SelfImproveDeleteWorktreeAction,
                                                                            ),
                                                                        )
                                                                        .build(window, cx)
                                                                    })
                                                                    .on_mouse_down(
                                                                        MouseButton::Left,
                                                                        |_, _, cx| {
                                                                            cx.stop_propagation();
                                                                        },
                                                                    )
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.self_improve_confirm_delete_ws_id =
                                                                                Some(ws_id_for_confirm.clone());
                                                                            cx.notify();
                                                                        },
                                                                    ))
                                                                    .child(
                                                                        Icon::new(IconName::Close)
                                                                            .size(px(12.0)),
                                                                    ),
                                                            )
                                                        },
                                                    ),
                                            )
                                    },
                                )),
                        ),
                )
            })
    }

    fn render_self_improve_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mono = cx.theme().mono_font_family.clone();

        if self.self_evolve_launching && self.active_self_evolve_pane().is_none() {
            return v_flex()
                .flex_1()
                .size_full()
                .min_w_0()
                .min_h_0()
                .items_center()
                .justify_center()
                .p_6()
                .child(
                    v_flex()
                        .max_w(px(460.0))
                        .p_5()
                        .gap_2()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary)
                        .items_center()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(cx.theme().foreground)
                                .child(t(loc, TextKey::SelfImprovePreparingWorktree)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t(loc, TextKey::SelfImproveStartingAgentHint)),
                        ),
                );
        }

        if let Some(sess) = self.active_self_evolve_pane() {
            let sid = sess.id.clone();
            let branch_label = self
                .last_evolve_plan
                .as_ref()
                .map(|p| p.branch.clone())
                .unwrap_or_else(|| sess.title.clone());
            let worktree_dir = crate::shorten_path_display(&sess.working_dir);
            let agent_name = sess
                .detected_agent
                .as_deref()
                .unwrap_or(sess.agent_label.as_str());

            let status_strip = h_flex()
                .flex_shrink_0()
                .px_4()
                .py_1()
                .justify_between()
                .items_center()
                .gap_2()
                .bg(cx.theme().sidebar)
                .border_b_1()
                .border_color(cx.theme().border)
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "{}: {branch_label}",
                                    t(loc, TextKey::SelfImproveIsolatedLabel)
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(cx.theme().muted_foreground)
                                .truncate()
                                .child(format!("{worktree_dir} · {agent_name}")),
                        ),
                );

            let terminal_body = match self.terminal_buffers.get(&sid) {
                Some(_) => self.render_pane_terminal(&sid, true, cx),
                None => v_flex()
                    .flex_1()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .p_4()
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono)
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::SelfImproveStartingTerminal)),
                    ),
            };

            return v_flex()
                .flex_1()
                .size_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(status_strip)
                .child(terminal_body);
        }

        // Empty state:
        // - If multiple supported agents are detected locally, let the user pick their preferred one.
        // - If 1 agent is detected (e.g., after the user clicked Stop), show a direct resume/start button.
        // - If 0 coding agents are detected, offer a Login Shell in the isolated worktree.
        let detected = self.detected_local_self_improve_agents();
        let mut action_row = h_flex().gap_2().flex_wrap().justify_center();
        if detected.len() > 1 {
            for (idx, (id, label)) in detected.iter().enumerate() {
                let id_str = (*id).to_string();
                let btn = if idx == 0 {
                    empty_state_cta_button(("pick-self-improve-agent", idx))
                } else {
                    Button::new(("pick-self-improve-agent", idx))
                        .outline()
                        .small()
                }
                .icon(IconName::Play)
                .label(*label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.launch_interactive_self_evolve_with_agent(id_str.clone(), window, cx);
                }));
                action_row = action_row.child(btn);
            }
        } else if let Some((id, label)) = detected.first() {
            let id_str = (*id).to_string();
            action_row = action_row.child(
                empty_state_cta_button("start-self-improve-agent")
                    .icon(IconName::Play)
                    .label(format!(
                        "{} ({label})",
                        t(loc, TextKey::StartSelfImproveAgent)
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.launch_interactive_self_evolve_with_agent(id_str.clone(), window, cx);
                    })),
            );
        } else {
            action_row = action_row.child(
                empty_state_cta_button("start-self-improve-shell")
                    .icon(IconName::Play)
                    .label(t(loc, TextKey::StartIsolatedShell))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.launch_interactive_self_evolve_with_agent(
                            "shell".to_string(),
                            window,
                            cx,
                        );
                    })),
            );
        }

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                v_flex()
                    .max_w(px(520.0))
                    .p_5()
                    .gap_3()
                    .items_center()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius_lg)
                    .bg(cx.theme().secondary)
                    .child(
                        Icon::new(IconName::Bot)
                            .size(px(28.0))
                            .text_color(cx.theme().primary),
                    )
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .child(t(loc, TextKey::TabSelfImprove)),
                    )
                    .child(action_row),
            )
    }

    fn render_debug_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mono = cx.theme().mono_font_family.clone();

        // Cached once per process so `render()` never hits filesystem metadata syscalls.
        static DESKTOP_EXE_META: std::sync::OnceLock<(String, Option<String>)> =
            std::sync::OnceLock::new();
        let (desktop_exe, desktop_mtime) = DESKTOP_EXE_META
            .get_or_init(|| {
                std::env::current_exe()
                    .ok()
                    .map(|p| {
                        let mtime = std::fs::metadata(&p)
                            .and_then(|m| m.modified())
                            .ok()
                            .map(format_local_system_time);
                        (p.to_string_lossy().to_string(), mtime)
                    })
                    .unwrap_or_else(|| ("(unknown)".to_string(), None))
            })
            .clone();

        let viewport_str = self
            .last_viewport_size
            .map(|(c, r)| format!("{c}x{r}"))
            .unwrap_or_else(|| t(loc, TextKey::DebugViewportUnmeasured).to_string());

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_4()
            .overflow_y_scrollbar();

        // 1. Component Versions & Runtime Health card.
        let mut versions_card = v_flex()
            .p_3()
            .gap_2()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .child(t(loc, TextKey::DebugVersionsTitle)),
            )
            .child(
                v_flex()
                    .p_2p5()
                    .gap_1()
                    .bg(cx.theme().secondary)
                    .rounded(cx.theme().radius)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(div().text_xs().font_semibold().child("tmate-desktop (UI)"))
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(mono.clone())
                                    .text_color(cx.theme().primary)
                                    .child(format!(
                                        "v{} · {} v{} · PID {}",
                                        format_version_for_display(tmate_domain::FULL_VERSION),
                                        t(loc, TextKey::ProtocolLabel),
                                        tmate_protocol::PROTOCOL_VERSION,
                                        std::process::id()
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "{}: {} · {}: {} · {}: {} · {}: {}",
                                t(loc, TextKey::DebugBuildLabel),
                                desktop_mtime
                                    .as_deref()
                                    .unwrap_or(t(loc, TextKey::DebugUnknownLabel)),
                                t(loc, TextKey::DebugViewportLabel),
                                viewport_str,
                                t(loc, TextKey::DebugBuffersLabel),
                                self.terminal_buffers.len(),
                                t(loc, TextKey::DebugOpenTabsLabel),
                                self.open_terminal_tabs.len()
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(cx.theme().muted_foreground)
                            .truncate()
                            .child(format!(
                                "{}: {desktop_exe}",
                                t(loc, TextKey::DebugBinaryLabel)
                            )),
                    ),
            );

        if let Some(st) = &self.snapshot.status {
            let started_local = format_local_datetime(st.started_at);
            let build_local = st
                .build_mtime
                .map(format_local_datetime)
                .unwrap_or_else(|| t(loc, TextKey::DebugBuildUnknownOlder).to_string());
            let mesh_str = st
                .mesh_listen_addr
                .as_deref()
                .map(|addr| {
                    if st.mesh_tls {
                        format!("{addr} (mTLS)")
                    } else {
                        addr.to_string()
                    }
                })
                .unwrap_or_else(|| t(loc, TextKey::DebugMeshDisabled).to_string());

            versions_card = versions_card.child(
                v_flex()
                    .p_2p5()
                    .gap_1()
                    .bg(cx.theme().secondary)
                    .rounded(cx.theme().radius)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(div().text_xs().font_semibold().child(if st.sandbox_mode {
                                t(loc, TextKey::DebugLocalDaemonSandboxTitle)
                            } else {
                                t(loc, TextKey::DebugLocalDaemonTitle)
                            }))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(mono.clone())
                                            .text_color(cx.theme().green)
                                            .child(format!(
                                                "v{} · {} v{} · PID {}",
                                                format_version_for_display(&st.daemon_version),
                                                t(loc, TextKey::ProtocolLabel),
                                                st.protocol_version,
                                                st.pid
                                            )),
                                    )
                                    .child(
                                        row_action_button("debug-restart-tmated")
                                            .outline()
                                            .icon(IconName::RefreshCw)
                                            .label(t(loc, TextKey::RestartLocalDaemon))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.restart_local_daemon(cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "{}: {started_local} · {}: {build_local} · {}: {}",
                                t(loc, TextKey::DebugStartedLabel),
                                t(loc, TextKey::DebugBuildLabel),
                                t(loc, TextKey::DebugServerLabel),
                                self.local_server_slug(),
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "{}: {} · {}: {} · {}: {}/{} {} · {}: {}",
                                "IPC",
                                st.ipc_endpoint,
                                "Mesh",
                                mesh_str,
                                t(loc, TextKey::DebugServersLabel),
                                st.online_servers,
                                st.total_servers,
                                t(loc, TextKey::DebugOnlineSuffix),
                                t(loc, TextKey::DebugActivePanesLabel),
                                st.active_panes
                            )),
                    )
                    .when_some(st.executable_path.as_ref(), |el, path| {
                        el.child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(cx.theme().muted_foreground)
                                .truncate()
                                .child(format!("{}: {path}", t(loc, TextKey::DebugBinaryLabel))),
                        )
                    }),
            );
        } else {
            versions_card = versions_card.child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().yellow)
                            .child(t(loc, TextKey::DaemonNotConnected)),
                    )
                    .child(
                        row_action_button("debug-start-tmated")
                            .outline()
                            .icon(IconName::RefreshCw)
                            .label(t(loc, TextKey::RestartLocalDaemon))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.restart_local_daemon(cx);
                            })),
                    ),
            );
        }

        // Mesh peer daemon versions summary (online/upgrading nodes only).
        let remote_servers: Vec<&tmate_domain::ServerRecord> = self
            .snapshot
            .servers
            .iter()
            .filter(|s| {
                s.id != "local"
                    && !s.is_local_alias
                    && matches!(s.status, ServerStatus::Online | ServerStatus::Upgrading)
            })
            .collect();
        if !remote_servers.is_empty() {
            let mut peer_list = v_flex().gap_1().pt_1();
            for srv in remote_servers {
                let status_color = match srv.status {
                    ServerStatus::Online => cx.theme().green,
                    ServerStatus::Upgrading => cx.theme().yellow,
                    ServerStatus::Foreign => cx.theme().warning,
                    ServerStatus::NotInitialized | ServerStatus::Offline => {
                        cx.theme().muted_foreground
                    }
                };
                peer_list = peer_list.child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .px_2()
                        .py_1()
                        .bg(cx.theme().secondary)
                        .rounded(cx.theme().radius)
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child(self.server_display_label(&srv.id)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(status_color)
                                .child(format!(
                                    "{:?} · {} {} · {} {}",
                                    srv.status,
                                    t(loc, TextKey::DebugDaemonLabel),
                                    srv.daemon_version
                                        .as_deref()
                                        .map(format_version_for_display)
                                        .unwrap_or_else(|| "-".to_string()),
                                    t(loc, TextKey::DebugMeshLabel),
                                    srv.mesh_addr.as_deref().unwrap_or("-")
                                )),
                        ),
                );
            }
            versions_card = versions_card.child(peer_list);
        }
        col = col.child(versions_card);

        // 2. Agent Hooks & MCP Health card (fetched on demand when Debug view is visible).
        {
            let mut hooks_card = v_flex()
                .p_3()
                .gap_2()
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius)
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(t(loc, TextKey::DebugAgentHooksTitle)),
                        )
                        .child(
                            row_action_button("debug-refresh-agent-diag")
                                .outline()
                                .icon(IconName::RefreshCw)
                                .label(t(loc, TextKey::DebugRefresh))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_agent_diagnostics(cx);
                                    cx.notify();
                                })),
                        ),
                );

            if let Some(diag) = &self.agent_diagnostics {
                let endpoint_color = if diag.endpoint_active {
                    cx.theme().green
                } else {
                    cx.theme().yellow
                };
                hooks_card = hooks_card.child(
                    h_flex()
                        .p_2()
                        .gap_3()
                        .bg(cx.theme().secondary)
                        .rounded(cx.theme().radius)
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(endpoint_color)
                                .child(if diag.endpoint_active {
                                    "Endpoint: Active"
                                } else {
                                    "Endpoint: Inactive"
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "{}: {} · {}: {} · MCP: {} · {}: {}",
                                    t(loc, TextKey::DebugHooksLabel),
                                    diag.total_hooks,
                                    t(loc, TextKey::DebugInjectedLabel),
                                    diag.total_injections,
                                    diag.total_mcp_calls,
                                    t(loc, TextKey::DebugErrorsLabel),
                                    diag.total_errors
                                )),
                        )
                        .when(diag.silent_warning_count > 0, |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(cx.theme().yellow)
                                    .child(format!(
                                        "{}: {}",
                                        t(loc, TextKey::DebugHookSilentWarning),
                                        diag.silent_warning_count
                                    )),
                            )
                        }),
                );

                if !diag.panes.is_empty() {
                    let mut pane_list = v_flex().gap_1();
                    for s in &diag.panes {
                        let (badge_text, badge_color) = match s.state {
                            tmate_protocol::PaneHookHealthState::Connected => {
                                (t(loc, TextKey::DebugHookConnected), cx.theme().green)
                            }
                            tmate_protocol::PaneHookHealthState::SilentWarning => {
                                (t(loc, TextKey::DebugHookSilentWarning), cx.theme().yellow)
                            }
                            tmate_protocol::PaneHookHealthState::NoHooks => {
                                (t(loc, TextKey::DebugHookNone), cx.theme().muted_foreground)
                            }
                        };
                        pane_list =
                            pane_list.child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .px_2()
                                    .py_1()
                                    .bg(cx.theme().secondary)
                                    .rounded(cx.theme().radius)
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .min_w_0()
                                            .child(
                                                div().text_xs().font_semibold().truncate().child(
                                                    format!("{} ({})", s.title, s.agent_kind),
                                                ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(badge_color)
                                                    .child(badge_text),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(mono.clone())
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!(
                                                "{} {} · {} {} · MCP {}",
                                                t(loc, TextKey::DebugHooksLabel),
                                                s.hook_count,
                                                t(loc, TextKey::DebugInjectedLabel),
                                                s.injected_count,
                                                s.mcp_call_count
                                            )),
                                    ),
                            );
                    }
                    hooks_card = hooks_card.child(pane_list);
                }

                hooks_card = hooks_card.child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().muted_foreground)
                        .pt_1()
                        .child(t(loc, TextKey::DebugRecentEvents)),
                );

                if diag.recent_events.is_empty() {
                    hooks_card = hooks_card.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::DebugNoEventsYet)),
                    );
                } else {
                    let mut ev_list = v_flex().gap_0p5();
                    for ev in diag.recent_events.iter().take(12) {
                        let ts = ev
                            .timestamp
                            .map(|t| {
                                t.with_timezone(&chrono::Local)
                                    .format("%H:%M:%S")
                                    .to_string()
                            })
                            .unwrap_or_else(|| "--:--:--".to_string());
                        let kind_tag = match ev.kind {
                            tmate_protocol::AgentDiagnosticKind::Hook => "HOOK",
                            tmate_protocol::AgentDiagnosticKind::Mcp => "MCP ",
                        };
                        let tool_part = ev
                            .tool_name
                            .as_deref()
                            .map(|n| format!(" · {n}"))
                            .unwrap_or_default();
                        let inj_part = if ev.injected_context { " [inj]" } else { "" };
                        let dur_part = ev
                            .duration_ms
                            .map(|ms| format!(" · {ms}ms"))
                            .unwrap_or_default();
                        let row_color = if ev.ok {
                            cx.theme().muted_foreground
                        } else {
                            cx.theme().red
                        };
                        let err_part = ev
                            .error_code
                            .as_deref()
                            .map(|c| format!(" [{c}]"))
                            .unwrap_or_default();
                        ev_list = ev_list.child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(row_color)
                                .truncate()
                                .child(format!(
                                    "{ts}  {kind_tag}  {}  {}{}{}{}{}",
                                    ev.agent_kind,
                                    ev.action,
                                    tool_part,
                                    inj_part,
                                    err_part,
                                    dur_part
                                )),
                        );
                    }
                    hooks_card = hooks_card.child(ev_list);
                }
            } else {
                hooks_card = hooks_card.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::DebugNoEventsYet)),
                );
            }

            col = col.child(hooks_card);
        }

        // 3. Live Runners & Tabs Inspector.
        let active_panes: Vec<&tmate_domain::PaneRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed))
            .collect();

        let mut runners_card = v_flex()
            .p_3()
            .gap_2()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(div().text_sm().font_semibold().child(format!(
                "{} ({})",
                t(loc, TextKey::DebugRunnersTitle),
                active_panes.len()
            )))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::DebugRunnersSubtitle)),
            );

        if active_panes.is_empty() {
            runners_card = runners_card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoPanes)),
            );
        } else {
            for (idx, sess) in active_panes.iter().enumerate() {
                let sid_open = sess.id.clone();
                let sid_stop = sess.id.clone();
                let dir_short = crate::shorten_path_display(&sess.working_dir);
                let agent_part = sess
                    .detected_agent
                    .as_deref()
                    .map(|a| format!(" · Agent: {a}"))
                    .unwrap_or_default();
                let buf_info = self
                    .terminal_buffers
                    .get(&sess.id)
                    .map(|b| {
                        format!(
                            "{} {} · {} {}x{}",
                            t(loc, TextKey::DebugOffsetLabel),
                            b.next_offset,
                            t(loc, TextKey::DebugGridLabel),
                            b.negotiated_cols,
                            b.negotiated_rows
                        )
                    })
                    .unwrap_or_else(|| t(loc, TextKey::DebugNotAttached).to_string());
                let runner_ver = sess
                    .runner_version
                    .as_deref()
                    .map(strip_embedded_utc_timestamp)
                    .unwrap_or_else(|| t(loc, TextKey::DebugRunnerVersionUnknown).to_string());
                let runner_pid = sess
                    .runner_pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let build_str = sess
                    .runner_build_mtime
                    .map(format_local_datetime)
                    .unwrap_or_else(|| "-".to_string());
                let (vt_label, vt_color) = match sess.runner_vt_snapshot {
                    Some(true) => (t(loc, TextKey::DebugVtSnapshotReady), cx.theme().green),
                    Some(false) => (t(loc, TextKey::DebugLegacyRunner), cx.theme().yellow),
                    None => (
                        t(loc, TextKey::DebugRemoteUnknown),
                        cx.theme().muted_foreground,
                    ),
                };
                let srv_label = self.team_server_label(&sess.server_id);

                let sid_stop_ctx = sid_stop.clone();
                runners_card = runners_card.child(
                    h_flex()
                        .p_2p5()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .bg(cx.theme().secondary)
                        .rounded(cx.theme().radius)
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                    target: crate::RowOverflowTarget::StopDebugPane(
                                        sid_stop_ctx.clone(),
                                    ),
                                    position: ev.position,
                                    align_right: false,
                                    confirming: false,
                                });
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(div().text_xs().font_semibold().truncate().child(
                                            format!("[{srv_label}] {dir_short}{agent_part}"),
                                        ))
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(cx.theme().radius)
                                                .border_1()
                                                .border_color(vt_color)
                                                .text_xs()
                                                .text_color(vt_color)
                                                .child(vt_label),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(mono.clone())
                                        .text_color(cx.theme().muted_foreground)
                                        .truncate()
                                        .child(format!(
                                            "{} · {} {} (v{}, {} {}, PID {}) · {}",
                                            sess.id,
                                            t(loc, TextKey::CompatRunnerLabel),
                                            sess.runner_id.as_deref().unwrap_or("-"),
                                            runner_ver,
                                            t(loc, TextKey::DebugBuildLabel),
                                            build_str,
                                            runner_pid,
                                            buf_info
                                        )),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .flex_shrink_0()
                                .child(
                                    row_action_button(("debug-open-tab", idx))
                                        .outline()
                                        .label(t(loc, TextKey::DebugActionOpenTab))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.set_active_view(crate::ActiveView::Sessions, cx);
                                            this.select_pane(sid_open.clone(), cx);
                                            this.term_focus_handle.focus(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("debug-runner-overflow", idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Ellipsis)
                                        .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                        .on_click(cx.listener(
                                            move |this, ev: &gpui::ClickEvent, _, cx| {
                                                this.row_overflow_menu =
                                                    Some(crate::RowOverflowMenu {
                                                        target:
                                                            crate::RowOverflowTarget::StopDebugPane(
                                                                sid_stop.clone(),
                                                            ),
                                                        position: ev.position(),
                                                        align_right: true,
                                                        confirming: false,
                                                    });
                                                cx.notify();
                                            },
                                        )),
                                ),
                        ),
                );
            }
        }
        col = col.child(runners_card);

        // 4. Recent Events & Audit Log.
        let mut audit_card = v_flex()
            .p_3()
            .gap_1p5()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .child(t(loc, TextKey::DebugAuditTitle)),
            );

        if self.on_demand.audit_log.is_empty() {
            let loading = self
                .on_demand
                .slot(crate::app::on_demand::OnDemandPanel::AuditLog)
                .loading();
            audit_card = audit_card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(
                        loc,
                        if loading {
                            TextKey::PanelLoading
                        } else {
                            TextKey::EmptyNoAuditLog
                        },
                    )),
            );
        } else {
            for entry in self.on_demand.audit_log.iter().take(20) {
                audit_card = audit_card.child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .bg(cx.theme().secondary)
                        .rounded(cx.theme().radius)
                        .child(div().text_xs().truncate().child(format!(
                            "[{}] {} ({}) — {}",
                            entry.actor, entry.action, entry.target, entry.detail
                        )))
                        .child(
                            div()
                                .text_xs()
                                .flex_shrink_0()
                                .font_family(mono.clone())
                                .text_color(cx.theme().muted_foreground)
                                .child(entry.timestamp.format("%H:%M:%S").to_string()),
                        ),
                );
            }
        }
        col = col.child(audit_card);

        col
    }
}
