//! Feature views for all 7 Activity Bar destinations in Teammate Desktop.
//!
//! Strictly uses `cx.theme()` semantic tokens (`ActiveTheme`) with zero hardcoded hex/RGB values.

use crate::{
    ActiveModal, PreviewContent, RightInspectorTab, ServerSubTab, SwitchMode, TeammateApp,
};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    scroll::ScrollableElement as _,
    switch::Switch,
    text::TextView,
    v_flex,
};
use gpui_kit::*;
use std::collections::BTreeMap;
use teammate_domain::{
    ApprovalStatus, CiStatus, ConfirmationPolicy, ForwardingMode, PrRecord, PrState, ServerStatus,
    SessionStatus,
};
use teammate_i18n::{TextKey, t};

impl TeammateApp {
    pub(crate) fn render_sessions_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;

        // 1. Left Session Sidebar — shows active sessions aligned with the top terminal tabs.
        let active_sessions: Vec<(usize, &teammate_domain::SessionRecord)> = self
            .snapshot
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed))
            .collect();

        let mut session_list = v_flex().flex_1().min_h_0().gap_1().overflow_y_scrollbar();
        if active_sessions.is_empty() {
            session_list = session_list.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoSessions)),
            );
        } else {
            // Virtual Linked Workspaces: automatically surfaced at the top ONLY when a workspace
            // spans 2+ distinct servers (e.g., after a cross-server Handoff).
            let mut ws_groups: BTreeMap<String, Vec<(usize, &teammate_domain::SessionRecord)>> =
                BTreeMap::new();
            for &(idx, sess) in &active_sessions {
                if !sess.workspace_name.trim().is_empty() {
                    ws_groups
                        .entry(sess.workspace_name.clone())
                        .or_default()
                        .push((idx, sess));
                }
            }
            let mut linked_session_ids: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            let mut linked_workspaces: Vec<(
                String,
                Vec<(usize, &teammate_domain::SessionRecord)>,
            )> = Vec::new();
            for (ws_name, rows) in ws_groups {
                let distinct_servers: std::collections::BTreeSet<&str> =
                    rows.iter().map(|(_, s)| s.server_id.as_str()).collect();
                if distinct_servers.len() >= 2 {
                    for (_, s) in &rows {
                        linked_session_ids.insert(s.id.as_str());
                    }
                    linked_workspaces.push((ws_name, rows));
                }
            }

            if !linked_workspaces.is_empty() {
                session_list = session_list.child(
                    div()
                        .px_2()
                        .pt_1()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().primary)
                        .child(t(loc, TextKey::LinkedWorkspaces)),
                );
                for (ws_name, rows) in linked_workspaces {
                    let servers_chain: Vec<&str> = {
                        let mut seen = Vec::new();
                        for (_, s) in &rows {
                            if !seen.contains(&s.server_id.as_str()) {
                                seen.push(s.server_id.as_str());
                            }
                        }
                        seen
                    };
                    session_list = session_list.child(
                        h_flex()
                            .px_2()
                            .pt_1p5()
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
                                        Icon::new(gpui_kit::assets::IconName::Link2)
                                            .size(px(13.0))
                                            .text_color(cx.theme().primary),
                                    )
                                    .child(
                                        div().text_xs().font_semibold().truncate().child(ws_name),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .flex_shrink_0()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(servers_chain.join(" ↔ ")),
                            ),
                    );
                    for (idx, sess) in rows {
                        let sid = sess.id.clone();
                        let selected =
                            self.selected_session_id.as_deref() == Some(sess.id.as_str());
                        let icon_color = match sess.status {
                            SessionStatus::NeedsApproval | SessionStatus::WaitingCredential => {
                                cx.theme().yellow
                            }
                            SessionStatus::Failed => cx.theme().red,
                            _ if selected => cx.theme().foreground,
                            _ => cx.theme().muted_foreground,
                        };
                        let srv_icon = if sess.server_id == "local" {
                            gpui_kit::assets::IconName::Laptop
                        } else {
                            gpui_kit::assets::IconName::Server
                        };
                        session_list = session_list.child(
                            div().pl_3().child(
                                Button::new(("sess-linked-row", idx))
                                    .ghost()
                                    .small()
                                    .w_full()
                                    .selected(selected)
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .overflow_hidden()
                                                    .child(
                                                        Icon::new(srv_icon)
                                                            .size(px(12.0))
                                                            .text_color(icon_color),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .truncate()
                                                            .child(sess.server_id.clone()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .flex_shrink_0()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(crate::shorten_path_display(
                                                        &self.session_display_cwd(sess),
                                                    )),
                                            ),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_session(sid.clone(), cx);
                                        window.focus(&this.term_focus_handle, cx);
                                    })),
                            ),
                        );
                    }
                }
                session_list =
                    session_list.child(div().my_1().h(px(1.0)).w_full().bg(cx.theme().border));
            }

            // Default grouping: by Server (matching herdr).
            let mut server_groups: BTreeMap<String, Vec<(usize, &teammate_domain::SessionRecord)>> =
                BTreeMap::new();
            for &(idx, sess) in &active_sessions {
                if !linked_session_ids.contains(sess.id.as_str()) {
                    server_groups
                        .entry(sess.server_id.clone())
                        .or_default()
                        .push((idx, sess));
                }
            }

            for (srv_idx, (server_id, rows)) in server_groups.into_iter().enumerate() {
                let srv_rec = self.snapshot.servers.iter().find(|s| s.id == server_id);
                let is_local =
                    server_id == "local" || srv_rec.map(|s| s.is_local_alias).unwrap_or(false);
                let srv_online = srv_rec
                    .map(|s| s.status == ServerStatus::Online)
                    .unwrap_or(server_id == "local");
                let srv_label = if srv_rec.map(|s| s.is_local_alias).unwrap_or(false) {
                    format!("{server_id} {}", t(loc, TextKey::ServerLocalAliasSuffix))
                } else {
                    server_id.clone()
                };
                let srv_icon = if is_local {
                    gpui_kit::assets::IconName::Laptop
                } else {
                    gpui_kit::assets::IconName::Server
                };
                let add_server_id = server_id.clone();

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
                                        .text_color(cx.theme().foreground)
                                        .truncate()
                                        .child(srv_label),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Button::new(("srv-group-add", srv_idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Plus)
                                        .tooltip(format!(
                                            "{} ({server_id})",
                                            t(loc, TextKey::NewSession)
                                        ))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_new_session_modal(
                                                Some(add_server_id.clone()),
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(div().size(px(6.0)).flex_shrink_0().rounded_full().bg(
                                    if srv_online {
                                        cx.theme().green
                                    } else {
                                        cx.theme().muted_foreground
                                    },
                                )),
                        ),
                );

                for (idx, sess) in rows {
                    let sid = sess.id.clone();
                    let selected = self.selected_session_id.as_deref() == Some(sess.id.as_str());
                    let term_icon_color = match sess.status {
                        SessionStatus::NeedsApproval | SessionStatus::WaitingCredential => {
                            cx.theme().yellow
                        }
                        SessionStatus::Failed => cx.theme().red,
                        _ if selected => cx.theme().foreground,
                        _ => cx.theme().muted_foreground,
                    };
                    session_list = session_list.child(
                        div().pl_3().child(
                            Button::new(("sess-row", idx))
                                .ghost()
                                .small()
                                .w_full()
                                .selected(selected)
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .items_center()
                                                .gap_1p5()
                                                .overflow_hidden()
                                                .child(
                                                    Icon::new(gpui_kit::assets::IconName::Terminal)
                                                        .size(px(12.0))
                                                        .text_color(term_icon_color),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .truncate()
                                                        .child(self.session_display_title(sess)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .flex_shrink_0()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(crate::shorten_path_display(
                                                    &self.session_display_cwd(sess),
                                                )),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_session(sid.clone(), cx);
                                    window.focus(&this.term_focus_handle, cx);
                                })),
                        ),
                    );
                }
            }
        }

        let sidebar = v_flex()
            .w_64()
            .min_w_64()
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .p_2()
            .gap_1()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .px_1()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::NavSessions)),
                    )
                    .child(
                        Button::new("new-session-btn")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip(t(loc, TextKey::NewSession))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_new_session_modal(None, window, cx);
                            })),
                    ),
            )
            .child(session_list);

        // 2. Center Workbench: Terminal Tab Strip + Primary Session Stream + Optional Preview Split
        let stream_placeholder = "No session selected.\n\nClick '+' to start a Login Shell terminal, or '+ New session' in the left rail for more options (copilot-cli, opencode, Dev Container…).";

        // The center pane *is* the terminal: a real VT100 grid (`crate::term`) rendered with
        // colors/cursor and real-time keyboard capture — no separate bordered input box or
        // "Send" button; typing goes straight to the PTY like any native terminal emulator.
        let primary_pane = match self
            .selected_session_id
            .clone()
            .and_then(|sid| self.terminal_buffers.get(&sid).map(|_| sid))
        {
            Some(sid) => {
                let buf = self.terminal_buffers.get(&sid).expect("checked above");
                let app_cursor = buf.grid.app_cursor_keys();
                let negotiated_size = (buf.negotiated_cols as usize, buf.negotiated_rows as usize);
                let key_sid = sid.clone();
                let scroll_sid = sid.clone();
                let resize_sid = sid.clone();
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(crate::term::render_terminal(
                        &buf.grid,
                        self.terminal_font.clone(),
                        px(self.terminal_font_size),
                        cx.theme().background,
                        negotiated_size,
                        self.term_focus_handle.clone(),
                        cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                            if ev.keystroke.modifiers.control
                                && ev.keystroke.modifiers.shift
                                && ev.keystroke.key.eq_ignore_ascii_case("v")
                            {
                                this.paste_clipboard_to_terminal(&key_sid, cx);
                                return;
                            }
                            if let Some(bytes) =
                                crate::term::encode_keystroke(&ev.keystroke, app_cursor)
                            {
                                this.send_terminal_bytes(&key_sid, bytes, cx);
                            }
                        }),
                        cx.listener(move |this, _, window, cx| {
                            window.focus(&this.term_focus_handle, cx);
                        }),
                        cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                            let lines = match ev.delta {
                                ScrollDelta::Lines(p) => (p.y * 3.0).round() as i32,
                                ScrollDelta::Pixels(p) => (f32::from(p.y) / 16.0).round() as i32,
                            };
                            if lines != 0 {
                                this.scroll_terminal(&scroll_sid, lines, cx);
                            }
                        }),
                        cx.processor(move |this, (cols, rows), _, cx| {
                            this.handle_terminal_resize(&resize_sid, cols, rows, cx);
                        }),
                    ))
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
                ),
        };

        let preview_split = self.render_preview_split(cx);

        let mut terminal_tabs = h_flex()
            .id("term-tabs-strip")
            .flex_1()
            .min_w_0()
            .h_full()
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

        for (idx, tab_sid) in self.open_terminal_tabs.iter().enumerate() {
            let Some(sess) = self.snapshot.sessions.iter().find(|s| &s.id == tab_sid) else {
                continue;
            };
            let is_active = self.selected_session_id.as_deref() == Some(tab_sid.as_str());
            let select_sid = tab_sid.clone();
            let close_sid = tab_sid.clone();
            let tab_icon_color = match sess.status {
                SessionStatus::NeedsApproval | SessionStatus::WaitingCredential => {
                    cx.theme().warning
                }
                SessionStatus::Failed => cx.theme().danger,
                _ if is_active => cx.theme().foreground,
                _ => cx.theme().muted_foreground,
            };
            let display_title = self.session_display_title(sess);
            let label = if sess.server_id == "local" {
                display_title
            } else {
                format!("{display_title} · {}", sess.server_id)
            };

            let mut tab = h_flex()
                .id(("term-tab", idx))
                .flex_shrink_0()
                .w(px(176.0))
                .pl(px(10.0))
                .pr(px(6.0))
                .gap(px(6.0))
                .items_center()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_session(select_sid.clone(), cx);
                    window.focus(&this.term_focus_handle, cx);
                }));

            tab = if is_active {
                tab.h(px(31.0))
                    .mb(px(-1.0))
                    .rounded_t(px(7.0))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .text_color(cx.theme().foreground)
            } else {
                tab.h(px(28.0))
                    .mb(px(2.0))
                    .rounded(px(6.0))
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            };

            tab = tab
                .child(
                    Icon::new(gpui_kit::assets::IconName::Terminal)
                        .size(px(12.0))
                        .text_color(tab_icon_color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_medium()
                        .truncate()
                        .child(label),
                )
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

        terminal_tabs = terminal_tabs.child(
            div()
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
                .on_click(cx.listener(|this, _, window, cx| {
                    this.quick_new_terminal(cx);
                    window.focus(&this.term_focus_handle, cx);
                }))
                .child(Icon::new(IconName::Plus).size(px(13.0))),
        );

        let center_header_actions = h_flex()
            .flex_shrink_0()
            .pb(px(4.0))
            .gap(px(4.0))
            .items_center()
            .child(
                Button::new("btn-switch-srv")
                    .ghost()
                    .xsmall()
                    .label(t(loc, TextKey::SwitchServer))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_switch_server_modal(SwitchMode::Handoff, cx);
                    })),
            )
            .child(
                Button::new("btn-toggle-inspector")
                    .ghost()
                    .xsmall()
                    .selected(self.right_panel_open)
                    .icon(IconName::PanelRight)
                    .tooltip(t(loc, TextKey::ToggleInspector))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.right_panel_open = !this.right_panel_open;
                        if this.right_panel_open {
                            this.refresh_workspace_inspector();
                        }
                        cx.notify();
                    })),
            );

        let center = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h(px(36.0))
                    .px(px(10.0))
                    .pt(px(5.0))
                    .pb_0()
                    .gap(px(6.0))
                    .justify_between()
                    .items_end()
                    .bg(cx.theme().tab_bar)
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(terminal_tabs)
                    .child(center_header_actions),
            )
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
        // toggled via the `btn-toggle-inspector` button in the center header.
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
                                .overflow_scrollbar()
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
                                .overflow_scrollbar()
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
                            .child("(Preview truncated at 256 KiB to preserve low memory)"),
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
                                    Button::new("diff-comment-send")
                                        .primary()
                                        .xsmall()
                                        .label("Send review note")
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
                // Breadcrumb bar: click `/` or any ancestor segment to navigate back up.
                let mut crumbs = h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_0p5()
                    .px_1()
                    .py_1()
                    .bg(cx.theme().secondary)
                    .rounded(cx.theme().radius)
                    .child(
                        Button::new("ws-crumb-root")
                            .ghost()
                            .xsmall()
                            .selected(self.current_files_dir.is_empty())
                            .label("/")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.enter_workspace_dir(String::new(), cx);
                            })),
                    );

                if !self.current_files_dir.is_empty() {
                    let mut accum = String::new();
                    for (seg_idx, seg) in self.current_files_dir.split('/').enumerate() {
                        if !accum.is_empty() {
                            accum.push('/');
                        }
                        accum.push_str(seg);
                        let target_dir = accum.clone();
                        let is_last = target_dir == self.current_files_dir;
                        crumbs = crumbs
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.enter_workspace_dir(target_dir.clone(), cx);
                                    })),
                            );
                    }
                }

                let mut list = v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .gap_0p5()
                    .overflow_y_scrollbar();

                if !self.current_files_dir.is_empty() {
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.navigate_workspace_dir_up(cx);
                            })),
                    );
                }

                if self.workspace_files.is_empty() {
                    list = list.child(
                        div()
                            .p_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::EmptyNoFiles)),
                    );
                } else {
                    for (idx, entry) in self.workspace_files.iter().take(400).enumerate() {
                        let display_name = entry
                            .relative_path
                            .rsplit('/')
                            .next()
                            .unwrap_or(&entry.relative_path)
                            .to_string();

                        if entry.is_dir {
                            let target_dir = entry.relative_path.clone();
                            list = list.child(
                                Button::new(("ws-dir", idx))
                                    .ghost()
                                    .xsmall()
                                    .w_full()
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.enter_workspace_dir(target_dir.clone(), cx);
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
                                    .selected(is_open)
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
                    .child(crumbs)
                    .child(list)
                    .into_any_element()
            }
            RightInspectorTab::Changes => {
                let mut col = v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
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
                    for (idx, diff) in self.workspace_diffs.iter().enumerate() {
                        let d = diff.clone();
                        col = col.child(
                            Button::new(("ws-diff", idx))
                                .ghost()
                                .xsmall()
                                .w_full()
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
            RightInspectorTab::Env => {
                let active = self.active_session();
                let srv = active
                    .and_then(|s| self.snapshot.servers.iter().find(|x| x.id == s.server_id))
                    .or_else(|| self.snapshot.servers.iter().find(|x| x.id == "local"));

                let mut col = v_flex().flex_1().min_h_0().gap_2().overflow_y_scrollbar();
                if let Some(s) = srv {
                    col = col
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child(format!("Host: {}", s.display_name)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "OS/Arch: {}/{} · Shell: {}",
                                    s.capabilities.os,
                                    s.capabilities.arch,
                                    s.capabilities.default_shell
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "Probed: copilot={} · opencode={} · docker={}",
                                    if s.capabilities.copilot_cli.installed {
                                        "yes"
                                    } else {
                                        "no"
                                    },
                                    if s.capabilities.opencode.installed {
                                        "yes"
                                    } else {
                                        "no"
                                    },
                                    if s.capabilities.docker_daemon_running {
                                        "live"
                                    } else {
                                        "off"
                                    },
                                )),
                        )
                        .child(
                            div()
                                .pt_1()
                                .text_xs()
                                .font_semibold()
                                .child("Server-Local Path Aliases (never synced)"),
                        );
                    if s.path_aliases.is_empty() {
                        col = col.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("None configured on this server."),
                        );
                    } else {
                        for alias in &s.path_aliases {
                            col = col.child(
                                div()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .child(format!(
                                        ".tm/{} (${}) -> {}",
                                        alias.name,
                                        alias.env_var_name(),
                                        alias.local_path
                                    )),
                            );
                        }
                    }
                }

                let ws_name = self.active_workspace_name();
                if let Some(dc) = &self.workspace_devcontainer {
                    let ports_str = if dc.forward_ports.is_empty() {
                        "none".to_string()
                    } else {
                        dc.forward_ports
                            .iter()
                            .map(|p| p.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    col = col
                        .child(
                            div()
                                .pt_2()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .text_xs()
                                .font_semibold()
                                .child(format!(
                                    "Dev Container · {}",
                                    if dc.detected {
                                        "devcontainer.json detected"
                                    } else {
                                        "Default image"
                                    }
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "Image: {} · Ports: {} · Running: {}",
                                    dc.image,
                                    ports_str,
                                    dc.running_container.as_deref().unwrap_or("none")
                                )),
                        );
                }

                let hs_enabled = self
                    .snapshot
                    .memory_config
                    .as_ref()
                    .map(|c| c.hindsight.enabled)
                    .unwrap_or(false);
                col = col
                    .child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .text_xs()
                            .font_semibold()
                            .child(format!(
                                "Workspace Memory ({}) · {}",
                                ws_name,
                                if hs_enabled {
                                    "FTS5 + Hindsight"
                                } else {
                                    "Local FTS5"
                                }
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.memory_note_input).xsmall()),
                            )
                            .child(
                                Button::new("env-remember-btn")
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionRemember))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_remember_note(window, cx);
                                    })),
                            ),
                    );

                let ws_notes: Vec<_> = self
                    .snapshot
                    .recent_memories
                    .iter()
                    .filter(|m| m.workspace_name == ws_name)
                    .take(5)
                    .collect();
                if ws_notes.is_empty() {
                    col = col.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("No saved notes yet (auto-bundled into HANDOFF.md on server switch)."),
                    );
                } else {
                    for note in ws_notes {
                        col = col.child(
                            div()
                                .p_1p5()
                                .text_xs()
                                .bg(cx.theme().secondary)
                                .border_1()
                                .border_color(cx.theme().border)
                                .rounded(cx.theme().radius)
                                .child(format!("[{:?}] {}", note.kind, note.content)),
                        );
                    }
                }
                col.into_any_element()
            }
        };

        v_flex()
            .w_72()
            .min_w_72()
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .p_2()
            .gap_2()
            .bg(cx.theme().sidebar)
            .border_l_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("rp-files")
                                    .ghost()
                                    .xsmall()
                                    .selected(self.right_tab == RightInspectorTab::Files)
                                    .label(t(loc, TextKey::TabFiles))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.right_tab = RightInspectorTab::Files;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("rp-changes")
                                    .ghost()
                                    .xsmall()
                                    .selected(self.right_tab == RightInspectorTab::Changes)
                                    .label(changes_label)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.right_tab = RightInspectorTab::Changes;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("rp-env")
                                    .ghost()
                                    .xsmall()
                                    .selected(self.right_tab == RightInspectorTab::Env)
                                    .label(t(loc, TextKey::TabEnv))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.right_tab = RightInspectorTab::Env;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        Button::new("rp-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip(t(loc, TextKey::ActionRefresh))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_workspace_inspector();
                                cx.notify();
                            })),
                    ),
            )
            .child(body)
    }

    pub(crate) fn render_needs_you_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .child(t(loc, TextKey::NavNeedsYou)),
            );

        if self.snapshot.approvals.is_empty() {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoApprovals)),
            );
        } else {
            for (idx, item) in self.snapshot.approvals.iter().enumerate() {
                let id_ok = item.id.clone();
                let id_no = item.id.clone();
                let ver = item.version;
                let pending = item.status == ApprovalStatus::Pending;

                let mut row = h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(div().text_sm().font_semibold().child(item.summary.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "{} · {} · {:?} (v{})",
                                        item.server_id, item.kind, item.status, item.version
                                    )),
                            ),
                    );

                if pending {
                    row = row.child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(("apr-ok", idx))
                                    .primary()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionApprove))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resolve_approval_item(id_ok.clone(), true, ver, cx);
                                    })),
                            )
                            .child(
                                Button::new(("apr-no", idx))
                                    .danger()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionReject))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resolve_approval_item(id_no.clone(), false, ver, cx);
                                    })),
                            ),
                    );
                }
                col = col.child(row);
            }
        }
        col
    }

    pub(crate) fn render_prs_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut grouped: BTreeMap<&str, Vec<&PrRecord>> = BTreeMap::new();
        for pr in &self.snapshot.prs {
            if self.hide_draft_prs && pr.state == PrState::Draft {
                continue;
            }
            grouped.entry(pr.repo.as_str()).or_default().push(pr);
        }

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .child(t(loc, TextKey::NavPullRequests)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("pr-hide-drafts")
                                    .ghost()
                                    .xsmall()
                                    .selected(self.hide_draft_prs)
                                    .label(t(loc, TextKey::HideDraftPrs))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.hide_draft_prs = !this.hide_draft_prs;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("pr-sync-gh")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .label(t(loc, TextKey::ActionSyncPrs))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sync_github_prs(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .p_2()
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(div().w_48().child(Input::new(&self.pr_repo_input).xsmall()))
                    .child(
                        div()
                            .w_20()
                            .child(Input::new(&self.pr_number_input).xsmall()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.pr_title_input).xsmall()),
                    )
                    .child(
                        Button::new("pr-link-btn")
                            .primary()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label(t(loc, TextKey::ActionLinkPr))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_link_pr(window, cx);
                            })),
                    ),
            );

        if grouped.is_empty() {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoPrs)),
            );
        } else {
            for (repo, list) in grouped {
                col = col.child(
                    div()
                        .pt_2()
                        .text_sm()
                        .font_semibold()
                        .child(format!("{repo} ({})", list.len())),
                );
                for pr in list {
                    let ci_color = match pr.ci_status {
                        CiStatus::Passing => cx.theme().green,
                        CiStatus::Failing => cx.theme().red,
                        CiStatus::Pending => cx.theme().yellow,
                        CiStatus::Unknown => cx.theme().muted_foreground,
                    };
                    let mut badges = h_flex().gap_2().items_center();
                    if pr.has_conflicts {
                        badges = badges.child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(cx.theme().red)
                                .child("Conflicts"),
                        );
                    }
                    badges = badges
                        .child(
                            div()
                                .text_xs()
                                .text_color(ci_color)
                                .child(format!("CI {:?}", pr.ci_status)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!("{:?} · Review {:?}", pr.state, pr.review_decision)),
                        );

                    col = col.child(
                        h_flex()
                            .p_2p5()
                            .justify_between()
                            .items_center()
                            .border_1()
                            .border_color(cx.theme().border)
                            .rounded(cx.theme().radius)
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .child(format!("#{} {}", pr.number, pr.title)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!(
                                                "branch: {} · Workspace: {}",
                                                pr.branch,
                                                pr.workspace_name.as_deref().unwrap_or("-")
                                            )),
                                    ),
                            )
                            .child(badges),
                    );
                }
            }
        }
        col
    }

    pub(crate) fn render_bots_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .child(t(loc, TextKey::NavBots)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .p_2()
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        div()
                            .w_32()
                            .child(Input::new(&self.bot_name_input).xsmall()),
                    )
                    .child(
                        div()
                            .w_32()
                            .child(Input::new(&self.bot_cron_input).xsmall()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.bot_precheck_input).xsmall()),
                    )
                    .child(
                        Button::new("bot-add-btn")
                            .primary()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label(t(loc, TextKey::ActionAddBot))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_bot_rule(window, cx);
                            })),
                    ),
            );

        if self.snapshot.bot_rules.is_empty() {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoBots)),
            );
        } else {
            for (idx, rule) in self.snapshot.bot_rules.iter().enumerate() {
                let rid = rule.id.clone();
                let rid_del = rule.id.clone();
                let rule_toggle = rule.clone();
                let enabled = rule.enabled;
                let trigger_label = match &rule.trigger {
                    teammate_domain::BotTrigger::Schedule { cron } => format!("Schedule: {cron}"),
                    teammate_domain::BotTrigger::Event { event_type } => {
                        format!("Event: {event_type}")
                    }
                    teammate_domain::BotTrigger::Manual => "Manual".to_string(),
                };
                col = col.child(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(div().text_sm().font_semibold().child(format!(
                                    "{}  [{}]",
                                    rule.name,
                                    if rule.enabled { "Active" } else { "Paused" }
                                )))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "{trigger_label} · Server: {} · Precheck: {}",
                                            rule.target_server_id,
                                            rule.precheck_command.as_deref().unwrap_or("(none)")
                                        )),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Switch::new(("bot-enabled-sw", idx))
                                        .checked(enabled)
                                        .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                            this.toggle_bot_rule_enabled(
                                                rule_toggle.clone(),
                                                *next,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new(("bot-run", idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Play)
                                        .label(t(loc, TextKey::ActionRunNow))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.trigger_bot_rule_now(rid.clone(), cx);
                                        })),
                                )
                                .child(
                                    Button::new(("bot-del", idx))
                                        .ghost()
                                        .xsmall()
                                        .label(t(loc, TextKey::ActionDelete))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.delete_bot_rule_by_id(rid_del.clone(), cx);
                                        })),
                                ),
                        ),
                );
            }
        }

        if !self.snapshot.bot_runs.is_empty() {
            col = col.child(div().pt_2().text_sm().font_semibold().child("Recent Runs"));
            for run in self.snapshot.bot_runs.iter().take(15) {
                col = col.child(
                    div()
                        .p_2()
                        .text_xs()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(format!(
                            "[{:?}] {} — {}",
                            run.status, run.rule_id, run.summary
                        )),
                );
            }
        }

        col
    }

    pub(crate) fn render_servers_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let header = h_flex()
            .justify_between()
            .items_center()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .child(t(loc, TextKey::NavServers)),
                    )
                    .child(
                        Button::new("srv-tab-nodes")
                            .ghost()
                            .xsmall()
                            .selected(self.server_sub_tab == ServerSubTab::Nodes)
                            .label(t(loc, TextKey::TabServerNodes))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.server_sub_tab = ServerSubTab::Nodes;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("srv-tab-aliases")
                            .ghost()
                            .xsmall()
                            .selected(self.server_sub_tab == ServerSubTab::Aliases)
                            .label(t(loc, TextKey::PathAliasesAndVenvs))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.server_sub_tab = ServerSubTab::Aliases;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("srv-sync-mesh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .label(t(loc, TextKey::ActionSyncMesh))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sync_mesh_now(cx);
                            })),
                    )
                    .child(
                        Button::new("srv-pair-mesh")
                            .ghost()
                            .xsmall()
                            .label(t(loc, TextKey::ActionPairMesh))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = Some(ActiveModal::PairMesh);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("srv-reprobe")
                            .ghost()
                            .xsmall()
                            .label(t(loc, TextKey::ActionReprobe))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reprobe_local_server(cx);
                            })),
                    )
                    .child(
                        Button::new("srv-add-btn")
                            .primary()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label(t(loc, TextKey::AddServer))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = Some(ActiveModal::AddServer);
                                cx.notify();
                            })),
                    ),
            );

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(header);

        match self.server_sub_tab {
            ServerSubTab::Nodes => {
                col = col.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Read-only ~/.ssh/config auto-discovery + custom servers saved strictly to Teammate servers.toml."),
                );

                let mut online_idx: Vec<usize> = Vec::new();
                let mut other_idx: Vec<usize> = Vec::new();
                for (i, s) in self.snapshot.servers.iter().enumerate() {
                    if s.status == ServerStatus::Online {
                        online_idx.push(i);
                    } else {
                        other_idx.push(i);
                    }
                }

                for (group_label, group_idx) in [
                    (TextKey::ServerGroupOnline, &online_idx),
                    (TextKey::ServerGroupOther, &other_idx),
                ] {
                    if group_idx.is_empty() {
                        continue;
                    }
                    col = col.child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{} ({})", t(loc, group_label), group_idx.len())),
                    );
                    for &idx in group_idx {
                        let srv = &self.snapshot.servers[idx];
                        let status_txt = match srv.status {
                            ServerStatus::Online => t(loc, TextKey::StatusOnline),
                            ServerStatus::NotInitialized => t(loc, TextKey::StatusNotInitialized),
                            ServerStatus::Offline => t(loc, TextKey::StatusOffline),
                            ServerStatus::Upgrading => t(loc, TextKey::StatusUpgrading),
                        };
                        let dot_color = match srv.status {
                            ServerStatus::Online => cx.theme().green,
                            ServerStatus::NotInitialized => cx.theme().yellow,
                            ServerStatus::Offline => cx.theme().red,
                            ServerStatus::Upgrading => cx.theme().accent_foreground,
                        };
                        let detail = if srv.status == ServerStatus::Online {
                            format!(
                                "{}/{} · copilot={} · opencode={} · docker={} · aliases={}",
                                srv.capabilities.os,
                                srv.capabilities.arch,
                                if srv.capabilities.copilot_cli.installed {
                                    "yes"
                                } else {
                                    "no"
                                },
                                if srv.capabilities.opencode.installed {
                                    "yes"
                                } else {
                                    "no"
                                },
                                if srv.capabilities.docker_daemon_running {
                                    "live"
                                } else {
                                    "off"
                                },
                                srv.path_aliases.len(),
                            )
                        } else if let Some(ssh) = &srv.ssh {
                            format!(
                                "ssh {}{}",
                                ssh.user
                                    .as_deref()
                                    .map(|u| format!("{u}@"))
                                    .unwrap_or_default(),
                                ssh.hostname
                            )
                        } else {
                            "Not initialized".to_string()
                        };

                        let sid = srv.id.clone();
                        let sid_rm = srv.id.clone();
                        let mut right = h_flex().gap_2().items_center().child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!("{:?} · {status_txt}", srv.source)),
                        );

                        if srv.status != ServerStatus::Online {
                            right = right.child(
                                Button::new(("srv-setup", idx))
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::SetupServer))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_setup_server_modal(sid.clone(), cx);
                                    })),
                            );
                        }

                        if srv.id != "local" {
                            right = right.child(
                                Button::new(("srv-rm", idx))
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionRemoveServer))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_server(sid_rm.clone(), cx);
                                    })),
                            );
                        }

                        col = col.child(
                            h_flex()
                                .p_3()
                                .justify_between()
                                .items_center()
                                .border_1()
                                .border_color(cx.theme().border)
                                .rounded(cx.theme().radius)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(div().size_2().rounded_full().bg(dot_color))
                                        .child(
                                            v_flex()
                                                .gap_0p5()
                                                .child(div().text_sm().font_semibold().child(
                                                    if srv.is_local_alias {
                                                        format!(
                                                            "{} {}",
                                                            srv.display_name,
                                                            t(loc, TextKey::ServerLocalAliasSuffix)
                                                        )
                                                    } else {
                                                        srv.display_name.clone()
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(detail),
                                                ),
                                        ),
                                )
                                .child(right),
                        );
                    }
                }
            }
            ServerSubTab::Aliases => {
                col = col.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Model weights & Python venvs stay strictly on each server's own local disk (never synced). Projected into sessions as .tm/<alias>, $TM_<ALIAS>, and container /tm/<alias>:ro."),
                );
                let mut srv_picker = h_flex().flex_wrap().gap_1();
                for (idx, srv) in self.snapshot.servers.iter().take(12).enumerate() {
                    let sid = srv.id.clone();
                    srv_picker = srv_picker.child(
                        Button::new(("alias-srv", idx))
                            .ghost()
                            .xsmall()
                            .selected(self.alias_target_server == srv.id)
                            .label(srv.id.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.alias_target_server = sid.clone();
                                cx.notify();
                            })),
                    );
                }
                col = col.child(srv_picker).child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .p_2()
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            div()
                                .w_32()
                                .child(Input::new(&self.alias_name_input).xsmall()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&self.alias_path_input).xsmall()),
                        )
                        .child(
                            Button::new("alias-add-btn")
                                .primary()
                                .xsmall()
                                .icon(IconName::Plus)
                                .label("Add Path Alias")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_add_path_alias(window, cx);
                                })),
                        ),
                );

                if let Some(srv) = self
                    .snapshot
                    .servers
                    .iter()
                    .find(|s| s.id == self.alias_target_server)
                {
                    for (idx, alias) in srv.path_aliases.iter().enumerate() {
                        let aname = alias.name.clone();
                        col = col.child(
                            h_flex()
                                .p_2p5()
                                .justify_between()
                                .items_center()
                                .border_1()
                                .border_color(cx.theme().border)
                                .rounded(cx.theme().radius)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .child(format!(
                                            ".tm/{}  (${})  ->  {}",
                                            alias.name,
                                            alias.env_var_name(),
                                            alias.local_path
                                        )),
                                )
                                .child(
                                    Button::new(("alias-rm", idx))
                                        .ghost()
                                        .xsmall()
                                        .label(t(loc, TextKey::ActionDelete))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_path_alias(&aname, cx);
                                        })),
                                ),
                        );
                    }
                }
            }
        }

        col
    }

    pub(crate) fn render_credentials_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .child(t(loc, TextKey::DynamicCredentialsTitle)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::DynamicCredentialsNote)),
            );

        if let Some(catalog) = &self.snapshot.credentials {
            for (idx, dyn_cred) in catalog.dynamic.iter().enumerate() {
                let kind = dyn_cred.kind;
                let checked = dyn_cred.enabled;
                let next_policy = match dyn_cred.policy {
                    ConfirmationPolicy::ConfirmEveryUse => ConfirmationPolicy::AllowForSession,
                    ConfirmationPolicy::AllowForSession => ConfirmationPolicy::ConfirmEveryUse,
                };
                col = col.child(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(div().text_sm().font_semibold().child(dyn_cred.display_name.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "Detected locally: {} · Policy: {:?} (content never read/stored)",
                                            dyn_cred.detected_locally, dyn_cred.policy
                                        )),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Button::new(("dyn-pol", idx))
                                        .ghost()
                                        .xsmall()
                                        .label(format!("{:?}", dyn_cred.policy))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_dynamic_cred(kind, checked, Some(next_policy), cx);
                                        })),
                                )
                                .child(
                                    Switch::new(("dyn-cred-sw", idx))
                                        .checked(checked)
                                        .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                            this.toggle_dynamic_cred(kind, *next, None, cx);
                                        })),
                                ),
                        ),
                );
            }

            col = col
                .child(
                    div()
                        .pt_2()
                        .text_base()
                        .font_semibold()
                        .child(t(loc, TextKey::CustomCredentialsTitle)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "{} · Loopback HTTP Proxy: {}",
                            t(loc, TextKey::CustomCredentialsNote),
                            catalog.proxy_url.as_deref().unwrap_or("disabled")
                        )),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .p_2()
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            div()
                                .w_32()
                                .child(Input::new(&self.cred_name_input).xsmall()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&self.cred_domains_input).xsmall()),
                        )
                        .child(
                            div()
                                .w_48()
                                .child(Input::new(&self.cred_secret_input).xsmall()),
                        )
                        .child(
                            Button::new("cred-mode-toggle")
                                .ghost()
                                .xsmall()
                                .label(match self.cred_new_mode {
                                    ForwardingMode::HttpProxyHeader => "HTTP Proxy (0 plaintext)",
                                    ForwardingMode::EphemeralEnvMemory => "Ephemeral Memory Env",
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cred_new_mode = match this.cred_new_mode {
                                        ForwardingMode::HttpProxyHeader => {
                                            ForwardingMode::EphemeralEnvMemory
                                        }
                                        ForwardingMode::EphemeralEnvMemory => {
                                            ForwardingMode::HttpProxyHeader
                                        }
                                    };
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("cred-add-btn")
                                .primary()
                                .xsmall()
                                .icon(IconName::Plus)
                                .label(t(loc, TextKey::ActionAddCustomCred))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_add_custom_credential(window, cx);
                                })),
                        ),
                );

            for (idx, custom) in catalog.custom.iter().enumerate() {
                let cname = custom.name.clone();
                let has_local_secret = catalog.secret_stored_locally.contains(&custom.name);
                col = col.child(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(div().text_sm().font_semibold().child(format!(
                                    "{}  [{}]",
                                    custom.name,
                                    if has_local_secret {
                                        "Secret in local 0600 vault"
                                    } else {
                                        "Metadata only"
                                    }
                                )))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "{:?} · domains: {}",
                                            custom.mode,
                                            custom.domain_allowlist.join(", ")
                                        )),
                                ),
                        )
                        .child(
                            Button::new(("cred-del", idx))
                                .ghost()
                                .xsmall()
                                .label(t(loc, TextKey::ActionDelete))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_custom_credential(cname.clone(), cx);
                                })),
                        ),
                );
            }
        }

        // Filterable Security Audit Log (zero plaintext secrets ever logged)
        let filter_q = self
            .audit_filter_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let filtered_audit: Vec<_> = self
            .snapshot
            .audit_log
            .iter()
            .filter(|e| {
                filter_q.is_empty()
                    || e.action.to_ascii_lowercase().contains(&filter_q)
                    || e.actor.to_ascii_lowercase().contains(&filter_q)
                    || e.target.to_ascii_lowercase().contains(&filter_q)
                    || e.detail.to_ascii_lowercase().contains(&filter_q)
            })
            .take(30)
            .collect();

        col = col
            .child(
                div()
                    .pt_3()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_base()
                    .font_semibold()
                    .child(t(loc, TextKey::AuditLogTitle)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::AuditLogNote)),
            )
            .child(
                div()
                    .w_full()
                    .child(Input::new(&self.audit_filter_input).xsmall()),
            );

        if filtered_audit.is_empty() {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoAuditLog)),
            );
        } else {
            for entry in filtered_audit {
                let badge_color = if entry.action.contains("denied")
                    || entry.detail.contains("rejected")
                    || entry.action.contains("delete")
                {
                    cx.theme().red
                } else if entry.action.contains("relay") || entry.action.contains("use") {
                    cx.theme().yellow
                } else {
                    cx.theme().green
                };
                col = col.child(
                    h_flex()
                        .p_2()
                        .gap_2()
                        .justify_between()
                        .items_center()
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_color(badge_color)
                                        .child(format!(
                                            "{} · {} -> {}",
                                            entry.action, entry.actor, entry.target
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(entry.detail.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().muted_foreground)
                                .child(entry.timestamp.format("%H:%M:%S").to_string()),
                        ),
                );
            }
        }

        col
    }

    pub(crate) fn render_settings_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .child(t(loc, TextKey::NavSettings)),
            )
            .child(
                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t(loc, TextKey::LanguageSetting)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(
                                        "English-first default with instant EN / 简体中文 toggle.",
                                    ),
                            ),
                    )
                    .child(
                        Button::new("settings-locale-btn")
                            .ghost()
                            .small()
                            .label(loc.display_name())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.locale = this.locale.toggle();
                                cx.notify();
                            })),
                    ),
            )
            .child({
                let current_size = self.terminal_font_size;
                let mut presets = h_flex().gap_1().items_center();
                for preset in [12.0_f32, 13.0, 14.0, 15.0, 16.0, 18.0] {
                    let is_selected = (current_size - preset).abs() < 0.1;
                    presets = presets.child(
                        Button::new(("settings-font-preset", preset as usize))
                            .ghost()
                            .xsmall()
                            .selected(is_selected)
                            .label(format!("{}", preset as u32))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_terminal_font_size(preset, cx);
                            })),
                    );
                }

                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t(loc, TextKey::TerminalFontSizeSetting)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "{} ({})",
                                        t(loc, TextKey::TerminalFontSizeNote),
                                        self.terminal_font.family
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_shrink_0()
                            .child(presets)
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("settings-font-dec")
                                            .ghost()
                                            .xsmall()
                                            .label("−")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_terminal_font_size(
                                                    this.terminal_font_size - 1.0,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        div()
                                            .min_w(px(44.0))
                                            .text_center()
                                            .text_xs()
                                            .font_semibold()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .child(format!("{:.0} px", current_size)),
                                    )
                                    .child(
                                        Button::new("settings-font-inc")
                                            .ghost()
                                            .xsmall()
                                            .label("+")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_terminal_font_size(
                                                    this.terminal_font_size + 1.0,
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
            });

        if let Some(st) = &self.snapshot.status {
            col = col.child(
                v_flex()
                    .p_3()
                    .gap_1()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child("Local teammated Daemon"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "v{} (protocol v{}) · node={} · pid={} · mesh={} (mTLS={}) · proxy={}",
                                st.daemon_version,
                                st.protocol_version,
                                st.node_id,
                                st.pid,
                                st.mesh_listen_addr.as_deref().unwrap_or("disabled"),
                                if st.mesh_tls { "on" } else { "off" },
                                st.cred_proxy_url.as_deref().unwrap_or("off")
                            )),
                    ),
            );
        }

        let (hs_enabled, local_mem_count) = self
            .snapshot
            .memory_config
            .as_ref()
            .map(|c| (c.hindsight.enabled, c.local_entries_count))
            .unwrap_or((false, 0));

        col = col
            .child(
                div()
                    .pt_2()
                    .text_sm()
                    .font_semibold()
                    .child(t(loc, TextKey::MemorySettingTitle)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::MemorySettingNote)),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "Layer 1 Built-in SQLite FTS5 + HANDOFF.md: Active ({local_mem_count} local entries, secret-scrubbed)"
                            )),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .child(t(loc, TextKey::HindsightSettingTitle)),
                            )
                            .child(
                                Switch::new("settings-hindsight-sw")
                                    .checked(hs_enabled)
                                    .on_click(cx.listener(|this, next: &bool, _, cx| {
                                        this.toggle_hindsight_enabled(*next, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.hindsight_url_input).xsmall()),
                            )
                            .child(
                                div()
                                    .w_32()
                                    .child(Input::new(&self.hindsight_prefix_input).xsmall()),
                            )
                            .child(
                                Button::new("settings-hindsight-save")
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionSave))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_hindsight_settings(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .pt_2()
                    .text_sm()
                    .font_semibold()
                    .child(t(loc, TextKey::AutoCheckpointSetting)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::AutoCheckpointOffNote)),
            );

        for (idx, ws) in self.snapshot.workspaces.iter().enumerate() {
            let wid = ws.id.clone();
            let enabled = ws.auto_checkpoint_enabled;
            col = col.child(
                h_flex()
                    .p_2p5()
                    .justify_between()
                    .items_center()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        div()
                            .text_xs()
                            .child(format!("{} ({})", ws.name, ws.root_path)),
                    )
                    .child(Switch::new(("ws-auto-cp", idx)).checked(enabled).on_click(
                        cx.listener(move |this, next: &bool, _, cx| {
                            this.toggle_workspace_auto_checkpoint(wid.clone(), *next, cx);
                        }),
                    )),
            );
        }

        col
    }
}
