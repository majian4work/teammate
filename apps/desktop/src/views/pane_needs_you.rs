//! Agent **Needs You** requests shown inside the asking pane instead of the global bell.
//!
//! The owner `tmated` binds a decision card to the verified asking pane (`ApprovalItem.pane_id`,
//! stable `pane-*` ID). An Agent's request (`ApprovalItem::is_agent_needs_you`) is handled in
//! that pane only and never enters the global bell, counter, history, or banner; when its pane
//! is gone it stays hidden and the owner answers the agent with a timeout. Every other approval
//! (Bot, Team chain, Self-Improve) keeps the global Needs You popover.

use std::collections::{HashMap, HashSet};

use super::*;
use tmate_domain::{ApprovalItem, PaneRecord};

/// Desktop-local state of in-pane cards (pure UI state, never synced).
#[derive(Debug, Default)]
pub(crate) struct PaneNeedsYouState {
    /// Cards expanded to show the full question.
    pub(crate) expanded: HashSet<String>,
    /// Cards with a decision in flight (buttons disabled to prevent double submits).
    pub(crate) in_flight: HashSet<String>,
    /// Card-local submit errors, already localized.
    pub(crate) errors: HashMap<String, String>,
    /// Version a card reached after this client decided it: an older snapshot that still holds
    /// the card as pending must never revive it.
    pub(crate) decided: HashMap<String, u64>,
    /// Generation of the newest approval list applied (see [`next_approval_fetch_gen`]).
    pub(crate) approval_fetch_gen: u64,
}

static APPROVAL_FETCH_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Stamp an approval list fetch at the moment it is issued; later fetches get higher numbers.
pub(crate) fn next_approval_fetch_gen() -> u64 {
    APPROVAL_FETCH_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

impl PaneNeedsYouState {
    pub(crate) fn is_superseded(&self, item: &ApprovalItem) -> bool {
        self.decided
            .get(&item.id)
            .is_some_and(|v| item.version < *v)
    }

    /// Keep the newest approval list across out-of-order snapshot replies: a snapshot whose
    /// approval fetch was issued before the one already applied keeps the current list.
    pub(crate) fn guard_approvals(
        &mut self,
        current: &[ApprovalItem],
        snap: &mut crate::WorkbenchSnapshot,
    ) {
        if snap.approvals_gen < self.approval_fetch_gen {
            snap.approvals = current.to_vec();
            snap.approvals_gen = self.approval_fetch_gen;
        } else {
            self.approval_fetch_gen = snap.approvals_gen;
        }
    }

    /// Drop state of cards that were decided, expired, or removed (e.g. remotely).
    pub(crate) fn prune(&mut self, approvals: &[ApprovalItem]) {
        let pending: HashSet<&str> = approvals
            .iter()
            .filter(|a| a.status == ApprovalStatus::Pending && !self.is_superseded(a))
            .map(|a| a.id.as_str())
            .collect();
        self.expanded.retain(|id| pending.contains(id.as_str()));
        self.errors.retain(|id, _| pending.contains(id.as_str()));
        // A floor outlives the snapshot that caught up with it: a slower fetch started before
        // the decision may still land afterwards.
        self.decided
            .retain(|id, _| approvals.iter().any(|a| &a.id == id));
    }
}

/// Keyboard focus after a sidebar attention jump selects a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JumpFocus {
    /// A terminal approval prompt is answered by typing, so the terminal takes focus.
    Terminal,
    /// All terminals share one focus handle and the selection moves its input target, so a
    /// focused terminal is released: keystrokes meant for the previous pane never reach the
    /// agent's terminal, and the previous pane keeps its draft untouched.
    Release,
    /// Focus is outside the terminals (e.g. a text field); the jump leaves it alone.
    Keep,
}

pub(crate) fn attention_jump_focus(to_needs_you_card: bool, terminal_focused: bool) -> JumpFocus {
    match (to_needs_you_card, terminal_focused) {
        (false, _) => JumpFocus::Terminal,
        (true, true) => JumpFocus::Release,
        (true, false) => JumpFocus::Keep,
    }
}

/// Where a single approval card belongs in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalPlacement<'a> {
    /// Handled inside this live pane only.
    Pane(&'a str),
    /// Listed in the global Needs You popover (and counted by the bell when pending).
    Global,
    /// An Agent's request that is finished, stale, or whose pane is gone: shown nowhere.
    Hidden,
}

pub(crate) fn approval_placement<'a>(
    item: &'a ApprovalItem,
    panes: &[PaneRecord],
    state: &PaneNeedsYouState,
) -> ApprovalPlacement<'a> {
    if !item.is_agent_needs_you() {
        return ApprovalPlacement::Global;
    }
    if item.status != ApprovalStatus::Pending || state.is_superseded(item) {
        return ApprovalPlacement::Hidden;
    }
    match item.pane_id.as_deref().filter(|id| !id.is_empty()) {
        Some(pid) if panes.iter().any(|p| p.id == pid && p.status.is_live()) => {
            ApprovalPlacement::Pane(pid)
        }
        _ => ApprovalPlacement::Hidden,
    }
}

/// Pending cards to handle inside `pane_id`, oldest first.
pub(crate) fn pane_needs_you_items<'a>(
    approvals: &'a [ApprovalItem],
    panes: &[PaneRecord],
    state: &PaneNeedsYouState,
    pane_id: &str,
) -> Vec<&'a ApprovalItem> {
    let mut items: Vec<&ApprovalItem> = approvals
        .iter()
        .filter(|a| approval_placement(a, panes, state) == ApprovalPlacement::Pane(pane_id))
        .collect();
    items.sort_by_key(|a| a.created_at);
    items
}

/// The question of an Agent's request: the owner puts a one-line routing header (`Team '<name>'
/// decision request from <alias>:`) before the first newline, which only repeats the asking
/// pane. A summary without a newline (older owners) is shown whole.
pub(crate) fn decision_question_text(item: &ApprovalItem) -> &str {
    if item.is_agent_needs_you()
        && let Some((_, body)) = item.summary.split_once('\n')
    {
        return body;
    }
    &item.summary
}

/// Only non-Agent approvals announce themselves with a banner; an Agent's card is its own notice
/// inside the asking pane. `kind` is carried by every interactive `approval.created` event.
pub(crate) fn approval_event_wants_banner(event_type: &str, payload: &serde_json::Value) -> bool {
    event_type == "approval.created"
        && payload.get("kind").and_then(|k| k.as_str())
            != Some(tmate_domain::APPROVAL_KIND_TEAM_DECISION)
}

/// Localized card error for a failed decision submit.
pub(crate) fn pane_needs_you_error_text(loc: Locale, err: &tmate_client::ClientError) -> String {
    match err {
        tmate_client::ClientError::Remote { code, .. } if code == "owner_offline" => {
            t(loc, TextKey::PaneNeedsYouOwnerOffline).to_string()
        }
        tmate_client::ClientError::Remote { code, .. }
            if code == "already_decided" || code == "conflict" =>
        {
            t(loc, TextKey::PaneNeedsYouAlreadyDecided).to_string()
        }
        other => t(loc, TextKey::PaneNeedsYouSubmitFailed).replace("{error}", &other.to_string()),
    }
}

impl TmateApp {
    pub(crate) fn approval_is_global(&self, item: &ApprovalItem) -> bool {
        approval_placement(item, &self.snapshot.sessions, &self.pane_needs_you)
            == ApprovalPlacement::Global
            && !(item.status == ApprovalStatus::Pending && self.pane_needs_you.is_superseded(item))
    }

    pub(crate) fn global_pending_approval_count(&self) -> usize {
        self.snapshot
            .approvals
            .iter()
            .filter(|a| a.status == ApprovalStatus::Pending && self.approval_is_global(a))
            .count()
    }

    /// Live panes holding an Agent Needs You card whose owner is online (an offline owner's
    /// card cannot be decided yet). Feeds the Workspace row hint and its jump target.
    pub(crate) fn needs_you_pane_ids(&self) -> HashSet<String> {
        self.snapshot
            .approvals
            .iter()
            .filter_map(|card| {
                match approval_placement(card, &self.snapshot.sessions, &self.pane_needs_you) {
                    ApprovalPlacement::Pane(pid) => Some(pid),
                    _ => None,
                }
            })
            .filter(|pid| {
                self.snapshot
                    .sessions
                    .iter()
                    .any(|p| p.id == *pid && self.pane_owner_online(p))
            })
            .map(str::to_string)
            .collect()
    }

    /// Compact in-pane card: one-line question preview, expand toggle, Reject / Approve.
    /// Overlays the top of the terminal (no PTY resize) and never takes keyboard focus, so a
    /// half-typed draft in the agent's prompt stays untouched. In a narrow split the actions wrap
    /// below the preview instead of being clipped.
    pub(crate) fn render_pane_needs_you(
        &self,
        pane_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let items = pane_needs_you_items(
            &self.snapshot.approvals,
            &self.snapshot.sessions,
            &self.pane_needs_you,
            pane_id,
        );
        if items.is_empty() {
            return None;
        }
        let loc = self.locale;
        let owner_online = self
            .snapshot
            .sessions
            .iter()
            .find(|p| p.id == pane_id)
            .is_some_and(|p| self.pane_owner_online(p));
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
            let expanded = self.pane_needs_you.expanded.contains(&item.id);
            let busy = self.pane_needs_you.in_flight.contains(&item.id);
            let error = self.pane_needs_you.errors.get(&item.id).cloned();
            let question = decision_question_text(item).trim().to_string();
            let preview = question.lines().next().unwrap_or_default().to_string();
            let id_toggle = item.id.clone();
            let id_ok = item.id.clone();
            let id_no = item.id.clone();
            let ver = item.version;
            let key = SharedString::from(item.id.clone());
            let can_decide = owner_online && !busy;

            let title = h_flex()
                .flex_1()
                .min_w(px(120.0))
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
                );
            let actions = h_flex()
                .flex_none()
                .ml_auto()
                .gap_2()
                .items_center()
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
                            let state = &mut this.pane_needs_you;
                            if !state.expanded.remove(&id_toggle) {
                                state.expanded.insert(id_toggle.clone());
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("pane-ny-no-{key}")))
                        .danger()
                        .xsmall()
                        .label(t(loc, TextKey::ActionReject))
                        .disabled(!can_decide)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.resolve_approval_item(id_no.clone(), false, ver, true, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("pane-ny-ok-{key}")))
                        .primary()
                        .xsmall()
                        .label(t(loc, TextKey::ActionApprove))
                        .disabled(!can_decide)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.resolve_approval_item(id_ok.clone(), true, ver, true, cx);
                        })),
                );
            let header = h_flex()
                .flex_wrap()
                .gap_x_2()
                .gap_y_1()
                .items_center()
                .child(title)
                .child(actions);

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
            let notice = if !owner_online {
                Some((
                    t(loc, TextKey::PaneNeedsYouOwnerOffline).to_string(),
                    cx.theme().muted_foreground,
                ))
            } else {
                error.map(|e| (e, cx.theme().danger))
            };
            if let Some((text, color)) = notice {
                card = card.child(
                    div()
                        .text_xs()
                        .text_color(color)
                        .whitespace_normal()
                        .child(text),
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
        ApprovalPlacement, JumpFocus, PaneNeedsYouState, approval_event_wants_banner,
        approval_placement, attention_jump_focus, decision_question_text, next_approval_fetch_gen,
        pane_needs_you_items,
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
            kind: tmate_domain::APPROVAL_KIND_TEAM_DECISION.into(),
            summary: "Team 'dev: core' decision request from alpha:\n合并吗？\n第二行".into(),
            status,
            version: 1,
            ..Default::default()
        }
    }

    fn place<'a>(c: &'a ApprovalItem, panes: &[PaneRecord]) -> ApprovalPlacement<'a> {
        approval_placement(c, panes, &PaneNeedsYouState::default())
    }

    #[test]
    fn pending_card_for_live_pane_stays_in_that_pane_only() {
        let panes = [pane("pane-a", PaneStatus::Running)];
        let c = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        assert_eq!(place(&c, &panes), ApprovalPlacement::Pane("pane-a"));
    }

    #[test]
    fn agent_cards_never_fall_back_to_global() {
        let panes = [pane("pane-a", PaneStatus::Completed)];
        let legacy = card("apr-1", None, ApprovalStatus::Pending);
        let orphan = card("apr-2", Some("pane-a"), ApprovalStatus::Pending);
        let missing = card("apr-3", Some("pane-gone"), ApprovalStatus::Pending);
        let done = card("apr-4", Some("pane-a"), ApprovalStatus::Rejected);
        for c in [&legacy, &orphan, &missing, &done] {
            assert_eq!(place(c, &panes), ApprovalPlacement::Hidden, "{}", c.id);
        }
    }

    #[test]
    fn non_agent_approvals_keep_the_global_popover() {
        let panes = [pane("pane-a", PaneStatus::Running)];
        let mut chain = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        chain.kind = tmate_domain::APPROVAL_KIND_TEAM_CHAIN.into();
        let mut bot = card("apr-2", Some("pane-a"), ApprovalStatus::Pending);
        bot.kind = "bot_action".into();
        bot.bot_run_id = Some("run-1".into());
        for c in [&chain, &bot] {
            assert_eq!(place(c, &panes), ApprovalPlacement::Global, "{}", c.id);
        }
    }

    #[test]
    fn out_of_order_snapshot_never_rolls_back_the_approval_list() {
        let panes = [pane("pane-a", PaneStatus::Running)];
        let pending = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        let mut state = PaneNeedsYouState::default();
        state.decided.insert("apr-1".into(), 2);
        let (older, newer) = (next_approval_fetch_gen(), next_approval_fetch_gen());
        // The newer reply (card already removed) lands first and releases the floor.
        let mut fresh = crate::WorkbenchSnapshot {
            approvals_gen: newer,
            ..Default::default()
        };
        state.guard_approvals(&[], &mut fresh);
        state.prune(&fresh.approvals);
        assert!(state.decided.is_empty());
        // The slower reply issued earlier still holds the pending card: it must not revive it.
        let mut stale = crate::WorkbenchSnapshot {
            approvals: vec![pending.clone()],
            approvals_gen: older,
            ..Default::default()
        };
        state.guard_approvals(&fresh.approvals, &mut stale);
        assert!(stale.approvals.is_empty());
        assert_eq!(stale.approvals_gen, newer);
        assert!(pane_needs_you_items(&stale.approvals, &panes, &state, "pane-a").is_empty());
        // A later fetch is applied as usual.
        let mut later = crate::WorkbenchSnapshot {
            approvals: vec![pending],
            approvals_gen: next_approval_fetch_gen(),
            ..Default::default()
        };
        state.guard_approvals(&stale.approvals, &mut later);
        assert_eq!(later.approvals.len(), 1);
        assert_eq!(state.approval_fetch_gen, later.approvals_gen);
    }

    #[test]
    fn decided_floor_blocks_a_stale_snapshot_from_reviving_the_card() {
        let panes = [pane("pane-a", PaneStatus::Running)];
        let stale = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        let mut state = PaneNeedsYouState::default();
        state.expanded.insert("apr-1".into());
        state.errors.insert("apr-1".into(), "x".into());
        state.decided.insert("apr-1".into(), 2);
        assert_eq!(
            approval_placement(&stale, &panes, &state),
            ApprovalPlacement::Hidden
        );
        // Pruning against the stale snapshot drops UI state but keeps the floor.
        state.prune(std::slice::from_ref(&stale));
        assert!(state.expanded.is_empty() && state.errors.is_empty());
        assert_eq!(state.decided.get("apr-1"), Some(&2));
        assert!(
            pane_needs_you_items(std::slice::from_ref(&stale), &panes, &state, "pane-a").is_empty()
        );
        // Once the card is gone from the snapshot the floor is released (bounded state).
        state.prune(&[]);
        assert!(state.decided.is_empty());
    }

    #[test]
    fn failed_approval_fetch_is_never_faked_as_an_empty_list() {
        let src = include_str!("../lib.rs");
        assert!(src.contains("client.list_approvals().await?"));
        assert!(!src.contains("list_approvals().await.unwrap_or_default()"));
    }

    #[test]
    fn needs_you_jump_never_hands_a_focused_terminal_to_the_agent_pane() {
        assert_eq!(attention_jump_focus(true, true), JumpFocus::Release);
        assert_eq!(attention_jump_focus(true, false), JumpFocus::Keep);
        assert_eq!(attention_jump_focus(false, false), JumpFocus::Terminal);
        assert_eq!(attention_jump_focus(false, true), JumpFocus::Terminal);
    }

    #[test]
    fn prune_keeps_state_of_live_pending_cards() {
        let live = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        let mut state = PaneNeedsYouState::default();
        state.expanded.insert("apr-1".into());
        state.expanded.insert("apr-gone".into());
        state.prune(std::slice::from_ref(&live));
        assert!(state.expanded.contains("apr-1"));
        assert!(!state.expanded.contains("apr-gone"));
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
        let state = PaneNeedsYouState::default();
        let ids: Vec<&str> = pane_needs_you_items(&all, &panes, &state, "pane-a")
            .iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, ["apr-1", "apr-2"]);
    }

    #[test]
    fn decision_text_drops_only_the_routing_header_line() {
        let c = card("apr-1", Some("pane-a"), ApprovalStatus::Pending);
        assert_eq!(decision_question_text(&c), "合并吗？\n第二行");
        // Names containing ": " no longer confuse the split; an older single-line summary
        // is shown whole.
        let mut legacy = c.clone();
        legacy.summary = "Team 'a: b' decision request from x: 问题".into();
        assert_eq!(decision_question_text(&legacy), legacy.summary);
        let mut chain = c.clone();
        chain.kind = tmate_domain::APPROVAL_KIND_TEAM_CHAIN.into();
        assert_eq!(decision_question_text(&chain), chain.summary);
    }

    #[test]
    fn only_non_agent_approvals_raise_a_banner() {
        let ev = "approval.created";
        let decision = serde_json::json!({ "kind": tmate_domain::APPROVAL_KIND_TEAM_DECISION });
        let chain = serde_json::json!({ "kind": tmate_domain::APPROVAL_KIND_TEAM_CHAIN });
        assert!(!approval_event_wants_banner(ev, &decision));
        assert!(approval_event_wants_banner(ev, &chain));
        assert!(approval_event_wants_banner(ev, &serde_json::json!({})));
        assert!(!approval_event_wants_banner("approval.resolved", &chain));
    }
}
