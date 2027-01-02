//! End-to-end tests of the Epoch 2 L1 Delta Push kernel: the daemon hub and server against
//! the `tmate-client` session over an in-memory duplex stream.

use std::sync::{Arc, Mutex};

use buffa::Message;
use bytes::{BufMut, BytesMut};
use tmate_client::epoch2::{
    CoreMirror, Cursor, DeltaTail, L1Client, L1ClientError, PendingBudget, StreamEvent, TailEvent,
};
use tmate_protocol::epoch2::frame::{Layer, LayerLimits, PREFIX_LEN};
use tmate_protocol::epoch2::hello::{
    BUSINESS_MIN_FRAME_LEN, BUSINESS_MIN_HEADER_LEN, HelloPath, IpcHello, IpcHelloAck,
    MAX_INSTANCE_ID_LEN, Offer, decode_hello, encode_hello, negotiate,
};
use tmate_protocol::epoch2::io::{FrameReader, encode_protobuf_frame, read_hello_async};
use tmate_protocol::epoch2::l1::{
    CoreSnapshot, Envelope, Error as ErrorBody, ErrorCode, Kind, Operation, Pane, PaneRemoved,
    ResyncReason, SubscribeRequest, SubscribeResponse, SubscriptionEvent, Team, TeamMessage,
    Workspace, WorkspaceRemoved, subscription_event::Event,
};
use tokio::io::{AsyncWriteExt, DuplexStream};

use super::delta_hub::{DeltaHub, DeltaHubConfig, LiveEnd, Refused};
use super::l1_server::{
    CoreSnapshotSource, CursorSnapshot, L1ServerIdentity, ServeError, serve_l1_connection,
};

const NODE: &str = "node-test";
const INSTANCE: &str = "instance-a";

fn offer() -> Offer {
    Offer::first("0.5.0", &[Layer::L1])
}

/// Owner state plus its hub. `change` mutates the state, then publishes, as the daemon does.
struct World {
    hub: Arc<DeltaHub>,
    state: Mutex<CoreMirror>,
    /// Applied right after the next snapshot read, like a change racing the snapshot.
    race_snapshot: Mutex<Option<Event>>,
}

impl CoreSnapshotSource for World {
    fn core_snapshot(&self) -> CursorSnapshot {
        let (snapshot, instance_id, revision) = self.hub.snapshot_at(|| {
            let state = self.state.lock().unwrap();
            CoreSnapshot {
                servers: state.servers.values().cloned().collect(),
                workspaces: state.workspaces.values().cloned().collect(),
                panes: state.panes.values().cloned().collect(),
                teams: state.teams.values().cloned().collect(),
                ..Default::default()
            }
        });
        if let Some(event) = self.race_snapshot.lock().unwrap().take() {
            self.change(event);
        }
        CursorSnapshot {
            snapshot,
            instance_id,
            revision,
        }
    }
}

impl World {
    fn new(config: DeltaHubConfig) -> Arc<Self> {
        Self::with_instance(INSTANCE, config)
    }

    fn with_instance(instance_id: &str, config: DeltaHubConfig) -> Arc<Self> {
        Arc::new(Self {
            hub: Arc::new(DeltaHub::new(instance_id, config)),
            state: Mutex::default(),
            race_snapshot: Mutex::default(),
        })
    }

    /// Commits and publishes under one hub guard, as the owner does.
    fn change(&self, event: Event) -> u64 {
        let guard = self.hub.begin();
        self.state.lock().unwrap().apply(&event);
        guard
            .publish(&SubscriptionEvent {
                event: Some(event),
                ..Default::default()
            })
            .expect("publish")
    }

    fn mirror(&self) -> CoreMirror {
        self.state.lock().unwrap().clone()
    }

    /// Starts a server on one end of a duplex stream and returns the other end.
    fn serve(self: &Arc<Self>, capacity: usize) -> DuplexStream {
        let (client, server) = tokio::io::duplex(capacity);
        let world = Arc::clone(self);
        tokio::spawn(async move {
            let identity = L1ServerIdentity::new(1, NODE, offer());
            let source: Arc<dyn CoreSnapshotSource> = world.clone();
            let _ = serve_l1_connection(server, Arc::clone(&world.hub), source, &identity).await;
        });
        client
    }

    async fn connect(self: &Arc<Self>) -> L1Client<DuplexStream> {
        L1Client::connect(self.serve(64 * 1024), offer())
            .await
            .expect("connect")
    }
}

fn workspace(id: &str, root_path: &str) -> Event {
    Event::WorkspaceUpserted(Box::new(Workspace {
        workspace_id: id.into(),
        owner_node_id: NODE.into(),
        name: "teammate".into(),
        root_path: root_path.into(),
        ..Default::default()
    }))
}

fn pane(id: &str, workspace_id: &str) -> Event {
    Event::PaneUpserted(Box::new(Pane {
        pane_id: id.into(),
        workspace_id: workspace_id.into(),
        owner_node_id: NODE.into(),
        ..Default::default()
    }))
}

fn changes() -> Vec<Event> {
    vec![
        workspace("ws-1", "/src/a"),
        pane("pane-1", "ws-1"),
        pane("pane-2", "ws-1"),
        Event::TeamUpserted(Box::new(Team {
            team_id: "team-1".into(),
            name: "dev".into(),
            ..Default::default()
        })),
        Event::TeamMessageAppended(Box::new(TeamMessage {
            message_id: "tmsg-1".into(),
            team_id: "team-1".into(),
            body: "hello".into(),
            ..Default::default()
        })),
        Event::PaneRemoved(Box::new(PaneRemoved {
            pane_id: "pane-1".into(),
            ..Default::default()
        })),
        workspace("ws-1", "/src/b"),
        workspace("ws-2", "/src/c"),
        Event::WorkspaceRemoved(Box::new(WorkspaceRemoved {
            workspace_id: "ws-2".into(),
            ..Default::default()
        })),
    ]
}

/// Drains `n` deltas into `mirror`, checking each revision follows the previous one.
async fn apply_deltas(client: &mut L1Client<DuplexStream>, mirror: &mut CoreMirror, n: usize) {
    for _ in 0..n {
        let before = client.cursor().expect("subscribed").revision;
        match client.next_event().await.expect("event") {
            StreamEvent::Delta { revision, event } => {
                assert_eq!(revision, before + 1);
                mirror.apply(&event);
            }
            other => panic!("expected a delta, got {other:?}"),
        }
    }
}

async fn snapshot_then_subscribe(client: &mut L1Client<DuplexStream>) -> CoreMirror {
    let snapshot = client.get_core_snapshot().await.expect("snapshot");
    client
        .subscribe(Some(&snapshot.cursor))
        .await
        .expect("subscribe");
    CoreMirror::from_snapshot(&snapshot.snapshot)
}

#[tokio::test]
async fn deltas_converge_to_the_owner_state() {
    let world = World::new(DeltaHubConfig::default());
    world.change(workspace("ws-0", "/src/z"));
    let mut client = world.connect().await;
    let mut mirror = snapshot_then_subscribe(&mut client).await;
    assert_eq!(client.cursor().unwrap().revision, 1);
    assert_eq!(client.cursor().unwrap().instance_id, INSTANCE);
    assert_eq!(client.node_id(), NODE);

    let changes = changes();
    let n = changes.len();
    for event in changes {
        world.change(event);
    }
    apply_deltas(&mut client, &mut mirror, n).await;
    assert_eq!(mirror, world.mirror());
    assert_eq!(
        client.cursor().unwrap().revision,
        world.hub.current_revision()
    );
}

#[tokio::test]
async fn changes_between_snapshot_and_subscribe_are_replayed() {
    let world = World::new(DeltaHubConfig::default());
    world.change(workspace("ws-0", "/src/z"));
    let mut client = world.connect().await;
    let snapshot = client.get_core_snapshot().await.unwrap();
    let mut mirror = CoreMirror::from_snapshot(&snapshot.snapshot);

    let changes = changes();
    let n = changes.len();
    for event in changes {
        world.change(event);
    }
    client.subscribe(Some(&snapshot.cursor)).await.unwrap();
    apply_deltas(&mut client, &mut mirror, n).await;
    assert_eq!(mirror, world.mirror());
}

#[tokio::test]
async fn change_racing_the_snapshot_read_is_not_lost() {
    let world = World::new(DeltaHubConfig::default());
    world.change(workspace("ws-0", "/src/z"));
    *world.race_snapshot.lock().unwrap() = Some(pane("pane-1", "ws-0"));
    let mut client = world.connect().await;
    let mut mirror = snapshot_then_subscribe(&mut client).await;
    assert!(
        mirror.panes.is_empty(),
        "the snapshot was read before the change"
    );
    apply_deltas(&mut client, &mut mirror, 1).await;
    assert_eq!(mirror, world.mirror());
}

#[tokio::test]
async fn live_only_subscription_starts_at_the_current_revision() {
    let world = World::new(DeltaHubConfig::default());
    world.change(workspace("ws-0", "/src/z"));
    world.change(workspace("ws-1", "/src/y"));
    let mut client = world.connect().await;
    client.subscribe(None).await.unwrap();
    // Resubscribing cancels the first subscription, which the daemon must honour.
    client.subscribe(None).await.unwrap();
    assert_eq!(client.cursor().unwrap().revision, 2);
    world.change(pane("pane-1", "ws-1"));
    match client.next_event().await.unwrap() {
        StreamEvent::Delta { revision: 3, event } => assert_eq!(event, pane("pane-1", "ws-1")),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn subscribers_share_one_encoding_of_each_event() {
    let world = World::new(DeltaHubConfig::default());
    let mut a = world.hub.subscribe(None, None).unwrap();
    let mut b = world.hub.subscribe(None, None).unwrap();
    world.change(workspace("ws-1", "/src/a"));
    let (a, b) = (a.live.recv().await.unwrap(), b.live.recv().await.unwrap());
    assert_eq!(a.revision, 1);
    assert_eq!(a.frame.as_ptr(), b.frame.as_ptr(), "one shared buffer");

    // Replay hands out the same buffer as the live stream.
    let replay = world
        .hub
        .subscribe(Some(0), Some(INSTANCE))
        .unwrap()
        .replay();
    assert_eq!(replay[0].frame.as_ptr(), a.frame.as_ptr());
}

#[tokio::test]
async fn concurrent_subscribers_receive_identical_streams() {
    let world = World::new(DeltaHubConfig::default());
    let mut clients = Vec::new();
    for _ in 0..4 {
        let mut client = world.connect().await;
        let mirror = snapshot_then_subscribe(&mut client).await;
        clients.push((client, mirror));
    }
    let changes = changes();
    let n = changes.len();
    let publisher = {
        let world = Arc::clone(&world);
        tokio::spawn(async move {
            for event in changes {
                world.change(event);
                tokio::task::yield_now().await;
            }
        })
    };
    let mut tasks = Vec::new();
    for (mut client, mut mirror) in clients {
        tasks.push(tokio::spawn(async move {
            apply_deltas(&mut client, &mut mirror, n).await;
            mirror
        }));
    }
    publisher.await.unwrap();
    for task in tasks {
        assert_eq!(task.await.unwrap(), world.mirror());
    }
}

#[tokio::test]
async fn slow_consumer_gets_lagged_resync_and_recovers() {
    let world = World::new(DeltaHubConfig {
        subscriber_queue: 4,
        ..DeltaHubConfig::default()
    });
    // A small pipe that the client does not drain: the server blocks writing and its
    // broadcast receiver falls behind.
    let mut client = L1Client::connect(world.serve(512), offer()).await.unwrap();
    let mut mirror = snapshot_then_subscribe(&mut client).await;
    let long = "x".repeat(200);
    for i in 0..64 {
        world.change(workspace(&format!("ws-{i}"), &long));
        tokio::task::yield_now().await;
    }
    let mut deltas = 0;
    let reason = loop {
        match client.next_event().await.unwrap() {
            StreamEvent::Delta { event, .. } => {
                mirror.apply(&event);
                deltas += 1;
            }
            StreamEvent::Resync(reason) => break reason,
            StreamEvent::Skipped { .. } => panic!("no unknown deltas were sent"),
        }
    };
    assert_eq!(reason, ResyncReason::RESYNC_REASON_EVENT_STREAM_LAGGED);
    assert!(deltas < 64, "lag was detected");
    assert!(client.cursor().is_none(), "the subscription ended");

    // Recovery on the same connection.
    let mut mirror = snapshot_then_subscribe(&mut client).await;
    assert_eq!(mirror, world.mirror());
    world.change(pane("pane-1", "ws-1"));
    apply_deltas(&mut client, &mut mirror, 1).await;
    assert_eq!(mirror, world.mirror());
}

#[tokio::test]
async fn subscribe_reports_each_resync_reason() {
    let world = World::new(DeltaHubConfig {
        history_max_events: 3,
        ..DeltaHubConfig::default()
    });
    for i in 0..5 {
        world.change(workspace(&format!("ws-{i}"), "/src"));
    }
    let mut client = world.connect().await;
    let cases = [
        (
            Cursor {
                instance_id: "instance-old".into(),
                revision: 5,
            },
            ResyncReason::RESYNC_REASON_DAEMON_RESTARTED,
        ),
        (
            Cursor {
                instance_id: INSTANCE.into(),
                revision: 6,
            },
            ResyncReason::RESYNC_REASON_REVISION_AHEAD_OF_DAEMON,
        ),
        (
            Cursor {
                instance_id: INSTANCE.into(),
                revision: 1,
            },
            ResyncReason::RESYNC_REASON_REVISION_EVICTED_FROM_BUFFER,
        ),
    ];
    for (cursor, reason) in cases {
        client.subscribe(Some(&cursor)).await.unwrap();
        assert_eq!(
            client.next_event().await.unwrap(),
            StreamEvent::Resync(reason)
        );
    }
    // The oldest retained revision is 3, so resuming after 2 replays 3..=5.
    let cursor = Cursor {
        instance_id: INSTANCE.into(),
        revision: 2,
    };
    client.subscribe(Some(&cursor)).await.unwrap();
    for expected in 3..=5 {
        match client.next_event().await.unwrap() {
            StreamEvent::Delta { revision, .. } => assert_eq!(revision, expected),
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn hub_replays_strictly_after_the_cursor_and_evicts_by_count_and_bytes() {
    let by_count = DeltaHub::new(
        INSTANCE,
        DeltaHubConfig {
            history_max_events: 2,
            ..DeltaHubConfig::default()
        },
    );
    let publish = |hub: &DeltaHub, root: &str| {
        hub.publish(&SubscriptionEvent {
            event: Some(workspace("ws-1", root)),
            ..Default::default()
        })
        .unwrap()
    };
    for _ in 0..4 {
        publish(&by_count, "/src");
    }
    let replay = by_count
        .subscribe(Some(2), Some(INSTANCE))
        .unwrap()
        .replay();
    assert_eq!(
        replay.iter().map(|p| p.revision).collect::<Vec<_>>(),
        [3, 4]
    );
    assert!(
        by_count
            .subscribe(Some(4), None)
            .unwrap()
            .replay()
            .is_empty()
    );
    assert_eq!(
        by_count.subscribe(Some(1), None).err().map(|r| r.reason),
        Some(ResyncReason::RESYNC_REASON_REVISION_EVICTED_FROM_BUFFER)
    );

    let by_bytes = DeltaHub::new(
        INSTANCE,
        DeltaHubConfig {
            history_max_bytes: 1500,
            ..DeltaHubConfig::default()
        },
    );
    let long = "y".repeat(600);
    for _ in 0..4 {
        publish(&by_bytes, &long);
    }
    // Each frame is over 600 bytes, so at most two fit in 1500.
    assert_eq!(
        by_bytes.subscribe(Some(1), None).err().map(|r| r.reason),
        Some(ResyncReason::RESYNC_REASON_REVISION_EVICTED_FROM_BUFFER)
    );
    let replay = by_bytes.subscribe(Some(2), None).unwrap().replay();
    assert_eq!(
        replay.iter().map(|p| p.revision).collect::<Vec<_>>(),
        [3, 4]
    );

    // Empty history with a stale cursor cannot be served.
    let fresh = DeltaHub::new(INSTANCE, DeltaHubConfig::default());
    assert!(fresh.subscribe(Some(0), None).unwrap().replay().is_empty());
}

#[tokio::test]
async fn idle_subscribe_and_cancel_leave_no_registry_entries() {
    let world = World::new(DeltaHubConfig {
        subscriber_queue: 1,
        ..DeltaHubConfig::default()
    });
    for _ in 0..1000 {
        drop(world.hub.subscribe(None, None).unwrap());
    }
    assert_eq!(world.hub.subscriber_count(), 0, "dropped receivers");
    let mut kept = Vec::new();
    for _ in 0..100 {
        let sub = world.hub.subscribe(None, None).unwrap();
        sub.live.cancel_handle().cancel();
        kept.push(sub);
    }
    assert_eq!(world.hub.subscriber_count(), 0, "cancelled, still held");
    for mut sub in kept {
        assert_eq!(sub.live.recv().await, Err(LiveEnd::Cancelled));
    }
    // A cancel frees queued replay and live frames at once, not when the receiver drops.
    world.change(workspace("ws-0", "/0"));
    let held = world.hub.subscribe(Some(0), Some(INSTANCE)).unwrap();
    world.change(workspace("ws-0", "/00"));
    assert_eq!(held.replay().len(), 1);
    assert_eq!(held.live.queued().0, 1);
    held.live.cancel_handle().cancel();
    assert!(held.replay().is_empty());
    assert_eq!(held.live.queued(), (0, 0));
    drop(held);
    // Lagged and restarted subscribers leave the registry too.
    let _lagging = world.hub.subscribe(None, None).unwrap();
    world.change(workspace("ws-1", "/a"));
    world.change(workspace("ws-2", "/b"));
    assert_eq!(world.hub.subscriber_count(), 0, "lagged");
    let _restarted = world.hub.subscribe(None, None).unwrap();
    assert!(world.hub.publish(&oversized_team_message()).is_err());
    assert_eq!(world.hub.subscriber_count(), 0, "restarted");
}

#[tokio::test]
async fn subscribe_labels_each_subscription_with_the_stream_it_joined() {
    let hub = Arc::new(DeltaHub::new(INSTANCE, DeltaHubConfig::default()));
    let start = Arc::new(std::sync::Barrier::new(2));
    let restarter = std::thread::spawn({
        let (hub, start) = (Arc::clone(&hub), Arc::clone(&start));
        move || {
            start.wait();
            for _ in 0..200 {
                assert!(hub.publish(&oversized_team_message()).is_err());
            }
        }
    });
    // Both threads leave the barrier together, and the loop subscribes at least once
    // after it, so subscriptions interleave with the restarts however they are scheduled.
    let mut subs = vec![hub.subscribe(None, None).unwrap()];
    start.wait();
    loop {
        subs.push(hub.subscribe(None, None).unwrap());
        if restarter.is_finished() {
            break;
        }
    }
    restarter.join().unwrap();
    let last = hub.instance_id();
    assert!(!subs.is_empty());
    for mut sub in subs {
        // Joined the final stream exactly when no restart ended it.
        let restarted = tokio::time::timeout(std::time::Duration::ZERO, sub.live.recv())
            .await
            .is_ok_and(|r| r == Err(LiveEnd::StreamRestarted));
        assert_eq!(
            sub.instance_id != last,
            restarted,
            "{} (last {last})",
            sub.instance_id
        );
        // A refusal carries the cursor it was judged against.
        match hub.subscribe(Some(sub.revision), Some(&sub.instance_id)) {
            Ok(fresh) => assert_eq!(fresh.instance_id, sub.instance_id),
            Err(refused) => {
                assert_eq!(refused.reason, ResyncReason::RESYNC_REASON_DAEMON_RESTARTED);
                assert_eq!(refused.instance_id, last);
            }
        }
    }
}

fn oversized_team_message() -> SubscriptionEvent {
    let huge = "z".repeat(usize::try_from(LayerLimits::CEILING.max_frame_len).unwrap());
    SubscriptionEvent {
        event: Some(Event::TeamMessageAppended(Box::new(TeamMessage {
            message_id: "tmsg-huge".into(),
            team_id: "team-1".into(),
            body: huge,
            ..Default::default()
        }))),
        ..Default::default()
    }
}

#[tokio::test]
async fn unpublishable_committed_change_takes_no_revision_and_forces_resync() {
    let world = World::new(DeltaHubConfig::default());
    world.change(workspace("ws-0", "/src/z"));
    let mut client = world.connect().await;
    let mut mirror = snapshot_then_subscribe(&mut client).await;
    let old = client.cursor().unwrap().clone();
    let mut raw = world.hub.subscribe(None, None).unwrap();

    // The owner committed a change whose delta cannot be encoded.
    let guard = world.hub.begin();
    world
        .state
        .lock()
        .unwrap()
        .apply(&workspace("ws-0", "/src/moved"));
    assert!(guard.publish(&oversized_team_message()).is_err());
    assert_eq!(world.hub.current_revision(), 1, "no revision taken");

    assert_eq!(raw.live.recv().await, Err(LiveEnd::StreamRestarted));
    assert_eq!(
        client.next_event().await.unwrap(),
        StreamEvent::Resync(ResyncReason::RESYNC_REASON_DAEMON_RESTARTED)
    );
    // No cursor from before the gap resumes, even one at the current revision.
    let new_instance = world.hub.instance_id();
    assert_ne!(new_instance, INSTANCE);
    // Nothing from before the gap is replayed under the new stream either.
    assert!(matches!(
        world.hub.subscribe(Some(0), Some(&new_instance)),
        Err(Refused {
            reason: ResyncReason::RESYNC_REASON_REVISION_EVICTED_FROM_BUFFER,
            ..
        })
    ));
    client.subscribe(Some(&old)).await.unwrap();
    assert_eq!(
        client.next_event().await.unwrap(),
        StreamEvent::Resync(ResyncReason::RESYNC_REASON_DAEMON_RESTARTED)
    );

    // A fresh snapshot carries the change and the new stream; revisions continue.
    mirror = {
        let fresh = snapshot_then_subscribe(&mut client).await;
        assert_ne!(fresh, mirror);
        fresh
    };
    assert_eq!(mirror, world.mirror());
    assert_eq!(client.cursor().unwrap().instance_id, new_instance);
    assert_eq!(world.change(pane("pane-1", "ws-0")), 2);
    apply_deltas(&mut client, &mut mirror, 1).await;
    assert_eq!(mirror, world.mirror());
}

#[test]
fn commit_guard_orders_publishes_by_commit() {
    let hub = Arc::new(DeltaHub::new(INSTANCE, DeltaHubConfig::default()));
    let mut live = hub.subscribe(None, None).unwrap().live;
    let owner = Arc::new(Mutex::new(Vec::<&str>::new()));
    let event = |root: &str| SubscriptionEvent {
        event: Some(workspace("ws-1", root)),
        ..Default::default()
    };

    let a = hub.begin();
    owner.lock().unwrap().push("a");
    let (committed_tx, committed_rx) = std::sync::mpsc::channel();
    let b = std::thread::spawn({
        let (hub, owner) = (Arc::clone(&hub), Arc::clone(&owner));
        move || {
            let guard = hub.begin();
            owner.lock().unwrap().push("b");
            committed_tx.send(()).unwrap();
            guard.publish(&event("/b")).unwrap()
        }
    });
    assert!(
        committed_rx
            .recv_timeout(std::time::Duration::from_millis(200))
            .is_err(),
        "B committed while A held the guard"
    );
    assert_eq!(a.publish(&event("/a")).unwrap(), 1);
    committed_rx.recv().unwrap();
    assert_eq!(b.join().unwrap(), 2);
    assert_eq!(*owner.lock().unwrap(), ["a", "b"]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        for (revision, root) in [(1, "/a"), (2, "/b")] {
            let published = live.recv().await.unwrap();
            assert_eq!(published.revision, revision);
            let frame = FrameReader::new(super::delta_hub::event_frame_limits())
                .next(&mut &published.frame[..])
                .await
                .unwrap()
                .unwrap();
            let body = SubscriptionEvent::decode_from_slice(&frame.body).unwrap();
            assert_eq!(body.event, event(root).event);
        }
    });
}

#[tokio::test]
async fn subscriber_queue_is_bounded_by_bytes() {
    let hub = DeltaHub::new(
        INSTANCE,
        DeltaHubConfig {
            subscriber_queue_bytes: 1000,
            ..DeltaHubConfig::default()
        },
    );
    let publish = |root: &str| {
        hub.publish(&SubscriptionEvent {
            event: Some(workspace("ws-1", root)),
            ..Default::default()
        })
        .unwrap()
    };
    // One frame over the budget still fits an empty queue.
    let mut big = hub.subscribe(None, None).unwrap().live;
    publish(&"b".repeat(1500));
    assert_eq!(big.queued().0, 1);
    assert_eq!(big.recv().await.unwrap().revision, 1);

    let mut slow = hub.subscribe(None, None).unwrap().live;
    let mut fast = hub.subscribe(None, None).unwrap().live;
    let long = "y".repeat(600);
    publish(&long);
    assert_eq!(fast.recv().await.unwrap().revision, 2);
    publish(&long);
    // The second unsent ~600-byte frame would put `slow` over 1000 bytes.
    assert_eq!(slow.recv().await, Err(LiveEnd::Lagged));
    assert_eq!(slow.queued(), (0, 0), "a lagged queue holds no frames");
    assert_eq!(fast.recv().await.unwrap().revision, 3);
    publish(&long);
    assert_eq!(slow.recv().await, Err(LiveEnd::Lagged), "lag is final");
    assert_eq!(fast.recv().await.unwrap().revision, 4);
}

#[tokio::test]
async fn slow_consumer_over_the_byte_budget_gets_lagged_resync() {
    let world = World::new(DeltaHubConfig {
        subscriber_queue_bytes: 2048,
        ..DeltaHubConfig::default()
    });
    let mut client = L1Client::connect(world.serve(512), offer()).await.unwrap();
    snapshot_then_subscribe(&mut client).await;
    let long = "x".repeat(200);
    for i in 0..64 {
        world.change(workspace(&format!("ws-{i}"), &long));
        tokio::task::yield_now().await;
    }
    let reason = loop {
        match client.next_event().await.unwrap() {
            StreamEvent::Resync(reason) => break reason,
            StreamEvent::Delta { .. } => {}
            StreamEvent::Skipped { .. } => panic!("no unknown deltas were sent"),
        }
    };
    assert_eq!(reason, ResyncReason::RESYNC_REASON_EVENT_STREAM_LAGGED);
}

#[tokio::test]
async fn subscription_error_during_a_request_reaches_next_event() {
    let world = World::new(DeltaHubConfig::default());
    let mut client = L1Client::connect(world.serve(64 * 1024), small_l1_offer())
        .await
        .unwrap();
    client.subscribe(None).await.unwrap();
    world.change(pane("pane-1", "ws-1"));
    world.change(Event::TeamMessageAppended(Box::new(TeamMessage {
        message_id: "tmsg-1".into(),
        team_id: "team-1".into(),
        body: "m".repeat(4096),
        ..Default::default()
    })));
    // The daemon ends the subscription with TOO_LARGE while the client awaits this reply.
    client.get_core_snapshot().await.unwrap();
    let five = std::time::Duration::from_secs(5);
    assert!(matches!(
        tokio::time::timeout(five, client.next_event())
            .await
            .expect("no hang")
            .unwrap(),
        StreamEvent::Delta { revision: 1, .. }
    ));
    match tokio::time::timeout(five, client.next_event())
        .await
        .expect("no hang")
    {
        Err(L1ClientError::Remote { code, .. }) => {
            assert_eq!(code, ErrorCode::ERROR_CODE_TOO_LARGE);
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(client.cursor().is_none());
    assert!(matches!(
        client.next_event().await,
        Err(L1ClientError::NotSubscribed)
    ));
}

#[tokio::test]
async fn client_pending_budget_cancels_and_resyncs() {
    let budgets = [
        PendingBudget {
            max_frames: 2,
            max_bytes: usize::MAX,
        },
        PendingBudget {
            max_frames: usize::MAX,
            max_bytes: 600,
        },
    ];
    for budget in budgets {
        let world = World::new(DeltaHubConfig::default());
        let mut client = world.connect().await;
        client.set_pending_budget(budget);
        client.subscribe(None).await.unwrap();
        for i in 0..5 {
            world.change(workspace(&format!("ws-{i}"), &"r".repeat(200)));
        }
        client.get_core_snapshot().await.unwrap();
        assert_eq!(
            client.next_event().await.unwrap(),
            StreamEvent::Resync(ResyncReason::RESYNC_REASON_EVENT_STREAM_LAGGED),
            "{budget:?}"
        );
        assert!(client.cursor().is_none());
        // The daemon honoured the cancel: a new subscription is accepted.
        let mut mirror = snapshot_then_subscribe(&mut client).await;
        world.change(pane("pane-1", "ws-1"));
        apply_deltas(&mut client, &mut mirror, 1).await;
        assert_eq!(mirror, world.mirror());
    }
}

#[tokio::test]
async fn cancel_is_read_while_the_writer_is_backpressured() {
    let world = World::new(DeltaHubConfig::default());
    let long = "c".repeat(300);
    for i in 0..200 {
        world.change(workspace(&format!("ws-{i}"), &long));
    }
    let mut peer = RawPeer::client_with_pipe(&world, 1024).await;
    let request = |request_id, kind: Kind, operation: Operation| Envelope {
        request_id,
        kind: kind.into(),
        operation: operation.into(),
        ..Default::default()
    };
    let subscribe = SubscribeRequest {
        since_revision: Some(0),
        expected_instance_id: Some(INSTANCE.into()),
        ..Default::default()
    };
    peer.send(
        &request(1, Kind::KIND_REQUEST, Operation::OPERATION_SUBSCRIBE),
        &subscribe,
    )
    .await;
    // The server now blocks writing the replay into the full pipe.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    peer.send(
        &request(1, Kind::KIND_CANCEL, Operation::OPERATION_SUBSCRIBE),
        &SubscribeResponse::default(),
    )
    .await;
    peer.send(
        &request(
            2,
            Kind::KIND_REQUEST,
            Operation::OPERATION_GET_CORE_SNAPSHOT,
        ),
        &SubscribeResponse::default(),
    )
    .await;
    let mut events = 0;
    loop {
        let (header, _) = peer.recv().await;
        match (header.kind.as_known(), header.request_id) {
            (Some(Kind::KIND_EVENT), 0) => events += 1,
            (Some(Kind::KIND_RESPONSE), 1) => {}
            (Some(Kind::KIND_RESPONSE), 2) => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(
        events < 20,
        "{events} replayed deltas were written after the cancel"
    );
}

/// Polls `cond` without reading from the peer; the server must make it true on its own.
async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !cond() {
        assert!(tokio::time::Instant::now() < end, "never: {what}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn cancel_frees_the_subscription_while_the_peer_is_not_reading() {
    let world = World::new(DeltaHubConfig::default());
    let long = "c".repeat(300);
    for i in 0..200 {
        world.change(workspace(&format!("ws-{i}"), &long));
    }
    let request = |request_id, kind: Kind, operation: Operation| Envelope {
        request_id,
        kind: kind.into(),
        operation: operation.into(),
        ..Default::default()
    };
    let subscribe = SubscribeRequest {
        since_revision: Some(0),
        expected_instance_id: Some(INSTANCE.into()),
        ..Default::default()
    };

    // An open subscription whose replay has the writer blocked on the full pipe.
    let mut peer = RawPeer::client_with_pipe(&world, 1024).await;
    peer.send(
        &request(1, Kind::KIND_REQUEST, Operation::OPERATION_SUBSCRIBE),
        &subscribe,
    )
    .await;
    eventually("subscribed", || world.hub.subscriber_count() == 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    peer.send(
        &request(1, Kind::KIND_CANCEL, Operation::OPERATION_SUBSCRIBE),
        &SubscribeResponse::default(),
    )
    .await;
    // Released while the peer still reads nothing.
    eventually("cancel released the subscription", || {
        world.hub.subscriber_count() == 0
    })
    .await;
    world.change(workspace("ws-late", "/late"));
    assert_eq!(world.hub.subscriber_count(), 0);
    drop(peer);

    // A cancel read before the writer reaches its Subscribe: the writer is blocked on a
    // snapshot reply, so the Subscribe is opened already cancelled.
    const PIPE: usize = 1024;
    let mut peer = RawPeer::client_with_pipe(&world, PIPE).await;
    peer.send(
        &request(
            1,
            Kind::KIND_REQUEST,
            Operation::OPERATION_GET_CORE_SNAPSHOT,
        ),
        &SubscribeResponse::default(),
    )
    .await;
    peer.send(
        &request(2, Kind::KIND_REQUEST, Operation::OPERATION_SUBSCRIBE),
        &subscribe,
    )
    .await;
    peer.send(
        &request(2, Kind::KIND_CANCEL, Operation::OPERATION_SUBSCRIBE),
        &SubscribeResponse::default(),
    )
    .await;
    peer.send(
        &request(
            3,
            Kind::KIND_REQUEST,
            Operation::OPERATION_GET_CORE_SNAPSHOT,
        ),
        &SubscribeResponse::default(),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    // Read all but one pipe's worth of the snapshot reply: the writer finishes it into a
    // full pipe and then blocks writing the Subscribe reply.
    let mut prefix = [0u8; 4];
    tokio::io::AsyncReadExt::read_exact(&mut peer.stream, &mut prefix)
        .await
        .unwrap();
    let total = 4 + u32::from_be_bytes(prefix) as usize;
    assert!(total > 4 * PIPE);
    let mut skip = vec![0u8; total - 4 - PIPE];
    tokio::io::AsyncReadExt::read_exact(&mut peer.stream, &mut skip)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        world.hub.subscriber_count(),
        0,
        "the early cancel left the subscription open behind its blocked reply"
    );
    let mut rest = vec![0u8; PIPE];
    tokio::io::AsyncReadExt::read_exact(&mut peer.stream, &mut rest)
        .await
        .unwrap();
    let mut events = 0;
    loop {
        let (header, _) = peer.recv().await;
        match (header.kind.as_known(), header.request_id) {
            (Some(Kind::KIND_RESPONSE), 2) => {}
            (Some(Kind::KIND_EVENT), 0) => events += 1,
            (Some(Kind::KIND_RESPONSE), 3) => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(
        events, 0,
        "a subscription cancelled before it opened replayed"
    );
    assert_eq!(world.hub.subscriber_count(), 0);
}

#[tokio::test]
async fn a_full_inbound_queue_closes_the_connection_and_frees_the_subscription() {
    let world = World::new(DeltaHubConfig::default());
    let long = "c".repeat(300);
    for i in 0..200 {
        world.change(workspace(&format!("ws-{i}"), &long));
    }
    let (client, server) = tokio::io::duplex(1024);
    let served = tokio::spawn({
        let world = Arc::clone(&world);
        async move {
            let identity = L1ServerIdentity::new(1, NODE, offer());
            let source: Arc<dyn CoreSnapshotSource> = world.clone();
            serve_l1_connection(server, Arc::clone(&world.hub), source, &identity).await
        }
    });
    let mut peer = RawPeer::handshake(client).await;
    let request = |request_id, kind: Kind, operation: Operation| Envelope {
        request_id,
        kind: kind.into(),
        operation: operation.into(),
        ..Default::default()
    };
    let limits = peer.limits;
    let frame = |header: &Envelope| {
        let mut out = BytesMut::new();
        encode_protobuf_frame(
            Layer::L1,
            header,
            &SubscribeResponse::default(),
            &limits,
            &mut out,
        )
        .unwrap();
        out
    };
    let subscribe = SubscribeRequest {
        since_revision: Some(0),
        expected_instance_id: Some(INSTANCE.into()),
        ..Default::default()
    };
    peer.send(
        &request(1, Kind::KIND_REQUEST, Operation::OPERATION_SUBSCRIBE),
        &subscribe,
    )
    .await;
    // The writer blocks on the replay: the peer reads nothing from here on.
    eventually("subscribed", || world.hub.subscriber_count() == 1).await;
    // More requests than the FIFO holds, then the CANCEL: a reader that waited for room
    // would never reach it.
    let mut burst = BytesMut::new();
    for request_id in 2..2 + 40 {
        burst.extend_from_slice(&frame(&request(
            request_id,
            Kind::KIND_REQUEST,
            Operation::OPERATION_GET_CORE_SNAPSHOT,
        )));
    }
    burst.extend_from_slice(&frame(&request(
        1,
        Kind::KIND_CANCEL,
        Operation::OPERATION_SUBSCRIBE,
    )));
    let _ = peer.stream.write_all(&burst).await;
    eventually("overload released the subscription", || {
        world.hub.subscriber_count() == 0
    })
    .await;
    let served = tokio::time::timeout(std::time::Duration::from_secs(5), served)
        .await
        .expect("the overloaded connection stayed open")
        .unwrap();
    assert!(
        matches!(served, Err(ServeError::InboundOverflow(_))),
        "{served:?}"
    );
    world.change(workspace("ws-late", "/late"));
    assert_eq!(world.hub.subscriber_count(), 0);
}

#[tokio::test]
async fn hello_deadline_covers_the_reply_to_a_peer_that_never_reads() {
    let world = World::new(DeltaHubConfig::default());
    let deadline = std::time::Duration::from_millis(100);
    let foreign = {
        let hello = br#"{"plane":"l0","epoch":1,"request":{"pid":3}}"#;
        let mut out = Vec::new();
        out.put_u32(u32::try_from(hello.len()).unwrap());
        out.extend_from_slice(hello);
        out
    };
    let good = encode_hello(&IpcHello::new(2, offer())).unwrap();
    for (hello, accepted) in [(good, true), (foreign, false)] {
        // Smaller than any Ack or rejection, so writing the reply blocks.
        let (mut client, server) = tokio::io::duplex(16);
        let mut identity = L1ServerIdentity::new(1, NODE, offer());
        identity.hello_deadline = deadline;
        let source: Arc<dyn CoreSnapshotSource> = world.clone();
        let hub = Arc::clone(&world.hub);
        let writer = tokio::spawn(async move {
            client.write_all(&hello).await.unwrap();
            // Holds the stream open without reading.
            std::future::pending::<()>().await;
            drop(client);
        });
        let started = tokio::time::Instant::now();
        let served = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            serve_l1_connection(server, hub, source, &identity),
        )
        .await
        .expect("the handshake outlived its deadline");
        assert!(started.elapsed() < deadline * 5, "{:?}", started.elapsed());
        if accepted {
            assert!(
                matches!(served, Err(ServeError::HelloTimeout(_))),
                "{served:?}"
            );
        } else {
            assert!(matches!(served, Err(ServeError::Hello(_))), "{served:?}");
        }
        writer.abort();
    }
}

#[tokio::test]
async fn hello_deadline_closes_silent_peers() {
    let world = World::new(DeltaHubConfig::default());
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let mut identity = L1ServerIdentity::new(1, NODE, offer());
    identity.hello_deadline = std::time::Duration::from_millis(50);
    let source: Arc<dyn CoreSnapshotSource> = world.clone();
    let hub = Arc::clone(&world.hub);
    let served = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        serve_l1_connection(server, hub, source, &identity),
    )
    .await
    .expect("the server gave up");
    assert!(
        matches!(served, Err(ServeError::HelloTimeout(_))),
        "{served:?}"
    );
    let mut rest = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut client, &mut rest)
        .await
        .unwrap();
    assert!(rest.is_empty(), "closed without a reply");

    // The client side: a daemon that never answers.
    let (client_end, _silent) = tokio::io::duplex(64 * 1024);
    let deadline = std::time::Duration::from_millis(50);
    let connected = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        L1Client::connect_within(client_end, offer(), deadline),
    )
    .await
    .expect("the client gave up");
    assert!(matches!(connected, Err(L1ClientError::HelloTimeout(_))));
}

fn small_l1_offer() -> Offer {
    let mut small = offer();
    for layer in &mut small.layers {
        if layer.layer == Layer::L1.as_byte() {
            layer.max_frame_len = BUSINESS_MIN_FRAME_LEN;
            layer.max_header_len = BUSINESS_MIN_HEADER_LEN;
        }
    }
    small
}

#[tokio::test]
async fn standard_replies_fit_the_business_floor() {
    let long_instance = "i".repeat(MAX_INSTANCE_ID_LEN - 21);
    let world = World::with_instance(&long_instance, DeltaHubConfig::default());
    world.change(workspace("ws-0", "/src"));
    let mut client = L1Client::connect(world.serve(64 * 1024), small_l1_offer())
        .await
        .unwrap();
    assert_eq!(
        client.session().business.unwrap().max_frame_len,
        BUSINESS_MIN_FRAME_LEN
    );
    // Subscribe response and replay at the floor.
    let cursor = Cursor {
        instance_id: long_instance.clone(),
        revision: 0,
    };
    client.subscribe(Some(&cursor)).await.unwrap();
    assert!(matches!(
        client.next_event().await.unwrap(),
        StreamEvent::Delta { revision: 1, .. }
    ));
    // TOO_LARGE error at the floor.
    world.change(workspace("ws-1", &"p".repeat(2048)));
    assert!(matches!(
        client.next_event().await,
        Err(L1ClientError::Remote {
            code: ErrorCode::ERROR_CODE_TOO_LARGE,
            ..
        })
    ));
    // ResyncRequired for a stale cursor at the floor.
    let stale = Cursor {
        instance_id: long_instance.clone(),
        revision: u64::MAX,
    };
    client.subscribe(Some(&stale)).await.unwrap();
    assert_eq!(
        client.next_event().await.unwrap(),
        StreamEvent::Resync(ResyncReason::RESYNC_REASON_REVISION_AHEAD_OF_DAEMON)
    );
    // ResyncRequired under the longest (restarted) stream id at the floor.
    client.subscribe(None).await.unwrap();
    assert!(world.hub.publish(&oversized_team_message()).is_err());
    assert_eq!(world.hub.instance_id().len(), long_instance.len() + 2);
    assert_eq!(
        client.next_event().await.unwrap(),
        StreamEvent::Resync(ResyncReason::RESYNC_REASON_DAEMON_RESTARTED)
    );
}

#[tokio::test]
async fn delta_over_the_negotiated_limit_ends_the_subscription() {
    let world = World::new(DeltaHubConfig::default());
    let mut small = offer();
    for layer in &mut small.layers {
        if layer.layer == Layer::L1.as_byte() {
            layer.max_frame_len = 1024;
        }
    }
    let mut client = L1Client::connect(world.serve(64 * 1024), small)
        .await
        .unwrap();
    client.subscribe(None).await.unwrap();
    world.change(workspace("ws-1", &"p".repeat(2048)));
    match client.next_event().await {
        Err(L1ClientError::Remote { code, .. }) => {
            assert_eq!(code, ErrorCode::ERROR_CODE_TOO_LARGE);
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(client.cursor().is_none());
    // The connection stays usable.
    client.subscribe(None).await.unwrap();
    world.change(pane("pane-1", "ws-1"));
    assert!(matches!(
        client.next_event().await.unwrap(),
        StreamEvent::Delta { revision: 2, .. }
    ));
}

/// A hand-driven peer for cases the client never produces.
struct RawPeer {
    stream: DuplexStream,
    frames: FrameReader,
    limits: tmate_protocol::epoch2::frame::FrameLimits,
}

impl RawPeer {
    async fn client(world: &Arc<World>) -> Self {
        Self::client_with_pipe(world, 64 * 1024).await
    }

    async fn client_with_pipe(world: &Arc<World>, capacity: usize) -> Self {
        Self::handshake(world.serve(capacity)).await
    }

    async fn handshake(mut stream: DuplexStream) -> Self {
        stream
            .write_all(&encode_hello(&IpcHello::new(2, offer())).unwrap())
            .await
            .unwrap();
        let ack: IpcHelloAck = decode_hello(&read_hello_async(&mut stream).await.unwrap()).unwrap();
        let limits = ack.session.frame_limits();
        Self {
            stream,
            frames: FrameReader::new(limits),
            limits,
        }
    }

    async fn send<M: Message>(&mut self, header: &Envelope, body: &M) {
        let mut out = BytesMut::new();
        encode_protobuf_frame(Layer::L1, header, body, &self.limits, &mut out).unwrap();
        self.stream.write_all(&out).await.unwrap();
    }

    async fn recv(&mut self) -> (Envelope, bytes::Bytes) {
        let frame = self.frames.next(&mut self.stream).await.unwrap().unwrap();
        (frame.decode_header().unwrap(), frame.body)
    }
}

#[tokio::test]
async fn unknown_operations_and_kinds_are_answered_with_errors() {
    let world = World::new(DeltaHubConfig::default());
    let mut peer = RawPeer::client(&world).await;
    let cases = [
        (Kind::KIND_REQUEST, 77, ErrorCode::ERROR_CODE_UNSUPPORTED),
        (Kind::KIND_RESPONSE, 1, ErrorCode::ERROR_CODE_INVALID),
    ];
    for (request_id, (kind, operation, code)) in (10u64..).zip(cases) {
        let header = Envelope {
            request_id,
            kind: kind.into(),
            operation: buffa::EnumValue::from(operation),
            ..Default::default()
        };
        peer.send(&header, &SubscribeResponse::default()).await;
        let (reply, body) = peer.recv().await;
        assert_eq!(reply.request_id, request_id);
        assert_eq!(reply.kind.as_known(), Some(Kind::KIND_ERROR));
        assert_eq!(
            ErrorBody::decode_from_slice(&body).unwrap().code.as_known(),
            Some(code)
        );
    }
}

#[tokio::test]
async fn a_second_subscription_on_one_connection_is_rejected() {
    let world = World::new(DeltaHubConfig::default());
    let mut peer = RawPeer::client(&world).await;
    for request_id in [1, 2] {
        let header = Envelope {
            request_id,
            kind: Kind::KIND_REQUEST.into(),
            operation: Operation::OPERATION_SUBSCRIBE.into(),
            ..Default::default()
        };
        peer.send(&header, &SubscribeResponse::default()).await;
    }
    assert_eq!(
        peer.recv().await.0.kind.as_known(),
        Some(Kind::KIND_RESPONSE)
    );
    let (reply, body) = peer.recv().await;
    assert_eq!(reply.request_id, 2);
    assert_eq!(
        ErrorBody::decode_from_slice(&body).unwrap().code.as_known(),
        Some(ErrorCode::ERROR_CODE_INVALID)
    );
}

#[tokio::test]
async fn foreign_epoch1_hello_is_rejected() {
    let world = World::new(DeltaHubConfig::default());
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let identity = L1ServerIdentity::new(1, NODE, offer());
    let source: Arc<dyn CoreSnapshotSource> = world.clone();
    let task = tokio::spawn({
        let hub = Arc::clone(&world.hub);
        async move { serve_l1_connection(server, hub, source, &identity).await }
    });
    let hello = br#"{"plane":"l0","epoch":1,"request":{"pid":3}}"#;
    let mut out = Vec::new();
    out.put_u32(u32::try_from(hello.len()).unwrap());
    out.extend_from_slice(hello);
    client.write_all(&out).await.unwrap();
    let reply = read_hello_async(&mut client).await.unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(reply["epoch"], 2, "{reply}");
    assert!(
        reply["message"].as_str().unwrap().contains("foreign"),
        "{reply}"
    );
    assert!(matches!(task.await.unwrap(), Err(ServeError::Hello(_))));
}

/// A hand-driven daemon for the client's own checks.
struct FakeDaemon {
    stream: DuplexStream,
    frames: FrameReader,
    limits: tmate_protocol::epoch2::frame::FrameLimits,
}

impl FakeDaemon {
    async fn start() -> (Self, L1Client<DuplexStream>) {
        let (client_end, mut stream) = tokio::io::duplex(64 * 1024);
        let client = tokio::spawn(L1Client::connect(client_end, offer()));
        let hello: IpcHello = decode_hello(&read_hello_async(&mut stream).await.unwrap()).unwrap();
        let session = negotiate(HelloPath::Ipc, &offer(), &hello.request.offer).unwrap();
        let limits = session.frame_limits();
        stream
            .write_all(&encode_hello(&IpcHelloAck::new(1, NODE, offer(), session)).unwrap())
            .await
            .unwrap();
        let client = client.await.unwrap().unwrap();
        let daemon = Self {
            stream,
            frames: FrameReader::new(limits),
            limits,
        };
        (daemon, client)
    }

    async fn recv(&mut self) -> Envelope {
        let frame = self.frames.next(&mut self.stream).await.unwrap().unwrap();
        frame.decode_header().unwrap()
    }

    async fn send_raw(&mut self, header: &Envelope, body: &[u8]) {
        let header = header.encode_to_vec();
        let mut out = BytesMut::with_capacity(PREFIX_LEN + header.len() + body.len());
        out.put_u32(u32::try_from(1 + 4 + header.len() + body.len()).unwrap());
        out.put_u8(Layer::L1.as_byte());
        out.put_u32(u32::try_from(header.len()).unwrap());
        out.extend_from_slice(&header);
        out.extend_from_slice(body);
        self.stream.write_all(&out).await.unwrap();
    }

    async fn event(&mut self, revision: Option<u64>, instance_id: &str, body: &[u8]) {
        let header = Envelope {
            kind: Kind::KIND_EVENT.into(),
            operation: Operation::OPERATION_SUBSCRIBE.into(),
            revision,
            instance_id: Some(instance_id.into()),
            ..Default::default()
        };
        self.send_raw(&header, body).await;
    }

    /// Accepts the client's Subscribe at `revision`; returns its request id.
    async fn accept_subscribe(&mut self, revision: u64) -> u64 {
        let request = self.recv().await;
        assert_eq!(
            request.operation.as_known(),
            Some(Operation::OPERATION_SUBSCRIBE)
        );
        let header = Envelope {
            request_id: request.request_id,
            kind: Kind::KIND_RESPONSE.into(),
            operation: Operation::OPERATION_SUBSCRIBE.into(),
            revision: Some(revision),
            instance_id: Some(INSTANCE.into()),
            ..Default::default()
        };
        let mut out = BytesMut::new();
        encode_protobuf_frame(
            Layer::L1,
            &header,
            &SubscribeResponse::default(),
            &self.limits,
            &mut out,
        )
        .unwrap();
        self.stream.write_all(&out).await.unwrap();
        request.request_id
    }
}

fn encoded(event: Event) -> Vec<u8> {
    SubscriptionEvent {
        event: Some(event),
        ..Default::default()
    }
    .encode_to_vec()
}

#[tokio::test]
async fn client_detects_gaps_and_cancels_the_subscription() {
    let cases: [(Option<u64>, &str, ResyncReason); 4] = [
        (
            Some(12),
            INSTANCE,
            ResyncReason::RESYNC_REASON_REVISION_GAP_DETECTED,
        ),
        (
            Some(10),
            INSTANCE,
            ResyncReason::RESYNC_REASON_REVISION_GAP_DETECTED,
        ),
        (
            None,
            INSTANCE,
            ResyncReason::RESYNC_REASON_REVISION_GAP_DETECTED,
        ),
        (
            Some(11),
            "instance-b",
            ResyncReason::RESYNC_REASON_DAEMON_RESTARTED,
        ),
    ];
    for (revision, instance_id, reason) in cases {
        let (mut daemon, mut client) = FakeDaemon::start().await;
        let subscribe = tokio::spawn(async move {
            client.subscribe(None).await.unwrap();
            client
        });
        let request_id = daemon.accept_subscribe(10).await;
        let mut client = subscribe.await.unwrap();
        daemon
            .event(revision, instance_id, &encoded(pane("pane-1", "ws-1")))
            .await;
        assert_eq!(
            client.next_event().await.unwrap(),
            StreamEvent::Resync(reason)
        );
        assert!(client.cursor().is_none());
        let cancel = daemon.recv().await;
        assert_eq!(cancel.kind.as_known(), Some(Kind::KIND_CANCEL));
        assert_eq!(cancel.request_id, request_id);
    }
}

#[tokio::test]
async fn client_skips_unknown_deltas_and_advances_the_cursor() {
    let (mut daemon, mut client) = FakeDaemon::start().await;
    let subscribe = tokio::spawn(async move {
        client.subscribe(None).await.unwrap();
        client
    });
    daemon.accept_subscribe(10).await;
    let mut client = subscribe.await.unwrap();
    // Field 99 (length-delimited, empty): a oneof variant from a newer daemon.
    daemon.event(Some(11), INSTANCE, &[0x9a, 0x06, 0x00]).await;
    daemon
        .event(Some(12), INSTANCE, &encoded(pane("pane-1", "ws-1")))
        .await;
    assert_eq!(
        client.next_event().await.unwrap(),
        StreamEvent::Skipped { revision: 11 }
    );
    assert!(matches!(
        client.next_event().await.unwrap(),
        StreamEvent::Delta { revision: 12, .. }
    ));
}

fn team_message(id: &str) -> Event {
    Event::TeamMessageAppended(Box::new(TeamMessage {
        message_id: id.into(),
        team_id: "team-1".into(),
        body: "hello".into(),
        ..Default::default()
    }))
}

#[tokio::test]
async fn delta_tail_shows_a_repeated_team_message_once() {
    let world = World::new(DeltaHubConfig::default());
    world.change(workspace("ws-1", "/repo"));
    let mut tail = DeltaTail::connect(world.serve(64 * 1024), offer())
        .await
        .unwrap();
    assert_eq!(tail.mirror(), &world.mirror(), "snapshot first");
    world.change(team_message("tmsg-1"));
    // The owner announces the same message again (Append is idempotent by message ID).
    world.change(team_message("tmsg-1"));
    world.change(team_message("tmsg-2"));
    let mut shown = Vec::new();
    for _ in 0..2 {
        match tail.next().await.unwrap() {
            TailEvent::Delta {
                event: Event::TeamMessageAppended(m),
                ..
            } => shown.push(m.message_id.clone()),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(shown, ["tmsg-1", "tmsg-2"]);
    assert_eq!(
        tail.cursor().unwrap().revision,
        world.hub.current_revision(),
        "the repeat still advanced the cursor"
    );
}

#[tokio::test]
async fn delta_tail_recovers_a_resync_with_one_snapshot_and_keeps_tailing() {
    let world = World::new(DeltaHubConfig {
        subscriber_queue: 4,
        ..DeltaHubConfig::default()
    });
    // A small pipe the tail does not drain: the subscriber falls behind and is lagged.
    let mut tail = DeltaTail::connect(world.serve(512), offer()).await.unwrap();
    let long = "x".repeat(200);
    for i in 0..64 {
        world.change(workspace(&format!("ws-{i}"), &long));
        tokio::task::yield_now().await;
    }
    let reason = loop {
        match tail.next().await.unwrap() {
            TailEvent::Delta { .. } => {}
            TailEvent::Resynced(reason) => break reason,
            TailEvent::Skipped { .. } => panic!("no unknown deltas were sent"),
        }
    };
    assert_eq!(reason, ResyncReason::RESYNC_REASON_EVENT_STREAM_LAGGED);
    assert_eq!(tail.resyncs(), 1);
    assert_eq!(tail.mirror(), &world.mirror(), "reloaded from the snapshot");
    assert_eq!(
        tail.cursor().unwrap().revision,
        world.hub.current_revision(),
        "resubscribed from the new snapshot"
    );
    world.change(pane("pane-1", "ws-1"));
    assert!(matches!(
        tail.next().await.unwrap(),
        TailEvent::Delta {
            event: Event::PaneUpserted(_),
            ..
        }
    ));
    assert_eq!(tail.mirror(), &world.mirror());
}
