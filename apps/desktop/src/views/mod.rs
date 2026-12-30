//! Feature views for all 7 Activity Bar destinations in Teammate Desktop.
//!
//! Strictly uses `cx.theme()` semantic tokens (`ActiveTheme`) with zero hardcoded hex/RGB values.

pub(crate) use crate::gpui::prelude::FluentBuilder as _;
pub(crate) use crate::{
    ActiveView, PreviewContent, RightInspectorTab, SelfImproveSubTab, ServerSubTab, TmateApp,
};
pub(crate) use gpui_kit::component::{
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
pub(crate) use gpui_kit::*;
pub(crate) use std::collections::{BTreeMap, HashMap};
pub(crate) use tmate_domain::{
    ApprovalStatus, CiStatus, PaneStatus, PrRecord, PrState, ServerStatus,
};
pub(crate) use tmate_i18n::{Locale, TextKey, t};

mod automation;
mod chrome;
mod debug;
pub(crate) mod servers;
mod settings;
pub(crate) mod workspaces;

pub(crate) use servers::{
    format_incompatible_peer_summary, format_incompatible_peer_title,
    peer_version_direction_is_newer,
};

/// Canonical primary display name for a server record (Scheme A):
/// - Mesh-joined peers use their network-wide canonical `server_slug`.
/// - Unjoined `SshConfig` / `Custom` servers (no `server_slug` yet) use their local alias (`display_name` / `id`).
pub(crate) fn canonical_server_name<'a>(
    srv: &'a tmate_domain::ServerRecord,
    fallback_id: &'a str,
) -> &'a str {
    if let Some(slug) = srv
        .server_slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("node-"))
    {
        return slug;
    }
    let dname = srv.display_name.trim();
    if !dname.is_empty() {
        dname
    } else {
        fallback_id
    }
}

/// Secondary local SSH / Custom alias to display in the Servers page subtitle when it differs
/// from the server's canonical Mesh name. Returns `None` for the local server, unjoined
/// `SshConfig`/`Custom` servers (which already show their alias as the primary title), or when
/// the local alias matches the Mesh name.
pub(crate) fn secondary_local_alias<'a>(
    srv: &'a tmate_domain::ServerRecord,
    canonical_label: &str,
) -> Option<&'a str> {
    if srv.id == "local" || srv.is_local_alias {
        return None;
    }
    // Only show a secondary local alias once the server has a Mesh canonical name.
    srv.server_slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("node-"))?;

    let local_alias = srv
        .ssh
        .as_ref()
        .map(|ep| ep.host_alias.trim())
        .filter(|a| !a.is_empty())
        .or_else(|| {
            matches!(
                srv.source,
                tmate_domain::ServerSource::SshConfig | tmate_domain::ServerSource::Custom
            )
            .then_some(srv.id.trim())
            .filter(|a| !a.is_empty())
        })?;

    (!local_alias.eq_ignore_ascii_case(canonical_label.trim())).then_some(local_alias)
}

/// Stable display comparator for servers across the sidebar, Servers page, and modals.
///
/// Order: local server (`id == "local"` or `is_local_alias`) first, then case-insensitive
/// canonical name (`server_slug` if joined, else `display_name`, else `id`), then case-insensitive
/// `id`. Status (`Online`, `Offline`, `Upgrading`, `Foreign`, `NotInitialized`) is intentionally
/// excluded so peer state transitions never cause rows to jump around.
pub(crate) fn cmp_server_entries_stable(
    a_id: &str,
    a_rec: Option<&tmate_domain::ServerRecord>,
    b_id: &str,
    b_rec: Option<&tmate_domain::ServerRecord>,
) -> std::cmp::Ordering {
    let a_local = a_id == "local" || a_rec.is_some_and(|s| s.is_local_alias);
    let b_local = b_id == "local" || b_rec.is_some_and(|s| s.is_local_alias);
    let a_name = a_rec
        .map(|s| canonical_server_name(s, a_id).to_lowercase())
        .unwrap_or_else(|| a_id.to_lowercase());
    let b_name = b_rec
        .map(|s| canonical_server_name(s, b_id).to_lowercase())
        .unwrap_or_else(|| b_id.to_lowercase());
    b_local
        .cmp(&a_local)
        .then_with(|| a_name.cmp(&b_name))
        .then_with(|| a_id.to_lowercase().cmp(&b_id.to_lowercase()))
        .then_with(|| a_id.cmp(b_id))
}

pub(crate) fn cmp_servers_stable(
    a: &tmate_domain::ServerRecord,
    b: &tmate_domain::ServerRecord,
) -> std::cmp::Ordering {
    cmp_server_entries_stable(&a.id, Some(a), &b.id, Some(b))
}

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
pub(crate) fn render_addr_chip(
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

pub(crate) fn agent_tab_color(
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
    pub(crate) fn section_group(rows: Vec<AnyElement>, cx: &Context<Self>) -> Div {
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
}
