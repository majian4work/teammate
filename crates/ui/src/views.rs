//! Feature views for all 7 Activity Bar destinations in Teammate Desktop.
//!
//! Strictly uses `cx.theme()` semantic tokens (`ActiveTheme`) with zero hardcoded hex/RGB values.

use crate::gpui::prelude::FluentBuilder as _;
use crate::{
    ActiveModal, ActiveView, PreviewContent, RightInspectorTab, SelfImproveSubTab, ServerSubTab,
    SwitchMode, TmateApp,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    StyledExt as _, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, Textarea},
    scroll::ScrollableElement as _,
    switch::Switch,
    text::TextView,
    v_flex,
};
use gpui_kit::*;
use std::collections::{BTreeMap, HashMap};
use tmate_domain::{
    ApprovalStatus, CiStatus, ConfirmationPolicy, ForwardingMode, PrRecord, PrState, ServerStatus,
    SessionStatus,
};
use tmate_i18n::{TextKey, t};

/// Convert any embedded UTC build timestamp (`YYYY-MM-DD HH:MMZ`) in a version
/// string into the viewer's local timezone (`YYYY-MM-DD HH:MM`) for display,
/// while keeping the underlying canonical UTC string untouched for comparisons.
pub(crate) fn format_version_for_display(ver: &str) -> String {
    let bytes = ver.as_bytes();
    if bytes.len() < 17 {
        return ver.to_string();
    }
    for i in 0..=bytes.len() - 17 {
        let slice = &bytes[i..i + 17];
        if slice[4] == b'-'
            && slice[7] == b'-'
            && slice[10] == b' '
            && slice[13] == b':'
            && slice[16] == b'Z'
            && let Ok(ts_str) = std::str::from_utf8(&slice[..16])
            && let Ok(naive) = chrono::NaiveDateTime::parse_from_str(ts_str, "%Y-%m-%d %H:%M")
        {
            let local = naive
                .and_utc()
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string();
            let mut out = String::with_capacity(ver.len());
            out.push_str(&ver[..i]);
            out.push_str(&local);
            out.push_str(&ver[i + 17..]);
            return out;
        }
    }
    ver.to_string()
}

/// Pick a distinct semantic theme color for a detected coding agent tab.
///
/// The first instance of each known agent gets its signature accent color; if multiple tabs
/// inside the same session run the same agent (e.g. two `Copilot` tabs), subsequent tabs rotate
/// through the theme palette so each sidebar pill and top tab share a unique matching color.
fn agent_tab_color(
    agent: &str,
    duplicate_index: usize,
    theme: &gpui_kit::component::Theme,
) -> Hsla {
    let palette = [
        theme.blue,
        theme.green,
        theme.yellow,
        theme.cyan,
        theme.magenta,
        theme.primary,
    ];
    let base_idx = match agent {
        "Copilot" => 0,
        "OpenCode" => 1,
        "Claude" => 2,
        "Codex" => 3,
        "Gemini" => 4,
        "Aider" => 5,
        "Goose" => 1,
        "Amp" => 2,
        "Cursor" => 3,
        "Kiro" => 4,
        "Cline" => 5,
        _ => {
            let hash = agent.bytes().fold(0usize, |acc, b| {
                acc.wrapping_mul(31).wrapping_add(b as usize)
            });
            hash % palette.len()
        }
    };
    palette[(base_idx + duplicate_index) % palette.len()]
}

impl TmateApp {
    /// Compact unified TitleBar (Herdr / Chrome style): combines window dragging &
    /// native minimize/maximize/close controls with the active session's terminal tab strip
    /// on a single 36px top row.
    pub(crate) fn render_session_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.session_context_menu.clone()?;
        let loc = self.locale;
        let switch_sid = menu.target_sid.clone();
        let rename_gid = menu.group_id.clone();
        let close_gid = menu.group_id.clone();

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
                        .w(px(184.0))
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
                            Button::new("ctx-sess-switch")
                                .ghost()
                                .small()
                                .w_full()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::new(gpui_kit::assets::IconName::Server)
                                                .size(px(13.0))
                                                .text_color(cx.theme().muted_foreground),
                                        )
                                        .child(
                                            div().text_xs().child(t(loc, TextKey::SwitchServer)),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.session_context_menu = None;
                                    this.select_session(switch_sid.clone(), cx);
                                    this.open_switch_server_modal(SwitchMode::Handoff, cx);
                                })),
                        )
                        .child(
                            Button::new("ctx-sess-rename")
                                .ghost()
                                .small()
                                .w_full()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::new(IconName::FileText)
                                                .size(px(13.0))
                                                .text_color(cx.theme().muted_foreground),
                                        )
                                        .child(
                                            div().text_xs().child(t(loc, TextKey::RenameSession)),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_rename_session_modal(rename_gid.clone(), window, cx);
                                })),
                        )
                        .child(div().h(px(1.0)).w_full().my_0p5().bg(cx.theme().border))
                        .child(
                            Button::new("ctx-sess-close")
                                .ghost()
                                .small()
                                .w_full()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::new(IconName::Close)
                                                .size(px(13.0))
                                                .text_color(cx.theme().red),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(cx.theme().red)
                                                .child(t(loc, TextKey::CloseSession)),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.close_session_group(close_gid.clone(), cx);
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let title_bar_left_pad = if cfg!(target_os = "macos") {
            80.0
        } else {
            12.0
        };
        // Activity bar (`w_12` = 48px) + Sessions sidebar (`w_64` = 256px) = 304px.
        let sessions_left_offset = (48.0 + 256.0) - title_bar_left_pad;

        let brand_slot = if self.active_view == ActiveView::Sessions {
            h_flex()
                .flex_shrink_0()
                .w(px(sessions_left_offset))
                .h_full()
                .items_center()
                .border_r_1()
                .border_color(cx.theme().border)
                .text_xs()
                .font_semibold()
                .text_color(cx.theme().foreground)
                .child("Teammate")
        } else {
            h_flex()
                .flex_shrink_0()
                .h_full()
                .pr(px(10.0))
                .items_center()
                .text_xs()
                .font_semibold()
                .text_color(cx.theme().foreground)
                .child("Teammate")
        };

        let mut bar = TitleBar::new().h(px(36.0)).child(brand_slot);

        if self.active_view == ActiveView::Sessions {
            let mut terminal_tabs = h_flex()
                .id("term-tabs-strip")
                .flex_1()
                .min_w_0()
                .h_full()
                .pl(px(6.0))
                .pt(px(4.0))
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

            let active_group_id = self.active_session_group_id();
            let mut seen_tab_agents: HashMap<String, usize> = HashMap::new();
            for (idx, tab_sid) in self.open_terminal_tabs.iter().enumerate() {
                let Some(sess) = self
                    .snapshot
                    .sessions
                    .iter()
                    .find(|s| &s.id == tab_sid && !Self::is_self_evolve_session(s))
                else {
                    continue;
                };
                if let Some(ref cur_group) = active_group_id
                    && sess.group_id() != cur_group
                {
                    continue;
                }
                let is_active = self.selected_session_id.as_deref() == Some(tab_sid.as_str());
                let select_sid = tab_sid.clone();
                let close_sid = tab_sid.clone();
                let tab_agent = self.session_detected_agent(sess);
                let agent_color = tab_agent.as_deref().map(|agent| {
                    let count = seen_tab_agents.entry(agent.to_string()).or_insert(0);
                    let dup_idx = *count;
                    *count += 1;
                    agent_tab_color(agent, dup_idx, cx.theme())
                });
                let tab_icon_color = match sess.status {
                    SessionStatus::NeedsApproval | SessionStatus::WaitingCredential => {
                        cx.theme().warning
                    }
                    SessionStatus::Failed => cx.theme().danger,
                    _ => match agent_color {
                        Some(c) => c,
                        None if is_active => cx.theme().foreground,
                        None => cx.theme().muted_foreground,
                    },
                };
                let is_warming = self.warming_tabs.contains_key(tab_sid);
                let tab_icon = if is_warming {
                    gpui_kit::component::spinner::Spinner::new()
                        .xsmall()
                        .color(cx.theme().primary)
                        .into_any_element()
                } else if tab_agent.is_some() {
                    Icon::new(IconName::Bot)
                        .size(px(13.0))
                        .text_color(tab_icon_color)
                        .into_any_element()
                } else {
                    Icon::new(gpui_kit::assets::IconName::Terminal)
                        .size(px(12.0))
                        .text_color(tab_icon_color)
                        .into_any_element()
                };
                let dir_label = self.session_display_title(sess);

                let mut tab = h_flex()
                    .id(("term-tab", idx))
                    .flex_shrink_0()
                    .w(if tab_agent.is_some() {
                        px(200.0)
                    } else {
                        px(168.0)
                    })
                    .pl(px(10.0))
                    .pr(px(6.0))
                    .gap(px(6.0))
                    .items_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_session(select_sid.clone(), cx);
                        window.focus(&this.term_focus_handle, cx);
                    }));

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

                let title_el = if let Some(agent) = tab_agent {
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(px(4.0))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_semibold()
                                .text_color(agent_color.unwrap_or(cx.theme().primary))
                                .child(agent),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("·"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(if is_active {
                                    cx.theme().foreground
                                } else {
                                    cx.theme().muted_foreground
                                })
                                .truncate()
                                .child(dir_label),
                        )
                        .into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_medium()
                        .truncate()
                        .child(dir_label)
                        .into_any_element()
                };

                let cwd_warning_tip = self.tab_cwd_warning_tooltip(sess);
                tab = tab
                    .child(tab_icon)
                    .child(title_el)
                    .when_some(cwd_warning_tip, |el, tip| {
                        el.child(
                            Button::new(("term-tab-cwd-warn", idx))
                                .ghost()
                                .xsmall()
                                .tooltip(tip)
                                .icon(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(12.0))
                                        .text_color(cx.theme().yellow),
                                ),
                        )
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
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.quick_new_terminal(cx);
                        window.focus(&this.term_focus_handle, cx);
                    }))
                    .child(Icon::new(IconName::Plus).size(px(13.0))),
            );

            let header_actions = h_flex()
                .flex_shrink_0()
                .pr(px(6.0))
                .gap(px(4.0))
                .items_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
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

            bar = bar.child(terminal_tabs).child(header_actions);
        } else {
            let section_label = match self.active_view {
                ActiveView::Sessions => "",
                ActiveView::PullRequests => t(loc, TextKey::NavPullRequests),
                ActiveView::Bots => t(loc, TextKey::NavBots),
                ActiveView::Servers => t(loc, TextKey::NavServers),
                ActiveView::Sync => t(loc, TextKey::NavSync),
                ActiveView::Settings => t(loc, TextKey::NavSettings),
                ActiveView::SelfImproveDebug => t(loc, TextKey::NavSelfImproveDebug),
            };
            bar = bar.child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("· {section_label}")),
            );
        }

        bar
    }

    pub(crate) fn render_session_terminal(&self, sid: &str, cx: &mut Context<Self>) -> Div {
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

        let search_matches = if self.term_search_open {
            self.term_search_matches.clone()
        } else {
            Vec::new()
        };
        let active_search_match = if self.term_search_open && !self.term_search_matches.is_empty() {
            Some(self.term_search_active_idx)
        } else {
            None
        };

        let opts = crate::term::TerminalRenderOptions {
            font: self.terminal_font.clone(),
            font_size: px(self.terminal_font_size),
            bg: cx.theme().background,
            accent: cx.theme().primary,
            negotiated_size,
            layout: std::rc::Rc::clone(&buf.layout),
            selection: buf.selection,
            search_matches,
            active_search_match,
            hovered_link: buf.hovered_link.clone(),
        };

        let callbacks = crate::term::TerminalCallbacks {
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
        };

        let mut container = v_flex()
            .relative()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(crate::term::render_terminal(
                &buf.grid,
                opts,
                self.term_focus_handle.clone(),
                callbacks,
            ));

        if self.term_search_open {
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
                        Button::new("term-search-prev")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronUp)
                            .tooltip(t(self.locale, TextKey::PreviousMatch))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.step_terminal_search(-1, cx);
                            })),
                    )
                    .child(
                        Button::new("term-search-next")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronDown)
                            .tooltip(t(self.locale, TextKey::NextMatch))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.step_terminal_search(1, cx);
                            })),
                    )
                    .child(
                        Button::new("term-search-close")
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

    pub(crate) fn render_sessions_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;

        // 1. Left Session Sidebar — shows active sessions aligned with the top terminal tabs.
        let active_sessions: Vec<(usize, &tmate_domain::SessionRecord)> = self
            .snapshot
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && !Self::is_self_evolve_session(s)
            })
            .collect();

        let mut session_list = v_flex()
            .flex_1()
            .min_h_0()
            .pr_3()
            .gap_1()
            .overflow_y_scrollbar();
        let mut linked_split_panel: Option<AnyElement> = None;
        {
            let active_group_id = self.active_session_group_id();

            // Virtual Session Groups: visually link original and switched logical sessions
            // across N servers (rendered in a dedicated bottom split panel while keeping every
            // session intact under its own Server above).
            let mut linked_group_ids: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            type LinkedMember<'a> = (
                String,
                crate::VirtualMemberRole,
                Vec<(usize, &'a tmate_domain::SessionRecord)>,
            );
            type LinkedGroup<'a> = (String, Vec<LinkedMember<'a>>);
            let mut virtual_groups: Vec<LinkedGroup<'_>> = Vec::new();

            for vg in &self.virtual_session_groups {
                let mut members: Vec<LinkedMember<'_>> = Vec::new();
                for member in &vg.members {
                    let mut tabs: Vec<(usize, &tmate_domain::SessionRecord)> = active_sessions
                        .iter()
                        .copied()
                        .filter(|(_, s)| s.group_id() == member.group_id)
                        .collect();
                    if !tabs.is_empty() {
                        tabs.sort_by_key(|(_, s)| s.created_at);
                        let role = vg.member_role(&member.group_id);
                        members.push((member.group_id.clone(), role, tabs));
                    }
                }
                if members.len() >= 2 {
                    for (gid, _, _) in &members {
                        linked_group_ids.insert(gid.clone());
                    }
                    virtual_groups.push((vg.name.clone(), members));
                }
            }

            // Fallback auto-linking by non-empty `workspace_name` across 2+ distinct servers,
            // excluding sessions that the user explicitly unlinked.
            let mut ws_groups: BTreeMap<String, Vec<(usize, &tmate_domain::SessionRecord)>> =
                BTreeMap::new();
            for &(idx, sess) in &active_sessions {
                if !linked_group_ids.contains(sess.group_id())
                    && !self.unlinked_group_ids.contains(sess.group_id())
                    && !sess.workspace_name.trim().is_empty()
                {
                    ws_groups
                        .entry(sess.workspace_name.clone())
                        .or_default()
                        .push((idx, sess));
                }
            }
            for (ws_name, rows) in ws_groups {
                let distinct_servers: std::collections::BTreeSet<&str> =
                    rows.iter().map(|(_, s)| s.server_id.as_str()).collect();
                if distinct_servers.len() >= 2 {
                    let mut grouped_members: Vec<(
                        String,
                        Vec<(usize, &tmate_domain::SessionRecord)>,
                    )> = Vec::new();
                    for (idx, s) in rows {
                        let gid = s.group_id().to_string();
                        linked_group_ids.insert(gid.clone());
                        if let Some((_, list)) = grouped_members.iter_mut().find(|(k, _)| k == &gid)
                        {
                            list.push((idx, s));
                        } else {
                            grouped_members.push((gid, vec![(idx, s)]));
                        }
                    }
                    for (_, tabs) in &mut grouped_members {
                        tabs.sort_by_key(|(_, s)| s.created_at);
                    }
                    grouped_members.sort_by_key(|(_, tabs)| tabs[0].1.created_at);
                    let last_idx = grouped_members.len().saturating_sub(1);
                    let typed_members: Vec<LinkedMember<'_>> = grouped_members
                        .into_iter()
                        .enumerate()
                        .map(|(i, (gid, tabs))| {
                            let role = if i == last_idx {
                                crate::VirtualMemberRole::Active
                            } else {
                                crate::VirtualMemberRole::Standby
                            };
                            (gid, role, tabs)
                        })
                        .collect();
                    virtual_groups.push((ws_name, typed_members));
                }
            }

            if !virtual_groups.is_empty() {
                let vg_count = virtual_groups.len();
                let mut linked_scroll = v_flex()
                    .max_h(px(210.0))
                    .pr_3()
                    .gap_1()
                    .overflow_y_scrollbar();

                for (vg_name, members) in virtual_groups {
                    let servers_chain: Vec<String> = {
                        let mut seen = Vec::new();
                        for (_, _, tabs) in &members {
                            let label = self.server_display_label(&tabs[0].1.server_id);
                            if !seen.contains(&label) {
                                seen.push(label);
                            }
                        }
                        seen
                    };
                    linked_scroll = linked_scroll.child(
                        h_flex()
                            .px_1()
                            .pt_1()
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
                                            .size(px(12.0))
                                            .text_color(cx.theme().primary),
                                    )
                                    .child(
                                        div().text_xs().font_semibold().truncate().child(vg_name),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .flex_shrink_0()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(servers_chain.join(" → ")),
                            ),
                    );

                    // Visually connect all linked sessions with a left primary accent line.
                    let mut group_box = v_flex()
                        .ml_2()
                        .pl_2()
                        .gap(px(2.0))
                        .border_l_2()
                        .border_color(cx.theme().primary);

                    for (gid, role, tabs) in members {
                        let (first_idx, first_tab) = tabs[0];
                        let tab_count = tabs.len();
                        let selected = active_group_id.as_deref() == Some(gid.as_str());
                        let target_sid = if selected {
                            self.selected_session_id
                                .clone()
                                .unwrap_or_else(|| first_tab.id.clone())
                        } else {
                            first_tab.id.clone()
                        };
                        let has_cwd_warn = tabs
                            .iter()
                            .any(|(_, s)| self.tab_cwd_warning_tooltip(s).is_some());
                        let mut seen_agents: HashMap<String, usize> = HashMap::new();
                        let mut agent_entries: Vec<(usize, String, String, Hsla, bool)> =
                            Vec::new();
                        for (tab_idx, s) in &tabs {
                            if let Some(agent) = self.session_detected_agent(s) {
                                let dup_idx = {
                                    let count = seen_agents.entry(agent.clone()).or_insert(0);
                                    let current = *count;
                                    *count += 1;
                                    current
                                };
                                let color = agent_tab_color(&agent, dup_idx, cx.theme());
                                let is_tab_active =
                                    self.selected_session_id.as_deref() == Some(s.id.as_str());
                                agent_entries.push((
                                    *tab_idx,
                                    s.id.clone(),
                                    agent,
                                    color,
                                    is_tab_active,
                                ));
                            }
                        }
                        let icon_color = if tabs.iter().any(|(_, s)| {
                            matches!(
                                s.status,
                                SessionStatus::NeedsApproval | SessionStatus::WaitingCredential
                            )
                        }) {
                            cx.theme().yellow
                        } else if tabs.iter().any(|(_, s)| s.status == SessionStatus::Failed) {
                            cx.theme().red
                        } else if !agent_entries.is_empty() {
                            cx.theme().primary
                        } else if selected {
                            cx.theme().foreground
                        } else {
                            cx.theme().muted_foreground
                        };
                        let srv_icon = if first_tab.server_id == "local" {
                            gpui_kit::assets::IconName::Laptop
                        } else {
                            gpui_kit::assets::IconName::Server
                        };
                        let srv_label = self.server_display_label(&first_tab.server_id);
                        let is_switching_linked =
                            self.switching_server.as_ref().is_some_and(|sw| {
                                sw.target_server == first_tab.server_id
                                    || sw.source_group_id.as_deref() == Some(gid.as_str())
                            });
                        let ctx_group_id = gid.clone();
                        let ctx_target_sid = target_sid.clone();
                        let activate_gid = gid.clone();
                        let unlink_gid = gid.clone();
                        let (role_label, role_color) = match role {
                            crate::VirtualMemberRole::Active => {
                                (t(loc, TextKey::RoleActive), cx.theme().primary)
                            }
                            crate::VirtualMemberRole::Standby => {
                                (t(loc, TextKey::RoleStandby), cx.theme().muted_foreground)
                            }
                            crate::VirtualMemberRole::Outdated => {
                                (t(loc, TextKey::RoleOutdated), cx.theme().yellow)
                            }
                            crate::VirtualMemberRole::Diverged => {
                                (t(loc, TextKey::RoleDiverged), cx.theme().yellow)
                            }
                        };

                        let mut row_block = v_flex().gap(px(2.0)).child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap(px(2.0))
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.session_context_menu =
                                            Some(crate::SessionContextMenu {
                                                group_id: ctx_group_id.clone(),
                                                target_sid: ctx_target_sid.clone(),
                                                position: ev.position,
                                            });
                                        cx.notify();
                                    }),
                                )
                                .child(
                                    Button::new(("sess-linked-row", first_idx))
                                        .ghost()
                                        .small()
                                        .flex_1()
                                        .min_w_0()
                                        .selected(selected)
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
                                                        .child(if is_switching_linked {
                                                            gpui_kit::component::spinner::Spinner::new()
                                                                .xsmall()
                                                                .color(cx.theme().primary)
                                                                .into_any_element()
                                                        } else {
                                                            Icon::new(srv_icon)
                                                                .size(px(12.0))
                                                                .text_color(if role == crate::VirtualMemberRole::Active {
                                                                    cx.theme().primary
                                                                } else {
                                                                    icon_color
                                                                })
                                                                .into_any_element()
                                                        })
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .truncate()
                                                                .when(
                                                                    role == crate::VirtualMemberRole::Active,
                                                                    |d| d.font_semibold(),
                                                                )
                                                                .when(
                                                                    role != crate::VirtualMemberRole::Active
                                                                        && !selected,
                                                                    |d| {
                                                                        d.text_color(
                                                                            cx.theme()
                                                                                .muted_foreground,
                                                                        )
                                                                    },
                                                                )
                                                                .child(srv_label),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .flex_shrink_0()
                                                        .items_center()
                                                        .gap_1()
                                                        .when(
                                                            role == crate::VirtualMemberRole::Diverged
                                                                || has_cwd_warn,
                                                            |el| {
                                                                el.child(
                                                                    Icon::new(
                                                                        IconName::TriangleAlert,
                                                                    )
                                                                    .size(px(11.0))
                                                                    .text_color(cx.theme().yellow),
                                                                )
                                                            },
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.0))
                                                                .font_medium()
                                                                .text_color(role_color)
                                                                .child(role_label),
                                                        )
                                                        .when(tab_count > 1, |el| {
                                                            el.child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(
                                                                        cx.theme().muted_foreground,
                                                                    )
                                                                    .child(format!("{tab_count}")),
                                                            )
                                                        }),
                                                ),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.session_context_menu = None;
                                            this.select_session(target_sid.clone(), cx);
                                            window.focus(&this.term_focus_handle, cx);
                                        })),
                                )
                                .when(role != crate::VirtualMemberRole::Active, |el| {
                                    el.child(
                                        Button::new(("sess-linked-sync", first_idx))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::RefreshCw)
                                            .tooltip(t(loc, TextKey::ActionSyncActivate))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.activate_virtual_member(
                                                    activate_gid.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    Button::new(("sess-linked-unlink", first_idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Close)
                                        .tooltip(t(loc, TextKey::ActionUnlink))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.unlink_virtual_member(unlink_gid.clone(), cx);
                                        })),
                                ),
                        );

                        if !agent_entries.is_empty() {
                            let mut agent_pills = h_flex()
                                .flex_wrap()
                                .items_center()
                                .gap_1()
                                .pl(px(18.0))
                                .pr_1()
                                .pb(px(3.0));
                            for (tab_idx, agent_sid, agent_name, agent_color, is_tab_active) in
                                agent_entries
                            {
                                let pill = h_flex()
                                    .id(("sess-linked-agent-pill", tab_idx))
                                    .items_center()
                                    .gap(px(4.0))
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if is_tab_active {
                                        agent_color
                                    } else {
                                        agent_color.opacity(0.45)
                                    })
                                    .bg(if is_tab_active {
                                        agent_color.opacity(0.22)
                                    } else {
                                        agent_color.opacity(0.10)
                                    })
                                    .text_color(agent_color)
                                    .text_xs()
                                    .font_medium()
                                    .hover(|s| s.bg(agent_color.opacity(0.25)))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.session_context_menu = None;
                                        this.select_session(agent_sid.clone(), cx);
                                        window.focus(&this.term_focus_handle, cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::Bot)
                                            .size(px(11.0))
                                            .text_color(agent_color),
                                    )
                                    .child(agent_name);
                                agent_pills = agent_pills.child(pill);
                            }
                            row_block = row_block.child(agent_pills);
                        }

                        group_box = group_box.child(row_block);
                    }
                    linked_scroll = linked_scroll.child(group_box);
                }

                linked_split_panel = Some(
                    v_flex()
                        .flex_shrink_0()
                        .pt_2()
                        .gap_1()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(
                            h_flex()
                                .px_1()
                                .justify_between()
                                .items_center()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            Icon::new(gpui_kit::assets::IconName::Link2)
                                                .size(px(12.0))
                                                .text_color(cx.theme().primary),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(t(loc, TextKey::LinkedWorkspaces)),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!("{vg_count}")),
                                ),
                        )
                        .child(linked_scroll)
                        .into_any_element(),
                );
            }

            // Layer 1: Servers (local pinned at top, all other online servers sorted by name).
            let mut server_ids: Vec<String> = self
                .snapshot
                .servers
                .iter()
                .filter(|s| s.status == ServerStatus::Online)
                .map(|s| s.id.clone())
                .collect();
            for &(_, sess) in &active_sessions {
                if !server_ids.iter().any(|id| id == &sess.server_id) {
                    server_ids.push(sess.server_id.clone());
                }
            }
            server_ids.sort_by(|a, b| {
                let a_rec = self.snapshot.servers.iter().find(|s| &s.id == a);
                let b_rec = self.snapshot.servers.iter().find(|s| &s.id == b);
                let a_local = a == "local" || a_rec.map(|s| s.is_local_alias).unwrap_or(false);
                let b_local = b == "local" || b_rec.map(|s| s.is_local_alias).unwrap_or(false);
                let a_name = a_rec
                    .map(|s| s.display_name.to_lowercase())
                    .unwrap_or_else(|| a.to_lowercase());
                let b_name = b_rec
                    .map(|s| s.display_name.to_lowercase())
                    .unwrap_or_else(|| b.to_lowercase());
                b_local
                    .cmp(&a_local)
                    .then_with(|| a_name.cmp(&b_name))
                    .then_with(|| a.cmp(b))
            });

            let active_group_id = self.active_session_group_id();

            for (srv_idx, server_id) in server_ids.into_iter().enumerate() {
                let srv_rec = self.snapshot.servers.iter().find(|s| s.id == server_id);
                let is_local =
                    server_id == "local" || srv_rec.map(|s| s.is_local_alias).unwrap_or(false);
                let srv_online = srv_rec
                    .map(|s| s.status == ServerStatus::Online)
                    .unwrap_or(server_id == "local");
                let srv_label = if is_local {
                    if srv_rec.map(|s| s.is_local_alias).unwrap_or(false) {
                        format!("{server_id} {}", t(loc, TextKey::ServerLocalAliasSuffix))
                    } else {
                        "Local".to_string()
                    }
                } else {
                    srv_rec
                        .map(|s| s.display_name.clone())
                        .unwrap_or_else(|| server_id.clone())
                };
                let srv_icon = if is_local {
                    gpui_kit::assets::IconName::Laptop
                } else {
                    gpui_kit::assets::IconName::Server
                };
                let add_server_id = server_id.clone();
                let is_switching_target = self
                    .switching_server
                    .as_ref()
                    .is_some_and(|sw| sw.target_server == server_id);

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
                                        .child(srv_label.clone()),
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
                                            "{} ({srv_label})",
                                            t(loc, TextKey::NewSession)
                                        ))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.create_new_session_on_server(
                                                add_server_id.clone(),
                                                cx,
                                            );
                                            window.focus(&this.term_focus_handle, cx);
                                        })),
                                )
                                .child(if is_switching_target {
                                    gpui_kit::component::spinner::Spinner::new()
                                        .xsmall()
                                        .color(cx.theme().primary)
                                        .into_any_element()
                                } else {
                                    div()
                                        .size(px(6.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(if srv_online {
                                            cx.theme().green
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .into_any_element()
                                }),
                        ),
                );

                // Layer 2: Logical Sessions under this Server (grouped by `session_group_id`).
                // Every session always stays visible under its Server even when linked across servers.
                let mut grouped: Vec<(String, Vec<(usize, &tmate_domain::SessionRecord)>)> =
                    Vec::new();
                for &(idx, sess) in &active_sessions {
                    if sess.server_id != server_id {
                        continue;
                    }
                    let gid = sess.group_id().to_string();
                    if let Some((_, list)) = grouped.iter_mut().find(|(k, _)| k == &gid) {
                        list.push((idx, sess));
                    } else {
                        grouped.push((gid, vec![(idx, sess)]));
                    }
                }
                for (_, tabs) in &mut grouped {
                    tabs.sort_by_key(|(_, s)| s.created_at);
                }
                // Order sessions chronologically (oldest first) so newly created sessions append at the bottom.
                grouped.sort_by_key(|(_, tabs)| tabs[0].1.created_at);

                for (gid, tabs) in grouped {
                    let (first_idx, first_tab) = tabs[0];
                    let tab_count = tabs.len();
                    let selected = active_group_id.as_deref() == Some(gid.as_str());
                    let is_linked_group = linked_group_ids.contains(&gid);
                    let has_cwd_warn = tabs
                        .iter()
                        .any(|(_, s)| self.tab_cwd_warning_tooltip(s).is_some());
                    let target_sid = if selected {
                        self.selected_session_id
                            .clone()
                            .unwrap_or_else(|| first_tab.id.clone())
                    } else {
                        first_tab.id.clone()
                    };
                    // Collect every tab running a detected agent (unmerged) with its matched color.
                    let mut seen_agents: HashMap<String, usize> = HashMap::new();
                    let mut agent_entries: Vec<(usize, String, String, Hsla, bool)> = Vec::new();
                    for (tab_idx, s) in &tabs {
                        if let Some(agent) = self.session_detected_agent(s) {
                            let dup_idx = {
                                let count = seen_agents.entry(agent.clone()).or_insert(0);
                                let current = *count;
                                *count += 1;
                                current
                            };
                            let color = agent_tab_color(&agent, dup_idx, cx.theme());
                            let is_tab_active =
                                self.selected_session_id.as_deref() == Some(s.id.as_str());
                            agent_entries.push((
                                *tab_idx,
                                s.id.clone(),
                                agent,
                                color,
                                is_tab_active,
                            ));
                        }
                    }
                    let has_agents = !agent_entries.is_empty();
                    let term_icon_color = if tabs.iter().any(|(_, s)| {
                        matches!(
                            s.status,
                            SessionStatus::NeedsApproval | SessionStatus::WaitingCredential
                        )
                    }) {
                        cx.theme().yellow
                    } else if tabs.iter().any(|(_, s)| s.status == SessionStatus::Failed) {
                        cx.theme().red
                    } else if has_agents {
                        cx.theme().primary
                    } else if selected {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    };
                    let session_name = self.session_group_display_name(first_tab);
                    let ctx_group_id = first_tab.group_id().to_string();
                    let ctx_target_sid = target_sid.clone();
                    let is_switching_source = self
                        .switching_server
                        .as_ref()
                        .and_then(|sw| sw.source_group_id.as_deref())
                        == Some(gid.as_str());

                    let mut session_block = v_flex().pl_3().gap(px(2.0)).child(
                        div()
                            .w_full()
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.session_context_menu = Some(crate::SessionContextMenu {
                                        group_id: ctx_group_id.clone(),
                                        target_sid: ctx_target_sid.clone(),
                                        position: ev.position,
                                    });
                                    cx.notify();
                                }),
                            )
                            .child(
                                Button::new(("sess-row", first_idx))
                                    .ghost()
                                    .small()
                                    .w_full()
                                    .selected(selected)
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
                                                    .child(if is_switching_source {
                                                        gpui_kit::component::spinner::Spinner::new()
                                                            .xsmall()
                                                            .color(cx.theme().primary)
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
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap_1()
                                                    .when(is_linked_group, |el| {
                                                        el.child(
                                                            Icon::new(
                                                                gpui_kit::assets::IconName::Link2,
                                                            )
                                                            .size(px(11.0))
                                                            .text_color(cx.theme().primary),
                                                        )
                                                    })
                                                    .when(has_cwd_warn, |el| {
                                                        el.child(
                                                            Icon::new(IconName::TriangleAlert)
                                                                .size(px(11.0))
                                                                .text_color(cx.theme().yellow),
                                                        )
                                                    })
                                                    .when(tab_count > 1, |el| {
                                                        el.child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(
                                                                    cx.theme().muted_foreground,
                                                                )
                                                                .child(format!("{tab_count}")),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.session_context_menu = None;
                                        this.select_session(target_sid.clone(), cx);
                                        window.focus(&this.term_focus_handle, cx);
                                    })),
                            ),
                    );

                    if !agent_entries.is_empty() {
                        let mut agent_pills = h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1()
                            .pl(px(18.0))
                            .pr_1()
                            .pb(px(3.0));
                        for (tab_idx, agent_sid, agent_name, agent_color, is_tab_active) in
                            agent_entries
                        {
                            let pill = h_flex()
                                .id(("sess-agent-pill", tab_idx))
                                .items_center()
                                .gap(px(4.0))
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(if is_tab_active {
                                    agent_color
                                } else {
                                    cx.theme().border
                                })
                                .bg(if is_tab_active {
                                    cx.theme().secondary
                                } else {
                                    cx.theme().sidebar
                                })
                                .text_size(px(10.0))
                                .font_medium()
                                .text_color(if is_tab_active {
                                    cx.theme().foreground
                                } else {
                                    cx.theme().muted_foreground
                                })
                                .hover(|s| {
                                    s.bg(cx.theme().secondary).text_color(cx.theme().foreground)
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_session(agent_sid.clone(), cx);
                                    window.focus(&this.term_focus_handle, cx);
                                }))
                                .child(
                                    Icon::new(IconName::Bot)
                                        .size(px(11.0))
                                        .text_color(agent_color),
                                )
                                .child(agent_name);
                            agent_pills = agent_pills.child(pill);
                        }
                        session_block = session_block.child(agent_pills);
                    }

                    session_list = session_list.child(session_block);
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
                            .child(t(loc, TextKey::NavServers)),
                    )
                    .child(
                        Button::new("sidebar-add-machine")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip(t(loc, TextKey::AddMachine))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_add_machine_modal(cx);
                            })),
                    ),
            )
            .child(session_list)
            .children(linked_split_panel);

        // 2. Center Workbench: Terminal Tab Strip + Primary Session Stream + Optional Preview Split
        let stream_placeholder = "No session selected.\n\nClick '+ New session' under a server in the left rail to start a Login Shell.";

        // The center pane *is* the terminal: a real VT100 grid (`crate::term`) rendered with
        // colors/cursor and real-time keyboard capture — no separate bordered input box or
        // "Send" button; typing goes straight to the PTY like any native terminal emulator.
        let primary_pane = match self
            .selected_session_id
            .clone()
            .and_then(|sid| self.terminal_buffers.get(&sid).map(|_| sid))
        {
            Some(sid) => self.render_session_terminal(&sid, cx),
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

        let center = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .bg(cx.theme().background)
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
                    .pr_3()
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

                let mut col = v_flex()
                    .flex_1()
                    .min_h_0()
                    .pr_3()
                    .gap_2()
                    .overflow_y_scrollbar();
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

    pub(crate) fn render_notifications_popover(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.notifications_open {
            return None;
        }
        let loc = self.locale;
        let pending_count = self
            .snapshot
            .approvals
            .iter()
            .filter(|a| a.status == ApprovalStatus::Pending)
            .count();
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

        let mut list = v_flex()
            .flex_1()
            .min_h_0()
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

        if self.snapshot.approvals.is_empty() && !has_error && !has_history {
            list = list.child(
                div()
                    .py_6()
                    .text_center()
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
                let srv_label = if item.server_id == "local" {
                    "Local"
                } else {
                    item.server_id.as_str()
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
                            .child(div().text_xs().font_semibold().child(item.summary.clone()))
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
                                Button::new(("apr-no", idx))
                                    .danger()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionReject))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resolve_approval_item(id_no.clone(), false, ver, cx);
                                    })),
                            )
                            .child(
                                Button::new(("apr-ok", idx))
                                    .primary()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionApprove))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resolve_approval_item(id_ok.clone(), true, ver, cx);
                                    })),
                            ),
                    );
                }
                list = list.child(row);
            }
        }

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
                        .h(px(320.0))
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
                        .child(list),
                )
                .into_any_element(),
        )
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
                    tmate_domain::BotTrigger::Schedule { cron } => format!("Schedule: {cron}"),
                    tmate_domain::BotTrigger::Event { event_type } => {
                        format!("Event: {event_type}")
                    }
                    tmate_domain::BotTrigger::Manual => "Manual".to_string(),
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
        let is_nodes = self.server_sub_tab == ServerSubTab::Nodes;
        let is_env = self.server_sub_tab == ServerSubTab::Environment;
        let is_updates = self.server_sub_tab == ServerSubTab::Updates;

        let local_daemon_ver = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.daemon_version.as_str())
            .unwrap_or(tmate_domain::BUILD_VERSION);
        let has_outdated_node = local_daemon_ver != tmate_domain::BUILD_VERSION
            || self.snapshot.servers.iter().any(|srv| {
                srv.id != "local"
                    && !srv.is_local_alias
                    && srv
                        .daemon_version
                        .as_deref()
                        .is_some_and(|v| v != local_daemon_ver)
            });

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
                                    cx.notify();
                                }),
                            )
                            .child(t(loc, TextKey::TabServerNodes)),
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
                                    cx.notify();
                                }),
                            )
                            .child(t(loc, TextKey::TabEnvironment)),
                    )
                    .child(
                        h_flex()
                            .id("srv-tab-updates")
                            .h_full()
                            .px_4()
                            .gap_1p5()
                            .items_center()
                            .text_xs()
                            .border_b_2()
                            .when(is_updates, |el| {
                                el.bg(cx.theme().background)
                                    .border_color(cx.theme().primary)
                                    .text_color(cx.theme().foreground)
                                    .font_semibold()
                            })
                            .when(!is_updates, |el| {
                                el.border_color(gpui::transparent_black())
                                    .text_color(cx.theme().muted_foreground)
                                    .hover(|s| {
                                        s.bg(cx.theme().secondary).text_color(cx.theme().foreground)
                                    })
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.server_sub_tab = ServerSubTab::Updates;
                                    cx.notify();
                                }),
                            )
                            .child(t(loc, TextKey::TabServerUpdates))
                            .when(has_outdated_node, |el| {
                                el.child(div().size(px(6.)).rounded_full().bg(cx.theme().yellow))
                            }),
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
                            .label(t(loc, TextKey::AddMachine))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_add_machine_modal(cx);
                            })),
                    ),
            );

        if is_env {
            return v_flex()
                .flex_1()
                .size_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .bg(cx.theme().background)
                .child(tab_bar)
                .child(self.render_credentials_view(cx));
        }

        if is_updates {
            return v_flex()
                .flex_1()
                .size_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .bg(cx.theme().background)
                .child(tab_bar)
                .child(self.render_server_updates_view(cx));
        }

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar();

        match self.server_sub_tab {
            ServerSubTab::Environment | ServerSubTab::Updates => {}
            ServerSubTab::Nodes => {
                let online_idx: Vec<usize> = self
                    .snapshot
                    .servers
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| (s.status == ServerStatus::Online).then_some(i))
                    .collect();

                if !online_idx.is_empty() {
                    col = col.child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "{} ({})",
                                t(loc, TextKey::ServerGroupOnline),
                                online_idx.len()
                            )),
                    );
                    for &idx in &online_idx {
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
                            let ver_prefix = srv
                                .daemon_version
                                .as_deref()
                                .map(|v| format!("v{} · ", format_version_for_display(v)))
                                .unwrap_or_default();
                            format!(
                                "{ver_prefix}{}/{} · copilot={} · opencode={} · docker={} · aliases={}",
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
                        let sid_env = srv.id.clone();
                        let sid_custom = srv.id.clone();
                        let srv_label = if srv.id == "local" {
                            "Local".to_string()
                        } else {
                            srv.display_name.clone()
                        };
                        let dotenv_global_on = self.snapshot.dotenv_config.enabled;
                        let env_hook_on = dotenv_global_on
                            && !self
                                .snapshot
                                .dotenv_config
                                .disabled_servers
                                .iter()
                                .any(|d| d == &srv.id);
                        let effective_count = self
                            .snapshot
                            .dotenv_config
                            .effective_vars_for(&srv.id)
                            .len();
                        let has_custom = self
                            .snapshot
                            .dotenv_config
                            .server_overrides
                            .get(&srv.id)
                            .is_some_and(|raw| !tmate_domain::parse_dotenv(raw).is_empty())
                            || self
                                .snapshot
                                .dotenv_config
                                .server_disabled_keys
                                .get(&srv.id)
                                .is_some_and(|keys| !keys.is_empty());
                        let env_btn_label = if effective_count > 0 {
                            format!("Env ({effective_count})")
                        } else {
                            "Env".to_string()
                        };
                        let mut right = h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Switch::new(("srv-env-hook", idx))
                                    .xsmall()
                                    .checked(env_hook_on)
                                    .disabled(!dotenv_global_on)
                                    .label(t(loc, TextKey::DotenvHookLabel))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_dotenv_server(sid_env.clone(), cx);
                                    })),
                            )
                            .child(
                                Button::new(("srv-env-edit", idx))
                                    .ghost()
                                    .xsmall()
                                    .selected(has_custom)
                                    .label(env_btn_label)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_server_env_modal(
                                            sid_custom.clone(),
                                            srv_label.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{:?} · {status_txt}", srv.source)),
                            );

                        let is_connecting = matches!(
                            &self.connect_notice,
                            Some(crate::ServerConnectNotice::Connecting { server_id })
                                if server_id == &srv.id
                        );
                        if srv.status != ServerStatus::Online {
                            if is_connecting {
                                right = right.child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .px_2()
                                        .text_xs()
                                        .text_color(cx.theme().primary)
                                        .child(
                                            gpui_kit::component::spinner::Spinner::new()
                                                .xsmall()
                                                .color(cx.theme().primary),
                                        )
                                        .child(t(loc, TextKey::ConnectingToServer)),
                                );
                            } else {
                                right = right.child(
                                    Button::new(("srv-setup", idx))
                                        .primary()
                                        .xsmall()
                                        .label(t(loc, TextKey::SetupServer))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.connect_server(sid.clone(), cx);
                                        })),
                                );
                            }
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

                        let is_switching_srv = self
                            .switching_server
                            .as_ref()
                            .is_some_and(|sw| sw.target_server == srv.id);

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
                                        .child(if is_switching_srv {
                                            gpui_kit::component::spinner::Spinner::new()
                                                .xsmall()
                                                .color(cx.theme().primary)
                                                .into_any_element()
                                        } else {
                                            div()
                                                .size_2()
                                                .rounded_full()
                                                .bg(dot_color)
                                                .into_any_element()
                                        })
                                        .child(
                                            v_flex()
                                                .gap_0p5()
                                                .child(div().text_sm().font_semibold().child(
                                                    if srv.id == "local" {
                                                        "Local".to_string()
                                                    } else if srv.is_local_alias {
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

                col = col.child(
                    div().pt_2().child(
                        Button::new("srv-add-bottom")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .label(t(loc, TextKey::AddMachine))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_add_machine_modal(cx);
                            })),
                    ),
                );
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

    pub(crate) fn render_server_updates_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let update_source = self.update_source;
        let busy = self.update_in_progress;

        let desktop_ver = tmate_domain::BUILD_VERSION.to_string();
        let local_daemon_ver = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.daemon_version.clone())
            .unwrap_or_else(|| desktop_ver.clone());
        let ref_ver = local_daemon_ver.clone();
        let local_outdated = local_daemon_ver != desktop_ver;

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar();

        // 1. Local Build & Daemon Version Info
        let mut info_card = v_flex()
            .p_3()
            .gap_1()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .child("Local Build & tmated Daemon"),
            )
            .child(
                div()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "Desktop UI: v{} · protocol v{} · pid={}",
                        format_version_for_display(tmate_domain::FULL_VERSION),
                        tmate_protocol::PROTOCOL_VERSION,
                        std::process::id(),
                    )),
            );

        if let Some(st) = &self.snapshot.status {
            info_card = info_card.child(
                div()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "Local tmated: v{} (protocol v{}) · node={} · pid={} · mesh={} (mTLS={}) · proxy={}",
                        format_version_for_display(&st.daemon_version),
                        st.protocol_version,
                        st.node_id,
                        st.pid,
                        st.mesh_listen_addr.as_deref().unwrap_or("disabled"),
                        if st.mesh_tls { "on" } else { "off" },
                        st.cred_proxy_url.as_deref().unwrap_or("off")
                    )),
            );
        }
        col = col.child(info_card);

        // 2. One-Click Component Updates (Local + All Initialized/Mesh Remote Nodes)
        let mut nodes_list = v_flex().gap_1p5();
        let local_daemon_disp = format_version_for_display(&local_daemon_ver);
        let desktop_disp = format_version_for_display(&desktop_ver);
        let mut all_nodes: Vec<(String, String, String, Option<bool>, String)> = vec![(
            "local".to_string(),
            format!(
                "Local ({}/{})",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
            if local_outdated {
                format!("tmated v{local_daemon_disp} · UI v{desktop_disp}")
            } else {
                format!("v{local_daemon_disp}")
            },
            Some(!local_outdated),
            "local".to_string(),
        )];
        for srv in &self.snapshot.servers {
            if srv.id == "local"
                || srv.is_local_alias
                || (srv.mesh_addr.is_none()
                    && srv.daemon_version.is_none()
                    && srv.status == tmate_domain::ServerStatus::NotInitialized)
            {
                continue;
            }
            let plat = if !srv.capabilities.os.is_empty() && !srv.capabilities.arch.is_empty() {
                format!("{}/{}", srv.capabilities.os, srv.capabilities.arch)
            } else {
                "ssh".to_string()
            };
            let (ver_text, up_to_date) = match &srv.daemon_version {
                Some(v) => (
                    format!("v{}", format_version_for_display(v)),
                    Some(v == &ref_ver),
                ),
                None => ("not initialized".to_string(), None),
            };
            all_nodes.push((
                srv.id.clone(),
                format!("{} ({plat})", srv.display_name),
                ver_text,
                up_to_date,
                srv.id.clone(),
            ));
        }

        for (row_idx, (sid, label, ver, up_to_date, target_id)) in all_nodes.into_iter().enumerate()
        {
            let version_badge: Option<AnyElement> = up_to_date.map(|same| {
                let (text, color) = if same {
                    (t(loc, TextKey::UpdateBadgeUpToDate), cx.theme().success)
                } else {
                    (t(loc, TextKey::UpdateBadgeOutdated), cx.theme().yellow)
                };
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(color)
                    .text_size(px(10.))
                    .text_color(color)
                    .child(text)
                    .into_any_element()
            });

            let status_el: Option<AnyElement> = match self.node_update_status.get(&sid) {
                Some(crate::NodeUpdateUiStatus::Updating) => Some(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(gpui_kit::component::spinner::Spinner::new().xsmall())
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t(loc, TextKey::UpdateStatusUpdating)),
                        )
                        .into_any_element(),
                ),
                Some(crate::NodeUpdateUiStatus::Done(detail)) => Some(
                    div()
                        .text_xs()
                        .text_color(cx.theme().success)
                        .child(format!("{} · {detail}", t(loc, TextKey::UpdateStatusDone)))
                        .into_any_element(),
                ),
                Some(crate::NodeUpdateUiStatus::Failed(err)) => Some(
                    div()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .max_w(px(320.))
                        .truncate()
                        .child(format!("{}: {err}", t(loc, TextKey::UpdateStatusFailed)))
                        .into_any_element(),
                ),
                None => None,
            };

            let mut version_row = h_flex().gap_1p5().items_center().child(
                div()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(ver),
            );
            if let Some(badge) = version_badge {
                version_row = version_row.child(badge);
            }

            let mut right_row = h_flex().gap_2().items_center();
            if let Some(st_el) = status_el {
                right_row = right_row.child(st_el);
            }
            right_row = right_row.child(
                Button::new(("srv-update-node", row_idx))
                    .ghost()
                    .xsmall()
                    .disabled(busy)
                    .label(t(loc, TextKey::UpdateNodeAction))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.trigger_upgrade_node(target_id.clone(), cx);
                    })),
            );

            nodes_list = nodes_list.child(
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
                                    .child(label),
                            )
                            .child(version_row),
                    )
                    .child(right_row),
            );
        }

        let source_pills = h_flex()
            .gap_1()
            .items_center()
            .child(
                Button::new("srv-update-src-auto")
                    .ghost()
                    .xsmall()
                    .selected(update_source == tmate_protocol::UpdateSource::Auto)
                    .label(t(loc, TextKey::UpdateSourceAuto))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.update_source = tmate_protocol::UpdateSource::Auto;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("srv-update-src-local")
                    .ghost()
                    .xsmall()
                    .selected(update_source == tmate_protocol::UpdateSource::LocalCopy)
                    .label(t(loc, TextKey::UpdateSourceLocal))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.update_source = tmate_protocol::UpdateSource::LocalCopy;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("srv-update-src-gh")
                    .ghost()
                    .xsmall()
                    .selected(update_source == tmate_protocol::UpdateSource::GithubRelease)
                    .label(t(loc, TextKey::UpdateSourceGithub))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.update_source = tmate_protocol::UpdateSource::GithubRelease;
                        cx.notify();
                    })),
            );

        col = col.child(
            v_flex()
                .p_3()
                .gap_2()
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius)
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .child(t(loc, TextKey::UpdatesTitle)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t(loc, TextKey::UpdatesNote)),
                                ),
                        )
                        .child(
                            Button::new("srv-update-all-btn")
                                .primary()
                                .small()
                                .disabled(busy)
                                .label(t(loc, TextKey::UpdateAllAction))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_upgrade_all(cx);
                                })),
                        ),
                )
                .child(source_pills)
                .child(nodes_list),
        );

        col
    }

    pub(crate) fn render_credentials_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let dotenv = &self.snapshot.dotenv_config;
        let parsed_count = tmate_domain::parse_dotenv(&dotenv.raw_dotenv).len();
        let dotenv_enabled = dotenv.enabled;

        let dotenv_card = v_flex()
            .p_3()
            .gap_2p5()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t(loc, TextKey::DotenvTitle)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "v{} · {} vars",
                                        dotenv.generation, parsed_count
                                    )),
                            ),
                    )
                    .child(
                        Switch::new("dotenv-global-toggle")
                            .checked(dotenv_enabled)
                            .label(if dotenv_enabled {
                                t(loc, TextKey::DotenvEnabledAll)
                            } else {
                                t(loc, TextKey::DotenvDisabledAll)
                            })
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                this.toggle_dotenv_global(*checked, cx);
                            })),
                    ),
            )
            .child(Textarea::new(&self.dotenv_input).small())
            .child(
                h_flex().justify_end().child(
                    Button::new("dotenv-save")
                        .small()
                        .primary()
                        .label(t(loc, TextKey::DotenvSaveAndRefresh))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.save_dotenv_config(cx);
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
            .child(dotenv_card)
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .child(t(loc, TextKey::DynamicCredentialsTitle)),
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
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .child(dyn_cred.display_name.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "Detected: {} · Policy: {:?}",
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
                                            this.toggle_dynamic_cred(
                                                kind,
                                                checked,
                                                Some(next_policy),
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Switch::new(("dyn-cred-sw", idx)).checked(checked).on_click(
                                        cx.listener(move |this, next: &bool, _, cx| {
                                            this.toggle_dynamic_cred(kind, *next, None, cx);
                                        }),
                                    ),
                                ),
                        ),
                );
            }

            col = col
                .child(
                    h_flex()
                        .pt_2()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(t(loc, TextKey::CustomCredentialsTitle)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "Proxy: {}",
                                    catalog.proxy_url.as_deref().unwrap_or("off")
                                )),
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
        v_flex()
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
            })
    }

    pub(crate) fn render_sync_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let (hs_enabled, local_mem_count) = self
            .snapshot
            .memory_config
            .as_ref()
            .map(|c| (c.hindsight.enabled, c.local_entries_count))
            .unwrap_or((false, 0));

        let mut col = v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .gap_3()
            .bg(cx.theme().background)
            .overflow_y_scrollbar()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .child(t(loc, TextKey::NavSync)),
                    )
                    .child(
                        Button::new("sync-view-mesh-now")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .label(t(loc, TextKey::ActionSyncMesh))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sync_mesh_now(cx);
                            })),
                    ),
            )
            // 1. Cross-Machine Agent Memory
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        div()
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
                                Switch::new("sync-hindsight-sw")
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
                                Button::new("sync-hindsight-save")
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionSave))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_hindsight_settings(cx);
                                    })),
                            ),
                    ),
            );

        // 2. Background Auto-Checkpointing (per-workspace, OFF by default)
        let mut auto_cp_card = v_flex()
            .p_3()
            .gap_2()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                div()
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

        if self.snapshot.workspaces.is_empty() {
            auto_cp_card = auto_cp_card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoWorkspaces)),
            );
        } else {
            for (idx, ws) in self.snapshot.workspaces.iter().enumerate() {
                let wid = ws.id.clone();
                let enabled = ws.auto_checkpoint_enabled;
                auto_cp_card = auto_cp_card.child(
                    h_flex()
                        .p_2p5()
                        .justify_between()
                        .items_center()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().secondary)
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
        }

        col = col.child(auto_cp_card);
        col
    }

    pub(crate) fn render_self_improve_debug_view(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let is_improve = self.self_improve_tab == SelfImproveSubTab::SelfImprove;
        let is_debug = self.self_improve_tab == SelfImproveSubTab::Debug;

        let mut header_actions = h_flex().gap_2().items_center();
        if is_improve {
            if self.active_self_evolve_session().is_some() {
                header_actions = header_actions
                    .child(
                        Button::new("evolve-new-worktree")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label(t(loc, TextKey::NewSelfImproveWorktree))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.launch_interactive_self_evolve(window, cx);
                            })),
                    )
                    .child(
                        Button::new("evolve-stop-session")
                            .ghost()
                            .xsmall()
                            .label(t(loc, TextKey::ActionStop))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stop_self_evolve_session(cx);
                            })),
                    );
            }
        } else {
            header_actions = header_actions
                .child(
                    Button::new("debug-sync-mesh")
                        .ghost()
                        .xsmall()
                        .label(t(loc, TextKey::ActionSyncMesh))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sync_mesh_now(cx);
                        })),
                )
                .child(
                    Button::new("debug-refresh")
                        .ghost()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .label(t(loc, TextKey::ActionRefresh))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_sync();
                            cx.notify();
                        })),
                );
        }

        let top_bar = h_flex()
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
                                    .hover(|s| {
                                        s.bg(cx.theme().secondary).text_color(cx.theme().foreground)
                                    })
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.self_improve_tab = SelfImproveSubTab::SelfImprove;
                                    this.maybe_auto_launch_self_evolve(window, cx);
                                    cx.notify();
                                }),
                            )
                            .child(Icon::new(IconName::Bot).xsmall())
                            .child(t(loc, TextKey::TabSelfImprove)),
                    )
                    .child(
                        h_flex()
                            .id("subtab-debug")
                            .h_full()
                            .px_4()
                            .gap_1p5()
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
                                    .hover(|s| {
                                        s.bg(cx.theme().secondary).text_color(cx.theme().foreground)
                                    })
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.self_improve_tab = SelfImproveSubTab::Debug;
                                    this.refresh_sync();
                                    cx.notify();
                                }),
                            )
                            .child(Icon::new(gpui_kit::assets::IconName::Cpu).xsmall())
                            .child(t(loc, TextKey::TabDebug)),
                    ),
            )
            .child(header_actions);

        let body = if is_improve {
            self.render_self_improve_tab(cx).into_any_element()
        } else {
            self.render_debug_tab(cx).into_any_element()
        };

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(top_bar)
            .child(body)
    }

    fn render_self_improve_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mono = cx.theme().mono_font_family.clone();

        if let Some(sess) = self.active_self_evolve_session() {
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
                .px_3()
                .py_1()
                .justify_between()
                .items_center()
                .gap_2()
                .bg(cx.theme().secondary)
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
                                .font_semibold()
                                .text_color(cx.theme().green)
                                .child(format!("Isolated: {branch_label}")),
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
                Some(_) => self.render_session_terminal(&sid, cx),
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
                            .child("Starting isolated Self-Improve agent terminal"),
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
                let btn = Button::new(("pick-self-improve-agent", idx))
                    .small()
                    .icon(IconName::Play)
                    .label(*label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.launch_interactive_self_evolve_with_agent(id_str.clone(), window, cx);
                    }));
                action_row = action_row.child(if idx == 0 {
                    btn.primary()
                } else {
                    btn.outline()
                });
            }
        } else if let Some((id, label)) = detected.first() {
            let id_str = (*id).to_string();
            action_row = action_row.child(
                Button::new("start-self-improve-agent")
                    .primary()
                    .small()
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
                Button::new("start-self-improve-shell")
                    .primary()
                    .small()
                    .icon(IconName::Play)
                    .label("Start Isolated Shell")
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

        // Gather live desktop binary metadata.
        let (desktop_exe, desktop_mtime) = std::env::current_exe()
            .ok()
            .map(|p| {
                let mtime = std::fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .ok()
                    .map(|st| {
                        chrono::DateTime::<chrono::Local>::from(st)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string()
                    });
                (p.to_string_lossy().to_string(), mtime)
            })
            .unwrap_or_else(|| ("(unknown)".to_string(), None));

        let viewport_str = self
            .last_viewport_size
            .map(|(c, r)| format!("{c}x{r}"))
            .unwrap_or_else(|| "unmeasured".to_string());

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
                                        "v{} · proto v{} · pid {}",
                                        format_version_for_display(tmate_domain::FULL_VERSION),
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
                                "Build: {} · Viewport: {} · Buffers: {} · Open Tabs: {}",
                                desktop_mtime.as_deref().unwrap_or("unknown"),
                                viewport_str,
                                self.terminal_buffers.len(),
                                self.open_terminal_tabs.len()
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(cx.theme().muted_foreground)
                            .truncate()
                            .child(format!("Binary: {desktop_exe}")),
                    ),
            );

        if let Some(st) = &self.snapshot.status {
            let started_local = st
                .started_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            let build_local = st
                .build_mtime
                .map(|m| {
                    m.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| "unknown (older tmated)".to_string());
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
                .unwrap_or_else(|| "disabled".to_string());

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
                                "tmated (Local Daemon · SANDBOX)"
                            } else {
                                "tmated (Local Daemon)"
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
                                                "v{} · proto v{} · pid {}",
                                                format_version_for_display(&st.daemon_version),
                                                st.protocol_version,
                                                st.pid
                                            )),
                                    )
                                    .child(
                                        Button::new("debug-restart-tmated")
                                            .ghost()
                                            .xsmall()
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
                                "Started: {started_local} · Build: {build_local} · Node: {}",
                                st.node_id
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "IPC: {} · Mesh: {} · Servers: {}/{} online · Active Sessions: {}",
                                st.ipc_endpoint,
                                mesh_str,
                                st.online_servers,
                                st.total_servers,
                                st.active_sessions
                            )),
                    )
                    .when_some(st.executable_path.as_ref(), |el, path| {
                        el.child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(cx.theme().muted_foreground)
                                .truncate()
                                .child(format!("Binary: {path}")),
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
                            .child("tmated: not connected"),
                    )
                    .child(
                        Button::new("debug-start-tmated")
                            .ghost()
                            .xsmall()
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
                                .child(format!("{} ({})", srv.display_name, srv.id)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(status_color)
                                .child(format!(
                                    "{:?} · daemon {} · mesh {}",
                                    srv.status,
                                    srv.daemon_version.as_deref().unwrap_or("-"),
                                    srv.mesh_addr.as_deref().unwrap_or("-")
                                )),
                        ),
                );
            }
            versions_card = versions_card.child(peer_list);
        }
        col = col.child(versions_card);

        // 3. Live Runners & Tabs Inspector.
        let active_sessions: Vec<&tmate_domain::SessionRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed))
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
                active_sessions.len()
            )))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::DebugRunnersSubtitle)),
            );

        if active_sessions.is_empty() {
            runners_card = runners_card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoSessions)),
            );
        } else {
            for (idx, sess) in active_sessions.iter().enumerate() {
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
                            "offset {} · grid {}x{}",
                            b.next_offset, b.negotiated_cols, b.negotiated_rows
                        )
                    })
                    .unwrap_or_else(|| "not attached".to_string());
                let runner_ver = sess.runner_version.as_deref().unwrap_or("legacy/unknown");
                let runner_pid = sess
                    .runner_pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let build_str = sess
                    .runner_build_mtime
                    .map(|m| {
                        m.with_timezone(&chrono::Local)
                            .format("%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_else(|| "-".to_string());
                let (vt_label, vt_color) = match sess.runner_vt_snapshot {
                    Some(true) => (t(loc, TextKey::DebugVtSnapshotReady), cx.theme().green),
                    Some(false) => (t(loc, TextKey::DebugLegacyRunner), cx.theme().yellow),
                    None => ("Remote / Unknown", cx.theme().muted_foreground),
                };

                runners_card = runners_card.child(
                    h_flex()
                        .p_2p5()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .bg(cx.theme().secondary)
                        .rounded(cx.theme().radius)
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
                                            format!(
                                                "[{}] {}{}",
                                                sess.server_id, dir_short, agent_part
                                            ),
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
                                            "{} · runner {} (v{}, build {}, pid {}) · {}",
                                            sess.id,
                                            sess.runner_id.as_deref().unwrap_or("-"),
                                            runner_ver,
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
                                    Button::new(("debug-open-tab", idx))
                                        .ghost()
                                        .xsmall()
                                        .label(t(loc, TextKey::DebugActionOpenTab))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.active_view = crate::ActiveView::Sessions;
                                            this.select_session(sid_open.clone(), cx);
                                            this.term_focus_handle.focus(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("debug-stop-tab", idx))
                                        .ghost()
                                        .xsmall()
                                        .label(t(loc, TextKey::ActionStop))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.close_terminal_tab(sid_stop.clone(), cx);
                                        })),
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

        if self.snapshot.audit_log.is_empty() {
            audit_card = audit_card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::EmptyNoAuditLog)),
            );
        } else {
            for entry in self.snapshot.audit_log.iter().take(20) {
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
