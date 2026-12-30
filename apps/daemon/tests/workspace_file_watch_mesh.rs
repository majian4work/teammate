//! Two-node Mesh E2E test for FU54 (Files panel live refresh):
//! Verifies that a remote viewer daemon forwards `WatchWorkspaceFiles` to the owner daemon,
//! receives a debounced `MeshFrame::WorkspaceFilesChanged` invalidation over mTLS Mesh when
//! files are created/deleted on the owner's disk, re-emits `workspace.files_changed` on its
//! local L1 subscription stream, and cleanly unwatches when the viewer releases the watch.

use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, SubscriptionMessage, TmateClient};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

#[tokio::test]
async fn remote_viewer_receives_owner_push_invalidation_over_mesh() {
    let tmp_viewer = tempdir().unwrap();
    let tmp_owner = tempdir().unwrap();
    let watched_dir = tmp_owner.path().join("project");
    let sub_dir = watched_dir.join("src");
    std::fs::create_dir_all(&sub_dir).unwrap();

    let data_v = tmp_viewer.path().join("data");
    let cfg_v = tmp_viewer.path().join("config");
    let ipc_v = default_ipc_endpoint(&data_v, true);

    let data_o = tmp_owner.path().join("data");
    let cfg_o = tmp_owner.path().join("config");
    let ipc_o = default_ipc_endpoint(&data_o, true);

    let engine_v = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_v.clone(),
        config_dir: cfg_v,
        ipc_endpoint: ipc_v.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("viewer-node".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();

    let engine_o = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_o.clone(),
        config_dir: cfg_o,
        ipc_endpoint: ipc_o.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("owner-node".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();

    let task_v = tokio::spawn(run_daemon(engine_v.clone()));
    let task_o = tokio::spawn(run_daemon(engine_o.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let client_v = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc_v,
        data_dir: Some(data_v),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    let client_o = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc_o,
        data_dir: Some(data_o),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    // Create a real workspace on the owner daemon and sync it to the viewer so the viewer
    // recognizes `owner-node` as the authoritative workspace owner.
    let ws = client_o
        .scan_workspace(
            "local".into(),
            watched_dir.to_string_lossy().into_owned(),
            Some("project".into()),
        )
        .await
        .expect("scan workspace on owner");

    // Pair viewer -> owner over mTLS Mesh and sync workspace metadata.
    let (token, owner_mesh_addr) = client_o.create_join_token().await.unwrap();
    client_v.join_peer(owner_mesh_addr, token).await.unwrap();
    let _ = client_v.sync_mesh_now().await;
    let _ = client_o.sync_mesh_now().await;

    // Open L1 subscription stream on the viewer daemon.
    let st = client_v.status().await.unwrap();
    let mut sub = client_v
        .subscribe(st.current_revision, Some(st.instance_id), Vec::new())
        .await
        .unwrap();

    // Viewer subscribes to owner's `project/src` directory via Mesh forwarding.
    client_v
        .watch_workspace_files(
            ws.id.clone(),
            watched_dir.to_string_lossy().into_owned(),
            Some("owner-node".into()),
            "src".into(),
            "desktop-viewer-1".into(),
            Some(60),
        )
        .await
        .expect("remote watch should succeed");

    // Mutate files on the owner's disk inside `src/`.
    std::fs::write(sub_dir.join("hello.rs"), "fn main() {}").unwrap();
    std::fs::write(sub_dir.join("world.rs"), "pub fn hi() {}").unwrap();

    // Viewer must receive the debounced `workspace.files_changed` event on its L1 stream.
    let mut received = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), sub.next()).await {
            Ok(Some(SubscriptionMessage::Event(ev)))
                if ev.event_type == "workspace.files_changed" =>
            {
                received = Some(ev);
                break;
            }
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(_) => continue,
        }
    }
    let ev = received.expect("viewer should receive workspace.files_changed invalidation");
    assert_eq!(ev.entity_id, ws.id);
    assert_eq!(
        ev.payload.get("workspace_id").and_then(|v| v.as_str()),
        Some(ws.id.as_str())
    );
    assert_eq!(
        ev.payload.get("rel_dir").and_then(|v| v.as_str()),
        Some("src")
    );

    // Non-owner peer (and unknown/local workspaces) must be rejected by inbound owner check.
    let forged_unknown = engine_v
        .handle_mesh_frame(
            tmate_protocol::MeshFrame::WorkspaceFilesChanged {
                workspace_id: "ws-does-not-exist".into(),
                rel_dir: "src".into(),
            },
            Some(&engine_o.node_id),
        )
        .await;
    assert!(
        matches!(
            forged_unknown,
            tmate_protocol::MeshFrame::Unsupported { .. }
        ),
        "expected Unsupported for unknown workspace, got {forged_unknown:?}"
    );
    let local_ws = client_v
        .scan_workspace(
            "local".into(),
            tmp_viewer.path().to_string_lossy().into_owned(),
            Some("local-only".into()),
        )
        .await
        .expect("scan local workspace on viewer");
    let forged_local = engine_v
        .handle_mesh_frame(
            tmate_protocol::MeshFrame::WorkspaceFilesChanged {
                workspace_id: local_ws.id.clone(),
                rel_dir: String::new(),
            },
            Some(&engine_o.node_id),
        )
        .await;
    assert!(
        matches!(forged_local, tmate_protocol::MeshFrame::Unsupported { .. }),
        "expected Unsupported when remote peer claims local workspace, got {forged_local:?}"
    );

    // Unwatch cleanly over Mesh.
    client_v
        .unwatch_workspace_files(
            ws.id,
            Some("owner-node".into()),
            "src".into(),
            "desktop-viewer-1".into(),
        )
        .await
        .expect("remote unwatch should succeed");

    drop(sub);
    let _ = client_v.shutdown_daemon().await;
    let _ = client_o.shutdown_daemon().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task_v).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task_o).await;
}
