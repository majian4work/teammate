//! Agent **Needs You** requests shown inside the asking pane instead of the global bell.
//!
//! The owner `tmated` binds a decision card to the verified asking pane (`ApprovalItem.pane_id`,
//! stable `pane-*` ID). Desktop only routes by that ID: a pending card whose pane is live is
//! handled in that pane; unbound cards (other approval kinds, records from older daemons) and
//! cards whose pane is gone stay in the global Needs You popover so nothing is silently lost.

use super::*;
use tmate_domain::{ApprovalItem, PaneRecord};

/// Where a single approval card belongs in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalPlacement<'a> {
    /// Handled inside this live pane only.
    Pane(&'a str),
    /// Listed in the global Needs You popover (and counted by the bell when pending).
    Global,
    /// A finished pane-bound card: neither the pane nor the global history shows it.
    Hidden,
}

pub(crate) fn approval_placement<'a>(
    item: &'a ApprovalItem,
    panes: &[PaneRecord],
) -> ApprovalPlacement<'a> {
    let Some(pane_id) = item.pane_id.as_deref().filter(|id| !id.is_empty()) else {
        return ApprovalPlacement::Global;
    };
    if item.status != ApprovalStatus::Pending {
        return ApprovalPlacement::Hidden;
    }
    if panes.iter().any(|p| p.id == pane_id && p.status.is_live()) {
        ApprovalPlacement::Pane(pane_id)
    } else {
        ApprovalPlacement::Global
    }
}

/// Pending cards to handle inside `pane_id`, oldest first.
pub(crate) fn pane_needs_you_items<'a>(
    approvals: &'a [ApprovalItem],
    panes: &[PaneRecord],
    pane_id: &str,
) -> Vec<&'a ApprovalItem> {
    let mut items: Vec<&ApprovalItem> = approvals
        .iter()
        .filter(|a| approval_placement(a, panes) == ApprovalPlacement::Pane(pane_id))
        .collect();
    items.sort_by_key(|a| a.created_at);
    items
}

/// The question text of a team decision, without the routing prefix that only repeats the
/// asking pane (`Team '<name>' decision request from <alias>: <question>`).
pub(crate) fn decision_question_text(item: &ApprovalItem) -> &str {
    if item.kind == "team_decision"
        && let Some(from) = item.summary.find("' decision request from ")
        && let Some(sep) = item.summary[from..].find(": ")
    {
        return &item.summary[from + sep + 2..];
    }
    &item.summary
}

impl TmateApp {
    pub(crate) fn approval_is_global(&self, item: &ApprovalItem) -> bool {
        approval_placement(item, &self.snapshot.sessions) == ApprovalPlacement::Global
    }

    pub(crate) fn global_pending_approval_count(&self) -> usize {
        self.snapshot
            .approvals
            .iter()
            .filter(|a| a.status == ApprovalStatus::Pending && self.approval_is_global(a))
            .count()
    }

    /// Workspace locator hook: live panes in workspace `ws_key` (`PaneRecord::workspace_key`)
    /// that currently hold an Agent Needs You request, oldest request first.
    #[allow(dead_code)]
    pub(crate) fn workspace_needs_you_pane_ids(&self, ws_key: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut cards: Vec<&ApprovalItem> = self.snapshot.approvals.iter().collect();
        cards.sort_by_key(|a| a.created_at);
        for card in cards {
            if let ApprovalPlacement::Pane(pid) = approval_placement(card, &self.snapshot.sessions)
                && self
                    .snapshot
                    .sessions
                    .iter()
                    .any(|p| p.id == pid && p.workspace_key() == ws_key)
                && !out.iter().any(|o| o == pid)
            {
                out.push(pid.to_string());
            }
        }
        out
    }

    /// Compact in-pane card: one-line question preview, expand toggle, Reject / Approve.
    /// Overlays the top of the terminal (no PTY resize) and never takes keyboard focus, so a
    /// half-typed draft in the agent's prompt stays untouched.
    pub(crate) fn render_pane_needs_you(
        &self,
        pane_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let items =
            pane_needs_you_items(&self.snapshot.approvals, &self.snapshot.sessions, pane_id);
        if items.is_empty() {
            return None;
        }
        let loc = self.locale;
        let mut stack = v_flex()
            .id(SharedString::from(format!("pane-needs-you-{pane_id}")))
            .absolute()
            .top_2()
            .left_2()
            .right_4()
            .max_h(px(300.0))
            .overflow_y_scroll()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().warning.opacity(0.6))
            .rounded(cx.theme().radius)
            .shadow_md()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation());
        for (index, item) in items.into_iter().enumerate() {
            let expanded = self.expanded_pane_approvals.contains(&item.id);
            let question = decision_question_text(item).trim().to_string();
            let preview = question.lines().next().unwrap_or_default().to_string();
            let id_toggle = item.id.clone();
            let id_ok = item.id.clone();
            let id_no = item.id.clone();
            let ver = item.version;
            let key = SharedString::from(item.id.clone());

            let header = h_flex()
                .gap_2()
                .items_center()
                .child(
                    Icon::new(IconName::Bell)
                        .xsmall()
                        .text_color(cx.theme().warning),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().warning)
                        .child(t(loc, TextKey::PaneNeedsYouLabel)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .truncate()
                        .text_color(cx.theme().foreground)
                        .when(!expanded, |el| el.child(preview)),
                )
                .child(
                    Button::new(SharedString::from(format!("pane-ny-toggle-{key}")))
                        .ghost()
                        .xsmall()
                        .icon(if expanded {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .tooltip(t(
                            loc,
                            if expanded {
                                TextKey::PaneNeedsYouCollapse
                            } else {
                                TextKey::PaneNeedsYouExpand
                            },
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.expanded_pane_approvals.remove(&id_toggle) {
                                this.expanded_pane_approvals.insert(id_toggle.clone());
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("pane-ny-no-{key}")))
                        .danger()
                        .xsmall()
                        .label(t(loc, TextKey::ActionReject))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.expanded_pane_approvals.remove(&id_no);
                            this.resolve_approval_item(id_no.clone(), false, ver, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("pane-ny-ok-{key}")))
                        .primary()
                        .xsmall()
                        .label(t(loc, TextKey::ActionApprove))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.expanded_pane_approvals.remove(&id_ok);
                            this.resolve_approval_item(id_ok.clone(), true, ver, cx);
                        })),
                );

            // One opaque surface for the whole stack: gaps between separate cards would
            // let half-covered terminal rows show through.
            let mut card = v_flex()
                .pl_2()
                .pr_3()
                .py_1p5()
                .gap_1p5()
                .when(index > 0, |el| {
                    el.border_t_1().border_color(cx.theme().border)
                })
                .child(header);
            if expanded {
                card = card.child(
                    div()
                        .id(SharedString::from(format!("pane-ny-full-{key}")))
                        .max_h(px(200.0))
                        .overflow_y_scroll()
                        .pr_3()
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .whitespace_normal()
                        .child(question),
                );
            }
            stack = stack.child(card);
        }
        Some(stack.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ApprovalPlacement, approval_placement, decision_question_text, pane_needs_you_items,
    };
    use tmate_domain::{ApprovalItem, ApprovalStatus, PaneRecord, PaneStatus};

    fn pane(id: &str, status: PaneStatus) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            status,
            ..Default::default()
        }
    }

    fn card(id: &str, pane: Option<&str>, status: ApprovalStatus) -> ApprovalItem {
        ApprovalItem {
            id: id.into(),
            pane_id: pane.map(str::to_string),
            kind: "team_decision".into(),
            summary: "Team 'dev: core' decision request from alpha: 合并吗？\n第二行".into(),
            status,
            ..Default::default()
        }
    }

    #[test]
    fn pending_card_for_live_pane_stays_in_that_pane_only() {
        let panes = [pane("pane-a", PaneStatus::Running)];
        let c = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        assert_eq!(
            approval_placement(&c, &panes),
            ApprovalPlacement::Pane("pane-a")
        );
    }

    #[test]
    fn unbound_or_orphaned_cards_fall_back_to_global() {
        let panes = [pane("pane-a", PaneStatus::Completed)];
        let legacy = card("apr-1", None, ApprovalStatus::Pending);
        let orphan = card("apr-2", Some("pane-a"), ApprovalStatus::Pending);
        let missing = card("apr-3", Some("pane-gone"), ApprovalStatus::Pending);
        let legacy_done = card("apr-4", None, ApprovalStatus::Approved);
        for c in [&legacy, &orphan, &missing, &legacy_done] {
            assert_eq!(
                approval_placement(c, &panes),
                ApprovalPlacement::Global,
                "{}",
                c.id
            );
        }
    }

    #[test]
    fn finished_pane_card_never_enters_global_history() {
        let panes = [pane("pane-a", PaneStatus::Running)];
        let done = card("apr-1", Some("pane-a"), ApprovalStatus::Rejected);
        assert_eq!(approval_placement(&done, &panes), ApprovalPlacement::Hidden);
    }

    #[test]
    fn identical_text_cards_are_listed_separately_by_id() {
        let panes = [
            pane("pane-a", PaneStatus::Running),
            pane("pane-b", PaneStatus::Running),
        ];
        let mut first = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        let mut second = card("apr-2", Some("pane-a"), ApprovalStatus::Pending);
        let other = card("apr-3", Some("pane-b"), ApprovalStatus::Pending);
        first.created_at = chrono::DateTime::from_timestamp(10, 0).unwrap();
        second.created_at = chrono::DateTime::from_timestamp(20, 0).unwrap();
        let all = [second.clone(), other, first.clone()];
        let ids: Vec<&str> = pane_needs_you_items(&all, &panes, "pane-a")
            .iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, ["apr-1", "apr-2"]);
    }

    #[test]
    fn decision_text_drops_only_the_routing_prefix() {
        let c = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        assert_eq!(decision_question_text(&c), "合并吗？\n第二行");
        let mut other = c.clone();
        other.kind = "team_chain".into();
        assert_eq!(decision_question_text(&other), other.summary);
    }

    #[test]
    fn approval_created_is_never_echoed_as_a_banner() {
        // The card itself is the notice; a banner copy re-entered the bell history and status bar.
        let panes_src = include_str!("../app/panes.rs");
        assert!(!panes_src.contains("\"approval.created\""));
    }
}
