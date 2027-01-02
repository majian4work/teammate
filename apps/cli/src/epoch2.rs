//! Opt-in Epoch 2 L1 path for CLI waits and `tmate watch` (`docs/design/EPOCH2.md` §9.4).
//!
//! Until the cutover (E2-40) the daemon serves no Epoch 2 endpoint by default; setting
//! [`ENDPOINT_ENV`] to one makes these commands follow typed deltas through
//! `tmate_client::epoch2` instead of the Epoch 1 event stream.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use tmate_client::epoch2::{Applied, CoreMirror, DeltaTail, IpcStream, TailEvent, connect_ipc};
use tmate_protocol::epoch2::frame::Layer;
use tmate_protocol::epoch2::hello::Offer;
use tmate_protocol::epoch2::l1::{self, subscription_event::Event};

use crate::{ChildWaitRow, child_wait_rows, children_wait_ready};

/// Endpoint (Unix socket path or Windows pipe name) of an Epoch 2 L1 listener.
pub(crate) const ENDPOINT_ENV: &str = "TMATE_EPOCH2_IPC";

pub(crate) fn endpoint() -> Option<String> {
    std::env::var(ENDPOINT_ENV)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn offer() -> Offer {
    Offer::first(env!("CARGO_PKG_VERSION"), &[Layer::L1])
}

async fn tail(endpoint: &str) -> anyhow::Result<DeltaTail<IpcStream>> {
    let client = connect_ipc(endpoint, offer())
        .await
        .map_err(|e| anyhow::anyhow!("Epoch 2 endpoint {endpoint}: {e}"))?;
    Ok(DeltaTail::start(client).await?)
}

/// `tmate watch`: prints the snapshot summary, then one line per delta until `limit`
/// deltas or `timeout_s` seconds.
pub(crate) async fn watch(
    endpoint: &str,
    json: bool,
    limit: Option<usize>,
    timeout_s: Option<u64>,
) -> anyhow::Result<()> {
    let mut tail = tail(endpoint).await?;
    let cursor = tail.cursor().cloned();
    let m = tail.mirror();
    let (instance_id, revision) =
        cursor.map_or((String::new(), 0), |c| (c.instance_id, c.revision));
    if json {
        println!(
            "{}",
            serde_json::json!({
                "kind": "snapshot",
                "instance_id": instance_id,
                "revision": revision,
                "servers": m.servers.len(),
                "workspaces": m.workspaces.len(),
                "panes": m.panes.len(),
                "teams": m.teams.len(),
                "pending_approvals": m.approvals.len(),
            })
        );
    } else {
        println!(
            "snapshot r{revision} ({instance_id}): {} servers, {} workspaces, {} panes, {} teams, {} pending approvals",
            m.servers.len(),
            m.workspaces.len(),
            m.panes.len(),
            m.teams.len(),
            m.approvals.len()
        );
    }
    let deadline = timeout_s.map(|s| tokio::time::Instant::now() + Duration::from_secs(s));
    let mut printed = 0usize;
    while limit.is_none_or(|l| printed < l) {
        let next = match deadline {
            Some(d) => match tokio::time::timeout_at(d, tail.next()).await {
                Ok(next) => next?,
                Err(_) => break,
            },
            None => tail.next().await?,
        };
        println!("{}", format_tail_event(&next, json));
        printed += 1;
    }
    Ok(())
}

fn format_tail_event(event: &TailEvent, json: bool) -> String {
    let (revision, kind, id, applied) = match event {
        TailEvent::Delta {
            revision,
            event,
            applied,
        } => {
            let (kind, id) = describe(event);
            let applied = match applied {
                Applied::Core => "core",
                Applied::NonCore => "non_core",
                Applied::Signal => "signal",
                Applied::Ignored => "ignored",
            };
            (Some(*revision), kind.to_owned(), id, Some(applied))
        }
        TailEvent::Skipped { revision } => (Some(*revision), "unknown".into(), String::new(), None),
        TailEvent::Resynced(reason) => (None, "resynced".into(), resync_reason(*reason), None),
    };
    if json {
        let mut v = serde_json::json!({ "kind": kind, "id": id });
        if let Some(r) = revision {
            v["revision"] = r.into();
        }
        if let Some(a) = applied {
            v["applied"] = a.into();
        }
        v.to_string()
    } else {
        match revision {
            Some(r) => format!("r{r} {kind} {id}").trim_end().to_owned(),
            None => format!("{kind} {id}"),
        }
    }
}

fn resync_reason(reason: l1::ResyncReason) -> String {
    use l1::ResyncReason as R;
    match reason {
        R::RESYNC_REASON_DAEMON_RESTARTED => "daemon_restarted",
        R::RESYNC_REASON_REVISION_AHEAD_OF_DAEMON => "revision_ahead_of_daemon",
        R::RESYNC_REASON_REVISION_EVICTED_FROM_BUFFER => "revision_evicted_from_buffer",
        R::RESYNC_REASON_REVISION_GAP_DETECTED => "revision_gap_detected",
        R::RESYNC_REASON_EVENT_STREAM_LAGGED => "event_stream_lagged",
        _ => "unspecified",
    }
    .to_owned()
}

/// Delta kind and the stable ID it is keyed by.
fn describe(event: &Event) -> (&'static str, String) {
    match event {
        Event::ServerUpserted(s) => ("server_upserted", s.node_id.clone()),
        Event::ServerRemoved(s) => ("server_removed", s.node_id.clone()),
        Event::WorkspaceUpserted(w) => ("workspace_upserted", w.workspace_id.clone()),
        Event::WorkspaceRemoved(w) => ("workspace_removed", w.workspace_id.clone()),
        Event::PaneUpserted(p) => ("pane_upserted", p.pane_id.clone()),
        Event::PaneRemoved(p) => ("pane_removed", p.pane_id.clone()),
        Event::TeamUpserted(t) => ("team_upserted", t.team_id.clone()),
        Event::TeamRemoved(t) => ("team_removed", t.team_id.clone()),
        Event::TeamMessageAppended(m) => ("team_message_appended", m.message_id.clone()),
        Event::ResyncRequired(_) => ("resync_required", String::new()),
        Event::ApprovalUpserted(a) => ("approval_upserted", a.approval_id.clone()),
        Event::ApprovalResolved(a) => ("approval_resolved", a.approval_id.clone()),
        Event::DaemonStatusUpserted(d) => ("daemon_status_upserted", d.node_id.clone()),
        Event::IncompatiblePeersUpserted(_) => ("incompatible_peers_upserted", String::new()),
        Event::TeamReportUpserted(r) => (
            "team_report_upserted",
            format!("{}/{}", r.message_id, r.recipient_pane_id),
        ),
        Event::DispatchUpserted(d) => ("dispatch_upserted", d.dispatch_id.clone()),
        Event::TodoUpserted(t) => ("todo_upserted", t.todo_id.clone()),
        Event::TodoRemoved(t) => ("todo_removed", t.todo_id.clone()),
        Event::Invalidated(_) => ("invalidated", String::new()),
        Event::WorkspaceFilesChanged(w) => ("workspace_files_changed", w.workspace_id.clone()),
        Event::UpdateChecked(_) => ("update_checked", String::new()),
        Event::UpgradeProgress(_) => ("upgrade_progress", String::new()),
        Event::PaneIdleWakeup(p) => ("pane_idle_wakeup", p.pane_id.clone()),
        Event::TeamHopGuardBlocked(t) => ("team_hop_guard_blocked", t.team_id.clone()),
        Event::ServerBootstrapProgress(b) => {
            ("server_bootstrap_progress", b.correlation_id.clone())
        }
    }
}

/// `tmate wait --children` on typed deltas: children come from the core mirror (pane
/// deltas), their launch tasks from dispatch deltas. Dispatches are not core state, so
/// the ones that existed before the wait (or across a Resync) are loaded once through
/// `client`; nothing is re-listed per event.
pub(crate) async fn wait_for_children(
    client: &tmate_client::TmateClient,
    endpoint: &str,
    parent: &str,
    all: bool,
    timeout: Option<u32>,
) -> anyhow::Result<(bool, Vec<ChildWaitRow>)> {
    let secs = timeout.unwrap_or(60).clamp(1, 600);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(secs));
    let mut tail = tail(endpoint).await?;
    let mut wait = ChildWait::new(parent);
    loop {
        let missing = wait.missing_dispatches(tail.mirror());
        if !missing.is_empty() {
            let loaded = client.get_dispatches(missing.clone()).await?;
            wait.loaded(missing, loaded);
        }
        let rows = wait.rows(tail.mirror());
        if let Some(ready) = children_wait_ready(all, &rows) {
            return Ok((false, ready));
        }
        let next = match tokio::time::timeout_at(deadline, tail.next()).await {
            Ok(next) => next?,
            Err(_) => return Ok((true, rows)),
        };
        wait.apply(&next);
    }
}

/// Dispatch state a children wait keeps beside the core mirror.
struct ChildWait {
    parent: String,
    dispatches: BTreeMap<String, tmate_domain::Dispatch>,
    /// Launch dispatch ids already loaded or known from a delta since the last Resync.
    known: BTreeSet<String>,
}

impl ChildWait {
    fn new(parent: &str) -> Self {
        Self {
            parent: parent.to_owned(),
            dispatches: BTreeMap::new(),
            known: BTreeSet::new(),
        }
    }

    fn children<'a>(&self, mirror: &'a CoreMirror) -> impl Iterator<Item = &'a l1::Pane> {
        let parent = self.parent.clone();
        mirror.panes.values().filter(move |p| {
            p.spawn
                .as_option()
                .is_some_and(|s| s.parent_pane_id == parent)
        })
    }

    /// Launch dispatches of current children not loaded yet.
    fn missing_dispatches(&self, mirror: &CoreMirror) -> Vec<String> {
        self.children(mirror)
            .filter_map(|p| p.spawn.as_option()?.launch_dispatch_id.clone())
            .filter(|id| !self.known.contains(id))
            .collect()
    }

    /// Records a load of `ids`. A record already replaced by a delta is kept: the delta is
    /// at least as new as anything the load could return.
    fn loaded(&mut self, ids: Vec<String>, loaded: Vec<tmate_domain::Dispatch>) {
        for d in loaded {
            if !self.known.contains(&d.id) {
                self.dispatches.insert(d.id.clone(), d);
            }
        }
        self.known.extend(ids);
    }

    fn apply(&mut self, event: &TailEvent) {
        match event {
            TailEvent::Delta {
                event: Event::DispatchUpserted(d),
                ..
            } => {
                self.known.insert(d.dispatch_id.clone());
                self.dispatches
                    .insert(d.dispatch_id.clone(), dispatch_from_proto(d));
            }
            // Dispatch deltas may have been lost: load them again.
            TailEvent::Resynced(_) => self.known.clear(),
            _ => {}
        }
    }

    fn rows(&self, mirror: &CoreMirror) -> Vec<ChildWaitRow> {
        let panes: Vec<tmate_domain::PaneRecord> =
            self.children(mirror).map(pane_from_proto).collect();
        let dispatches: Vec<tmate_domain::Dispatch> = self.dispatches.values().cloned().collect();
        child_wait_rows(&self.parent, &panes, &dispatches)
    }
}

/// The fields of a pane a children wait reads.
fn pane_from_proto(p: &l1::Pane) -> tmate_domain::PaneRecord {
    use l1::PaneStatus as P;
    use tmate_domain::PaneStatus as D;
    let status = match p.status.as_known() {
        Some(P::PANE_STATUS_STARTING) => D::Starting,
        Some(P::PANE_STATUS_IDLE) => D::Idle,
        Some(P::PANE_STATUS_NEEDS_APPROVAL) => D::NeedsApproval,
        Some(P::PANE_STATUS_WAITING_CREDENTIAL) => D::WaitingCredential,
        Some(P::PANE_STATUS_COMPLETED) => D::Completed,
        Some(P::PANE_STATUS_FAILED) => D::Failed,
        Some(P::PANE_STATUS_UNKNOWN_OFFLINE) => D::UnknownOffline,
        // Running, or a status this client does not know: still live.
        _ => D::Running,
    };
    tmate_domain::PaneRecord {
        id: p.pane_id.clone(),
        status,
        active_tool: p.active_tool.clone(),
        spawn: p.spawn.as_option().map(|s| {
            Box::new(tmate_domain::PaneSpawn {
                parent_pane_id: s.parent_pane_id.clone(),
                parent_node_id: s.parent_node_id.clone(),
                launch_dispatch_id: s.launch_dispatch_id.clone(),
                task_title: s.launch_dispatch_title.clone(),
                close_when_done: s.close_when_done,
                depth: u8::try_from(s.depth).unwrap_or(u8::MAX),
                ..Default::default()
            })
        }),
        ..Default::default()
    }
}

/// The fields of a dispatch a children wait reads.
fn dispatch_from_proto(d: &l1::Dispatch) -> tmate_domain::Dispatch {
    use l1::DispatchStatus as P;
    use tmate_domain::DispatchStatus as D;
    let status = match d.status.as_known() {
        Some(P::DISPATCH_STATUS_SENT) => D::Sent,
        Some(P::DISPATCH_STATUS_RUNNING) => D::Running,
        Some(P::DISPATCH_STATUS_UNDELIVERED) => D::Undelivered,
        Some(P::DISPATCH_STATUS_DONE) => D::Done,
        Some(P::DISPATCH_STATUS_FAILED) => D::Failed,
        Some(P::DISPATCH_STATUS_CANCELLED) => D::Cancelled,
        _ => D::Queued,
    };
    tmate_domain::Dispatch {
        id: d.dispatch_id.clone(),
        status,
        output_excerpt: d.output_excerpt.clone(),
        blocked_reason: d.blocked_reason.clone(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_lines_carry_revision_kind_and_stable_id() {
        let event = TailEvent::Delta {
            revision: 7,
            event: Event::PaneRemoved(Box::new(l1::PaneRemoved {
                pane_id: "pane-a".into(),
                ..Default::default()
            })),
            applied: Applied::Core,
        };
        assert_eq!(format_tail_event(&event, false), "r7 pane_removed pane-a");
        let v: serde_json::Value = serde_json::from_str(&format_tail_event(&event, true)).unwrap();
        assert_eq!(v["revision"], 7);
        assert_eq!(v["kind"], "pane_removed");
        assert_eq!(v["id"], "pane-a");
        assert_eq!(v["applied"], "core");
        let resync = TailEvent::Resynced(l1::ResyncReason::RESYNC_REASON_EVENT_STREAM_LAGGED);
        assert_eq!(
            format_tail_event(&resync, false),
            "resynced event_stream_lagged"
        );
    }

    #[test]
    fn a_load_never_overwrites_a_newer_dispatch_delta_and_resync_reloads() {
        let mut wait = ChildWait::new("pane-p");
        wait.apply(&TailEvent::Delta {
            revision: 3,
            event: Event::DispatchUpserted(Box::new(l1::Dispatch {
                dispatch_id: "dsp-a".into(),
                status: l1::DispatchStatus::DISPATCH_STATUS_DONE.into(),
                ..Default::default()
            })),
            applied: Applied::NonCore,
        });
        wait.loaded(
            vec!["dsp-a".into()],
            vec![tmate_domain::Dispatch {
                id: "dsp-a".into(),
                status: tmate_domain::DispatchStatus::Running,
                ..Default::default()
            }],
        );
        assert_eq!(
            wait.dispatches["dsp-a"].status,
            tmate_domain::DispatchStatus::Done
        );
        wait.apply(&TailEvent::Resynced(
            l1::ResyncReason::RESYNC_REASON_DAEMON_RESTARTED,
        ));
        assert!(
            wait.known.is_empty(),
            "a Resync reloads every launch dispatch"
        );
        wait.loaded(
            vec!["dsp-a".into()],
            vec![tmate_domain::Dispatch {
                id: "dsp-a".into(),
                status: tmate_domain::DispatchStatus::Failed,
                ..Default::default()
            }],
        );
        assert_eq!(
            wait.dispatches["dsp-a"].status,
            tmate_domain::DispatchStatus::Failed
        );
    }
}
