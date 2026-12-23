//! Verifies `ListServers` collapses a `~/.ssh/config`/Custom alias that merely loops back to
//! localhost into the daemon's own `local` entry, flagging the surviving row `is_local_alias`.

use std::time::Duration;
use teammate_client::{ClientOptions, TeammateClient};
use teammate_server_core::{DaemonConfig, TeammatedEngine, default_ipc_endpoint, run_daemon};
use tempfile::tempdir;

#[tokio::test]
async fn ssh_alias_pointing_at_localhost_is_merged_into_local_entry() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: None,
        repo_root_hint: None,
    };

    let engine = TeammatedEngine::initialize(cfg).await.unwrap();
    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TeammateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    // Simulate the user adding an SSH-aliased server named "bmg-dev" that actually targets the
    // very same physical machine over loopback.
    client
        .add_custom_server(
            "bmg-dev".into(),
            "bmg-dev".into(),
            "localhost".into(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let servers = client.list_servers().await.unwrap();

    // No separate "local" row should remain once merged, and no duplicate "bmg-dev" row either —
    // just the single surviving, merged entry.
    assert!(servers.iter().all(|s| s.id != "local"));
    let merged = servers
        .iter()
        .find(|s| s.id == "bmg-dev")
        .expect("merged bmg-dev row should survive");
    assert!(merged.is_local_alias);
    assert_eq!(merged.status, teammate_domain::ServerStatus::Online);

    daemon_task.abort();
}

#[tokio::test]
async fn self_joined_mesh_peer_with_matching_node_id_is_dropped_from_list() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: None,
        repo_root_hint: None,
    };

    let engine = TeammatedEngine::initialize(cfg).await.unwrap();

    // Simulate this node having joined its own Mesh (e.g. `tmate join` accidentally targeting
    // itself): the resulting peer record carries this daemon's own `node_id`.
    let self_join_ghost = teammate_domain::ServerRecord {
        id: "majian-desk".into(),
        node_id: Some(engine.node_id.clone()),
        display_name: "majian-desk".into(),
        source: teammate_domain::ServerSource::MeshPeer,
        status: teammate_domain::ServerStatus::Online,
        ..Default::default()
    };
    engine.store.upsert_server(&self_join_ghost).unwrap();

    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TeammateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let servers = client.list_servers().await.unwrap();
    assert!(
        servers.iter().all(|s| s.id != "majian-desk"),
        "self-join ghost (matching node_id) should be dropped, got: {servers:?}"
    );
    assert!(servers.iter().any(|s| s.id == "local"));

    daemon_task.abort();
}

#[tokio::test]
async fn distinct_offline_peer_sharing_hostname_is_not_hidden() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: None,
        repo_root_hint: None,
    };

    let engine = TeammatedEngine::initialize(cfg).await.unwrap();

    // A genuinely different `teammated` identity (different node_id) that merely happens to run
    // on a host with the same OS hostname (common in dev/test fixtures, or containers) must stay
    // visible even while Offline — hostname alone must never cause it to be hidden.
    let local = engine
        .store
        .get_server("local")
        .unwrap()
        .expect("local server record should exist");
    let distinct_peer = teammate_domain::ServerRecord {
        id: "majian-desk".into(),
        node_id: Some("node-genuinely-different".into()),
        display_name: "majian-desk".into(),
        source: teammate_domain::ServerSource::MeshPeer,
        status: teammate_domain::ServerStatus::Offline,
        capabilities: local.capabilities.clone(),
        ..Default::default()
    };
    engine.store.upsert_server(&distinct_peer).unwrap();

    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TeammateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let servers = client.list_servers().await.unwrap();
    assert!(
        servers.iter().any(|s| s.id == "majian-desk"),
        "a genuinely distinct offline peer must stay visible, got: {servers:?}"
    );

    daemon_task.abort();
}

#[tokio::test]
async fn remove_server_explicitly_forgets_a_stale_record() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: None,
        repo_root_hint: None,
    };

    let engine = TeammatedEngine::initialize(cfg).await.unwrap();
    let stale = teammate_domain::ServerRecord {
        id: "majian-desk".into(),
        node_id: Some("node-stale-identity".into()),
        display_name: "majian-desk".into(),
        source: teammate_domain::ServerSource::MeshPeer,
        status: teammate_domain::ServerStatus::Offline,
        ..Default::default()
    };
    engine.store.upsert_server(&stale).unwrap();

    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TeammateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    assert!(
        client
            .list_servers()
            .await
            .unwrap()
            .iter()
            .any(|s| s.id == "majian-desk")
    );

    client.remove_server("majian-desk".into()).await.unwrap();

    let servers = client.list_servers().await.unwrap();
    assert!(servers.iter().all(|s| s.id != "majian-desk"));

    daemon_task.abort();
}
