//! Two-node Mesh E2E for the delegation tree (`docs/design/todo/DELEGATION_TREE.md`):
//! a parent on node A opens a child with a task on node B; B stores `spawn`, binds the launch
//! Dispatch and delivers the task to the child's PTY; a foreign parent is rejected; and the
//! parent's exit cascades to the remote child.

use std::time::Duration;

use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{PaneRecord, PaneStatus, RuntimeKind};
use tmate_protocol::{ClientRequest, PaneSpawnRequest};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

async fn start(dir: &std::path::Path, name: &str) -> (std::sync::Arc<TmatedEngine>, TmateClient) {
    let data = dir.join("data");
    let ipc = default_ipc_endpoint(&data, true);
    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data.clone(),
        config_dir: dir.join("config"),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some(name.into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();
    tokio::spawn(run_daemon(engine.clone()));
    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc,
        data_dir: Some(data),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    (engine, client)
}

fn parent_pane(id: &str, server_id: &str) -> PaneRecord {
    PaneRecord {
        id: id.into(),
        server_id: server_id.into(),
        workspace_id: "ws-parent".into(),
        workspace_name: "coord".into(),
        workspace_num: 1,
        tab_num: 1,
        pane_num: 1,
        runtime: RuntimeKind::CopilotCli,
        status: PaneStatus::Running,
        ..Default::default()
    }
}

fn create_child(parent: &str, cwd: &str, task: &str) -> ClientRequest {
    let shell_args: Vec<String> = if cfg!(windows) {
        vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "$line = Read-Host; Write-Output \"GOT:$line\"; Read-Host".into(),
        ]
    } else {
        vec!["-c".into(), "cat".into()]
    };
    ClientRequest::CreatePane {
        server_id: "server-b".into(),
        working_dir: cwd.into(),
        workspace_name: None,
        title: None,
        runtime: RuntimeKind::LoginShell,
        use_devcontainer: false,
        aliases: Vec::new(),
        venv: None,
        extra_args: shell_args,
        workspace_id: None,
        tab_num: None,
        cols: None,
        rows: None,
        new_workspace: false,
        spawn: Some(PaneSpawnRequest {
            parent_pane_id: parent.into(),
            task: task.into(),
            close_when_done: false,
        }),
    }
}

async fn wait_until(what: &str, secs: u64, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn remote_child_gets_launch_task_and_follows_parent_exit() {
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let (engine_a, client_a) = start(tmp_a.path(), "server-a").await;
    let (engine_b, client_b) = start(tmp_b.path(), "server-b").await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (token, mesh_addr_a) = client_a.create_join_token().await.unwrap();
    client_b.join_peer(mesh_addr_a, token).await.unwrap();
    let _ = client_a.sync_mesh_now().await;
    let _ = client_b.sync_mesh_now().await;
    let node_a = client_a.status().await.unwrap().node_id;

    // Parent on A, mirrored on B (as Mesh pane gossip does); plus a live pane owned by B.
    engine_a
        .store
        .upsert_pane(&parent_pane("pane-parent", "local"))
        .unwrap();
    engine_b
        .store
        .upsert_pane(&parent_pane("pane-parent", &node_a))
        .unwrap();
    engine_a
        .store
        .upsert_pane(&parent_pane("pane-b-owned", "server-b"))
        .unwrap();
    engine_b
        .store
        .upsert_pane(&parent_pane("pane-b-owned", "local"))
        .unwrap();

    let cwd = tmp_b.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.to_string_lossy().to_string();

    // A parent that A does not own is rejected (by A, and again by owner B on the forwarded
    // request, which checks the authenticated Mesh caller).
    let forged = client_a
        .create_pane_request(create_child("pane-b-owned", &cwd, "nope"))
        .await
        .expect_err("foreign parent must be rejected");
    assert!(
        forged.to_string().contains("unauthorized_parent_pane"),
        "got {forged:?}"
    );

    let child = client_a
        .create_pane_request(create_child(
            "pane-parent",
            &cwd,
            "DELEGATED_TASK_42\nsecond line",
        ))
        .await
        .expect("delegated remote child");
    let spawn = child.spawn.as_deref().expect("child carries spawn");
    assert_eq!(spawn.parent_pane_id, "pane-parent");
    assert_eq!(spawn.parent_node_id, node_a);
    assert_eq!(spawn.depth, 1);
    assert_eq!(spawn.task_title, "DELEGATED_TASK_42");
    assert_eq!(child.title, "DELEGATED_TASK_42");
    let launch_id = spawn.launch_dispatch_id.clone().expect("launch dispatch");

    // The owner stored `spawn` with the bound launch Dispatch and delivered the task.
    wait_until("owner binds launch dispatch", 10, || {
        engine_b
            .store
            .get_pane(&child.id)
            .ok()
            .flatten()
            .and_then(|p| p.spawn)
            .and_then(|s| s.launch_dispatch_id)
            .as_deref()
            == Some(launch_id.as_str())
    })
    .await;
    let mut out = String::new();
    for _ in 0..100 {
        let chunk = client_a.read_terminal(child.id.clone(), 0).await.unwrap();
        out = String::from_utf8_lossy(&chunk.data).into_owned();
        if out.contains("DELEGATED_TASK_42") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        out.contains("DELEGATED_TASK_42"),
        "task not delivered: {out:?}"
    );
    // `tmate wait --children` looks the launch dispatch up by id over real L1 IPC.
    let by_id = client_a
        .get_dispatches(vec![launch_id.clone(), "dsp-missing".into()])
        .await
        .unwrap();
    assert_eq!(
        by_id.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
        vec![launch_id.as_str()]
    );

    // Parent exits on A: the remote child's unfinished work is cancelled and the child closed.
    client_a.stop_pane("pane-parent".into()).await.unwrap();
    wait_until("remote child closes after parent exit", 15, || {
        engine_b
            .store
            .get_pane(&child.id)
            .ok()
            .flatten()
            .is_some_and(|p| p.status == PaneStatus::Completed)
    })
    .await;
    wait_until("launch dispatch terminal on owner", 10, || {
        engine_b
            .store
            .get_dispatch(&launch_id)
            .ok()
            .flatten()
            .is_some_and(|d| d.status.is_terminal())
    })
    .await;
}
