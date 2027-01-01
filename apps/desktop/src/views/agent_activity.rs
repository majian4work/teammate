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

/// Shape of one Workspace-row status mark. Only `FilledDot` / `Ring` are dot-like; the others
/// read as an icon or plain text, so they never look like a second dot next to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowMarkShape {
    /// Team dispatch (`Send` icon).
    DispatchIcon,
    /// Agent working loader glyph.
    WorkingGlyph,
    /// Text-only hint (e.g. `Report`).
    Label,
    FilledDot,
    Ring,
}

/// Semantic theme token of a row mark (mapped to `cx.theme()` at render time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowMarkTone {
    Primary,
    Info,
    Warning,
    Danger,
}

pub(crate) type RowMark = (RowMarkShape, RowMarkTone);

/// Passive activity hint of a Workspace row (hidden while an approval is shown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowActivity {
    Working,
    Report,
}

/// Team dispatch mark: a `Send` icon, accent while running, danger once undelivered — never a
/// dot, so it cannot pair with the approval / unread / report dots in the same color.
pub(crate) fn dispatch_row_mark(undelivered: bool) -> RowMark {
    let tone = if undelivered {
        RowMarkTone::Danger
    } else {
        RowMarkTone::Primary
    };
    (RowMarkShape::DispatchIcon, tone)
}

pub(crate) fn activity_row_mark(activity: RowActivity) -> RowMark {
    match activity {
        RowActivity::Working => (RowMarkShape::WorkingGlyph, RowMarkTone::Info),
        RowActivity::Report => (RowMarkShape::Label, RowMarkTone::Primary),
    }
}

pub(crate) fn attention_row_mark(kind: AttentionKind) -> RowMark {
    match kind {
        AttentionKind::Approval => (RowMarkShape::FilledDot, RowMarkTone::Warning),
        AttentionKind::Unread => (RowMarkShape::Ring, RowMarkTone::Primary),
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

    /// Mirrors the Workspace row render order left of `wN` (dispatch, activity, attention); the
    /// activity hint is hidden while an approval is shown.
    fn workspace_row_marks(
        dispatch_undelivered: Option<bool>,
        activity: Option<RowActivity>,
        attention: Option<AttentionKind>,
    ) -> Vec<RowMark> {
        let activity = activity.filter(|_| attention != Some(AttentionKind::Approval));
        dispatch_undelivered
            .map(dispatch_row_mark)
            .into_iter()
            .chain(activity.map(activity_row_mark))
            .chain(attention.map(attention_row_mark))
            .collect()
    }

    #[test]
    fn workspace_row_never_shows_two_same_colored_dots_side_by_side() {
        let dispatch = [None, Some(false), Some(true)];
        let activity = [None, Some(RowActivity::Working), Some(RowActivity::Report)];
        let attention = [
            None,
            Some(AttentionKind::Approval),
            Some(AttentionKind::Unread),
        ];
        let dot_like = |s: RowMarkShape| matches!(s, RowMarkShape::FilledDot | RowMarkShape::Ring);
        for d in dispatch {
            for a in activity {
                for n in attention {
                    let marks = workspace_row_marks(d, a, n);
                    // At most one dot-like mark per row, so no two dots can sit side by side.
                    assert!(
                        marks.iter().filter(|(s, _)| dot_like(*s)).count() <= 1,
                        "{d:?} {a:?} {n:?} -> {marks:?}"
                    );
                    for pair in marks.windows(2) {
                        assert_ne!(pair[0], pair[1], "{d:?} {a:?} {n:?} -> {marks:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn dispatch_mark_is_an_icon_distinct_from_attention_tones() {
        assert_eq!(
            dispatch_row_mark(false),
            (RowMarkShape::DispatchIcon, RowMarkTone::Primary)
        );
        assert_eq!(
            dispatch_row_mark(true),
            (RowMarkShape::DispatchIcon, RowMarkTone::Danger)
        );
        // Undelivered must not reuse the approval warning color.
        assert_ne!(
            dispatch_row_mark(true).1,
            attention_row_mark(AttentionKind::Approval).1
        );
        assert_eq!(
            activity_row_mark(RowActivity::Report).0,
            RowMarkShape::Label
        );
    }

    #[test]
    fn workspace_row_render_uses_shared_row_mark_styles() {
        let src = include_str!("workspaces.rs");
        let team = include_str!("../team_chat.rs");
        assert!(src.contains("dispatch_row_mark(dot_info.undelivered)"));
        assert!(src.contains("IconName::Send"));
        assert!(src.contains("activity_row_mark("));
        assert!(src.contains("attention_row_mark(kind)"));
        assert!(!team.contains("pub color: gpui::Hsla"));
    }
}
