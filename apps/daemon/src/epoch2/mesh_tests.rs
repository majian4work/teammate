//! E2-21 (§9.2 item 6): records replicated over Mesh reach Epoch 2 clients as the same
//! per-entity deltas as local commits. A remote owner's changes are fed to a mirror daemon
//! through its real inbound L3 apply path; the mirror's client must converge on each change
//! with one delta per changed entity, never a Resync and never a full re-projection.

use std::sync::Arc;

use tmate_domain::{
    APPROVAL_KIND_TEAM_DECISION, ApprovalItem, ApprovalStatus, Dispatch, DispatchStatus,
    PaneStatus, ServerRecord, ServerSource, ServerStatus,
};
use tmate_protocol::epoch2::l1::subscription_event::Event;
use tmate_protocol::{
    ClientRequest, ClientResponse, IncompatiblePeerInfo, MeshFrame, epoch2::l1::ApprovalStatus as P,
};

use super::publisher_tests::{Probe, call, engine, entity_deltas, local_pane, scan_workspace};
use crate::TmatedEngine;
use crate::handlers::lifecycle::RetireReason;

const OWNER_SLUG: &str = "owner-a";

/// An owner and a mirror that trusts it as a paired, compatible Mesh peer.
async fn paired() -> (
    Arc<TmatedEngine>,
    Arc<TmatedEngine>,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let (owner, owner_dir) = engine("e221-owner").await;
    let (mirror, mirror_dir) = engine("e221-mirror").await;
    mirror
        .store
        .upsert_server(&ServerRecord {
            id: OWNER_SLUG.into(),
            node_id: Some(owner.node_id.clone()),
            server_slug: Some(OWNER_SLUG.into()),
            server_slug_claimed: true,
            display_name: OWNER_SLUG.into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some("127.0.0.1:9".into()),
            daemon_version: Some(crate::DAEMON_VERSION.into()),
            ..Default::default()
        })
        .unwrap();
    mirror.mesh.mark_peer_compatible(&owner.node_id);
    (owner, mirror, owner_dir, mirror_dir)
}

/// Sends every causal event the mirror lacks as one authenticated inbound `SyncBatch`.
async fn replicate(owner: &TmatedEngine, mirror: &TmatedEngine) -> usize {
    let vv = mirror.store.version_vector().unwrap();
    let events = owner.store.events_missing_for(&vv).unwrap();
    let n = events.len();
    if n > 0 {
        let reply = mirror
            .handle_mesh_frame(MeshFrame::SyncBatch { events }, Some(&owner.node_id))
            .await;
        assert!(
            !matches!(
                reply,
                MeshFrame::Reject { .. } | MeshFrame::Unsupported { .. }
            ),
            "{reply:?}"
        );
    }
    n
}

/// Resends the owner's whole log: every event is already stored.
async fn replay_all(owner: &TmatedEngine, mirror: &TmatedEngine) {
    let events = owner.store.events_missing_for(&Default::default()).unwrap();
    assert!(!events.is_empty());
    mirror
        .handle_mesh_frame(MeshFrame::SyncBatch { events }, Some(&owner.node_id))
        .await;
}

fn count(events: &[&Event], pred: impl Fn(&Event) -> bool) -> usize {
    events.iter().filter(|e| pred(e)).count()
}

fn expect_one(events: &[Event], what: &str, pred: impl Fn(&Event) -> bool) {
    let entity = entity_deltas(events);
    assert_eq!(count(&entity, pred), 1, "{what}: {events:?}");
}

#[tokio::test]
async fn remote_owner_changes_converge_as_per_entity_deltas() {
    let (owner, mirror, owner_dir, _mirror_dir) = paired().await;
    let mut probe = Probe::attach(&mirror).await;
    assert!(probe.drain().await.is_empty());
    let full = mirror.epoch2.reprojections();
    let revision = mirror.epoch2.hub().current_revision();

    // The owner creates one entity of each replicated kind.
    let root = owner_dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ws = scan_workspace(&owner, &root).await;
    let mut pane = local_pane("pane-remote", &ws);
    pane.extra
        .insert("future_l3_field".into(), serde_json::json!("kept"));
    owner.persist_local_pane_locked(&pane).unwrap();
    let team = match call(
        &owner,
        ClientRequest::CreateTeam {
            name: "remote-team".into(),
            description: String::new(),
            members: vec![],
        },
    )
    .await
    {
        ClientResponse::Team(t) => t.id,
        other => panic!("{other:?}"),
    };
    let todo = match call(
        &owner,
        ClientRequest::CreateTodo {
            title: "remote todo".into(),
            priority: None,
            note: None,
            assignee_pane_id: None,
            assignee_label: None,
            workspace_id: Some(ws.clone()),
            team_id: None,
        },
    )
    .await
    {
        ClientResponse::Todo(t) => t.id,
        other => panic!("{other:?}"),
    };
    let approval = ApprovalItem {
        id: "apr-remote-e221".into(),
        server_id: owner.node_id.clone(),
        kind: APPROVAL_KIND_TEAM_DECISION.into(),
        pane_id: Some(pane.id.clone()),
        summary: "ship it?".into(),
        status: ApprovalStatus::Pending,
        version: 1,
        created_at: chrono::Utc::now(),
        ..Default::default()
    };
    owner
        .store
        .insert_approval_and_record(&owner.node_id, &approval)
        .unwrap();
    let resp = call(
        &owner,
        ClientRequest::SendTeamMessage {
            team_id: team.clone(),
            body: "hello from the owner".into(),
            mentions: vec![],
            author: None,
            reply_to_message_id: None,
            hop_depth: 0,
            intent: None,
            reply_to_dispatch_id: None,
        },
    )
    .await;
    assert!(!matches!(resp, ClientResponse::Error { .. }), "{resp:?}");

    assert!(replicate(&owner, &mirror).await > 0);
    let events = probe.drain().await;
    expect_one(&events, "workspace", |e| {
        matches!(e, Event::WorkspaceUpserted(w)
            if w.workspace_id == ws && w.owner_node_id == owner.node_id)
    });
    expect_one(
        &events,
        "pane",
        |e| matches!(e, Event::PaneUpserted(p) if p.pane_id == pane.id),
    );
    expect_one(
        &events,
        "team",
        |e| matches!(e, Event::TeamUpserted(t) if t.team_id == team),
    );
    expect_one(
        &events,
        "todo",
        |e| matches!(e, Event::TodoUpserted(t) if t.todo_id == todo),
    );
    expect_one(
        &events,
        "approval",
        |e| matches!(e, Event::ApprovalUpserted(a) if a.approval_id == approval.id),
    );
    expect_one(
        &events,
        "message",
        |e| matches!(e, Event::TeamMessageAppended(m) if m.body == "hello from the owner"),
    );
    assert!(
        !entity_deltas(&events).iter().any(|e| matches!(
            e,
            Event::WorkspaceRemoved(_)
                | Event::PaneRemoved(_)
                | Event::TeamRemoved(_)
                | Event::ServerRemoved(_)
        )),
        "{events:?}"
    );
    assert_eq!(probe.mirror, probe.owner());
    assert_eq!(probe.mirror.workspaces[&ws].name, "repo");
    // Unknown L3 fields survive the mirror's read/modify/write.
    let stored = mirror.store.get_pane(&pane.id).unwrap().expect("mirrored");
    assert_eq!(stored.extra["future_l3_field"], "kept");

    // Each later owner change publishes exactly its own delta.
    call(
        &owner,
        ClientRequest::RenameWorkspace {
            workspace_id: ws.clone(),
            name: Some("renamed".into()),
        },
    )
    .await;
    replicate(&owner, &mirror).await;
    let events = probe.drain().await;
    match entity_deltas(&events).as_slice() {
        [Event::WorkspaceUpserted(w)] => assert_eq!(w.name, "renamed"),
        other => panic!("expected one workspace upsert, got {other:?}"),
    }

    let resolved = owner
        .store
        .resolve_approval_and_record(&owner.node_id, &approval.id, true, 1, |_| true)
        .unwrap();
    assert!(
        !format!("{resolved:?}").contains("Conflict"),
        "{resolved:?}"
    );
    call(&owner, ClientRequest::DeleteTodo { id: todo.clone() }).await;
    replicate(&owner, &mirror).await;
    let events = probe.drain().await;
    let entity = entity_deltas(&events);
    assert_eq!(entity.len(), 2, "{events:?}");
    assert_eq!(
        count(&entity, |e| matches!(e, Event::ApprovalResolved(a)
            if a.approval_id == approval.id
                && a.status.as_known() == Some(P::APPROVAL_STATUS_APPROVED))),
        1,
        "{events:?}"
    );
    assert_eq!(
        count(
            &entity,
            |e| matches!(e, Event::TodoRemoved(t) if t.todo_id == todo)
        ),
        1,
        "{events:?}"
    );

    // The owner retires its last pane (pane and workspace tombstones) and deletes the Team.
    let mut exited = pane.clone();
    exited.status = PaneStatus::Completed;
    owner.persist_local_pane_locked(&exited).unwrap();
    assert!(
        owner
            .retire_local_pane(&pane.id, RetireReason::Exited, None)
            .is_some()
    );
    call(
        &owner,
        ClientRequest::DeleteTeam {
            team_id: team.clone(),
        },
    )
    .await;
    replicate(&owner, &mirror).await;
    let events = probe.drain().await;
    let entity = entity_deltas(&events);
    for (what, n) in [
        (
            "pane removed",
            count(
                &entity,
                |e| matches!(e, Event::PaneRemoved(p) if p.pane_id == pane.id),
            ),
        ),
        (
            "workspace removed",
            count(
                &entity,
                |e| matches!(e, Event::WorkspaceRemoved(w) if w.workspace_id == ws),
            ),
        ),
        (
            "team removed",
            count(
                &entity,
                |e| matches!(e, Event::TeamRemoved(t) if t.team_id == team),
            ),
        ),
    ] {
        assert_eq!(n, 1, "{what}: {events:?}");
    }
    assert!(!probe.mirror.panes.contains_key(&pane.id));
    assert!(!probe.mirror.workspaces.contains_key(&ws));
    assert_eq!(probe.mirror, probe.owner());

    // A dispatch the mirror sent to the owner: the owner's inbound status update.
    let dispatch = Dispatch {
        id: "dispatch-remote".into(),
        message_id: "message-remote".into(),
        resolved_server_id: OWNER_SLUG.into(),
        payload: "run it".into(),
        ..Default::default()
    };
    mirror.store.upsert_dispatch(&dispatch, None).unwrap();
    assert_eq!(
        entity_deltas(&probe.drain().await).len(),
        1,
        "local dispatch row"
    );
    let mut update = dispatch.clone();
    update.status = DispatchStatus::Running;
    update
        .extra
        .insert("future_l3_field".into(), serde_json::json!(1));
    mirror
        .handle_mesh_frame(
            MeshFrame::DispatchUpdated {
                dispatch: Box::new(update),
            },
            Some(&owner.node_id),
        )
        .await;
    let events = probe.drain().await;
    match entity_deltas(&events).as_slice() {
        [Event::DispatchUpserted(d)] => assert_eq!(d.dispatch_id, dispatch.id),
        other => panic!("expected one dispatch upsert, got {other:?}"),
    }
    assert_eq!(
        mirror
            .store
            .get_dispatch(&dispatch.id)
            .unwrap()
            .unwrap()
            .status,
        DispatchStatus::Running
    );

    // A redelivered log and a sync with nothing new publish nothing.
    replay_all(&owner, &mirror).await;
    mirror.emit_event("mesh.synced", "mesh", "idle sync", serde_json::json!({}));
    assert!(probe.drain().await.is_empty());

    // No Resync (the probe fails on one) and no full re-projection on the Mesh path.
    assert_eq!(mirror.epoch2.reprojections(), full);
    assert!(mirror.epoch2.hub().current_revision() > revision);
}

#[tokio::test]
async fn mesh_peer_incompatibility_hides_and_restores_its_entities() {
    let (owner, mirror, owner_dir, _mirror_dir) = paired().await;
    let root = owner_dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ws = scan_workspace(&owner, &root).await;
    owner
        .persist_local_pane_locked(&local_pane("pane-iso", &ws))
        .unwrap();
    replicate(&owner, &mirror).await;
    let mut probe = Probe::attach(&mirror).await;
    assert!(probe.mirror.workspaces.contains_key(&ws));
    assert!(probe.mirror.panes.contains_key("pane-iso"));

    // Mesh learns in memory that the owner is incompatible: nothing is written.
    mirror.mesh.record_incompatible_peer(IncompatiblePeerInfo {
        node_id: owner.node_id.clone(),
        server_id: OWNER_SLUG.into(),
        display_name: OWNER_SLUG.into(),
        reason: "protocol".into(),
        ..Default::default()
    });
    mirror.emit_event(
        "mesh.synced",
        "mesh",
        "peer incompatible",
        serde_json::json!({}),
    );
    let events = probe.drain().await;
    let entity = entity_deltas(&events);
    assert_eq!(
        count(
            &entity,
            |e| matches!(e, Event::WorkspaceRemoved(w) if w.workspace_id == ws)
        ),
        1,
        "{events:?}"
    );
    assert_eq!(
        count(
            &entity,
            |e| matches!(e, Event::PaneRemoved(p) if p.pane_id == "pane-iso")
        ),
        1,
        "{events:?}"
    );
    assert_eq!(
        count(
            &entity,
            |e| matches!(e, Event::IncompatiblePeersUpserted(s) if s.peers.len() == 1)
        ),
        1,
        "{events:?}"
    );
    assert_eq!(probe.mirror, probe.owner());

    assert!(mirror.mesh.forget_incompatible_peer(&owner.node_id));
    mirror.emit_event(
        "mesh.synced",
        "mesh",
        "peer compatible",
        serde_json::json!({}),
    );
    let events = probe.drain().await;
    let entity = entity_deltas(&events);
    assert_eq!(
        count(
            &entity,
            |e| matches!(e, Event::WorkspaceUpserted(w) if w.workspace_id == ws)
        ),
        1,
        "{events:?}"
    );
    assert_eq!(
        count(
            &entity,
            |e| matches!(e, Event::PaneUpserted(p) if p.pane_id == "pane-iso")
        ),
        1,
        "{events:?}"
    );
    assert!(probe.mirror.panes.contains_key("pane-iso"));
    assert_eq!(probe.mirror, probe.owner());
}
