//! Remote output pump lifecycle across a peer going Offline and back Online.
#![cfg(test)]

use super::*;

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
    let cfg = DaemonConfig {
        data_dir: dir.path().join("data"),
        config_dir: dir.path().join("config"),
        ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        node_name: Some("pump-rejudge".into()),
        repo_root_hint: None,
        runner_binary: None,
        sandbox_mode: true,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    // A peer that accepts Mesh connections but never answers: once Online, the pump's forwarded
    // read just stays in flight instead of failing (and flipping the peer Offline again).
    let silent_peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer_addr = silent_peer.local_addr().unwrap().to_string();
    let mut server = ServerRecord {
        id: "peer".into(),
        display_name: "peer".into(),
        node_id: Some("node-peer".into()),
        source: ServerSource::Custom,
        status: ServerStatus::Offline,
        mesh_addr: Some(peer_addr),
        ..Default::default()
    };
    engine.store.upsert_server(&server).unwrap();
    let pane_id = "pane-remote-rejudge";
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

    engine.spawn_pane_output_pump(pane_id.to_string());
    {
        let map = engine
            .pane_output_pumps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // While Offline the pump's read fails with `pane_inactive` and it waits for this lock.
        std::thread::sleep(std::time::Duration::from_millis(300));
        // Reconnect: the peer is Online again and reconciliation finds the old pump registered.
        server.status = ServerStatus::Online;
        engine.store.upsert_server(&server).unwrap();
        assert!(map.get(pane_id).is_some_and(|h| !h.is_finished()));
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        pump_registered(&engine, pane_id),
        "the old pump must keep running for a viewed pane on an Online peer"
    );

    let _ = engine.shutdown_tx.send(true);
    drop(silent_peer);
}

/// Without a viewer (or with the peer still Offline) the failing pump deregisters as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_pump_failing_while_offline_exits_when_nothing_should_run() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = DaemonConfig {
        data_dir: dir.path().join("data"),
        config_dir: dir.path().join("config"),
        ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        node_name: Some("pump-exit".into()),
        repo_root_hint: None,
        runner_binary: None,
        sandbox_mode: true,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    engine
        .store
        .upsert_server(&ServerRecord {
            id: "peer".into(),
            display_name: "peer".into(),
            node_id: Some("node-peer".into()),
            source: ServerSource::Custom,
            status: ServerStatus::Offline,
            mesh_addr: Some("127.0.0.1:9".into()),
            ..Default::default()
        })
        .unwrap();
    let pane_id = "pane-remote-exit";
    engine
        .store
        .upsert_pane(&PaneRecord {
            id: pane_id.into(),
            workspace_id: "ws-remote".into(),
            server_id: "node-peer".into(),
            status: PaneStatus::Running,
            ..Default::default()
        })
        .unwrap();
    engine.active_l1_subscribers.fetch_add(1, Ordering::SeqCst);
    engine
        .l1_subscriber_visible
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(1, [pane_id.to_string()].into_iter().collect());
    engine.spawn_pane_output_pump(pane_id.to_string());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while pump_registered(&engine, pane_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "an Offline peer's pump must not keep spinning"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        !engine
            .pane_output_pumps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(pane_id)
    );
    let _ = engine.shutdown_tx.send(true);
}
