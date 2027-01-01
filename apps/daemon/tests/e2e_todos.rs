//! End-to-end: shared Todos over real Local IPC (`TmateClient`) and the `tmate todo` CLI.

use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{TodoItem, TodoPriority, TodoStatus};
use tmate_protocol::ClientRequest;
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

fn sibling_cli() -> Option<std::path::PathBuf> {
    let exe_name = if cfg!(windows) { "tmate.exe" } else { "tmate" };
    std::env::current_exe().ok().and_then(|p| {
        p.ancestors()
            .skip(1)
            .take(5)
            .map(|dir| dir.join(exe_name))
            .find(|cand| cand.is_file())
    })
}

// The CLI half runs blocking subprocesses; keep the in-process daemon on other workers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn todos_round_trip_over_ipc_events_and_cli() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let ipc = default_ipc_endpoint(&data_dir, true);
    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: tmp.path().join("config"),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("todo-e2e".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();
    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    // Wait until the IPC listener actually answers instead of guessing a startup delay.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while let Err(e) = client.status().await {
        assert!(
            std::time::Instant::now() < deadline,
            "daemon IPC never became ready: {e}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let created = client
        .mutate_todo(ClientRequest::CreateTodo {
            title: "ipc todo".into(),
            priority: Some(TodoPriority::P1),
            note: None,
            assignee_pane_id: None,
            assignee_label: Some("@reviewer".into()),
            workspace_id: None,
            team_id: None,
        })
        .await
        .unwrap();
    assert!(created.id.starts_with("todo-"));
    assert_eq!(created.assignee_label.as_deref(), Some("reviewer"));
    assert!(
        created.created_by_pane_id.is_none(),
        "L1 never sets a creator"
    );

    let done = client
        .mutate_todo(ClientRequest::UpdateTodo {
            id: created.id.clone(),
            title: None,
            status: Some(TodoStatus::Done),
            priority: None,
            note: None,
            assignee_pane_id: None,
            assignee_label: None,
            workspace_id: None,
            team_id: None,
        })
        .await
        .unwrap();
    assert_eq!(done.status, TodoStatus::Done);
    assert!(
        client
            .list_todos(None, None, None, false)
            .await
            .unwrap()
            .is_empty()
    );
    let all = client
        .list_todos(None, None, Some("reviewer".into()), true)
        .await
        .unwrap();
    assert_eq!(all.len(), 1);

    let err = client
        .mutate_todo(ClientRequest::CreateTodo {
            title: "x".into(),
            priority: None,
            note: None,
            assignee_pane_id: None,
            assignee_label: None,
            workspace_id: Some("w1".into()),
            team_id: None,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not found"), "{err}");

    let mut events = Vec::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        client.stream_events(0, |ev| {
            if ev.event_type == "todo.updated" {
                events.push(ev);
            }
            events.len() < 2
        }),
    )
    .await;
    assert_eq!(events.len(), 2, "create + update each emit todo.updated");
    assert_eq!(events[1].payload["todo"]["status"], "done");

    if let Some(bin) = sibling_cli() {
        let tmate = |args: &[&str]| {
            let out = std::process::Command::new(&bin)
                .arg("--ipc")
                .arg(&ipc)
                .args(args)
                .env_remove("TMATE_PANE_ID")
                .env_remove("TMATE_TEAM_ID")
                .output()
                .expect("run tmate");
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            assert!(
                out.status.success(),
                "tmate {args:?}: {stdout} {}",
                String::from_utf8_lossy(&out.stderr)
            );
            stdout
        };
        let added: TodoItem = serde_json::from_str(&tmate(&[
            "--json",
            "todo",
            "add",
            "cli todo",
            "--priority",
            "p0",
            "--note",
            "n",
        ]))
        .unwrap();
        assert_eq!(added.priority, TodoPriority::P0);
        let updated: TodoItem = serde_json::from_str(&tmate(&[
            "--json",
            "todo",
            "update",
            &added.id,
            "--status",
            "in-progress",
            "--note",
            "",
        ]))
        .unwrap();
        assert_eq!(updated.status, TodoStatus::InProgress);
        assert!(updated.note.is_none());
        let listed = tmate(&["todo", "ls"]);
        assert!(
            listed.contains(&added.id) && listed.contains("in_progress"),
            "{listed}"
        );
        assert!(!listed.contains(&created.id), "done hidden without --all");
        assert!(tmate(&["todo", "ls", "--all"]).contains(&created.id));
        assert!(tmate(&["todo", "rm", &added.id]).contains("Deleted"));
        let left: Vec<TodoItem> =
            serde_json::from_str(&tmate(&["--json", "todo", "ls", "--all"])).unwrap();
        assert_eq!(left.len(), 1);
    } else {
        eprintln!("tmate CLI binary not built; skipped CLI half");
    }

    client.shutdown_daemon().await.unwrap();
    daemon_task.await.unwrap().unwrap();
}
