//! Per-pane agent activity derived from owner-authoritative synced state.
//!
//! The owning `tmated` decides `PaneRecord::agent_turn_active`; Desktop only aggregates and
//! renders it, so the sidebar and Team member rows never guess "working" from output or PTY
//! liveness.

use std::collections::HashSet;

use tmate_domain::{PaneRecord, PaneStatus};

/// Display priority for an agent indicator: waiting on the user outranks working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AgentActivity {
    None,
    Working,
    NeedsApproval,
}

/// The single classification of "blocked on the user": a tool approval or a credential prompt.
/// Every indicator (Tab dot, Workspace hint, Team member row) must go through this helper so a
/// `WaitingCredential` pane never reads as approval in one place and as working in another.
pub(crate) fn pane_waits_on_user(sess: &PaneRecord, owner_online: bool) -> bool {
    owner_online
        && matches!(
            sess.status,
            PaneStatus::NeedsApproval | PaneStatus::WaitingCredential
        )
}

/// Activity of a single pane. `owner_online` must be false when the owning server is offline,
/// since its last mirrored record may still claim an in-flight turn.
pub(crate) fn pane_agent_activity(sess: &PaneRecord, owner_online: bool) -> AgentActivity {
    if pane_waits_on_user(sess, owner_online) {
        AgentActivity::NeedsApproval
    } else if owner_online && sess.is_agent_working() {
        AgentActivity::Working
    } else {
        AgentActivity::None
    }
}

/// The tool name to show for a pane, only while its agent is actually working: a stale
/// `active_tool` left on an exited pane, a pane whose agent quit, or an offline owner's mirror
/// must never surface as a live tool label.
pub(crate) fn working_tool_label(sess: &PaneRecord, owner_online: bool) -> Option<&str> {
    if pane_agent_activity(sess, owner_online) != AgentActivity::Working {
        return None;
    }
    sess.active_tool.as_deref().filter(|t| !t.trim().is_empty())
}

/// Highest-priority activity among `panes` (e.g. all panes of a Workspace or a member scope).
pub(crate) fn aggregate_agent_activity<'a>(
    panes: impl IntoIterator<Item = (&'a PaneRecord, bool)>,
) -> AgentActivity {
    panes
        .into_iter()
        .map(|(sess, online)| pane_agent_activity(sess, online))
        .max()
        .unwrap_or(AgentActivity::None)
}

/// Kind of a Workspace row's clickable attention hint. Approval outranks an unread completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttentionKind {
    Approval,
    Unread,
}

/// Approvals count only while the owner is online (an offline mirror may be stale); an unread
/// completion is a persisted marker and stays visible regardless. An exited pane has no view to
/// jump to, so it never counts. `needs_you` holds the panes with an Agent Needs You card (already
/// gated on a live pane with an online owner), which count as approvals too.
fn pane_has_attention(
    sess: &PaneRecord,
    owner_online: bool,
    kind: AttentionKind,
    needs_you: &HashSet<String>,
) -> bool {
    if matches!(sess.status, PaneStatus::Completed | PaneStatus::Failed) {
        return false;
    }
    match kind {
        AttentionKind::Approval => {
            pane_waits_on_user(sess, owner_online) || needs_you.contains(&sess.id)
        }
        AttentionKind::Unread => sess.unread_completed,
    }
}

/// Attention of a single pane, approval first (e.g. one row of the Self-Improve session list).
pub(crate) fn pane_attention(
    sess: &PaneRecord,
    owner_online: bool,
    needs_you: &HashSet<String>,
) -> Option<AttentionKind> {
    [AttentionKind::Approval, AttentionKind::Unread]
        .into_iter()
        .find(|&kind| pane_has_attention(sess, owner_online, kind, needs_you))
}

/// The hint a Workspace row shows for its own `panes`: the highest-priority kind and how many
/// of this Workspace's panes have it.
pub(crate) fn workspace_attention(
    panes: &[(&PaneRecord, bool)],
    needs_you: &HashSet<String>,
) -> Option<(AttentionKind, usize)> {
    [AttentionKind::Approval, AttentionKind::Unread]
        .into_iter()
        .find_map(|kind| {
            let n = panes
                .iter()
                .filter(|(s, online)| pane_has_attention(s, *online, kind, needs_you))
                .count();
            (n > 0).then_some((kind, n))
        })
}

/// Next pane (by stable `pane-*` ID) to jump to when the Workspace hint is clicked: cycles only
/// through this Workspace's panes of the shown kind, in tab/pane order, starting after `current`.
pub(crate) fn next_workspace_attention_pane(
    panes: &[(&PaneRecord, bool)],
    needs_you: &HashSet<String>,
    current: Option<&str>,
) -> Option<String> {
    let (kind, _) = workspace_attention(panes, needs_you)?;
    let mut candidates: Vec<&PaneRecord> = panes
        .iter()
        .filter(|(s, online)| pane_has_attention(s, *online, kind, needs_you))
        .map(|(s, _)| *s)
        .collect();
    candidates.sort_by(|a, b| {
        (a.tab_num, a.pane_num, a.id.as_str()).cmp(&(b.tab_num, b.pane_num, b.id.as_str()))
    });
    let next = current
        .and_then(|cur| candidates.iter().position(|s| s.id == cur))
        .map_or(0, |pos| (pos + 1) % candidates.len());
    Some(candidates[next].id.clone())
}

/// The one status icon a sidebar Workspace row or a Tab may show. Mutually exclusive: waiting on
/// the user outranks working, which outranks a finished-but-unread turn; idle shows nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowStatus {
    /// Tool approval, credential prompt, or Agent Needs You card.
    Waiting,
    Working,
    UnreadDone,
}

/// Picks the single row status from the attention hint and the working aggregate.
pub(crate) fn row_status(attention: Option<AttentionKind>, working: bool) -> Option<RowStatus> {
    match attention {
        Some(AttentionKind::Approval) => Some(RowStatus::Waiting),
        _ if working => Some(RowStatus::Working),
        Some(AttentionKind::Unread) => Some(RowStatus::UnreadDone),
        None => None,
    }
}

/// The one status classifier shared by a sidebar Workspace row and a (possibly split) Tab.
/// `panes` are the row's panes with their owner-online flag and `needs_you` the panes holding a
/// pending Agent Needs You card, so a decision card reads as waiting in both places. Returns the
/// status and how many panes have the shown attention kind (0 for working).
pub(crate) fn panes_row_status(
    panes: &[(&PaneRecord, bool)],
    needs_you: &HashSet<String>,
) -> Option<(RowStatus, usize)> {
    let attention = workspace_attention(panes, needs_you);
    let working = aggregate_agent_activity(panes.iter().copied()) == AgentActivity::Working;
    let status = row_status(attention.map(|(kind, _)| kind), working)?;
    let count = match (status, attention) {
        (RowStatus::Working, _) | (_, None) => 0,
        (_, Some((_, n))) => n,
    };
    Some((status, count))
}

/// Whether the first waiting pane of a row waits on a credential prompt (vs. an approval or a
/// Needs You card), so a Tab tooltip names what it waits for.
pub(crate) fn waiting_on_credential(
    panes: &[(&PaneRecord, bool)],
    needs_you: &HashSet<String>,
) -> bool {
    panes
        .iter()
        .find(|(s, online)| pane_has_attention(s, *online, AttentionKind::Approval, needs_you))
        .is_some_and(|(s, online)| {
            pane_waits_on_user(s, *online) && s.status == PaneStatus::WaitingCredential
        })
}

/// Icon of a row status; every status is a self-explanatory icon, never a bare dot or text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowStatusIcon {
    Warning,
    Loader,
    Check,
}

/// Semantic theme token of a row status (mapped to `cx.theme()` at render time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowStatusTone {
    Warning,
    Info,
    Success,
}

pub(crate) fn row_status_mark(status: RowStatus) -> (RowStatusIcon, RowStatusTone) {
    match status {
        RowStatus::Waiting => (RowStatusIcon::Warning, RowStatusTone::Warning),
        RowStatus::Working => (RowStatusIcon::Loader, RowStatusTone::Info),
        RowStatus::UnreadDone => (RowStatusIcon::Check, RowStatusTone::Success),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> HashSet<String> {
        HashSet::new()
    }

    fn ws_pane(id: &str, tab: u32, pane_num: u32, status: PaneStatus, unread: bool) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            tab_num: tab,
            pane_num,
            status,
            unread_completed: unread,
            ..Default::default()
        }
    }

    #[test]
    fn workspace_hint_prefers_approval_and_counts_only_its_own_panes() {
        let a = ws_pane("pane-a", 1, 1, PaneStatus::Idle, true);
        let b = ws_pane("pane-b", 1, 2, PaneStatus::NeedsApproval, false);
        let c = ws_pane("pane-c", 2, 1, PaneStatus::NeedsApproval, true);
        let ws = [(&a, true), (&b, true), (&c, true)];
        assert_eq!(
            workspace_attention(&ws, &none()),
            Some((AttentionKind::Approval, 2))
        );
        // Approvals resolved: the unread completions surface with their own count.
        let b2 = ws_pane("pane-b", 1, 2, PaneStatus::Running, false);
        let c2 = ws_pane("pane-c", 2, 1, PaneStatus::Idle, true);
        assert_eq!(
            workspace_attention(&[(&a, true), (&b2, true), (&c2, true)], &none()),
            Some((AttentionKind::Unread, 2))
        );
        // An offline owner's stale approval never shows; its unread marker still does.
        assert_eq!(
            workspace_attention(&[(&c, false)], &none()),
            Some((AttentionKind::Unread, 1))
        );
        let idle = ws_pane("pane-d", 1, 1, PaneStatus::Running, false);
        assert_eq!(workspace_attention(&[(&idle, true)], &none()), None);
    }

    #[test]
    fn workspace_hint_jump_cycles_within_shown_kind_by_stable_id() {
        let unread = ws_pane("pane-u", 1, 1, PaneStatus::Idle, true);
        let late = ws_pane("pane-late", 2, 1, PaneStatus::NeedsApproval, false);
        let early = ws_pane("pane-early", 1, 2, PaneStatus::NeedsApproval, false);
        let ws = [(&unread, true), (&late, true), (&early, true)];
        assert_eq!(
            next_workspace_attention_pane(&ws, &none(), None).as_deref(),
            Some("pane-early")
        );
        assert_eq!(
            next_workspace_attention_pane(&ws, &none(), Some("pane-early")).as_deref(),
            Some("pane-late")
        );
        // Wraps around and never lands on the unread pane while approvals are shown.
        assert_eq!(
            next_workspace_attention_pane(&ws, &none(), Some("pane-late")).as_deref(),
            Some("pane-early")
        );
        assert_eq!(
            next_workspace_attention_pane(&ws, &none(), Some("pane-u")).as_deref(),
            Some("pane-early")
        );
        let quiet = ws_pane("pane-q", 1, 1, PaneStatus::Running, false);
        assert_eq!(
            next_workspace_attention_pane(&[(&quiet, true)], &none(), None),
            None
        );
    }

    #[test]
    fn exited_panes_never_count_or_become_jump_targets() {
        let done = ws_pane("pane-done", 1, 1, PaneStatus::Completed, true);
        let failed = ws_pane("pane-failed", 1, 2, PaneStatus::Failed, true);
        let live = ws_pane("pane-live", 2, 1, PaneStatus::Idle, true);
        assert_eq!(pane_attention(&done, true, &none()), None);
        assert_eq!(pane_attention(&failed, true, &none()), None);
        assert_eq!(
            workspace_attention(&[(&done, true), (&failed, true)], &none()),
            None,
            "a lingering unread marker on an exited pane must not raise a hint"
        );
        let ws = [(&done, true), (&failed, true), (&live, true)];
        assert_eq!(
            workspace_attention(&ws, &none()),
            Some((AttentionKind::Unread, 1))
        );
        for cur in [None, Some("pane-live"), Some("pane-done")] {
            assert_eq!(
                next_workspace_attention_pane(&ws, &none(), cur).as_deref(),
                Some("pane-live")
            );
        }
        let approval = ws_pane("pane-a", 1, 1, PaneStatus::NeedsApproval, true);
        assert_eq!(
            pane_attention(&approval, true, &none()),
            Some(AttentionKind::Approval)
        );
        assert_eq!(
            pane_attention(&approval, false, &none()),
            Some(AttentionKind::Unread)
        );
    }

    #[test]
    fn agent_needs_you_card_counts_as_approval_and_is_a_jump_target() {
        let asker = ws_pane("pane-asker", 2, 1, PaneStatus::Running, false);
        let unread = ws_pane("pane-u", 1, 1, PaneStatus::Idle, true);
        let tool = ws_pane("pane-tool", 1, 2, PaneStatus::NeedsApproval, false);
        let cards: HashSet<String> = ["pane-asker".to_string()].into();
        let ws = [(&unread, true), (&asker, true)];
        assert_eq!(
            workspace_attention(&ws, &cards),
            Some((AttentionKind::Approval, 1)),
            "the card outranks an unread completion in the same workspace"
        );
        assert_eq!(
            next_workspace_attention_pane(&ws, &cards, None).as_deref(),
            Some("pane-asker")
        );
        // Counted once per pane, together with a terminal approval prompt elsewhere.
        let ws = [(&asker, true), (&tool, true)];
        assert_eq!(
            workspace_attention(&ws, &cards),
            Some((AttentionKind::Approval, 2))
        );
        // Decided / expired: the card leaves the set and the row falls back to unread.
        assert_eq!(
            workspace_attention(&[(&unread, true), (&asker, true)], &none()),
            Some((AttentionKind::Unread, 1))
        );
    }

    fn pane(status: PaneStatus, turn: bool) -> PaneRecord {
        PaneRecord {
            status,
            agent_turn_active: turn,
            ..Default::default()
        }
    }

    #[test]
    fn working_requires_live_turn_and_online_owner() {
        assert_eq!(
            pane_agent_activity(&pane(PaneStatus::Running, true), true),
            AgentActivity::Working
        );
        assert_eq!(
            pane_agent_activity(&pane(PaneStatus::Running, false), true),
            AgentActivity::None,
            "a live PTY or running shell alone is not working"
        );
        for done in [
            PaneStatus::Completed,
            PaneStatus::Failed,
            PaneStatus::UnknownOffline,
        ] {
            assert_eq!(
                pane_agent_activity(&pane(done, true), true),
                AgentActivity::None,
                "exited pane must not keep a stale working flag ({done:?})"
            );
        }
        assert_eq!(
            pane_agent_activity(&pane(PaneStatus::Running, true), false),
            AgentActivity::None,
            "offline owner must not leave a residual indicator"
        );
    }

    #[test]
    fn aggregation_prefers_approval_then_working() {
        let idle = pane(PaneStatus::Idle, false);
        let busy = pane(PaneStatus::Running, true);
        let approval = pane(PaneStatus::NeedsApproval, true);
        assert_eq!(
            aggregate_agent_activity([(&idle, true), (&busy, true)]),
            AgentActivity::Working
        );
        assert_eq!(
            aggregate_agent_activity([(&busy, true), (&approval, true)]),
            AgentActivity::NeedsApproval
        );
        assert_eq!(
            aggregate_agent_activity([(&idle, true)]),
            AgentActivity::None
        );
        assert_eq!(
            aggregate_agent_activity(std::iter::empty()),
            AgentActivity::None
        );
    }

    #[test]
    fn tool_label_only_while_working() {
        let mut busy = pane(PaneStatus::Running, true);
        busy.active_tool = Some("bash".into());
        assert_eq!(working_tool_label(&busy, true), Some("bash"));
        assert_eq!(working_tool_label(&busy, false), None, "offline owner");

        let mut ended = busy.clone();
        ended.agent_turn_active = false;
        assert_eq!(working_tool_label(&ended, true), None, "turn over");

        let mut exited = busy;
        exited.status = PaneStatus::Failed;
        assert_eq!(working_tool_label(&exited, true), None, "pane exited");
    }

    #[test]
    fn row_status_is_one_icon_by_strict_priority() {
        let attention = [
            None,
            Some(AttentionKind::Approval),
            Some(AttentionKind::Unread),
        ];
        for a in attention {
            for working in [false, true] {
                let expected = match (a, working) {
                    (Some(AttentionKind::Approval), _) => Some(RowStatus::Waiting),
                    (_, true) => Some(RowStatus::Working),
                    (Some(AttentionKind::Unread), false) => Some(RowStatus::UnreadDone),
                    (None, false) => None,
                };
                assert_eq!(row_status(a, working), expected, "{a:?} working={working}");
            }
        }

        // From real panes: waiting > working > unread within one Workspace; idle stays blank.
        let unread = ws_pane("pane-u", 1, 1, PaneStatus::Idle, true);
        let mut busy = ws_pane("pane-b", 1, 2, PaneStatus::Running, false);
        busy.agent_turn_active = true;
        let cred = ws_pane("pane-c", 2, 1, PaneStatus::WaitingCredential, false);
        let status = |panes: &[(&PaneRecord, bool)]| {
            let working = aggregate_agent_activity(panes.iter().copied()) == AgentActivity::Working;
            row_status(workspace_attention(panes, &none()).map(|(k, _)| k), working)
        };
        assert_eq!(
            status(&[(&unread, true), (&busy, true), (&cred, true)]),
            Some(RowStatus::Waiting)
        );
        assert_eq!(
            status(&[(&unread, true), (&busy, true)]),
            Some(RowStatus::Working)
        );
        assert_eq!(status(&[(&unread, true)]), Some(RowStatus::UnreadDone));
        let idle = ws_pane("pane-i", 1, 1, PaneStatus::Idle, false);
        assert_eq!(status(&[(&idle, true)]), None);
    }

    #[test]
    fn needs_you_card_warns_on_an_otherwise_idle_tab() {
        let carded = ws_pane("pane-card", 1, 1, PaneStatus::Running, false);
        let cards: HashSet<String> = ["pane-card".to_string()].into();
        assert_eq!(panes_row_status(&[(&carded, true)], &none()), None);
        let (status, count) = panes_row_status(&[(&carded, true)], &cards).unwrap();
        assert_eq!((status, count), (RowStatus::Waiting, 1));
        assert_eq!(
            row_status_mark(status),
            (RowStatusIcon::Warning, RowStatusTone::Warning)
        );
        assert!(!waiting_on_credential(&[(&carded, true)], &cards));
    }

    #[test]
    fn needs_you_card_outranks_a_working_split_sibling() {
        let carded = ws_pane("pane-card", 1, 1, PaneStatus::Running, false);
        let mut busy = ws_pane("pane-busy", 1, 2, PaneStatus::Running, false);
        busy.agent_turn_active = true;
        let split = [(&busy, true), (&carded, true)];
        assert_eq!(
            panes_row_status(&split, &none()),
            Some((RowStatus::Working, 0))
        );
        let cards: HashSet<String> = ["pane-card".to_string()].into();
        let (status, _) = panes_row_status(&split, &cards).unwrap();
        assert_eq!(status, RowStatus::Waiting);
        assert_eq!(row_status_mark(status).0, RowStatusIcon::Warning);
    }

    #[test]
    fn split_row_aggregates_every_pane() {
        // p1 idle shell owns the tab button; p2 agent is mid-turn.
        let p1 = ws_pane("pane-1", 1, 1, PaneStatus::Running, false);
        let mut p2 = ws_pane("pane-2", 1, 2, PaneStatus::Running, false);
        p2.agent_turn_active = true;
        assert_eq!(
            panes_row_status(&[(&p1, true), (&p2, true)], &none()),
            Some((RowStatus::Working, 0))
        );
        assert_eq!(
            panes_row_status(&[(&p1, true), (&p2, false)], &none()),
            None
        );
        // A later working pane outranks an earlier unread one.
        let p0 = ws_pane("pane-0", 1, 1, PaneStatus::Running, true);
        assert_eq!(
            panes_row_status(&[(&p0, true), (&p2, true)], &none()),
            Some((RowStatus::Working, 0))
        );
        // Approval and credential both wait; the first waiting pane names the tooltip.
        let p3 = ws_pane("pane-3", 1, 3, PaneStatus::NeedsApproval, false);
        let p4 = ws_pane("pane-4", 1, 4, PaneStatus::WaitingCredential, false);
        let all = [(&p1, true), (&p2, true), (&p4, true), (&p3, true)];
        assert_eq!(
            panes_row_status(&all, &none()),
            Some((RowStatus::Waiting, 2))
        );
        assert!(waiting_on_credential(&all, &none()));
        assert!(!waiting_on_credential(&[(&p3, true), (&p4, true)], &none()));
        // Offline owner: stale approval hidden, persisted unread marker stays.
        let mut stale = p3.clone();
        stale.unread_completed = true;
        assert_eq!(
            panes_row_status(&[(&stale, false)], &none()),
            Some((RowStatus::UnreadDone, 1))
        );
        assert_eq!(panes_row_status(&[(&p3, false)], &none()), None);
    }

    #[test]
    fn waiting_credential_reads_as_waiting_in_every_indicator() {
        let mut sess = ws_pane("pane-cred", 1, 1, PaneStatus::WaitingCredential, false);
        sess.agent_turn_active = true;
        sess.active_tool = Some("git".into());
        for online in [true, false] {
            assert_eq!(
                panes_row_status(&[(&sess, online)], &none()).map(|(s, _)| s)
                    == Some(RowStatus::Waiting),
                online,
                "row / tab icon (online={online})"
            );
            assert_eq!(
                pane_agent_activity(&sess, online) == AgentActivity::NeedsApproval,
                online,
                "member glyph (online={online})"
            );
            assert_eq!(
                waiting_on_credential(&[(&sess, online)], &none()),
                online,
                "tooltip names the credential prompt (online={online})"
            );
        }
    }

    #[test]
    fn each_row_status_is_a_distinct_icon_with_its_semantic_tone() {
        assert_eq!(
            row_status_mark(RowStatus::Waiting),
            (RowStatusIcon::Warning, RowStatusTone::Warning)
        );
        assert_eq!(
            row_status_mark(RowStatus::Working),
            (RowStatusIcon::Loader, RowStatusTone::Info)
        );
        assert_eq!(
            row_status_mark(RowStatus::UnreadDone),
            (RowStatusIcon::Check, RowStatusTone::Success)
        );
    }

    #[test]
    fn sidebar_and_tabs_render_one_status_icon_without_report_or_send() {
        let ws = include_str!("workspaces.rs");
        let chrome = include_str!("chrome.rs");
        for src in [ws, chrome] {
            assert!(src.contains("render_row_status_icon("));
            assert!(!src.contains("IconName::Send"));
            assert!(!src.contains("TeamReportBadge"));
        }
        // Workspace rows and Tabs share one classifier and both feed it the Needs You cards.
        let compact = |src: &str| src.split_whitespace().collect::<String>();
        assert!(compact(ws).contains("panes_row_status(&ws_panes_online,&needs_you"));
        assert!(compact(chrome).contains("panes_row_status(&tab_panes_online,&needs_you"));
        for src in [ws, chrome] {
            assert!(src.contains("agent_activity::panes_row_status("));
            assert!(src.contains("self.needs_you_pane_ids()"));
            assert!(!src.contains("tab_attention_dot"));
            assert!(!src.contains("AttentionDotKind"));
        }
        let lib = include_str!("../lib.rs");
        assert!(!lib.contains("fn tab_attention_dot"));
        assert!(!lib.contains("fn pane_attention_dot_kind"));
        assert!(!ws.contains("pending_reports_for_panes"));
        assert!(!ws.contains("sidebar_dispatch_dot_for_workspace"));
        assert!(!ws.contains("NeedsYouJump"));
        assert!(!chrome.contains("term-tab-attn-dot"));
    }
}
