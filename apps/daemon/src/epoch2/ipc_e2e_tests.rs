//! Real IPC E2E of the opt-in Epoch 2 CLI path (`TMATE_EPOCH2_IPC`): a `TmatedEngine`
//! serving Epoch 1 and an Epoch 2 L1 listener on real Unix sockets, driven by the real
//! `tmate` binary.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tmate_domain::{Dispatch, DispatchStatus, PaneRecord, PaneSpawn, PaneStatus};
use tmate_protocol::epoch2::frame::Layer;
use tmate_protocol::epoch2::hello::Offer;
use tmate_protocol::{ClientEnvelope, ClientRequest, ClientResponse, PROTOCOL_VERSION};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixListener;

use super::l1_server::{CoreSnapshotSource, L1ServerIdentity, serve_l1_connection};
use crate::{DaemonConfig, TmatedEngine, new_id, run_daemon};

/// The `tmate` binary of this build (`cargo build -p tmate`; workspace test runs build it).
fn tmate_bin() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|p| {
        p.ancestors()
            .skip(1)
            .take(5)
            .map(|dir| dir.join("tmate"))
            .find(|cand| cand.is_file())
    })
}

struct Daemon {
    engine: Arc<TmatedEngine>,
    ipc: String,
    epoch2: String,
    _dir: tempfile::TempDir,
}

async fn start(tag: &str) -> Daemon {
    let dir = tempfile::tempdir().expect("tempdir");
    let ipc = dir.path().join("e1.sock").to_string_lossy().into_owned();
    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: dir.path().join("data"),
        config_dir: dir.path().join("cfg"),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        sandbox_mode: true,
        node_name: Some(format!("e2ipc-{tag}")),
        runner_binary: None,
        repo_root_hint: None,
    })
    .await
    .expect("init daemon");
    tokio::spawn(run_daemon(engine.clone()));

    let epoch2 = dir.path().join("e2.sock").to_string_lossy().into_owned();
    let listener = UnixListener::bind(&epoch2).expect("bind Epoch 2 socket");
    let served = engine.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hub = served.epoch2.hub();
            let source: Arc<dyn CoreSnapshotSource> = served.clone();
            let identity = L1ServerIdentity::new(
                std::process::id(),
                served.node_id.clone(),
                Offer::first("0.5.0", &[Layer::L1]),
            );
            tokio::spawn(async move {
                let _ = serve_l1_connection(stream, hub, source, &identity).await;
            });
        }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::net::UnixStream::connect(&ipc).await.is_err() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "Epoch 1 IPC never came up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Daemon {
        engine,
        ipc,
        epoch2,
        _dir: dir,
    }
}

impl Daemon {
    fn tmate(&self, bin: &PathBuf, args: &[&str]) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(bin);
        cmd.arg("--ipc")
            .arg(&self.ipc)
            .args(args)
            .env("TMATE_EPOCH2_IPC", &self.epoch2)
            .env_remove("TMATE_PANE_ID")
            .env_remove("TMATE_TEAM_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    async fn call(&self, request: ClientRequest) -> ClientResponse {
        self.engine
            .handle_request(ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: new_id("req"),
                idempotency_key: None,
                request,
            })
            .await
    }

    /// Waits until `n` Epoch 2 subscriptions are live (the CLI finished its snapshot).
    async fn subscribers(&self, n: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while self.engine.epoch2.hub().subscriber_count() < n {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the CLI never subscribed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn pane(id: &str, spawn: Option<PaneSpawn>) -> PaneRecord {
    PaneRecord {
        id: id.into(),
        title: "shell".into(),
        server_id: "local".into(),
        workspace_id: "ws-e2".into(),
        workspace_name: "repo".into(),
        workspace_num: 1,
        tab_num: 1,
        pane_num: 1,
        runtime: tmate_domain::RuntimeKind::LoginShell,
        status: PaneStatus::Running,
        working_dir: "/tmp".into(),
        spawn: spawn.map(Box::new),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tmate_watch_prints_the_snapshot_then_typed_deltas() {
    let Some(bin) = tmate_bin() else {
        eprintln!("skipping: no sibling `tmate` binary (cargo build -p tmate)");
        return;
    };
    let d = start("watch").await;
    let mut child = d
        .tmate(&bin, &["--json", "watch", "--timeout", "30"])
        .spawn()
        .expect("spawn tmate watch");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first: serde_json::Value =
        serde_json::from_str(&lines.next_line().await.unwrap().expect("snapshot line")).unwrap();
    assert_eq!(first["kind"], "snapshot", "{first}");
    d.subscribers(1).await;

    let resp = d
        .call(ClientRequest::CreateTeam {
            name: "alpha".into(),
            description: String::new(),
            members: vec![],
        })
        .await;
    let ClientResponse::Team(team) = resp else {
        panic!("{resp:?}")
    };
    let mut kinds = Vec::new();
    let line = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("a delta line");
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            kinds.push(v["kind"].as_str().unwrap_or_default().to_owned());
            if v["kind"] == "team_upserted" {
                break v;
            }
        }
    })
    .await
    .expect("team delta in time");
    assert_eq!(line["id"], team.id.as_str(), "keyed by the stable team id");
    assert!(line["revision"].as_u64().unwrap() > first["revision"].as_u64().unwrap());
    assert_eq!(line["applied"], "core");
    assert!(
        !kinds.contains(&"resynced".to_owned()),
        "no Resync on a healthy stream: {kinds:?}"
    );
    child.kill().await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tmate_wait_children_follows_pane_and_dispatch_deltas() {
    let Some(bin) = tmate_bin() else {
        eprintln!("skipping: no sibling `tmate` binary (cargo build -p tmate)");
        return;
    };
    let d = start("wait").await;
    let engine = &d.engine;
    engine
        .persist_local_pane_locked(&pane("pane-parent", None))
        .unwrap();
    let spawn = |task: Option<&str>| PaneSpawn {
        parent_pane_id: "pane-parent".into(),
        parent_node_id: engine.node_id.clone(),
        launch_dispatch_id: task.map(str::to_owned),
        task_title: task.map_or_else(String::new, |_| "build".to_owned()),
        depth: 1,
        ..Default::default()
    };
    engine
        .persist_local_pane_locked(&pane("pane-task", Some(spawn(Some("dispatch-task")))))
        .unwrap();
    engine
        .persist_local_pane_locked(&pane("pane-plain", Some(spawn(None))))
        .unwrap();
    engine
        .store
        .upsert_dispatch(
            &Dispatch {
                id: "dispatch-task".into(),
                message_id: "message-task".into(),
                resolved_pane_id: "pane-task".into(),
                payload: "build".into(),
                status: DispatchStatus::Running,
                ..Default::default()
            },
            None,
        )
        .unwrap();

    let child = d
        .tmate(
            &bin,
            &[
                "--json",
                "wait",
                "--children",
                "all",
                "--parent",
                "pane-parent",
                "--timeout",
                "30",
            ],
        )
        .spawn()
        .expect("spawn tmate wait");
    d.subscribers(1).await;
    // Give the CLI time to load the launch dispatch and block on the tail.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // The task finishes (a non-core dispatch delta) and the plain child exits (a core pane
    // delta); only the Epoch 2 stream carries either to the CLI.
    let mut done = engine.store.get_dispatch("dispatch-task").unwrap().unwrap();
    done.status = DispatchStatus::Done;
    done.output_excerpt = "all green".into();
    engine.store.upsert_dispatch(&done, None).unwrap();
    engine.emit_event(
        "dispatch.updated",
        "dispatch-task",
        "done",
        serde_json::json!({}),
    );
    let _ = engine.update_local_pane("pane-plain", |p| {
        p.status = PaneStatus::Completed;
        true
    });

    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .expect("wait returned in time")
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["timed_out"], false, "{v}");
    let mut rows: Vec<_> = v["children"].as_array().unwrap().clone();
    rows.sort_by_key(|r| r["pane_id"].as_str().unwrap_or_default().to_owned());
    assert_eq!(rows.len(), 2, "{v}");
    assert_eq!(rows[0]["pane_id"], "pane-plain");
    assert_eq!(rows[0]["status"], "exited");
    assert_eq!(rows[1]["pane_id"], "pane-task");
    assert_eq!(rows[1]["status"], "done");
    assert_eq!(rows[1]["output_excerpt"], "all green");
    assert_eq!(
        rows[1]["task_title"], "build",
        "projected through Pane.spawn"
    );
    assert!(rows.iter().all(|r| r["done"] == true), "{v}");
}
