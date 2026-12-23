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
