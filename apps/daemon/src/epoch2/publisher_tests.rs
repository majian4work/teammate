//! §9.5 acceptance tests of the publisher against a real `TmatedEngine`: committed writes on
//! real daemon paths reach an Epoch 2 client as exactly one delta each.

use std::sync::Arc;
use std::time::Duration;

use tmate_client::epoch2::{CoreMirror, L1Client, StreamEvent};
use tmate_domain::{ApprovalItem, ApprovalStatus, PaneRecord, PaneStatus};
use tmate_protocol::epoch2::frame::Layer;
use tmate_protocol::epoch2::hello::Offer;
use tmate_protocol::epoch2::l1::{SubscriptionEvent, subscription_event::Event};
use tmate_protocol::{ClientEnvelope, ClientRequest, ClientResponse, PROTOCOL_VERSION};
use tokio::io::DuplexStream;

use super::l1_server::{CoreSnapshotSource, L1ServerIdentity, serve_l1_connection};
use crate::{DaemonConfig, TmatedEngine, new_id};

pub(super) async fn engine(tag: &str) -> (Arc<TmatedEngine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = DaemonConfig {
        data_dir: dir.path().join("data"),
        config_dir: dir.path().join("cfg"),
        ipc_endpoint: {
            #[cfg(windows)]
            {
                format!(r"\\.\pipe\tmate-e2pub-{tag}-{}", new_id("pipe"))
            }
            #[cfg(unix)]
            {
                dir.path()
                    .join(format!("tmate-e2pub-{tag}.sock"))
                    .to_string_lossy()
                    .to_string()
            }
        },
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        sandbox_mode: true,
        node_name: Some(format!("test-{tag}")),
        runner_binary: None,
        repo_root_hint: None,
    };
    let eng = TmatedEngine::initialize(cfg).await.expect("init daemon");
    (eng, dir)
}

pub(super) async fn call(engine: &TmatedEngine, request: ClientRequest) -> ClientResponse {
    engine
        .handle_request(ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: new_id("req"),
            idempotency_key: None,
            request,
        })
        .await
}

fn offer() -> Offer {
    Offer::first("0.5.0", &[Layer::L1])
}

/// An Epoch 2 client following the engine's stream from a snapshot.
pub(super) struct Probe {
    engine: Arc<TmatedEngine>,
    client: L1Client<DuplexStream>,
    pub(super) mirror: CoreMirror,
}

/// A client connected to the engine's Epoch 2 L1 server.
async fn connect(engine: &Arc<TmatedEngine>) -> L1Client<DuplexStream> {
    let (client_end, server_end) = tokio::io::duplex(1 << 20);
    let hub = engine.epoch2.hub();
    let source: Arc<dyn CoreSnapshotSource> = engine.clone();
    let identity = L1ServerIdentity::new(1, engine.node_id.clone(), offer());
    tokio::spawn(async move {
        let _ = serve_l1_connection(server_end, hub, source, &identity).await;
    });
    L1Client::connect(client_end, offer())
        .await
        .expect("connect")
}

impl Probe {
    pub(super) async fn attach(engine: &Arc<TmatedEngine>) -> Self {
        let mut client = connect(engine).await;
        let snapshot = client.get_core_snapshot().await.expect("snapshot");
        client
            .subscribe(Some(&snapshot.cursor))
            .await
            .expect("subscribe");
        Self {
            engine: engine.clone(),
            client,
            mirror: CoreMirror::from_snapshot(&snapshot.snapshot),
        }
    }

    /// Publishes everything committed so far and returns the deltas it produced.
    pub(super) async fn drain(&mut self) -> Vec<Event> {
        self.engine.epoch2.flush(&self.engine);
        let target = self.engine.epoch2.hub().current_revision();
        let mut events = Vec::new();
        while self.client.cursor().expect("subscribed").revision < target {
            let next = tokio::time::timeout(Duration::from_secs(5), self.client.next_event())
                .await
                .expect("delta in time")
                .expect("stream");
            match next {
                StreamEvent::Delta { event, .. } => {
                    self.mirror.apply(&event);
                    events.push(event);
                }
                StreamEvent::Skipped { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        events
    }

    /// The owner's state as a fresh snapshot would show it.
    pub(super) fn owner(&self) -> CoreMirror {
        CoreMirror::from_snapshot(&self.engine.epoch2.snapshot(&self.engine).snapshot)
    }
}

/// Deltas other than the daemon status, which a core change may legitimately move too.
pub(super) fn entity_deltas(events: &[Event]) -> Vec<&Event> {
    events
        .iter()
        .filter(|e| !matches!(e, Event::DaemonStatusUpserted(_)))
        .collect()
}

pub(super) fn local_pane(id: &str, workspace_id: &str) -> PaneRecord {
    PaneRecord {
        id: id.into(),
        title: "shell".into(),
        server_id: "local".into(),
        workspace_id: workspace_id.into(),
        workspace_name: "repo".into(),
        workspace_num: 1,
        tab_num: 1,
        pane_num: 1,
        runtime: tmate_domain::RuntimeKind::LoginShell,
        status: PaneStatus::Running,
        working_dir: "/tmp".into(),
        ..Default::default()
    }
}

pub(super) async fn scan_workspace(engine: &TmatedEngine, root: &std::path::Path) -> String {
    let resp = call(
        engine,
        ClientRequest::ScanWorkspace {
            server_id: "local".into(),
            root_path: root.to_string_lossy().into_owned(),
            name: Some("repo".into()),
        },
    )
    .await;
    assert!(!matches!(resp, ClientResponse::Error { .. }), "{resp:?}");
    engine
        .store
        .list_workspaces()
        .unwrap()
        .into_iter()
        .find(|w| w.root_path == root.to_string_lossy())
        .expect("scanned workspace")
        .id
}

#[tokio::test]
async fn idle_publisher_publishes_nothing_until_a_snapshot() {
    let (engine, _dir) = engine("idle").await;
    call(
        &engine,
        ClientRequest::CreateTeam {
            name: "alpha".into(),
            description: String::new(),
            members: vec![],
        },
    )
    .await;
    engine.epoch2.flush(&engine);
    assert!(!engine.epoch2.is_active());
    assert_eq!(engine.epoch2.hub().current_revision(), 0);
}

#[tokio::test]
async fn each_core_commit_publishes_exactly_one_delta() {
    let (engine, dir) = engine("core").await;
    let mut probe = Probe::attach(&engine).await;
    assert!(probe.drain().await.is_empty(), "no change, no delta");

    // Workspace create, rename, failed rename.
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ws = scan_workspace(&engine, &root).await;
    let events = probe.drain().await;
    let upserts: Vec<_> = entity_deltas(&events)
        .into_iter()
        .filter(|e| matches!(e, Event::WorkspaceUpserted(w) if w.workspace_id == ws))
        .collect();
    assert_eq!(upserts.len(), 1, "{events:?}");

    call(
        &engine,
        ClientRequest::RenameWorkspace {
            workspace_id: ws.clone(),
            name: Some("renamed".into()),
        },
    )
    .await;
    let events = probe.drain().await;
    match entity_deltas(&events).as_slice() {
        [Event::WorkspaceUpserted(w)] => assert_eq!(w.name, "renamed"),
        other => panic!("expected one workspace upsert, got {other:?}"),
    }
    let resp = call(
        &engine,
        ClientRequest::RenameWorkspace {
            workspace_id: "ws-missing".into(),
            name: Some("x".into()),
        },
    )
    .await;
    assert!(matches!(resp, ClientResponse::Error { .. }), "{resp:?}");
    assert!(probe.drain().await.is_empty(), "failed write, no delta");

    // Pane: written on the owner path that announces nothing through `emit_event`.
    engine
        .persist_local_pane_locked(&local_pane("pane-a", &ws))
        .unwrap();
    let events = probe.drain().await;
    assert!(
        entity_deltas(&events)
            .iter()
            .filter(|e| matches!(e, Event::PaneUpserted(p) if p.pane_id == "pane-a"))
            .count()
            == 1,
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::DaemonStatusUpserted(s) if s.active_panes == 1)),
        "status follows the live pane count: {events:?}"
    );
    let _ = engine.update_local_pane("pane-a", |p| {
        p.unread_completed = true;
        true
    });
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::PaneUpserted(p)] if p.unread_completed),
        "{events:?}"
    );
    call(
        &engine,
        ClientRequest::MarkPaneRead {
            pane_id: "pane-a".into(),
        },
    )
    .await;
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::PaneUpserted(p)] if !p.unread_completed),
        "{events:?}"
    );
    assert!(!probe.mirror.panes["pane-a"].unread_completed);
    engine.store.delete_pane("pane-a").unwrap();
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::PaneRemoved(p)] if p.pane_id == "pane-a"),
        "{events:?}"
    );

    // Team create, update, delete.
    call(
        &engine,
        ClientRequest::CreateTeam {
            name: "alpha".into(),
            description: String::new(),
            members: vec![],
        },
    )
    .await;
    let events = probe.drain().await;
    let team = match entity_deltas(&events).as_slice() {
        [Event::TeamUpserted(t)] => t.team_id.clone(),
        other => panic!("expected one team upsert, got {other:?}"),
    };
    call(
        &engine,
        ClientRequest::UpdateTeam {
            team_id: team.clone(),
            name: None,
            description: Some("d".into()),
            active_group_id: None,
            require_chain_approval: None,
        },
    )
    .await;
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::TeamUpserted(t)] if t.team_id == team),
        "{events:?}"
    );
    call(
        &engine,
        ClientRequest::DeleteTeam {
            team_id: team.clone(),
        },
    )
    .await;
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::TeamRemoved(t)] if t.team_id == team),
        "{events:?}"
    );

    // Daemon status.
    call(
        &engine,
        ClientRequest::SetTerminalScrollbackLines { lines: 4321 },
    )
    .await;
    let events = probe.drain().await;
    assert!(
        matches!(events.as_slice(), [Event::DaemonStatusUpserted(s)]
            if s.terminal_scrollback_lines == Some(4321)),
        "{events:?}"
    );

    assert_eq!(probe.mirror, probe.owner());
}

#[tokio::test]
async fn approvals_publish_pending_then_resolved_and_skip_failed_resolves() {
    let (engine, _dir) = engine("approval").await;
    let mut probe = Probe::attach(&engine).await;
    engine
        .store
        .upsert_approval(&ApprovalItem {
            id: "approval-1".into(),
            server_id: "local".into(),
            kind: "tool".into(),
            summary: "run".into(),
            ..Default::default()
        })
        .unwrap();
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::ApprovalUpserted(a)] if a.approval_id == "approval-1"),
        "{events:?}"
    );
    assert_eq!(probe.mirror.approvals.len(), 1);

    let stale = call(
        &engine,
        ClientRequest::ResolveApproval {
            approval_id: "approval-1".into(),
            approved: true,
            expected_version: 99,
        },
    )
    .await;
    assert!(matches!(stale, ClientResponse::Error { .. }), "{stale:?}");
    assert!(probe.drain().await.is_empty(), "rejected CAS, no delta");

    call(
        &engine,
        ClientRequest::ResolveApproval {
            approval_id: "approval-1".into(),
            approved: true,
            expected_version: 1,
        },
    )
    .await;
    assert_eq!(
        engine
            .store
            .get_approval("approval-1")
            .unwrap()
            .unwrap()
            .status,
        ApprovalStatus::Approved
    );
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::ApprovalResolved(a)]
            if a.approval_id == "approval-1"
                && a.status.as_known()
                    == Some(tmate_protocol::epoch2::l1::ApprovalStatus::APPROVAL_STATUS_APPROVED)),
        "{events:?}"
    );
    assert!(probe.mirror.approvals.is_empty());
    assert_eq!(probe.mirror, probe.owner());
}

#[tokio::test]
async fn non_core_entities_and_signals_publish_once_per_change() {
    let (engine, _dir) = engine("noncore").await;
    let mut probe = Probe::attach(&engine).await;

    let resp = call(
        &engine,
        ClientRequest::CreateTodo {
            title: "ship".into(),
            priority: None,
            note: None,
            assignee_pane_id: None,
            assignee_label: None,
            workspace_id: None,
            team_id: None,
        },
    )
    .await;
    let todo = match resp {
        ClientResponse::Todo(t) => t.id,
        other => panic!("{other:?}"),
    };
    let events = probe.drain().await;
    assert!(
        matches!(events.as_slice(), [Event::TodoUpserted(t)] if t.todo_id == todo && t.title == "ship"),
        "{events:?}"
    );
    // Announcing an unchanged Todo again publishes nothing.
    engine.emit_event("todo.updated", &todo, "again", serde_json::json!({}));
    assert!(probe.drain().await.is_empty());
    call(&engine, ClientRequest::DeleteTodo { id: todo.clone() }).await;
    let events = probe.drain().await;
    assert!(
        matches!(events.as_slice(), [Event::TodoRemoved(t)] if t.todo_id == todo),
        "{events:?}"
    );

    let dispatch = tmate_domain::Dispatch {
        id: "dispatch-1".into(),
        message_id: "message-1".into(),
        payload: "hi".into(),
        ..Default::default()
    };
    engine.store.upsert_dispatch(&dispatch, None).unwrap();
    engine.emit_event(
        "dispatch.updated",
        "dispatch-1",
        "queued",
        serde_json::json!({}),
    );
    engine.emit_event(
        "dispatch.updated",
        "dispatch-1",
        "queued",
        serde_json::json!({}),
    );
    let events = probe.drain().await;
    assert!(
        matches!(events.as_slice(), [Event::DispatchUpserted(d)] if d.dispatch_id == "dispatch-1"),
        "{events:?}"
    );

    engine.emit_event(
        "workspace.files_changed",
        "ws-x",
        "files",
        serde_json::json!({ "workspace_id": "ws-x", "rel_dir": "src" }),
    );
    engine.emit_event("bot.updated", "bot-1", "bot", serde_json::json!({}));
    let events = probe.drain().await;
    assert!(
        matches!(events.as_slice(), [Event::WorkspaceFilesChanged(f), Event::Invalidated(i)]
            if f.workspace_id == "ws-x" && f.rel_dir == "src" && i.id == "bot-1"),
        "{events:?}"
    );
}

#[tokio::test]
async fn snapshot_tail_race_with_concurrent_commits_converges() {
    let (engine, dir) = engine("race").await;
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ws = scan_workspace(&engine, &root).await;
    // Activate first so the writers race the worker as well as the second client.
    let _first = Probe::attach(&engine).await;

    let writer = {
        let engine = engine.clone();
        let ws = ws.clone();
        tokio::spawn(async move {
            for i in 0..40 {
                let id = format!("pane-{i}");
                engine
                    .persist_local_pane_locked(&local_pane(&id, &ws))
                    .unwrap();
                if i % 3 == 0 {
                    engine.store.delete_pane(&id).unwrap();
                }
                call(
                    &engine,
                    ClientRequest::CreateTeam {
                        name: format!("team {i}"),
                        description: String::new(),
                        members: vec![],
                    },
                )
                .await;
                tokio::task::yield_now().await;
            }
        })
    };
    let mut probe = Probe::attach(&engine).await;
    writer.await.unwrap();
    probe.drain().await;
    assert_eq!(probe.mirror, probe.owner());
    assert_eq!(probe.mirror.panes.len(), 26);
    assert_eq!(probe.mirror.teams.len(), 40);
}

#[tokio::test]
async fn client_without_a_newer_variant_skips_it_and_stays_converged() {
    let (engine, _dir) = engine("nminus1").await;
    let mut probe = Probe::attach(&engine).await;
    // A variant this client does not know (field 99), as an N-1 client sees any newer one.
    let future: SubscriptionEvent = buffa::Message::decode(&mut &[0x9a, 0x06, 0x00][..]).unwrap();
    engine.epoch2.hub().begin().publish(&future).unwrap();
    call(
        &engine,
        ClientRequest::CreateTeam {
            name: "after".into(),
            description: String::new(),
            members: vec![],
        },
    )
    .await;
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::TeamUpserted(_)]),
        "{events:?}"
    );
    assert_eq!(
        probe.client.cursor().unwrap().revision,
        engine.epoch2.hub().current_revision()
    );
    assert_eq!(probe.mirror, probe.owner());
}

#[tokio::test]
async fn consecutive_commits_to_one_entity_each_publish_in_order() {
    let (engine, dir) = engine("order").await;
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ws = scan_workspace(&engine, &root).await;
    let mut probe = Probe::attach(&engine).await;
    // All of it is queued before anything is published.
    engine.epoch2.hold_worker(true);

    // Two renames of one workspace and two edits of one pane, nothing drained between.
    for name in ["first", "second"] {
        call(
            &engine,
            ClientRequest::RenameWorkspace {
                workspace_id: ws.clone(),
                name: Some(name.into()),
            },
        )
        .await;
    }
    engine
        .persist_local_pane_locked(&local_pane("pane-a", &ws))
        .unwrap();
    for title in ["one", "two"] {
        let _ = engine.update_local_pane("pane-a", |p| {
            p.title = title.into();
            true
        });
    }
    let events = probe.drain().await;
    match entity_deltas(&events).as_slice() {
        [
            Event::WorkspaceUpserted(a),
            Event::WorkspaceUpserted(b),
            Event::PaneUpserted(p0),
            Event::PaneUpserted(p1),
            Event::PaneUpserted(p2),
        ] => {
            assert_eq!((a.name.as_str(), b.name.as_str()), ("first", "second"));
            assert_eq!(
                [p0.title.as_str(), p1.title.as_str(), p2.title.as_str()],
                ["shell", "one", "two"]
            );
        }
        other => panic!("expected every commit in order, got {other:?}"),
    }

    // Created then deleted before anything is published: both still leave.
    engine
        .persist_local_pane_locked(&local_pane("pane-b", &ws))
        .unwrap();
    engine.store.delete_pane("pane-b").unwrap();
    let resp = call(
        &engine,
        ClientRequest::CreateTeam {
            name: "brief".into(),
            description: String::new(),
            members: vec![],
        },
    )
    .await;
    let team = match resp {
        ClientResponse::Team(t) => t.id,
        other => panic!("{other:?}"),
    };
    call(
        &engine,
        ClientRequest::DeleteTeam {
            team_id: team.clone(),
        },
    )
    .await;
    let events = probe.drain().await;
    match entity_deltas(&events).as_slice() {
        [
            Event::PaneUpserted(p),
            Event::PaneRemoved(r),
            Event::TeamUpserted(t),
            Event::TeamRemoved(tr),
        ] => {
            assert_eq!(
                (p.pane_id.as_str(), r.pane_id.as_str()),
                ("pane-b", "pane-b")
            );
            assert_eq!(
                (t.team_id.as_str(), tr.team_id.as_str()),
                (team.as_str(), team.as_str())
            );
        }
        other => panic!("expected create then delete, got {other:?}"),
    }

    // One transaction removing the last pane and its workspace publishes both rows.
    let retired = engine
        .store
        .retire_pane(&engine.node_id, "pane-a", true, &[])
        .unwrap()
        .expect("retired");
    assert!(
        retired.workspace.is_some(),
        "workspace closed with its last pane"
    );
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(),
            [Event::PaneRemoved(p), Event::WorkspaceRemoved(w)]
                if p.pane_id == "pane-a" && w.workspace_id == ws),
        "{events:?}"
    );
    assert_eq!(probe.mirror, probe.owner());
}

/// A snapshot taken while commits are still queued publishes them first and carries the
/// cursor after them, so a subscriber from it gets none of them again.
#[tokio::test]
async fn snapshot_with_queued_commits_carries_the_cursor_after_them() {
    let (engine, dir) = engine("queued").await;
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ws = scan_workspace(&engine, &root).await;
    let mut early = Probe::attach(&engine).await;
    engine.epoch2.hold_worker(true);
    engine
        .persist_local_pane_locked(&local_pane("pane-q", &ws))
        .unwrap();
    for title in ["one", "two"] {
        let _ = engine.update_local_pane("pane-q", |p| {
            p.title = title.into();
            true
        });
    }
    let before = engine.epoch2.hub().current_revision();
    let mut late = Probe::attach(&engine).await;
    engine.epoch2.hold_worker(false);
    assert!(
        engine.epoch2.hub().current_revision() > before,
        "snapshot published the queue"
    );
    assert_eq!(late.mirror.panes["pane-q"].title, "two");
    assert_eq!(
        late.client.cursor().unwrap().revision,
        engine.epoch2.hub().current_revision(),
        "cursor after everything the snapshot holds"
    );
    assert!(late.drain().await.is_empty(), "nothing replayed twice");
    let events = early.drain().await;
    assert_eq!(
        entity_deltas(&events)
            .iter()
            .filter(|e| matches!(e, Event::PaneUpserted(_)))
            .count(),
        3,
        "{events:?}"
    );
    assert_eq!(early.mirror, late.mirror);
    assert_eq!(late.mirror, late.owner());
}

/// Snapshots taken while commits are queued, published and the stream restarts: each
/// snapshot's cursor covers exactly what it contains, so the replay after it never repeats
/// or rolls back a value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_cursor_matches_its_content_under_concurrent_commits_and_restarts() {
    const EDITS: u32 = 400;
    let (engine, dir) = engine("cursor").await;
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let ws = scan_workspace(&engine, &root).await;
    let mut seed = local_pane("pane-v", &ws);
    seed.title = format!("{:04}", 0);
    engine.persist_local_pane_locked(&seed).unwrap();
    let _active = Probe::attach(&engine).await;

    let writer = {
        let engine = engine.clone();
        std::thread::spawn(move || {
            for n in 1..=EDITS {
                let _ = engine.update_local_pane("pane-v", |p| {
                    p.title = format!("{n:04}");
                    true
                });
                if n % 100 == 50 {
                    // An unencodable delta restarts the stream.
                    let _ = engine.epoch2.hub().publish(&oversized_signal());
                }
            }
        })
    };
    let mut probes = Vec::new();
    while !writer.is_finished() {
        let mut client = connect(&engine).await;
        let snapshot = client.get_core_snapshot().await.expect("snapshot");
        assert!(
            !snapshot.cursor.instance_id.is_empty(),
            "cursor names its stream"
        );
        if client.subscribe(Some(&snapshot.cursor)).await.is_ok() {
            probes.push((client, snapshot));
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    writer.join().unwrap();
    engine.epoch2.flush(&engine);
    let target = engine.epoch2.hub().current_revision();
    assert!(
        probes.len() > 2,
        "too few overlapping snapshots: {}",
        probes.len()
    );

    let title = |pane: &tmate_protocol::epoch2::l1::Pane| pane.title.parse::<u32>().unwrap();
    for (mut client, snapshot) in probes {
        let mut last_revision = snapshot.cursor.revision;
        let mut last_title = snapshot
            .snapshot
            .panes
            .iter()
            .find(|p| p.pane_id == "pane-v")
            .map(title)
            .expect("pane in snapshot");
        loop {
            if client.cursor().is_none_or(|c| {
                c.instance_id == engine.epoch2.hub().instance_id() && c.revision >= target
            }) {
                break;
            }
            let next = tokio::time::timeout(Duration::from_secs(5), client.next_event())
                .await
                .expect("delta in time")
                .expect("stream");
            match next {
                StreamEvent::Delta { revision, event } => {
                    assert!(revision > last_revision, "{revision} after {last_revision}");
                    last_revision = revision;
                    if let Event::PaneUpserted(p) = &event {
                        assert!(
                            title(p) > last_title,
                            "pane-v went from {last_title} to {} at revision {revision} \
                             (snapshot at {})",
                            p.title,
                            snapshot.cursor.revision
                        );
                        last_title = title(p);
                    }
                }
                StreamEvent::Skipped { revision } => {
                    assert!(revision > last_revision);
                    last_revision = revision;
                }
                StreamEvent::Resync(_) => break,
            }
        }
    }
}

fn oversized_signal() -> SubscriptionEvent {
    SubscriptionEvent {
        event: Some(Event::WorkspaceFilesChanged(Box::new(
            tmate_protocol::epoch2::l1::WorkspaceFilesChanged {
                workspace_id: "ws-huge".into(),
                rel_dir: "z".repeat(
                    usize::try_from(
                        tmate_protocol::epoch2::frame::LayerLimits::CEILING.max_frame_len,
                    )
                    .unwrap(),
                ),
                ..Default::default()
            },
        ))),
        ..Default::default()
    }
}

#[tokio::test]
async fn bootstrap_progress_is_one_run_keyed_by_a_correlation_and_node_id() {
    let (engine, _dir) = engine("bootstrap").await;
    let mut probe = Probe::attach(&engine).await;
    for (stage, fetched) in [("fetching", Some(5)), ("installing", None)] {
        engine.emit_event(
            "server.bootstrap.progress",
            "local",
            "bootstrap",
            serde_json::json!({
                "stage": stage,
                "peer": "local",
                "fetched_bytes": fetched,
                "total_bytes": 10,
            }),
        );
    }
    engine.emit_event(
        "server.bootstrap",
        "local",
        "bootstrapped",
        serde_json::json!({ "succeeded": true }),
    );
    engine.emit_event(
        "server.bootstrap.progress",
        "local",
        "bootstrap",
        serde_json::json!({ "stage": "delegating" }),
    );
    let events = probe.drain().await;
    use tmate_protocol::epoch2::l1::BootstrapStage as B;
    let runs: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ServerBootstrapProgress(b) => Some(b),
            _ => None,
        })
        .collect();
    match runs.as_slice() {
        [a, b, c, next] => {
            assert!(a.correlation_id.starts_with("boot"));
            assert_eq!(b.correlation_id, a.correlation_id);
            assert_eq!(c.correlation_id, a.correlation_id);
            assert_ne!(next.correlation_id, a.correlation_id, "a new run");
            let stages: Vec<_> = runs.iter().map(|r| r.stage.as_known()).collect();
            assert_eq!(
                stages,
                [
                    Some(B::BOOTSTRAP_STAGE_FETCHING),
                    Some(B::BOOTSTRAP_STAGE_INSTALLING),
                    Some(B::BOOTSTRAP_STAGE_SUCCEEDED),
                    Some(B::BOOTSTRAP_STAGE_DELEGATING),
                ]
            );
            assert_eq!(a.node_id.as_deref(), Some(engine.node_id.as_str()));
            assert_eq!(a.delegate_node_id.as_deref(), Some(engine.node_id.as_str()));
            assert_eq!((a.fetched_bytes, a.total_bytes), (Some(5), Some(10)));
            assert_eq!(a.display_name, "local");
        }
        other => panic!("expected four bootstrap steps, got {other:?}"),
    }
}

/// A failed first load must not open the gate the store shares: the triggers were never
/// installed, and an open gate would make every later load skip installing them. The next
/// snapshot retries and, once the store is readable, captures commits completely.
#[tokio::test]
async fn failed_first_load_keeps_the_gate_closed_and_the_retry_captures() {
    let (engine, dir) = engine("loadfail").await;
    let db = rusqlite::Connection::open(dir.path().join("data").join("tmated.db")).unwrap();
    db.execute_batch("ALTER TABLE todos RENAME TO todos_hidden")
        .unwrap();
    let _ = engine.epoch2.snapshot(&engine);
    assert!(
        !engine.epoch2.is_active(),
        "a failed load must not open the gate"
    );
    db.execute_batch("ALTER TABLE todos_hidden RENAME TO todos")
        .unwrap();
    drop(db);

    let mut probe = Probe::attach(&engine).await;
    assert!(engine.epoch2.is_active());
    call(
        &engine,
        ClientRequest::CreateTeam {
            name: "alpha".into(),
            description: String::new(),
            members: vec![],
        },
    )
    .await;
    let events = probe.drain().await;
    assert!(
        matches!(entity_deltas(&events).as_slice(), [Event::TeamUpserted(t)] if t.name == "alpha"),
        "{events:?}"
    );
}
