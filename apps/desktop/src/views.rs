//! Feature views for all 7 Activity Bar destinations in Teammate Desktop.
//!
//! Strictly uses `cx.theme()` semantic tokens (`ActiveTheme`) with zero hardcoded hex/RGB values.

use crate::gpui::prelude::FluentBuilder as _;
use crate::{
    ActiveView, PreviewContent, RightInspectorTab, SelfImproveSubTab, ServerSubTab, TmateApp,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    StyledExt as _, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    scroll::ScrollableElement as _,
    switch::Switch,
    text::TextView,
    v_flex,
};
use gpui_kit::*;
use std::collections::{BTreeMap, HashMap};
use tmate_domain::{ApprovalStatus, CiStatus, PaneStatus, PrRecord, PrState, ServerStatus};
use tmate_i18n::{Locale, TextKey, t};

const LOCAL_DATETIME_FMT: &str = "%Y-%m-%d %H:%M";

/// Format a UTC timestamp in the viewer's local timezone (`YYYY-MM-DD HH:MM`).
pub(crate) fn format_local_datetime(dt: chrono::DateTime<chrono::Utc>) -> String {
    dt.with_timezone(&chrono::Local)
        .format(LOCAL_DATETIME_FMT)
        .to_string()
}

/// Format a filesystem `SystemTime` in the viewer's local timezone (`YYYY-MM-DD HH:MM`).
pub(crate) fn format_local_system_time(st: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(st)
        .format(LOCAL_DATETIME_FMT)
        .to_string()
}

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
            && let Ok(naive) = chrono::NaiveDateTime::parse_from_str(ts_str, LOCAL_DATETIME_FMT)
        {
            let local = format_local_datetime(naive.and_utc());
            let mut out = String::with_capacity(ver.len());
            out.push_str(&ver[..i]);
            out.push_str(&local);
            out.push_str(&ver[i + 17..]);
            return out;
        }
    }
    ver.to_string()
}

/// Strip an embedded ` (YYYY-MM-DD HH:MMZ)` UTC timestamp from a version string
/// when the caller renders the local build timestamp separately.
pub(crate) fn strip_embedded_utc_timestamp(ver: &str) -> String {
    let bytes = ver.as_bytes();
    if bytes.len() < 19 {
        return ver.to_string();
    }
    for i in 0..=bytes.len() - 19 {
        let slice = &bytes[i..i + 19];
        if slice[0] == b'('
            && slice[5] == b'-'
            && slice[8] == b'-'
            && slice[11] == b' '
            && slice[14] == b':'
            && slice[17] == b'Z'
            && slice[18] == b')'
        {
            let start = if i > 0 && bytes[i - 1] == b' ' {
                i - 1
            } else {
                i
            };
            let mut out = String::with_capacity(ver.len());
            out.push_str(&ver[..start]);
            out.push_str(&ver[i + 19..]);
            return out.trim().to_string();
        }
    }
    ver.to_string()
}

/// Pick a distinct semantic theme color for a detected coding agent tab.
///
/// The first instance of each known agent gets its signature accent color; if multiple tabs
/// inside the same session run the same agent (e.g. two `Copilot` tabs), subsequent tabs rotate
/// through the theme palette so each sidebar pill and top tab share a unique matching color.
/// Compact, low-intrusion colored mini-badge for hierarchical addresses (`wX`, `tY`, `pZ`).
fn render_addr_chip(
    label: impl Into<SharedString>,
    tint: Hsla,
    mono: SharedString,
) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .px(px(4.0))
        .py(px(0.5))
        .rounded(px(4.0))
        .bg(tint.opacity(0.14))
        .text_size(px(10.0))
        .line_height(px(13.0))
        .font_medium()
        .font_family(mono)
        .text_color(tint.opacity(0.9))
        .child(label.into())
}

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
            // Compute an explicit pixel ceiling for the tab region because `gpui-component`'s
            // `TitleBar` wraps its children in a `flex_shrink_0()` container without `min_w_0()`.
            // Reserving brand slot (304px = activity bar 48 + sidebar 256) + inspector toggle (40px)
            // + OS window controls (108px on Windows/Linux) + 24px draggable breathing room
            // guarantees Minimize/Maximize/Close can never be pushed off-screen.
            let viewport_w = f32::from(window.viewport_size().width);
            let os_controls_w = if cfg!(target_os = "macos") {
                0.0
            } else {
                108.0
            };
            let avail_tabs_w =
                (viewport_w - (48.0 + 256.0) - 40.0 - os_controls_w - 24.0).max(160.0);

            let max_scroll_x = f32::from(self.tab_scroll_handle.max_offset().x).max(0.0);
            let cur_scroll_x = f32::from(self.tab_scroll_handle.offset().x);
            let is_tabs_overflowing = max_scroll_x > 1.0;
            let can_scroll_left = cur_scroll_x < -1.0;
            let can_scroll_right = -cur_scroll_x < max_scroll_x - 1.0;
            let scroll_btns_w = if is_tabs_overflowing { 52.0 } else { 0.0 };
            let max_strip_w = (avail_tabs_w - 36.0 - scroll_btns_w).max(112.0);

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
            let mut seen_tab_agents: HashMap<String, usize> = HashMap::new();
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
                let is_active = self.selected_pane_id.as_deref() == Some(tab_sid.as_str());
                let select_sid = tab_sid.clone();
                let close_sid = tab_sid.clone();
                let tab_agent = self.pane_detected_agent(sess);
                let agent_color = tab_agent.as_deref().map(|agent| {
                    let count = seen_tab_agents.entry(agent.to_string()).or_insert(0);
                    let dup_idx = *count;
                    *count += 1;
                    agent_tab_color(agent, dup_idx, cx.theme())
                });
                let tab_icon_color = match sess.status {
                    PaneStatus::NeedsApproval | PaneStatus::WaitingCredential => cx.theme().warning,
                    PaneStatus::Failed => cx.theme().danger,
                    _ => match agent_color {
                        Some(c) => c,
                        None if is_active => cx.theme().foreground,
                        None => cx.theme().muted_foreground,
                    },
                };
                let tab_agent_icon = tab_agent.is_some().then(|| {
                    Icon::new(IconName::Bot)
                        .size(px(13.0))
                        .text_color(tab_icon_color)
                        .into_any_element()
                });
                let is_lead_tab = self.is_workspace_lead_pane(sess.workspace_key(), &sess.id);
                let dir_label = self.pane_display_title(sess);

                let pref_tab_w = if tab_agent.is_some() {
                    px(200.0)
                } else {
                    px(168.0)
                };
                let mut tab = h_flex()
                    .id(("term-tab", idx))
                    .flex_shrink(1.0)
                    .w(pref_tab_w)
                    .min_w(px(112.0))
                    .max_w(pref_tab_w)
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

                let attention_indicator =
                    crate::pane_attention_dot_kind(sess).map(|kind| match kind {
                        crate::AttentionDotKind::NeedsApproval => (
                            cx.theme().warning,
                            t(self.locale, TextKey::AgentWaitingApproval).to_string(),
                        ),
                        crate::AttentionDotKind::UnreadCompleted => (
                            cx.theme().primary,
                            t(self.locale, TextKey::AgentCompletedUnread).to_string(),
                        ),
                        crate::AttentionDotKind::ActiveTool => {
                            let tool = sess.active_tool.as_deref().unwrap_or("");
                            (
                                cx.theme().info,
                                format!("{} {}", t(self.locale, TextKey::AgentRunningTool), tool),
                            )
                        }
                    });
                let tab_num_label = sess.tab_label();
                let tab_chip_tint = if is_active {
                    cx.theme().cyan
                } else {
                    cx.theme().muted_foreground
                };
                let lead_tip = t(self.locale, TextKey::LeadTabTooltip).to_string();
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
                                )
                                .tooltip(move |window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new(lead_tip.clone())
                                        .build(window, cx)
                                }),
                        )
                    })
                    .when_some(tab_agent_icon, |el, icon| el.child(icon))
                    .child(render_addr_chip(
                        tab_num_label,
                        tab_chip_tint,
                        cx.theme().mono_font_family.clone(),
                    ))
                    .child(title_el)
                    .when_some(attention_indicator, |el, (dot_color, tip)| {
                        el.child(
                            div()
                                .id(("term-tab-attn-dot", idx))
                                .flex_shrink_0()
                                .size(px(6.0))
                                .rounded_full()
                                .bg(dot_color)
                                .tooltip(move |window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                        .build(window, cx)
                                }),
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

            let header_actions = h_flex()
                .flex_shrink_0()
                .pr(px(6.0))
                .gap(px(6.0))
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
                                this.refresh_workspace_inspector(cx);
                            } else {
                                this.preview = None;
                            }
                            cx.notify();
                        })),
                );

            bar = bar.child(tabs_area).child(header_actions);
        } else {
            bar = bar.child(div().flex_1());
        }

        bar
    }

    pub(crate) fn render_pane_terminal(&self, sid: &str, cx: &mut Context<Self>) -> Div {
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
        let drop_sid = sid.to_string();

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
            .on_drop::<ExternalPaths>(cx.listener(
                move |this, paths: &ExternalPaths, window, cx| {
                    this.handle_terminal_external_paths_drop(&drop_sid, paths, window, cx);
                },
            ))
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

    pub(crate) fn render_panes_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;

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
            for &(_, sess) in &active_panes {
                let bucket_id = if self.is_local_server_id(&sess.server_id) {
                    "local".to_string()
                } else {
                    sess.server_id.clone()
                };
                if !server_ids.iter().any(|id| id == &bucket_id) {
                    server_ids.push(bucket_id);
                }
            }
            server_ids.sort_by(|a, b| {
                let a_rec = self.snapshot.servers.iter().find(|s| &s.id == a);
                let b_rec = self.snapshot.servers.iter().find(|s| &s.id == b);
                let a_local = a == "local" || a_rec.map(|s| s.is_local_alias).unwrap_or(false);
                let b_local = b == "local" || b_rec.map(|s| s.is_local_alias).unwrap_or(false);
                let a_rank = match a_rec.map(|s| s.status) {
                    Some(ServerStatus::Online) => 2u8,
                    Some(
                        ServerStatus::Offline
                        | ServerStatus::Upgrading
                        | ServerStatus::NotInitialized,
                    ) => 1u8,
                    Some(ServerStatus::Foreign) => 0u8,
                    None => u8::from(a == "local") * 2,
                };
                let b_rank = match b_rec.map(|s| s.status) {
                    Some(ServerStatus::Online) => 2u8,
                    Some(
                        ServerStatus::Offline
                        | ServerStatus::Upgrading
                        | ServerStatus::NotInitialized,
                    ) => 1u8,
                    Some(ServerStatus::Foreign) => 0u8,
                    None => u8::from(b == "local") * 2,
                };
                let a_name = a_rec
                    .map(|s| s.display_name.to_lowercase())
                    .unwrap_or_else(|| a.to_lowercase());
                let b_name = b_rec
                    .map(|s| s.display_name.to_lowercase())
                    .unwrap_or_else(|| b.to_lowercase());
                b_local
                    .cmp(&a_local)
                    .then_with(|| b_rank.cmp(&a_rank))
                    .then_with(|| a_name.cmp(&b_name))
                    .then_with(|| a.cmp(b))
            });

            let active_group_id = self.active_pane_group_id();

            for (srv_idx, server_id) in server_ids.into_iter().enumerate() {
                let srv_rec = self.snapshot.servers.iter().find(|s| {
                    s.id == server_id
                        || s.server_slug.as_deref() == Some(server_id.as_str())
                        || s.node_id.as_deref() == Some(server_id.as_str())
                });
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
                    session_list = session_list.child(
                        h_flex()
                            .id(("srv-group-needs-update", srv_idx))
                            .px_2()
                            .py_1()
                            .mt_1()
                            .rounded(cx.theme().radius)
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .cursor_pointer()
                            .hover(|s| s.bg(cx.theme().secondary))
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip_text.clone())
                                    .build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.navigate_to_server_card(nav_server_id.clone(), cx);
                            }))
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
                let mut grouped: Vec<(String, Vec<(usize, &tmate_domain::PaneRecord)>)> =
                    Vec::new();
                for &(idx, sess) in &active_panes {
                    let matches_server = if is_local {
                        self.is_local_server_id(&sess.server_id)
                    } else {
                        sess.server_id == server_id
                    };
                    if !matches_server {
                        continue;
                    }
                    let gid = sess.workspace_key().to_string();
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
                    let ws_num_label = first_tab.workspace_label();
                    let ws_attention_badge: Option<(Hsla, Option<String>)> = if tabs
                        .iter()
                        .any(|(_, s)| s.status == PaneStatus::NeedsApproval)
                    {
                        Some((
                            cx.theme().warning,
                            Some(t(loc, TextKey::NeedsYouJump).to_string()),
                        ))
                    } else if let Some(tool) = tabs.iter().find_map(|(_, s)| {
                        s.active_tool.as_deref().filter(|t| !t.trim().is_empty())
                    }) {
                        Some((cx.theme().info, Some(crate::format_short_tool_label(tool))))
                    } else if tabs.iter().any(|(_, s)| s.unread_completed) {
                        Some((cx.theme().primary, None))
                    } else {
                        None
                    };
                    let ctx_group_id = first_tab.workspace_key().to_string();

                    let session_block = v_flex().pl_3().gap(px(2.0)).child(
                        div()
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
                                                        Icon::new(IconName::Bot)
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
                                                        ws_attention_badge,
                                                        |el, (dot_color, micro_label)| {
                                                            el.child(
                                                                h_flex()
                                                                    .items_center()
                                                                    .gap(px(3.0))
                                                                    .child(
                                                                        div()
                                                                            .flex_shrink_0()
                                                                            .size(px(6.0))
                                                                            .rounded_full()
                                                                            .bg(dot_color),
                                                                    )
                                                                    .when_some(
                                                                        micro_label,
                                                                        |inner, lbl| {
                                                                            inner.child(
                                                                                div()
                                                                                    .text_size(px(
                                                                                        10.0,
                                                                                    ))
                                                                                    .text_color(
                                                                                        dot_color,
                                                                                    )
                                                                                    .child(lbl),
                                                                            )
                                                                        },
                                                                    ),
                                                            )
                                                        },
                                                    )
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
                            ),
                    );

                    session_list = session_list.child(session_block);
                }
            }
        }

        let needs_approval_count = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| s.status == PaneStatus::NeedsApproval)
            .count();
        let attention_count = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| s.status == PaneStatus::NeedsApproval || s.unread_completed)
            .count();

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
                    .when(attention_count > 0, |el| {
                        let pill_tint = if needs_approval_count > 0 {
                            cx.theme().warning
                        } else {
                            cx.theme().primary
                        };
                        el.child(
                            Button::new("sidebar-needs-you-jump")
                                .ghost()
                                .small()
                                .w_full()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .px_1()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .size(px(6.0))
                                                        .rounded_full()
                                                        .bg(pill_tint),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_medium()
                                                        .text_color(pill_tint)
                                                        .child(t(loc, TextKey::NeedsYouJump)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .text_color(pill_tint)
                                                .child(format!("{attention_count}")),
                                        ),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(sid) = crate::next_attention_pane_id(
                                        &this.snapshot.sessions,
                                        this.selected_pane_id.as_deref(),
                                    ) {
                                        this.select_pane(sid, cx);
                                        window.focus(&this.term_focus_handle, cx);
                                    }
                                })),
                        )
                    })
                    .child(session_list),
            );

        // 2. Center Workbench: Terminal Tab Strip + Primary Session Stream + Optional Preview Split
        let stream_placeholder = t(loc, TextKey::WorkspaceNoneSelectedHint);

        // The center pane *is* the terminal: a real VT100 grid (`crate::term`) rendered with
        // colors/cursor and real-time keyboard capture — no separate bordered input box or
        // "Send" button; typing goes straight to the PTY like any native terminal emulator.
        let primary_pane = match self
            .selected_pane_id
            .clone()
            .and_then(|sid| self.terminal_buffers.get(&sid).map(|_| sid))
        {
            Some(sid) => self.render_pane_terminal(&sid, cx),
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

        let is_empty = self.snapshot.approvals.is_empty() && !has_error && !has_history;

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

            for (idx, item) in self.snapshot.approvals.iter().enumerate() {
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
                                row_action_button(("apr-no", idx))
                                    .danger()
                                    .label(t(loc, TextKey::ActionReject))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resolve_approval_item(id_no.clone(), false, ver, cx);
                                    })),
                            )
                            .child(
                                row_action_button(("apr-ok", idx))
                                    .primary()
                                    .label(t(loc, TextKey::ActionApprove))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resolve_approval_item(id_ok.clone(), true, ver, cx);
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
}

/// Tier A — Page header text action button (`xsmall` 12px text + 24px height).
pub(crate) fn header_action_button(id: impl Into<gpui::ElementId>) -> Button {
    Button::new(id).xsmall().h(px(24.0)).px_2p5()
}

/// Tier A — Card, list row, and inline toolbar text action button (`xsmall` 12px text + 24px height).
pub(crate) fn row_action_button(id: impl Into<gpui::ElementId>) -> Button {
    Button::new(id).xsmall().h(px(24.0)).px_2p5()
}

/// Tier C — Centered empty-state primary CTA button (`primary` + `small`).
pub(crate) fn empty_state_cta_button(id: impl Into<gpui::ElementId>) -> Button {
    Button::new(id).primary().small()
}

pub(crate) enum PageHeaderLeft {
    Title(SharedString),
    Tabs(Vec<AnyElement>),
    Custom(AnyElement),
}

impl TmateApp {
    /// Unified Layout B 38px full-page top bar: left title or sub-tabs, right at most 2 actions.
    pub(crate) fn render_page_header(
        &self,
        left: PageHeaderLeft,
        actions: Vec<AnyElement>,
        cx: &Context<Self>,
    ) -> Div {
        let mut bar = h_flex()
            .flex_shrink_0()
            .h(px(38.0))
            .pr_3()
            .justify_between()
            .items_center()
            .gap_3()
            .bg(cx.theme().tab_bar)
            .border_b_1()
            .border_color(cx.theme().border);

        bar = match left {
            PageHeaderLeft::Title(title) => bar.child(
                h_flex().h_full().px_4().items_center().child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().foreground)
                        .child(title),
                ),
            ),
            PageHeaderLeft::Tabs(tabs) => {
                bar.child(h_flex().h_full().items_center().children(tabs))
            }
            PageHeaderLeft::Custom(el) => bar.child(el),
        };

        if !actions.is_empty() {
            bar = bar.child(h_flex().gap_2().items_center().children(actions));
        }

        bar
    }

    /// Single-level grouped card container with hairline dividers between rows (no nested cards).
    fn section_group(rows: Vec<AnyElement>, cx: &Context<Self>) -> Div {
        let mut card = v_flex()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius);
        for (idx, row) in rows.into_iter().enumerate() {
            let mut slot = div().w_full();
            if idx > 0 {
                slot = slot.border_t_1().border_color(cx.theme().border);
            }
            card = card.child(slot.child(row));
        }
        card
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

        let mut header_actions = vec![
            header_action_button("pr-sync-gh")
                .outline()
                .icon(IconName::RefreshCw)
                .label(t(loc, TextKey::ActionSyncPrs))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sync_github_prs(cx);
                }))
                .into_any_element(),
        ];
        if !grouped.is_empty() {
            header_actions.push(
                header_action_button("pr-open-link-modal")
                    .outline()
                    .label(t(loc, TextKey::ActionLinkPr))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_modal = Some(crate::ActiveModal::LinkPr);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        let header = self.render_page_header(
            PageHeaderLeft::Title(t(loc, TextKey::NavPullRequests).into()),
            header_actions,
            cx,
        );

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar();

        if !self.snapshot.prs.is_empty() {
            col = col.child(
                h_flex().justify_end().items_center().child(
                    row_action_button("pr-hide-drafts")
                        .outline()
                        .selected(self.hide_draft_prs)
                        .label(t(loc, TextKey::HideDraftPrs))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.hide_draft_prs = !this.hide_draft_prs;
                            cx.notify();
                        })),
                ),
            );
        }

        if grouped.is_empty() {
            col = col.child(
                v_flex()
                    .py_8()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::EmptyNoPrs)),
                    )
                    .child(
                        empty_state_cta_button("pr-empty-link-cta")
                            .label(t(loc, TextKey::ActionLinkPr))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = Some(crate::ActiveModal::LinkPr);
                                cx.notify();
                            })),
                    ),
            );
        } else {
            for (repo, list) in grouped {
                col = col.child(
                    div()
                        .pt_1()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("{repo} ({})", list.len())),
                );
                let mut rows: Vec<AnyElement> = Vec::with_capacity(list.len());
                for (pr_idx, pr) in list.into_iter().enumerate() {
                    let ci_color = match pr.ci_status {
                        CiStatus::Passing => cx.theme().green,
                        CiStatus::Failing => cx.theme().red,
                        CiStatus::Pending => cx.theme().yellow,
                        CiStatus::Unknown => cx.theme().muted_foreground,
                    };
                    let mut badges = h_flex().gap_2().items_center().flex_shrink_0();
                    if pr.has_conflicts {
                        badges = badges.child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(cx.theme().red)
                                .child(t(loc, TextKey::PrConflicts)),
                        );
                    }
                    badges = badges
                        .child(
                            div()
                                .text_xs()
                                .text_color(ci_color)
                                .child(crate::format_pr_ci_label(pr.ci_status, loc)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(crate::format_pr_status_label(
                                    pr.state,
                                    pr.review_decision,
                                    loc,
                                )),
                        );

                    let (display_title, source_tooltip) =
                        crate::format_pr_display_title(pr.number, &pr.title);
                    let title_el = if let Some(tip) = source_tooltip {
                        div()
                            .id(SharedString::from(format!("pr-title-{repo}-{pr_idx}")))
                            .text_xs()
                            .font_semibold()
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                    .build(window, cx)
                            })
                            .child(display_title)
                            .into_any_element()
                    } else {
                        div()
                            .text_xs()
                            .font_semibold()
                            .child(display_title)
                            .into_any_element()
                    };

                    let subtitle =
                        if pr.branch.is_empty() || pr.branch.eq_ignore_ascii_case("detected") {
                            pr.workspace_name
                                .clone()
                                .unwrap_or_else(|| t(loc, TextKey::PrAutoLinked).to_string())
                        } else {
                            format!(
                                "{} · {}",
                                pr.branch,
                                pr.workspace_name.as_deref().unwrap_or("-")
                            )
                        };

                    rows.push(
                        h_flex()
                            .p_2p5()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                v_flex().min_w_0().gap_0p5().child(title_el).child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(subtitle),
                                ),
                            )
                            .child(badges)
                            .into_any_element(),
                    );
                }
                col = col.child(Self::section_group(rows, cx));
            }
        }

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(header)
            .child(col)
    }

    pub(crate) fn render_bots_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let header_actions = if self.snapshot.bot_rules.is_empty() {
            Vec::new()
        } else {
            vec![
                header_action_button("bot-open-add-modal")
                    .outline()
                    .label(t(loc, TextKey::ActionAddBot))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_modal = Some(crate::ActiveModal::AddBotRule);
                        cx.notify();
                    }))
                    .into_any_element(),
            ]
        };
        let header = self.render_page_header(
            PageHeaderLeft::Title(t(loc, TextKey::NavBots).into()),
            header_actions,
            cx,
        );
        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar();

        if self.snapshot.bot_rules.is_empty() {
            col = col.child(
                v_flex()
                    .py_8()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::EmptyNoBots)),
                    )
                    .child(
                        empty_state_cta_button("bot-empty-add-cta")
                            .label(t(loc, TextKey::ActionAddBot))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = Some(crate::ActiveModal::AddBotRule);
                                cx.notify();
                            })),
                    ),
            );
        } else {
            let mut rows: Vec<AnyElement> = Vec::with_capacity(self.snapshot.bot_rules.len());
            for (idx, rule) in self.snapshot.bot_rules.iter().enumerate() {
                let rid = rule.id.clone();
                let rid_del = rule.id.clone();
                let rule_toggle = rule.clone();
                let enabled = rule.enabled;
                let trigger_label = match &rule.trigger {
                    tmate_domain::BotTrigger::Schedule { cron } => {
                        format!("{}: {cron}", t(loc, TextKey::BotTriggerSchedulePrefix))
                    }
                    tmate_domain::BotTrigger::Event { event_type } => {
                        format!("{}: {event_type}", t(loc, TextKey::BotTriggerEventPrefix))
                    }
                    tmate_domain::BotTrigger::Manual => {
                        t(loc, TextKey::BotTriggerManual).to_string()
                    }
                };
                let rid_ctx = rid_del.clone();
                rows.push(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                    target: crate::RowOverflowTarget::DeleteBotRule(
                                        rid_ctx.clone(),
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
                                .gap_0p5()
                                .child(div().text_sm().font_semibold().child(format!(
                                    "{}  [{}]",
                                    rule.name,
                                    if rule.enabled {
                                        t(loc, TextKey::BotStatusActive)
                                    } else {
                                        t(loc, TextKey::BotStatusPaused)
                                    }
                                )))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "{trigger_label} · {}: {} · {}: {}",
                                            t(loc, TextKey::ServerLabel),
                                            rule.target_server_id,
                                            t(loc, TextKey::BotPrecheckLabel),
                                            rule.precheck_command.as_deref().unwrap_or("-")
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
                                    row_action_button(("bot-run", idx))
                                        .outline()
                                        .icon(IconName::Play)
                                        .label(t(loc, TextKey::ActionRunNow))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.trigger_bot_rule_now(rid.clone(), cx);
                                        })),
                                )
                                .child(
                                    Button::new(("bot-overflow", idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Ellipsis)
                                        .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                        .on_click(cx.listener(
                                            move |this, ev: &gpui::ClickEvent, _, cx| {
                                                this.row_overflow_menu =
                                                    Some(crate::RowOverflowMenu {
                                                        target:
                                                            crate::RowOverflowTarget::DeleteBotRule(
                                                                rid_del.clone(),
                                                            ),
                                                        position: ev.position(),
                                                        align_right: true,
                                                        confirming: false,
                                                    });
                                                cx.notify();
                                            },
                                        )),
                                ),
                        )
                        .into_any_element(),
                );
            }
            col = col.child(Self::section_group(rows, cx));
        }

        if !self.snapshot.bot_runs.is_empty() {
            col = col.child(
                div()
                    .pt_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::RecentRunsTitle)),
            );
            let run_rows: Vec<AnyElement> = self
                .snapshot
                .bot_runs
                .iter()
                .take(15)
                .map(|run| {
                    div()
                        .p_2()
                        .text_xs()
                        .child(format!(
                            "[{:?}] {} — {}",
                            run.status, run.rule_id, run.summary
                        ))
                        .into_any_element()
                })
                .collect();
            col = col.child(Self::section_group(run_rows, cx));
        }

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(header)
            .child(col)
    }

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
        let check_error = check_report.and_then(|r| r.error.as_deref());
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
            check_error,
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
                bar.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .when(!release_summary.is_empty(), |el| {
                            let full_err = check_error.map(str::to_string);
                            el.child(
                                div()
                                    .id("srv-release-summary")
                                    .text_xs()
                                    .max_w(px(280.))
                                    .truncate()
                                    .text_color(if check_error.is_some() {
                                        cx.theme().danger
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .when_some(full_err, |d, tip| {
                                        d.tooltip(move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                                .build(window, cx)
                                        })
                                    })
                                    .child(release_summary),
                            )
                        })
                        .child(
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
                        )
                        .when(has_outdated_node, |el| {
                            el.child(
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
                            )
                        }),
                )
            });

        if is_env {
            return v_flex()
                .flex_1()
                .size_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .bg(cx.theme().background)
                .child(tab_bar)
                .child(self.render_credentials_view(window, cx));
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
                            || s.source == tmate_domain::ServerSource::MeshPeer)
                            .then_some(i)
                    })
                    .collect();
                node_idx.sort_by(|&a, &b| {
                    let sa = &self.snapshot.servers[a];
                    let sb = &self.snapshot.servers[b];
                    let a_local = sa.id == "local";
                    let b_local = sb.id == "local";
                    let a_online = sa.status == ServerStatus::Online;
                    let b_online = sb.status == ServerStatus::Online;
                    b_local
                        .cmp(&a_local)
                        .then_with(|| b_online.cmp(&a_online))
                        .then_with(|| {
                            sa.display_name
                                .to_ascii_lowercase()
                                .cmp(&sb.display_name.to_ascii_lowercase())
                        })
                        .then_with(|| sa.id.to_ascii_lowercase().cmp(&sb.id.to_ascii_lowercase()))
                });

                if !node_idx.is_empty() {
                    const NODE_ACTION_MIN_W: f32 = 88.0;
                    for &idx in &node_idx {
                        let srv = &self.snapshot.servers[idx];
                        let dot_color = match srv.status {
                            ServerStatus::Online => cx.theme().green,
                            ServerStatus::NotInitialized => cx.theme().yellow,
                            ServerStatus::Offline => cx.theme().red,
                            ServerStatus::Upgrading => cx.theme().accent_foreground,
                            ServerStatus::Foreign => cx.theme().warning,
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
                        let detail = if srv.status == ServerStatus::Online {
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
                            if let Some(addr) = &srv.mesh_addr {
                                format!("Offline · {addr}")
                            } else if let Some(ssh) = &srv.ssh {
                                format!(
                                    "Offline · ssh {}{}",
                                    ssh.user
                                        .as_deref()
                                        .map(|u| format!("{u}@"))
                                        .unwrap_or_default(),
                                    ssh.hostname
                                )
                            } else {
                                "Offline".to_string()
                            }
                        } else if srv.status == ServerStatus::Upgrading {
                            "Upgrading…".to_string()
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
                        let sid_custom = srv.id.clone();
                        let srv_label = self.server_display_label(&srv.id);
                        let srv_label_env = srv_label.clone();
                        let env_hook_on = self.snapshot.dotenv_config.enabled
                            && !self
                                .snapshot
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
                                            gpui_kit::component::spinner::Spinner::new().xsmall(),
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
                                            gpui_kit::component::spinner::Spinner::new().xsmall(),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(t(loc, TextKey::RestartStatusRestarting)),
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
                            Some(crate::NodeUpdateUiStatus::Failed(err)) => {
                                right = right.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().danger)
                                        .max_w(px(240.))
                                        .truncate()
                                        .child(format!(
                                            "{}: {err}",
                                            t(loc, TextKey::UpdateStatusFailed)
                                        )),
                                );
                            }
                            None => {}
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

                        let is_connecting = matches!(
                            &self.connect_notice,
                            Some(crate::ServerConnectNotice::Connecting { server_id, .. })
                                if server_id == &srv.id
                        );
                        if srv.status != ServerStatus::Online && !foreign_peer_is_newer {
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
                                        t(loc, TextKey::SetupServer)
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
                        let row = h_flex()
                            .px_3()
                            .py_2()
                            .justify_between()
                            .items_center()
                            .border_1()
                            .border_color(if is_highlighted {
                                cx.theme().warning
                            } else {
                                cx.theme().border
                            })
                            .when(is_highlighted, |s| s.border_2())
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

                        col = col.child(
                            row.gap_3()
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .size_2()
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .bg(dot_color),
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
                                .child(right),
                        );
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
                            .when(is_highlighted, |s| s.border_2())
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().secondary)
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
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child({
                                        let peer_restart_target = peer_target.clone();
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
                                        }))
                                    })
                                    .when(!peer_is_newer, |bar| {
                                        bar.child(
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
                                                    row_action_button(SharedString::from(format!(
                                                        "srv-incompat-upd-{}",
                                                        peer.node_id
                                                    )))
                                                    .primary()
                                                    .min_w(px(88.0))
                                                    .loading(is_rel_updating)
                                                    .disabled(is_busy || !latest_release_compatible)
                                                    .label(if is_rel_updating {
                                                        t(loc, TextKey::UpdateStatusUpdating)
                                                    } else {
                                                        t(loc, TextKey::UpdateNodeAction)
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.trigger_upgrade_node(
                                                            peer_target.clone(),
                                                            tmate_protocol::UpdateSource::GithubRelease,
                                                            None,
                                                            rel_tag.clone(),
                                                            cx,
                                                        );
                                                    })),
                                                ),
                                        )
                                    })
                                    .child(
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
                                    ),
                            ),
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
                        .children(rename_server_item)
                        .children(restart_server_item)
                        .children(destructive_item),
                )
                .into_any_element(),
        )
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

    pub(crate) fn render_credentials_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.sync_global_env_row_inputs(window, cx);
        let loc = self.locale;
        let dotenv_enabled = self.snapshot.dotenv_config.enabled;

        let mut env_body = v_flex().gap_2().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .w(px(260.))
                        .child(Input::new(&self.env_key_input).small()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.env_val_input).small()),
                )
                .child(
                    row_action_button("global-env-add")
                        .primary()
                        .w(px(80.))
                        .label(t(loc, TextKey::ActionAdd))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.upsert_global_env_var(window, cx);
                        })),
                ),
        );

        if !self.env_row_inputs.is_empty() {
            let mut list = v_flex().gap_1p5();
            for (idx, row) in self.env_row_inputs.iter().enumerate() {
                let rm_key = row.original_key.clone();
                let rm_key_ctx = row.original_key.clone();
                list = list.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                    target: crate::RowOverflowTarget::RemoveGlobalEnv(
                                        rm_key_ctx.clone(),
                                    ),
                                    position: ev.position,
                                    align_right: false,
                                    confirming: false,
                                });
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .child(div().w(px(260.)).child(Input::new(&row.key_input).small()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&row.val_input).small()),
                        )
                        .child(
                            Button::new(("global-env-overflow", idx))
                                .ghost()
                                .small()
                                .icon(IconName::Ellipsis)
                                .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                .on_click(cx.listener(
                                    move |this, ev: &gpui::ClickEvent, _, cx| {
                                        this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                            target: crate::RowOverflowTarget::RemoveGlobalEnv(
                                                rm_key.clone(),
                                            ),
                                            position: ev.position(),
                                            align_right: true,
                                            confirming: false,
                                        });
                                        cx.notify();
                                    },
                                )),
                        ),
                );
            }
            env_body = env_body.child(list);
        }

        let env_body_wrapped = div()
            .relative()
            .child(env_body.when(!dotenv_enabled, |this| this.opacity(0.45)))
            .when(!dotenv_enabled, |this| {
                this.child(
                    div()
                        .id("global-env-disabled-mask")
                        .occlude()
                        .absolute()
                        .inset_0()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().overlay.opacity(0.35)),
                )
            });

        let dotenv_card = v_flex()
            .p_3()
            .gap_2p5()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                h_flex().justify_end().items_center().child(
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
            .child(env_body_wrapped);

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar()
            .child(dotenv_card);

        if let Some(catalog) = &self.snapshot.credentials {
            let mut dyn_rows: Vec<AnyElement> = Vec::with_capacity(catalog.dynamic.len() + 1);
            dyn_rows.push(
                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t(loc, TextKey::DynamicCredentialsTitle)),
                    )
                    .child(
                        row_action_button("dyn-cred-reprobe")
                            .outline()
                            .icon(Icon::new(IconName::RefreshCw).xsmall())
                            .label(t(loc, TextKey::ActionRefresh))
                            .disabled(self.dynamic_creds_probing)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reprobe_dynamic_credentials(cx);
                            })),
                    )
                    .into_any_element(),
            );

            for (idx, dyn_cred) in catalog.dynamic.iter().enumerate() {
                let kind = dyn_cred.kind;
                let detected = dyn_cred.detected_locally;
                let checked = detected && dyn_cred.enabled;
                let mut left = v_flex().gap_0p5().child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(dyn_cred.display_name.clone()),
                );
                if !detected {
                    left = left.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::CredentialNotDetected)),
                    );
                }
                dyn_rows.push(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .when(!detected, |this| this.opacity(0.55))
                        .child(left)
                        .child(
                            Switch::new(("dyn-cred-sw", idx))
                                .checked(checked)
                                .disabled(!detected)
                                .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                    if detected {
                                        this.toggle_dynamic_cred(kind, *next, cx);
                                    }
                                })),
                        )
                        .into_any_element(),
                );
            }

            col = col.child(Self::section_group(dyn_rows, cx));
        }

        col
    }

    pub(crate) fn render_settings_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let is_general = self.settings_sub_tab == crate::SettingsSubTab::General;
        let is_labs = self.settings_sub_tab == crate::SettingsSubTab::Labs;

        let general_tab = h_flex()
            .id("settings-tab-general")
            .h_full()
            .px_4()
            .items_center()
            .text_xs()
            .border_b_2()
            .when(is_general, |el| {
                el.bg(cx.theme().background)
                    .border_color(cx.theme().primary)
                    .text_color(cx.theme().foreground)
                    .font_semibold()
            })
            .when(!is_general, |el| {
                el.border_color(gpui::transparent_black())
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.settings_sub_tab = crate::SettingsSubTab::General;
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::TabSettingsGeneral))
            .into_any_element();

        let labs_tab = h_flex()
            .id("settings-tab-labs")
            .h_full()
            .px_4()
            .items_center()
            .text_xs()
            .border_b_2()
            .when(is_labs, |el| {
                el.bg(cx.theme().background)
                    .border_color(cx.theme().primary)
                    .text_color(cx.theme().foreground)
                    .font_semibold()
            })
            .when(!is_labs, |el| {
                el.border_color(gpui::transparent_black())
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.settings_sub_tab = crate::SettingsSubTab::Labs;
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::LabsSection))
            .into_any_element();

        let header = self.render_page_header(
            PageHeaderLeft::Tabs(vec![general_tab, labs_tab]),
            vec![],
            cx,
        );

        let settings_row =
            |title: String, desc: String, control: AnyElement, cx: &Context<Self>| {
                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_semibold().child(title))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(desc),
                            ),
                    )
                    .child(div().flex_shrink_0().child(control))
                    .into_any_element()
            };

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar();

        if is_general {
            let lang_switcher = h_flex()
                .gap_1()
                .p_0p5()
                .rounded_md()
                .bg(cx.theme().secondary)
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    if loc == Locale::En {
                        Button::new("settings-locale-en").primary()
                    } else {
                        Button::new("settings-locale-en").outline()
                    }
                    .xsmall()
                    .label(Locale::En.display_name())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_locale(Locale::En, window, cx);
                    })),
                )
                .child(
                    if loc == Locale::ZhCn {
                        Button::new("settings-locale-zh").primary()
                    } else {
                        Button::new("settings-locale-zh").outline()
                    }
                    .xsmall()
                    .label(Locale::ZhCn.display_name())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_locale(Locale::ZhCn, window, cx);
                    })),
                )
                .into_any_element();

            let font_ctrl = h_flex()
                .gap_1p5()
                .items_center()
                .child(
                    div()
                        .w(px(64.0))
                        .child(Input::new(&self.terminal_font_size_input).small()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("px"),
                )
                .into_any_element();

            col = col.child(Self::section_group(
                vec![
                    settings_row(
                        t(loc, TextKey::LanguageSetting).to_string(),
                        t(loc, TextKey::LanguageSettingDesc).to_string(),
                        lang_switcher,
                        cx,
                    ),
                    settings_row(
                        t(loc, TextKey::TerminalFontSizeSetting).to_string(),
                        format!(
                            "{} · {}",
                            t(loc, TextKey::TerminalFontSizeNote),
                            self.terminal_font.family
                        ),
                        font_ctrl,
                        cx,
                    ),
                ],
                cx,
            ));

            // About card (reads cached status only — never blocks the UI thread).
            let app_ver = env!("CARGO_PKG_VERSION");
            let version_line = if let Some(st) = self.snapshot.status.as_ref() {
                format!(
                    "v{app_ver} · tmated v{} · {} v{}",
                    format_version_for_display(&st.daemon_version),
                    t(loc, TextKey::ProtocolLabel),
                    st.protocol_version
                )
            } else {
                format!("v{app_ver} · {}", t(loc, TextKey::DaemonNotConnected))
            };
            let releases_url = format!(
                "https://github.com/{}/releases",
                tmate_domain::DEFAULT_GITHUB_REPO
            );
            let releases_link = div()
                .id("settings-about-releases-link")
                .text_xs()
                .text_color(cx.theme().primary)
                .underline()
                .cursor_pointer()
                .on_click(move |_, _, _| {
                    crate::open_external_url(&releases_url);
                })
                .child(t(loc, TextKey::SettingsAboutReleases))
                .into_any_element();

            col = col.child(Self::section_group(
                vec![settings_row(
                    t(loc, TextKey::SettingsAboutTitle).to_string(),
                    version_line,
                    releases_link,
                    cx,
                )],
                cx,
            ));
        } else {
            col = col.child(Self::section_group(
                vec![
                    settings_row(
                        t(loc, TextKey::NavPullRequests).to_string(),
                        t(loc, TextKey::LabsPrsDesc).to_string(),
                        Switch::new("labs-prs-sw")
                            .small()
                            .checked(self.labs_prs_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.labs_prs_enabled = *checked;
                                this.persist_ui_prefs();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    ),
                    settings_row(
                        t(loc, TextKey::NavBots).to_string(),
                        t(loc, TextKey::LabsBotsDesc).to_string(),
                        Switch::new("labs-bots-sw")
                            .small()
                            .checked(self.labs_bots_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.labs_bots_enabled = *checked;
                                this.persist_ui_prefs();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    ),
                    settings_row(
                        t(loc, TextKey::NavSync).to_string(),
                        t(loc, TextKey::LabsSyncDesc).to_string(),
                        Switch::new("labs-sync-sw")
                            .small()
                            .checked(self.labs_memory_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.labs_memory_enabled = *checked;
                                if !*checked && this.active_view == ActiveView::Memory {
                                    this.active_view = ActiveView::Settings;
                                }
                                this.persist_ui_prefs();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    ),
                    settings_row(
                        t(loc, TextKey::LabsAgentDiagnostics).to_string(),
                        t(loc, TextKey::LabsAgentDiagnosticsDesc).to_string(),
                        Switch::new("labs-agent-diagnostics-sw")
                            .small()
                            .checked(self.labs_agent_diagnostics_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.labs_agent_diagnostics_enabled = *checked;
                                if !*checked {
                                    this.agent_diagnostics = None;
                                }
                                this.persist_ui_prefs();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    ),
                ],
                cx,
            ));
        }

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(header)
            .child(col)
    }

    pub(crate) fn render_memory_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let (hs_enabled, local_mem_count) = self
            .snapshot
            .memory_config
            .as_ref()
            .map(|c| (c.hindsight.enabled, c.local_entries_count))
            .unwrap_or((false, 0));

        let header = self.render_page_header(
            PageHeaderLeft::Title(t(loc, TextKey::TabMemory).into()),
            vec![],
            cx,
        );

        let col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar()
            .child(Self::section_group(
                vec![
                    v_flex()
                        .p_3()
                        .gap_1()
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
                                .child(
                                    t(loc, TextKey::MemoryLocalStatusActive)
                                        .replace("{n}", &local_mem_count.to_string()),
                                ),
                        )
                        .into_any_element(),
                    v_flex()
                        .p_3()
                        .gap_2()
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
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(t(loc, TextKey::HindsightPrefixLabel)),
                                        )
                                        .child(div().w_32().child(
                                            Input::new(&self.hindsight_prefix_input).xsmall(),
                                        )),
                                )
                                .child(
                                    row_action_button("sync-hindsight-save")
                                        .primary()
                                        .label(t(loc, TextKey::ActionSave))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_hindsight_settings(cx);
                                        })),
                                ),
                        )
                        .into_any_element(),
                ],
                cx,
            ));

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(header)
            .child(col)
    }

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
                    this.refresh_async(cx);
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
        let switcher_items: Vec<(String, String, String, String, bool)> = evolve_panes
            .iter()
            .map(|p| {
                let (slug, agent, is_running) = crate::format_self_evolve_session_meta(p);
                (
                    p.id.clone(),
                    p.workspace_id.clone(),
                    slug,
                    agent,
                    is_running,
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
                                    |(idx, (pid, ws_id, slug, agent, is_running))| {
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
                                                        this.self_evolve_pane_id =
                                                            Some(pid.clone());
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
                Some(_) => self.render_pane_terminal(&sid, cx),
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

        // 2. Agent Hooks & MCP Health card (opt-in via Settings -> Labs, zero overhead when off).
        if self.labs_agent_diagnostics_enabled {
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
                                            this.active_view = crate::ActiveView::Sessions;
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

pub(crate) fn format_release_summary(
    checking_updates: bool,
    latest_release_tag: Option<&str>,
    check_error: Option<&str>,
    loc: tmate_i18n::Locale,
) -> String {
    if checking_updates {
        String::new()
    } else if let Some(tag) = latest_release_tag {
        format!("{}: {tag}", t(loc, TextKey::UpdatesLatestReleaseLabel))
    } else if let Some(err) = check_error {
        if is_update_check_rate_limited(err) {
            t(loc, TextKey::UpdatesRateLimitedStatus).to_string()
        } else {
            t(loc, TextKey::UpdatesCheckFailedStatus).to_string()
        }
    } else {
        String::new()
    }
}
