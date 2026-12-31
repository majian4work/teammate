//! Per-pane agent activity derived from owner-authoritative synced state.
//!
//! The owning `tmated` decides `PaneRecord::agent_turn_active`; Desktop only aggregates and
//! renders it, so the sidebar and Team member rows never guess "working" from output or PTY
//! liveness.

use tmate_domain::{PaneRecord, PaneStatus};

/// Display priority for an agent indicator: waiting on the user outranks working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AgentActivity {
    None,
    Working,
    NeedsApproval,
}

/// Activity of a single pane. `owner_online` must be false when the owning server is offline,
/// since its last mirrored record may still claim an in-flight turn.
pub(crate) fn pane_agent_activity(sess: &PaneRecord, owner_online: bool) -> AgentActivity {
    if !owner_online {
        return AgentActivity::None;
    }
    match sess.status {
        PaneStatus::NeedsApproval | PaneStatus::WaitingCredential => AgentActivity::NeedsApproval,
        _ if sess.is_agent_working() => AgentActivity::Working,
        _ => AgentActivity::None,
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
