//! Delegation tree rows for the sidebar (`docs/design/DELEGATION.md`).
//!
//! The owner `tmated` stamps `PaneRecord::spawn` and owns the launch Dispatch; Desktop only
//! derives the display tree from the live pane snapshot (children are found by reverse lookup
//! on `spawn.parent_pane_id`). Retired panes are not in `live`, so their rows disappear.

use std::collections::HashSet;

use tmate_domain::{Dispatch, DispatchStatus, PaneRecord, PaneStatus};

/// How a delegated child row relates to its parent pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParentLink {
    /// Parent is in the same Workspace: the row is nested under it.
    Nested,
    /// Parent lives in another Workspace or Server: show a `↳` mark that jumps to it.
    Elsewhere(String),
    /// Parent pane has exited: the child stays as a plain root row.
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RowKind {
    /// A same-Workspace pane that owns at least one nested child.
    Parent,
    Child(ParentLink),
}

#[derive(Debug, Clone)]
pub(crate) struct DelegationRow<'a> {
    pub pane: &'a PaneRecord,
    /// Nesting level below the Workspace row (0 = directly under it).
    pub level: u8,
    pub kind: RowKind,
}

fn same_workspace(a: &PaneRecord, b: &PaneRecord) -> bool {
    a.server_id == b.server_id && a.workspace_key() == b.workspace_key()
}

fn parent_id(pane: &PaneRecord) -> Option<&str> {
    pane.spawn
        .as_deref()
        .map(|s| s.parent_pane_id.as_str())
        .filter(|id| !id.is_empty())
}

fn tab_order(a: &&PaneRecord, b: &&PaneRecord) -> std::cmp::Ordering {
    (a.tab_num, a.pane_num, a.id.as_str()).cmp(&(b.tab_num, b.pane_num, b.id.as_str()))
}

/// Delegation rows shown under one Workspace row, in stable tree order (parent followed by its
/// children, siblings by `tY`/`pZ`/`pane-*`). Returns nothing for a Workspace without delegated
/// children, so ordinary Workspaces keep their single row.
///
/// `ws_panes` are the Workspace's live panes; `live` is every live pane known to Desktop (used
/// to tell a parent in another Workspace/Server from an exited one).
pub(crate) fn workspace_delegation_rows<'a>(
    ws_panes: &[&'a PaneRecord],
    live: &[&'a PaneRecord],
) -> Vec<DelegationRow<'a>> {
    let find_live = |id: &str| live.iter().copied().find(|p| p.id == id);
    let nested_parent = |child: &PaneRecord| -> Option<&'a PaneRecord> {
        let pid = parent_id(child)?;
        ws_panes
            .iter()
            .copied()
            .find(|p| p.id == pid && p.id != child.id && same_workspace(p, child))
    };
    let mut roots: Vec<&PaneRecord> = ws_panes
        .iter()
        .copied()
        .filter(|p| {
            let has_nested_child = ws_panes
                .iter()
                .any(|c| nested_parent(c).is_some_and(|par| par.id == p.id));
            let is_child = p.spawn.is_some();
            (is_child || has_nested_child) && nested_parent(p).is_none()
        })
        .collect();
    roots.sort_by(tab_order);

    let mut out = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack: Vec<(&PaneRecord, u8)> = roots.into_iter().rev().map(|p| (p, 0)).collect();
    while let Some((pane, level)) = stack.pop() {
        if !seen.insert(pane.id.as_str()) {
            continue;
        }
        let kind = match (pane.spawn.is_some(), level) {
            (true, l) if l > 0 => RowKind::Child(ParentLink::Nested),
            (true, _) => {
                let pid = parent_id(pane).unwrap_or_default();
                match find_live(pid) {
                    Some(parent) if !same_workspace(parent, pane) => {
                        RowKind::Child(ParentLink::Elsewhere(parent.id.clone()))
                    }
                    _ => RowKind::Child(ParentLink::Gone),
                }
            }
            (false, _) => RowKind::Parent,
        };
        out.push(DelegationRow { pane, level, kind });
        let mut children: Vec<&PaneRecord> = ws_panes
            .iter()
            .copied()
            .filter(|c| nested_parent(c).is_some_and(|par| par.id == pane.id))
            .collect();
        children.sort_by(tab_order);
        for child in children.into_iter().rev() {
            stack.push((child, level.saturating_add(1)));
        }
    }
    out
}

/// Why a child is blocked, parsed from `Dispatch::blocked_reason` or the pane status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BlockedReason {
    Approval(Option<String>),
    Credential,
    Other(String),
}

pub(crate) fn parse_blocked_reason(raw: &str) -> BlockedReason {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("needs_approval") {
        let tool = rest.trim_start_matches(':').trim();
        return BlockedReason::Approval((!tool.is_empty()).then(|| tool.to_string()));
    }
    if raw == "waiting_credential" {
        return BlockedReason::Credential;
    }
    BlockedReason::Other(raw.to_string())
}

/// Status of a delegated child task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChildTaskState {
    /// Opened without a task (or the launch Dispatch is not cached) and no agent turn running.
    Idle,
    Queued,
    Working,
    Blocked(BlockedReason),
    Done,
    Failed,
    Cancelled,
}

/// Child task status from its launch Dispatch plus the pane's own approval/credential state.
/// A terminal launch Dispatch is final (as in the daemon's `child_view`): later turns of the
/// same pane waiting on approval/credentials only show the regular activity hint. Otherwise a
/// blocked pane outranks the Dispatch status; an offline owner's mirror never reads as blocked
/// or working.
pub(crate) fn child_task_state(
    pane: &PaneRecord,
    owner_online: bool,
    launch: Option<&Dispatch>,
) -> ChildTaskState {
    match launch.map(|d| d.status).filter(|s| s.is_terminal()) {
        Some(DispatchStatus::Done) => return ChildTaskState::Done,
        Some(DispatchStatus::Cancelled) => return ChildTaskState::Cancelled,
        Some(_) => return ChildTaskState::Failed,
        None => {}
    }
    if let Some(reason) = launch
        .filter(|d| !d.status.is_terminal())
        .and_then(|d| d.blocked_reason.as_deref())
        .filter(|r| owner_online && !r.trim().is_empty())
    {
        return ChildTaskState::Blocked(parse_blocked_reason(reason));
    }
    if super::agent_activity::pane_waits_on_user(pane, owner_online) {
        return ChildTaskState::Blocked(match pane.status {
            PaneStatus::WaitingCredential => BlockedReason::Credential,
            _ => BlockedReason::Approval(pane.active_tool.clone().filter(|t| !t.is_empty())),
        });
    }
    match launch.map(|d| d.status) {
        Some(DispatchStatus::Done) => ChildTaskState::Done,
        Some(DispatchStatus::Failed | DispatchStatus::Undelivered) => ChildTaskState::Failed,
        Some(DispatchStatus::Cancelled) => ChildTaskState::Cancelled,
        _ if owner_online && pane.is_agent_working() => ChildTaskState::Working,
        Some(DispatchStatus::Running) if owner_online => ChildTaskState::Working,
        Some(DispatchStatus::Queued | DispatchStatus::Sent) => ChildTaskState::Queued,
        _ => ChildTaskState::Idle,
    }
}

/// Launch Dispatch ids of live delegated children (the same live set as the sidebar).
pub(crate) fn live_launch_dispatch_ids<'a>(
    panes: impl IntoIterator<Item = &'a PaneRecord>,
) -> Vec<String> {
    let mut ids: Vec<String> = panes
        .into_iter()
        .filter(|p| !matches!(p.status, PaneStatus::Completed | PaneStatus::Failed))
        .filter_map(|p| p.spawn.as_deref()?.launch_dispatch_id.clone())
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Replaces the Dispatch cache with a fresh (capped) recent list while keeping cached launch
/// Dispatches of live children that fell off it. A cached terminal status is never rolled back
/// by a non-terminal entry of the (possibly older, in-flight) recent list. Returns the live
/// launch ids missing from the recent list (and not already terminal in the cache), to be
/// re-read by id off the UI thread.
pub(crate) fn apply_recent_dispatches(
    cache: &mut Vec<Dispatch>,
    mut recent: Vec<Dispatch>,
    live_launch_ids: &[String],
) -> Vec<String> {
    let old = std::mem::take(cache);
    for d in recent.iter_mut() {
        if !d.status.is_terminal()
            && let Some(done) = old.iter().find(|c| c.id == d.id && c.status.is_terminal())
        {
            *d = done.clone();
        }
    }
    let missing: Vec<&String> = live_launch_ids
        .iter()
        .filter(|id| !recent.iter().any(|d| &d.id == *id))
        .collect();
    let kept: Vec<Dispatch> = old
        .into_iter()
        .filter(|d| missing.contains(&&d.id))
        .collect();
    let fetch: Vec<String> = missing
        .into_iter()
        .filter(|id| !kept.iter().any(|d| &d.id == *id && d.status.is_terminal()))
        .cloned()
        .collect();
    *cache = recent;
    cache.extend(kept);
    fetch
}

/// The cached row of each id about to be re-read by id, as it was when the read was issued.
pub(crate) fn launch_backfill_baseline(
    cache: &[Dispatch],
    requested: &[String],
) -> Vec<(String, Option<Dispatch>)> {
    requested
        .iter()
        .map(|id| (id.clone(), cache.iter().find(|d| &d.id == id).cloned()))
        .collect()
}

/// Applies a by-id launch Dispatch read. Only requested ids are taken (an N-1 daemon ignores the
/// ids and answers with its recent list), only for children that are still live, and only while
/// the cached row is exactly what it was when the read was issued: a `dispatch.updated` delta
/// or a removal that landed meanwhile is newer than the reply and wins.
pub(crate) fn backfill_launch_dispatches(
    cache: &mut Vec<Dispatch>,
    fetched: Vec<Dispatch>,
    baseline: &[(String, Option<Dispatch>)],
    live_launch_ids: &[String],
) {
    for d in fetched {
        let Some((_, before)) = baseline.iter().find(|(id, _)| *id == d.id) else {
            continue;
        };
        if !live_launch_ids.contains(&d.id) {
            continue;
        }
        let pos = cache.iter().position(|c| c.id == d.id);
        if pos.map(|i| &cache[i]) != before.as_ref() {
            continue;
        }
        match pos {
            Some(i) if !cache[i].status.is_terminal() => cache[i] = d,
            Some(_) => {}
            None => cache.push(d),
        }
    }
}

/// Caps the Dispatch cache, evicting from the oldest end but never a live child's launch Dispatch.
pub(crate) fn trim_dispatch_cache(cache: &mut Vec<Dispatch>, cap: usize, keep: &[String]) {
    let mut excess = cache.len().saturating_sub(cap);
    let mut i = cache.len();
    while excess > 0 && i > 0 {
        i -= 1;
        if !keep.contains(&cache[i].id) {
            cache.remove(i);
            excess -= 1;
        }
    }
}

/// Row label for a child: its task title, else the regular pane title.
pub(crate) fn child_row_title(pane: &PaneRecord, fallback: impl FnOnce() -> String) -> String {
    pane.spawn
        .as_deref()
        .map(|s| s.task_title.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmate_domain::PaneSpawn;

    fn pane(id: &str, ws: &str, tab: u32) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            server_id: "local".into(),
            workspace_id: ws.into(),
            tab_num: tab,
            pane_num: 1,
            status: PaneStatus::Running,
            ..Default::default()
        }
    }

    fn child(id: &str, ws: &str, tab: u32, parent: &str) -> PaneRecord {
        let mut p = pane(id, ws, tab);
        p.spawn = Some(Box::new(PaneSpawn {
            parent_pane_id: parent.into(),
            task_title: format!("task {id}"),
            launch_dispatch_id: Some(format!("dsp-{id}")),
            depth: 1,
            ..Default::default()
        }));
        p
    }

    fn rows<'a>(ws: &[&'a PaneRecord], live: &[&'a PaneRecord]) -> Vec<(String, u8, RowKind)> {
        workspace_delegation_rows(ws, live)
            .into_iter()
            .map(|r| (r.pane.id.clone(), r.level, r.kind))
            .collect()
    }

    #[test]
    fn same_workspace_children_nest_under_parent_in_stable_tab_order() {
        let parent = pane("pane-p", "ws-1", 1);
        let plain = pane("pane-plain", "ws-1", 2);
        let late = child("pane-late", "ws-1", 4, "pane-p");
        let early = child("pane-early", "ws-1", 3, "pane-p");
        let grand = child("pane-grand", "ws-1", 5, "pane-early");
        // Snapshot order must not matter.
        let ws = [&grand, &late, &plain, &early, &parent];
        let got = rows(&ws, &ws);
        assert_eq!(
            got,
            vec![
                ("pane-p".into(), 0, RowKind::Parent),
                ("pane-early".into(), 1, RowKind::Child(ParentLink::Nested)),
                ("pane-grand".into(), 2, RowKind::Child(ParentLink::Nested)),
                ("pane-late".into(), 1, RowKind::Child(ParentLink::Nested)),
            ]
        );
    }

    #[test]
    fn cross_workspace_child_stays_in_place_with_parent_mark() {
        let parent = pane("pane-p", "ws-1", 1);
        let mut remote_parent = pane("pane-r", "ws-1", 1);
        remote_parent.server_id = "bmg".into();
        let here = child("pane-c", "ws-2", 1, "pane-p");
        let from_remote = child("pane-d", "ws-2", 2, "pane-r");
        let live = [&parent, &remote_parent, &here, &from_remote];
        assert_eq!(
            rows(&[&here, &from_remote], &live),
            vec![
                (
                    "pane-c".into(),
                    0,
                    RowKind::Child(ParentLink::Elsewhere("pane-p".into()))
                ),
                (
                    "pane-d".into(),
                    0,
                    RowKind::Child(ParentLink::Elsewhere("pane-r".into()))
                ),
            ]
        );
        // The parent's own Workspace shows no delegation rows (the child is not duplicated).
        assert!(rows(&[&parent], &live).is_empty());
    }

    #[test]
    fn retired_children_and_exited_parents_leave_no_stale_rows() {
        let parent = pane("pane-p", "ws-1", 1);
        let kid = child("pane-c", "ws-1", 2, "pane-p");
        assert_eq!(rows(&[&parent, &kid], &[&parent, &kid]).len(), 2);
        // Child retired (absent from live panes): the parent row disappears with it.
        assert!(rows(&[&parent], &[&parent]).is_empty());
        // Middle child retired: the grandchild becomes a root instead of nesting under nothing.
        let grand = child("pane-g", "ws-1", 3, "pane-c");
        assert_eq!(
            rows(&[&parent, &grand], &[&parent, &grand]),
            vec![("pane-g".into(), 0, RowKind::Child(ParentLink::Gone))]
        );
        // Parent exited: the child remains as a root without a nesting or jump mark.
        assert_eq!(
            rows(&[&kid], &[&kid]),
            vec![("pane-c".into(), 0, RowKind::Child(ParentLink::Gone))]
        );
    }

    #[test]
    fn self_parent_cycle_never_loops() {
        let me = child("pane-a", "ws-1", 1, "pane-a");
        assert_eq!(
            rows(&[&me], &[&me]),
            vec![("pane-a".into(), 0, RowKind::Child(ParentLink::Gone))]
        );
    }

    fn dispatch(status: DispatchStatus, blocked: Option<&str>) -> Dispatch {
        Dispatch {
            status,
            blocked_reason: blocked.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn child_state_prefers_blocked_reason_then_dispatch_status() {
        let p = child("pane-c", "ws-1", 1, "pane-p");
        let blocked = dispatch(DispatchStatus::Running, Some("needs_approval: shell"));
        assert_eq!(
            child_task_state(&p, true, Some(&blocked)),
            ChildTaskState::Blocked(BlockedReason::Approval(Some("shell".into())))
        );
        // Offline owner: a stale blocked/running mirror never reads as live.
        assert_eq!(
            child_task_state(&p, false, Some(&blocked)),
            ChildTaskState::Idle
        );
        let mut cred = p.clone();
        cred.status = PaneStatus::WaitingCredential;
        assert_eq!(
            child_task_state(&cred, true, None),
            ChildTaskState::Blocked(BlockedReason::Credential)
        );
        for (status, want) in [
            (DispatchStatus::Queued, ChildTaskState::Queued),
            (DispatchStatus::Sent, ChildTaskState::Queued),
            (DispatchStatus::Running, ChildTaskState::Working),
            (DispatchStatus::Done, ChildTaskState::Done),
            (DispatchStatus::Failed, ChildTaskState::Failed),
            (DispatchStatus::Undelivered, ChildTaskState::Failed),
            (DispatchStatus::Cancelled, ChildTaskState::Cancelled),
        ] {
            assert_eq!(
                child_task_state(&p, true, Some(&dispatch(status, None))),
                want,
                "{status:?}"
            );
        }
        // A terminal task ignores a leftover blocked reason.
        assert_eq!(
            child_task_state(
                &p,
                true,
                Some(&dispatch(DispatchStatus::Done, Some("waiting_credential")))
            ),
            ChildTaskState::Done
        );
        assert_eq!(child_task_state(&p, true, None), ChildTaskState::Idle);
    }

    #[test]
    fn terminal_launch_task_is_never_overridden_by_a_later_turn_wait() {
        // Mirrors the daemon's `child_view`: once the launch Dispatch is terminal the child is
        // done, whatever a later turn of the same pane is waiting on.
        for (status, want) in [
            (DispatchStatus::Done, ChildTaskState::Done),
            (DispatchStatus::Failed, ChildTaskState::Failed),
            (DispatchStatus::Cancelled, ChildTaskState::Cancelled),
        ] {
            for pane_status in [PaneStatus::NeedsApproval, PaneStatus::WaitingCredential] {
                let mut p = child("pane-c", "ws-1", 1, "pane-p");
                p.status = pane_status;
                p.active_tool = Some("bash".into());
                assert_eq!(
                    child_task_state(&p, true, Some(&dispatch(status, None))),
                    want,
                    "{status:?} + {pane_status:?}"
                );
            }
        }
        // A non-terminal launch still yields to the pane's own wait.
        let mut p = child("pane-c", "ws-1", 1, "pane-p");
        p.status = PaneStatus::WaitingCredential;
        assert_eq!(
            child_task_state(&p, true, Some(&dispatch(DispatchStatus::Running, None))),
            ChildTaskState::Blocked(BlockedReason::Credential)
        );
    }

    #[test]
    fn late_recent_list_never_rolls_a_subscribed_terminal_launch_back() {
        let mut p = child("pane-c", "ws-1", 1, "pane-p");
        let live = live_launch_dispatch_ids([&p]);
        // The recent list is requested while the launch still runs...
        let stale_recent = vec![
            dsp("dsp-pane-c", DispatchStatus::Running),
            dsp("dsp-other", DispatchStatus::Running),
        ];
        // ...the subscription then delivers the terminal status before that reply lands.
        let mut cache = vec![
            dsp("dsp-pane-c", DispatchStatus::Done),
            dsp("dsp-other", DispatchStatus::Queued),
        ];
        let missing = apply_recent_dispatches(&mut cache, stale_recent, &live);
        assert!(missing.is_empty());
        let launch = cache.iter().find(|d| d.id == "dsp-pane-c").unwrap();
        assert_eq!(launch.status, DispatchStatus::Done);
        let other = cache.iter().find(|d| d.id == "dsp-other").unwrap();
        assert_eq!(
            other.status,
            DispatchStatus::Running,
            "non-terminal entries still refresh"
        );
        // A later turn waiting on a credential does not mark the finished child Blocked.
        p.status = PaneStatus::WaitingCredential;
        assert_eq!(
            child_task_state(&p, true, Some(launch)),
            ChildTaskState::Done
        );
    }

    fn dsp(id: &str, status: DispatchStatus) -> Dispatch {
        Dispatch {
            id: id.into(),
            status,
            ..Default::default()
        }
    }

    #[test]
    fn launch_dispatches_beyond_the_recent_list_cap_are_kept_and_backfilled_by_id() {
        let old = child("pane-old", "ws-1", 2, "pane-p");
        let mut exited = child("pane-gone", "ws-1", 3, "pane-p");
        exited.status = PaneStatus::Completed;
        let mut idle = child("pane-idle", "ws-1", 4, "pane-p");
        idle.spawn.as_mut().unwrap().launch_dispatch_id = None;
        let live = live_launch_dispatch_ids([&old, &exited, &idle]);
        assert_eq!(
            live,
            ["dsp-pane-old"],
            "only live children with a launch task"
        );

        // Restart: empty cache, the 200-item recent list no longer holds the old launch.
        let recent: Vec<Dispatch> = (0..200)
            .map(|i| dsp(&format!("dsp-{i}"), DispatchStatus::Done))
            .collect();
        let mut cache = Vec::new();
        let missing = apply_recent_dispatches(&mut cache, recent.clone(), &live);
        assert_eq!(missing, ["dsp-pane-old"], "missing launch is re-read by id");
        assert_eq!(cache.len(), 200);

        // N-1 daemon ignores the ids and answers with its recent list plus noise: only the
        // requested id is taken.
        let mut answer = vec![dsp("dsp-unrelated", DispatchStatus::Running)];
        answer.push(dsp("dsp-pane-old", DispatchStatus::Done));
        let baseline = launch_backfill_baseline(&cache, &missing);
        backfill_launch_dispatches(&mut cache, answer, &baseline, &live);
        assert_eq!(cache.len(), 201);
        let launch = cache.iter().find(|d| d.id == "dsp-pane-old");
        assert_eq!(
            child_task_state(&old, true, launch),
            ChildTaskState::Done,
            "terminal status survives the restart"
        );

        // Resync: the terminal launch is kept across the reload and not re-read.
        let missing = apply_recent_dispatches(&mut cache, recent.clone(), &live);
        assert!(missing.is_empty());
        assert!(cache.iter().any(|d| d.id == "dsp-pane-old"));

        // A cached terminal status is never rolled back by a late by-id answer.
        let requested = ["dsp-pane-old".to_string()];
        let baseline = launch_backfill_baseline(&cache, &requested);
        backfill_launch_dispatches(
            &mut cache,
            vec![dsp("dsp-pane-old", DispatchStatus::Running)],
            &baseline,
            &live,
        );
        let launch = cache.iter().find(|d| d.id == "dsp-pane-old").unwrap();
        assert_eq!(launch.status, DispatchStatus::Done);

        // New dispatch events cap the cache without evicting the live launch.
        cache.insert(0, dsp("dsp-new", DispatchStatus::Queued));
        trim_dispatch_cache(&mut cache, 200, &live);
        assert_eq!(cache.len(), 200);
        assert!(cache.iter().any(|d| d.id == "dsp-pane-old"));
        assert!(cache.iter().any(|d| d.id == "dsp-new"));
    }

    #[test]
    fn late_by_id_reply_never_overwrites_a_newer_delta_or_revives_a_removed_row() {
        let live = vec![
            "dsp-a".to_string(),
            "dsp-b".to_string(),
            "dsp-c".to_string(),
        ];
        let mut cache = vec![dsp("dsp-a", DispatchStatus::Queued)];
        let requested = live.clone();
        let baseline = launch_backfill_baseline(&cache, &requested);
        // While the read is in flight: `dsp-a` gets a newer non-terminal delta, `dsp-b` arrives
        // by delta, and the child of `dsp-c` exits.
        cache[0].status = DispatchStatus::Running;
        cache[0].last_activity_ms = Some(2);
        cache.insert(0, dsp("dsp-b", DispatchStatus::Sent));
        let live_now = vec!["dsp-a".to_string(), "dsp-b".to_string()];
        backfill_launch_dispatches(
            &mut cache,
            vec![
                dsp("dsp-a", DispatchStatus::Queued),
                dsp("dsp-b", DispatchStatus::Queued),
                dsp("dsp-c", DispatchStatus::Running),
            ],
            &baseline,
            &live_now,
        );
        let status = |id: &str| cache.iter().find(|d| d.id == id).map(|d| d.status);
        assert_eq!(status("dsp-a"), Some(DispatchStatus::Running));
        assert_eq!(status("dsp-b"), Some(DispatchStatus::Sent));
        assert_eq!(status("dsp-c"), None, "removed child is not written back");

        // Nothing changed meanwhile: the reply is applied.
        let baseline = launch_backfill_baseline(&cache, &requested);
        backfill_launch_dispatches(
            &mut cache,
            vec![dsp("dsp-a", DispatchStatus::Done)],
            &baseline,
            &live_now,
        );
        assert_eq!(
            cache.iter().find(|d| d.id == "dsp-a").map(|d| d.status),
            Some(DispatchStatus::Done)
        );
    }

    #[test]
    fn dispatch_reload_backfills_launches_off_the_ui_thread() {
        let src: String = include_str!("../team_chat.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let start = src
            .find("pub(crate)fnrefresh_dispatches_async(")
            .expect("reload exists");
        let body = &src[start..];
        let body = &body[..body.find(".detach();").unwrap()];
        assert!(body.contains("delegation::apply_recent_dispatches("));
        assert!(body.contains("runtime.spawn(asyncmove{client.get_dispatches(missing).await})"));
        assert!(body.contains("ifmissing.is_empty(){return;}"));
        assert!(body.contains("delegation::launch_backfill_baseline(&this.dispatches,&missing)"));
        // The by-id reply lands only for the load that issued it, against the live set of now.
        let backfill = &body[body.find("client.get_dispatches(").unwrap()..];
        let guard = backfill
            .find("if!this.dispatch_load_current(generation){return;}")
            .expect("by-id reply is generation-guarded");
        assert!(
            guard
                < backfill
                    .find("delegation::backfill_launch_dispatches(")
                    .unwrap()
        );
        assert!(backfill.contains("&baseline,&live,"));
        assert!(backfill.contains("delegation::live_launch_dispatch_ids("));
        assert!(!body.contains("block_on("));
        assert!(!body.contains("this.dispatches=list"));
        assert!(!src.contains("self.dispatches.truncate("));
        assert!(src.contains("delegation::trim_dispatch_cache(&mutself.dispatches,200,&keep)"));
    }

    #[test]
    fn blocked_reason_parsing_and_task_title_fallback() {
        assert_eq!(
            parse_blocked_reason("needs_approval"),
            BlockedReason::Approval(None)
        );
        assert_eq!(
            parse_blocked_reason(" waiting_credential "),
            BlockedReason::Credential
        );
        assert_eq!(
            parse_blocked_reason("rate_limited"),
            BlockedReason::Other("rate_limited".into())
        );
        let kid = child("pane-c", "ws-1", 1, "pane-p");
        assert_eq!(child_row_title(&kid, || "zsh".into()), "task pane-c");
        let plain = pane("pane-x", "ws-1", 1);
        assert_eq!(child_row_title(&plain, || "zsh".into()), "zsh");
    }
}
