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
pub(crate) use tmate_domain::{ApprovalStatus, PaneStatus, ServerStatus};
pub(crate) use tmate_i18n::{Locale, TextKey, t};

pub(crate) mod agent_activity;
mod automation;
mod chrome;
mod debug;
pub(crate) mod delegation;
pub(crate) mod pane_needs_you;
pub(crate) mod right_rail;
pub(crate) mod servers;
mod settings;
pub(crate) mod todo_panel;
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

/// Resolve a pane/workspace `server_id` to the id of the server record it belongs to, so one
/// node renders as one sidebar group whether its mirrors are keyed by record id, NodeId, or
/// Mesh slug. Matching is by identity only (exact id, then NodeId, then a slug claimed by exactly
/// one record); unresolved ids are returned unchanged so distinct nodes are never merged.
pub(crate) fn server_record_bucket_id(
    server_id: &str,
    servers: &[tmate_domain::ServerRecord],
) -> String {
    let id = server_id.trim();
    if servers.iter().any(|s| s.id == id) {
        return id.to_string();
    }
    if let Some(s) = servers.iter().find(|s| s.node_id.as_deref() == Some(id)) {
        return s.id.clone();
    }
    let mut by_slug = servers
        .iter()
        .filter(|s| s.server_slug.as_deref().map(str::trim) == Some(id));
    if let (Some(s), None) = (by_slug.next(), by_slug.next()) {
        return s.id.clone();
    }
    id.to_string()
}

/// Sidebar server bucket for each pane (same order), resolving every distinct raw `server_id`
/// once per render. Local panes bucket as `"local"`; others via [`server_record_bucket_id`], so a
/// bucket is either an exact `ServerRecord.id` or an unresolved raw id with no record.
pub(crate) fn pane_server_buckets<'a>(
    panes: impl IntoIterator<Item = &'a tmate_domain::PaneRecord>,
    servers: &[tmate_domain::ServerRecord],
    is_local: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut resolved: std::collections::HashMap<&'a str, String> = Default::default();
    panes
        .into_iter()
        .map(|p| {
            resolved
                .entry(p.server_id.as_str())
                .or_insert_with(|| {
                    if is_local(&p.server_id) {
                        "local".to_string()
                    } else {
                        server_record_bucket_id(&p.server_id, servers)
                    }
                })
                .clone()
        })
        .collect()
}

/// Server record behind a sidebar bucket from [`pane_server_buckets`] (exact id only, so the
/// group header and status never pick a record whose slug merely collides with the bucket).
pub(crate) fn bucket_server_record<'a>(
    bucket: &str,
    servers: &'a [tmate_domain::ServerRecord],
) -> Option<&'a tmate_domain::ServerRecord> {
    servers.iter().find(|s| s.id == bucket)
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

/// The single status icon of a sidebar Workspace row or a Tab (see `agent_activity::row_status`):
/// warning triangle = waiting on you, loader = working, check = finished and not yet viewed.
/// Static (no animation), so an idle Desktop stays at zero redraws.
pub(crate) fn render_row_status_icon(
    id: impl Into<gpui::ElementId>,
    status: agent_activity::RowStatus,
    tip: SharedString,
    cx: &crate::gpui::App,
) -> gpui::Stateful<gpui::Div> {
    use agent_activity::{RowStatusIcon, RowStatusTone};
    let (icon, tone) = agent_activity::row_status_mark(status);
    let tint = match tone {
        RowStatusTone::Warning => cx.theme().warning,
        RowStatusTone::Info => cx.theme().info,
        RowStatusTone::Success => cx.theme().success,
    };
    let icon = match icon {
        RowStatusIcon::Warning => IconName::TriangleAlert,
        RowStatusIcon::Loader => IconName::Loader,
        RowStatusIcon::Check => IconName::Check,
    };
    div()
        .id(id)
        .flex_shrink_0()
        .size(px(14.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .child(Icon::new(icon).size(px(11.0)).text_color(tint))
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
        })
}

/// Static "agent is working on a request" glyph of Team member rows (no animation, so an idle
/// Desktop stays at zero redraws).
pub(crate) fn render_agent_working_glyph(
    id: impl Into<gpui::ElementId>,
    tint: Hsla,
    loc: Locale,
) -> AnyElement {
    let tip: SharedString = t(loc, TextKey::AgentWorkingTooltip).into();
    div()
        .id(id)
        .flex_shrink_0()
        .size(px(10.0))
        .flex()
        .items_center()
        .justify_center()
        .child(Icon::new(IconName::Loader).size(px(10.0)).text_color(tint))
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
        })
        .into_any_element()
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

#[cfg(test)]
mod tests {
    use super::{bucket_server_record, pane_server_buckets, server_record_bucket_id};
    use tmate_domain::ServerRecord;

    fn rec(id: &str, slug: Option<&str>, node: Option<&str>) -> ServerRecord {
        ServerRecord {
            id: id.into(),
            server_slug: slug.map(Into::into),
            node_id: node.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn mirrors_keyed_by_node_id_or_slug_share_one_server_bucket() {
        let servers = vec![
            rec("local", Some("majian-mobl"), Some("node-local")),
            rec("bmg-dev", Some("bmg-dev"), Some("node-c067")),
            rec("dvt02", Some("jf-aifw2"), Some("node-fb0c")),
        ];
        assert_eq!(server_record_bucket_id("bmg-dev", &servers), "bmg-dev");
        assert_eq!(server_record_bucket_id("node-c067", &servers), "bmg-dev");
        assert_eq!(server_record_bucket_id("jf-aifw2", &servers), "dvt02");
        assert_eq!(server_record_bucket_id("node-fb0c", &servers), "dvt02");
    }

    #[test]
    fn unknown_or_ambiguous_ids_are_never_merged_into_another_node() {
        let servers = vec![
            rec("a", Some("dup"), Some("node-a")),
            rec("b", Some("dup"), Some("node-b")),
            rec("box", None, Some("node-box")),
            // A different node whose Mesh slug collides with the `box` record id.
            rec("box-2", Some("box"), Some("node-box2")),
            rec("local", Some("me"), Some("node-me")),
        ];
        let pane = |srv: &str| tmate_domain::PaneRecord {
            server_id: srv.into(),
            ..Default::default()
        };
        let panes = [
            pane("box"),
            pane("node-box2"),
            pane("dup"),
            pane("node-zzz"),
            pane("node-b"),
            pane("local"),
            pane("node-me"),
            pane("box"),
        ];
        let calls = std::cell::Cell::new(0);
        let buckets = pane_server_buckets(&panes, &servers, |id| {
            calls.set(calls.get() + 1);
            id == "local" || id == "node-me"
        });
        assert_eq!(
            buckets,
            [
                "box", "box-2", "dup", "node-zzz", "b", "local", "local", "box"
            ]
        );
        // Each distinct raw server id is resolved once per render.
        assert_eq!(calls.get(), 7);
        // The group header resolves the same record by exact id, never a colliding slug.
        let header = |b: &str| bucket_server_record(b, &servers).map(|s| s.id.as_str());
        assert_eq!(header(&buckets[0]), Some("box"));
        assert_eq!(header(&buckets[1]), Some("box-2"));
        assert_eq!(header(&buckets[2]), None);
    }
}
