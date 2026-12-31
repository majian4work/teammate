//! Remote output pump lifecycle across a peer going Offline and back Online.
#![cfg(test)]

use super::*;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex as StdMutex};
use tokio::sync::{Notify, mpsc};

/// Test seam: a pump about to re-judge an Offline-routed failure reports it and waits for
/// `go`, so a test can interleave reconnect reconciliation deterministically.
struct RejudgeGate {
    reached: mpsc::UnboundedSender<()>,
    go: Arc<Notify>,
}

static REJUDGE_GATES: LazyLock<StdMutex<HashMap<String, RejudgeGate>>> =
    LazyLock::new(Default::default);
static OWNER_REPLIES: LazyLock<StdMutex<HashMap<String, ClientResponse>>> =
    LazyLock::new(Default::default);
static OWNER_READS: LazyLock<StdMutex<HashMap<String, mpsc::UnboundedSender<()>>>> =
    LazyLock::new(Default::default);

/// Test seam: a pump is sending a read of `pane_id` to the Online owner.
pub(crate) fn owner_read_issued(pane_id: &str) {
    if let Some(tx) = OWNER_READS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(pane_id)
    {
        let _ = tx.send(());
    }
}

fn observe_owner_reads(pane_id: &str) -> mpsc::UnboundedReceiver<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    OWNER_READS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pane_id.to_string(), tx);
    rx
}

async fn next_owner_read(reads: &mut mpsc::UnboundedReceiver<()>, why: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), reads.recv())
        .await
        .expect(why)
        .unwrap();
}

fn set_owner_reply(pane_id: &str, reply: ClientResponse) {
    OWNER_REPLIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pane_id.to_string(), reply);
}

fn owner_error(code: &str) -> ClientResponse {
    ClientResponse::Error {
        code: code.into(),
        message: "no such pane on the owner".into(),
    }
}

pub(crate) async fn rejudge_gate(pane_id: &str) {
    let gate = REJUDGE_GATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(pane_id);
    if let Some(gate) = gate {
        let _ = gate.reached.send(());
        gate.go.notified().await;
    }
}

/// Test seam: the reply the Online owner gives to a pump's forwarded read of `pane_id`.
pub(crate) fn owner_reply_override(pane_id: &str) -> Option<ClientResponse> {
    OWNER_REPLIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(pane_id)
        .cloned()
}

fn install_rejudge_gate(pane_id: &str) -> (mpsc::UnboundedReceiver<()>, Arc<Notify>) {
    let (reached, rx) = mpsc::unbounded_channel();
    let go = Arc::new(Notify::new());
    REJUDGE_GATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            pane_id.to_string(),
            RejudgeGate {
                reached,
                go: Arc::clone(&go),
            },
        );
    (rx, go)
}

async fn engine_with_viewed_remote_pane(
    dir: &std::path::Path,
    pane_id: &str,
    peer_status: ServerStatus,
    peer_addr: String,
) -> (Arc<TmatedEngine>, ServerRecord) {
    let cfg = DaemonConfig {
        data_dir: dir.join("data"),
        config_dir: dir.join("config"),
        ipc_endpoint: dir.join("tmated.sock").display().to_string(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        node_name: Some(format!("viewer-{pane_id}")),
        repo_root_hint: None,
        runner_binary: None,
        sandbox_mode: true,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let server = ServerRecord {
        id: "peer".into(),
        display_name: "peer".into(),
        node_id: Some("node-peer".into()),
        source: ServerSource::Custom,
        status: peer_status,
        mesh_addr: Some(peer_addr),
        ..Default::default()
    };
    engine.store.upsert_server(&server).unwrap();
    engine
        .store
        .upsert_pane(&PaneRecord {
            id: pane_id.into(),
            workspace_id: "ws-remote".into(),
            server_id: "node-peer".into(),
            status: PaneStatus::Running,
            runner_id: Some("run-remote".into()),
            ..Default::default()
        })
        .unwrap();
    engine.active_l1_subscribers.fetch_add(1, Ordering::SeqCst);
    engine
        .l1_subscriber_visible
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(1, [pane_id.to_string()].into_iter().collect());
    (engine, server)
}

async fn wait_deregistered(engine: &TmatedEngine, pane_id: &str, why: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while engine
        .pane_output_pumps
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(pane_id)
    {
        assert!(tokio::time::Instant::now() < deadline, "{why}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn pump_registered(engine: &TmatedEngine, pane_id: &str) -> bool {
    engine
        .pane_output_pumps
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(pane_id)
        .is_some_and(|h| !h.is_finished())
}

/// Reconnect reconciliation can run `spawn_pane_output_pump` while the pump that failed with
/// `pane_inactive` during the Offline window is still registered, so it skips. The old pump must
/// then re-judge under the pump-map lock and keep running instead of deregistering, otherwise a
/// viewed remote pane is left without a pump until some unrelated event rebuilds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_pump_failing_while_offline_keeps_running_when_peer_is_back() {
    let dir = tempfile::tempdir().unwrap();
    // A peer that accepts Mesh connections but never answers: once Online, the pump's forwarded
    // read just stays in flight instead of failing (and flipping the peer Offline again).
    let silent_peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer_addr = silent_peer.local_addr().unwrap().to_string();
    let pane_id = "pane-remote-rejudge";
    let (engine, mut server) =
        engine_with_viewed_remote_pane(dir.path(), pane_id, ServerStatus::Offline, peer_addr).await;
    let (mut reached, go) = install_rejudge_gate(pane_id);
    let mut owner_reads = observe_owner_reads(pane_id);

    engine.spawn_pane_output_pump(pane_id.to_string());
    // The Offline-routed read failed with `pane_inactive`; the pump is about to re-judge.
    tokio::time::timeout(std::time::Duration::from_secs(5), reached.recv())
        .await
        .expect("the pump reaches its Offline failure branch")
        .unwrap();
    // Reconnect: the peer is Online again and reconciliation finds the old pump registered,
    // so it skips spawning a new one.
    server.status = ServerStatus::Online;
    engine.store.upsert_server(&server).unwrap();
    engine.ensure_pane_output_pumps();
    assert!(pump_registered(&engine, pane_id));
    go.notify_one();
    // The re-judged pump keeps running and sends its next read to the Online owner, where it
    // stays in flight.
    next_owner_read(
        &mut owner_reads,
        "the kept pump reads from the Online owner",
    )
    .await;
    assert!(
        pump_registered(&engine, pane_id),
        "the old pump must keep running for a viewed pane on an Online peer"
    );

    let _ = engine.shutdown_tx.send(true);
    drop(silent_peer);
}

/// An Online owner that answers `not_found` has confirmed the mirror is stale (e.g. reinstalled
/// with an empty database): the pump stops instead of probing every 2s while the pane stays shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_pump_stops_when_the_online_owner_confirms_the_pane_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let silent_peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer_addr = silent_peer.local_addr().unwrap().to_string();
    let pane_id = "pane-owner-gone";
    set_owner_reply(pane_id, owner_error("not_found"));
    let (engine, _) =
        engine_with_viewed_remote_pane(dir.path(), pane_id, ServerStatus::Online, peer_addr).await;
    engine.spawn_pane_output_pump(pane_id.to_string());
    wait_deregistered(
        &engine,
        pane_id,
        "an owner-confirmed missing pane must not be probed forever",
    )
    .await;
    assert!(
        engine.remote_pump_should_run(pane_id),
        "still viewed on an Online peer: only the owner's answer stopped it"
    );
    let _ = engine.shutdown_tx.send(true);
    drop(silent_peer);
}

/// `pane_inactive` only says the owner has no runner right now (a restore in progress, or a late
/// reply racing a reconnect that the pump deduplicated): the pump keeps reading and resumes once
/// the owner answers again; only a run of such answers stops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_pump_survives_a_transient_pane_inactive_from_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let silent_peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer_addr = silent_peer.local_addr().unwrap().to_string();
    let pane_id = "pane-owner-restoring";
    set_owner_reply(pane_id, owner_error("pane_inactive"));
    let mut owner_reads = observe_owner_reads(pane_id);
    let (engine, _) =
        engine_with_viewed_remote_pane(dir.path(), pane_id, ServerStatus::Online, peer_addr).await;
    engine.spawn_pane_output_pump(pane_id.to_string());
    // Seed read plus two looped reads, all answered `pane_inactive`.
    for _ in 0..3 {
        next_owner_read(&mut owner_reads, "the pump keeps asking the owner").await;
        assert!(pump_registered(&engine, pane_id));
    }
    // The runner is back: the owner's next answer is a normal frame and the pump carries on.
    set_owner_reply(
        pane_id,
        ClientResponse::Terminal(TerminalChunk {
            pane_id: pane_id.into(),
            next_offset: 7,
            data: Vec::new(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        }),
    );
    for _ in 0..2 {
        next_owner_read(&mut owner_reads, "the pump keeps reading after recovery").await;
        assert!(pump_registered(&engine, pane_id));
    }
    // A stale mirror whose owner never gets a runner back is not probed forever.
    set_owner_reply(pane_id, owner_error("pane_inactive"));
    wait_deregistered(
        &engine,
        pane_id,
        "a run of pane_inactive answers stops the pump",
    )
    .await;
    let _ = engine.shutdown_tx.send(true);
    drop(silent_peer);
}

/// Without a viewer (or with the peer still Offline) the failing pump deregisters as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_pump_failing_while_offline_exits_when_nothing_should_run() {
    let dir = tempfile::tempdir().unwrap();
    let pane_id = "pane-remote-exit";
    let (engine, _) = engine_with_viewed_remote_pane(
        dir.path(),
        pane_id,
        ServerStatus::Offline,
        "127.0.0.1:9".into(),
    )
    .await;
    engine.spawn_pane_output_pump(pane_id.to_string());
    wait_deregistered(
        &engine,
        pane_id,
        "an Offline peer's pump must not keep spinning",
    )
    .await;
    let _ = engine.shutdown_tx.send(true);
}
