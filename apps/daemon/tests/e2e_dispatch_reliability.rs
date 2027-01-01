//! Two-node Mesh E2E tests for Dispatch Reliability:
//! - Cross-node `CreateDispatch` forwards to the target pane's owner node.
//! - Owner authoritatively drives `Queued -> Sent -> Running -> Done` and pushes
//!   `MeshFrame::DispatchUpdated` (with truncated payload preview <= 200 chars) to caller.
//! - Caller node rejects forged `MeshFrame::DispatchUpdated` from a non-owner peer.
//! - Terminal state automatically injects a concise feedback context into `Mcp { caller_pane_id }`
//!   on the caller's owning node.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{
    DispatchMode, DispatchOrigin, DispatchStatus, MAX_DISPATCH_WIRE_PREVIEW_CHARS, PaneRecord,
    PaneStatus, RuntimeKind,
};
use tmate_protocol::{
    MeshFrame, RunnerInfo, RunnerRequest, RunnerResponse, read_frame, write_frame,
};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

async fn spawn_mock_agent_runner(
    #[cfg_attr(windows, allow(unused_variables))] dir: &std::path::Path,
    pane_id: &str,
) -> (
    String,
    Arc<AtomicBool>,
    Arc<Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    let ep = {
        #[cfg(unix)]
        {
            dir.join(format!("{pane_id}.sock"))
                .to_string_lossy()
                .to_string()
        }
        #[cfg(windows)]
        {
            static MOCK_PIPE_SEQ: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(1);
            format!(
                r"\\.\pipe\tmate-mesh-dispatch-{}-{}-{}",
                std::process::id(),
                MOCK_PIPE_SEQ.fetch_add(1, Ordering::Relaxed),
                pane_id
            )
        }
    };
    #[cfg(unix)]
    let listener = tokio::net::UnixListener::bind(&ep).expect("bind mock unix sock");
    #[cfg(windows)]
    let mut win_server = tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(true)
        .create(&ep)
        .expect("create mock named pipe");

    let stop = Arc::new(AtomicBool::new(false));
    let writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let stop_srv = Arc::clone(&stop);
    let writes_srv = Arc::clone(&writes);
    let pid_str = pane_id.to_string();
    let ep_srv = ep.clone();
    let handle = tokio::spawn(async move {
        #[cfg(unix)]
        let _ = &ep_srv;
        while !stop_srv.load(Ordering::Relaxed) {
            #[cfg(windows)]
            let stream = {
                use tokio::net::windows::named_pipe::ServerOptions;
                match tokio::time::timeout(Duration::from_millis(400), win_server.connect()).await {
                    Ok(Ok(())) => {
                        let connected = win_server;
                        win_server = match ServerOptions::new().create(&ep_srv) {
                            Ok(s) => s,
                            Err(_) => break,
                        };
                        connected
                    }
                    Ok(Err(_)) => break,
                    Err(_) => continue,
                }
            };
            #[cfg(unix)]
            let stream =
                match tokio::time::timeout(Duration::from_millis(400), listener.accept()).await {
                    Ok(Ok((s, _))) => s,
                    _ => continue,
                };
            let conn_writes = Arc::clone(&writes_srv);
            let conn_pid = pid_str.clone();
            tokio::spawn(async move {
                serve_mock_agent_stream(stream, conn_writes, conn_pid).await;
            });
        }
    });
    (ep, stop, writes, handle)
}

async fn serve_mock_agent_stream<S>(
    mut stream: S,
    writes_srv: Arc<Mutex<Vec<Vec<u8>>>>,
    pid_str: String,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    const MOCK_OUTPUT: &[u8] = b"remote worker finished cleanly\r\n";

    let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await else {
        return;
    };
    let has_written = !writes_srv.lock().unwrap().is_empty();
    let total_len = if has_written {
        MOCK_OUTPUT.len() as u64
    } else {
        0
    };
    let resp = match req {
        RunnerRequest::GetInfo => RunnerResponse::Info(Box::new(RunnerInfo {
            runner_id: format!("run-{pid_str}"),
            pane_id: pid_str,
            pid: std::process::id(),
            command: "copilot".into(),
            working_dir: std::env::temp_dir().to_string_lossy().to_string(),
            running: true,
            exit_code: None,
            total_bytes_written: total_len,
            ring_start_offset: 0,
            detected_agent: Some("copilot".into()),
            runner_version: Some(env!("CARGO_PKG_VERSION").into()),
            executable_path: None,
            build_mtime: None,
            vt_snapshot_supported: false,
            started_at: Some(Utc::now()),
            agent_http_addr: None,
            agent_token: None,
            scrollback_limit: 0,
            total_history_lines: 0,
            history_oldest_seq: 0,
            history_generation: 0,
            human_input: None,
        })),
        RunnerRequest::WriteInput { data, .. } => {
            writes_srv.lock().unwrap().push(data);
            RunnerResponse::Ok
        }
        RunnerRequest::ReadOutput {
            since_offset: req_offset,
            wait_ms,
            ..
        } => {
            // Mirror real tmate-runner ring-buffer semantics: slice by the caller's
            // requested `offset` so a `ReadOutput` future cancelled mid-flight by
            // `tokio::select!` (e.g. on `TurnStarted`) can be retried without losing bytes.
            if has_written && (req_offset as usize) < MOCK_OUTPUT.len() {
                let slice = MOCK_OUTPUT[req_offset as usize..].to_vec();
                RunnerResponse::Output {
                    next_offset: MOCK_OUTPUT.len() as u64,
                    data: slice,
                    exited: false,
                    exit_code: None,
                    working_dir: None,
                    detected_agent: Some("copilot".into()),
                    detected_agent_checked: true,
                    last_command_exit_code: None,
                    total_history_lines: None,
                    history_oldest_seq: None,
                    history_generation: None,
                }
            } else {
                let w = wait_ms.unwrap_or(40).min(80);
                tokio::time::sleep(Duration::from_millis(w)).await;
                let now_written = !writes_srv.lock().unwrap().is_empty();
                let (next, data) = if now_written && (req_offset as usize) < MOCK_OUTPUT.len() {
                    (
                        MOCK_OUTPUT.len() as u64,
                        MOCK_OUTPUT[req_offset as usize..].to_vec(),
                    )
                } else {
                    (
                        if now_written {
                            MOCK_OUTPUT.len() as u64
                        } else {
                            0
                        },
                        Vec::new(),
                    )
                };
                RunnerResponse::Output {
                    next_offset: next,
                    data,
                    exited: false,
                    exit_code: None,
                    working_dir: None,
                    detected_agent: Some("copilot".into()),
                    detected_agent_checked: true,
                    last_command_exit_code: None,
                    total_history_lines: None,
                    history_oldest_seq: None,
                    history_generation: None,
                }
            }
        }
        _ => RunnerResponse::Ok,
    };
    let _ = write_frame(&mut stream, &resp).await;
}

#[tokio::test]
async fn cross_node_dispatch_owner_authoritative_mirrors_preview_and_rejects_forged_peer() {
    let tmp_caller = tempdir().unwrap();
    let tmp_owner = tempdir().unwrap();

    let data_c = tmp_caller.path().join("data");
    let cfg_c = tmp_caller.path().join("config");
    let ipc_c = default_ipc_endpoint(&data_c, true);

    let data_o = tmp_owner.path().join("data");
    let cfg_o = tmp_owner.path().join("config");
    let ipc_o = default_ipc_endpoint(&data_o, true);

    let engine_c = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_c.clone(),
        config_dir: cfg_c,
        ipc_endpoint: ipc_c.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("caller-node".into()),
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

    // Register a mock agent pane on owner-node and a caller pane on caller-node.
    let (owner_ep, stop_owner, _writes_owner, runner_task) =
        spawn_mock_agent_runner(tmp_owner.path(), "pane-remote-worker").await;
    engine_o
        .store
        .upsert_pane(&PaneRecord {
            id: "pane-remote-worker".into(),
            server_id: "local".into(),
            workspace_id: "ws-owner".into(),
            workspace_name: "proj".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            runtime: RuntimeKind::CopilotCli,
            status: PaneStatus::Running,
            runner_socket: Some(owner_ep),
            ..Default::default()
        })
        .unwrap();
    engine_c
        .store
        .upsert_pane(&PaneRecord {
            id: "pane-caller-1".into(),
            server_id: "local".into(),
            workspace_id: "ws-caller".into(),
            workspace_name: "coord".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            runtime: RuntimeKind::CopilotCli,
            status: PaneStatus::Running,
            ..Default::default()
        })
        .unwrap();

    let task_c = tokio::spawn(run_daemon(engine_c.clone()));
    let task_o = tokio::spawn(run_daemon(engine_o.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let client_c = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc_c,
        data_dir: Some(data_c),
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

    // Pair caller <-> owner over mTLS Mesh and sync peers.
    let (token, owner_mesh_addr) = client_o.create_join_token().await.unwrap();
    client_c.join_peer(owner_mesh_addr, token).await.unwrap();
    let _ = client_c.sync_mesh_now().await;
    let _ = client_o.sync_mesh_now().await;

    // Mirror owner's mock pane metadata into caller's store (as Mesh gossip does for live panes).
    let owner_node_id = client_o.status().await.unwrap().node_id;
    let caller_node_id = client_c.status().await.unwrap().node_id;
    engine_c
        .store
        .upsert_pane(&PaneRecord {
            id: "pane-remote-worker".into(),
            server_id: owner_node_id.clone(),
            workspace_id: "ws-owner".into(),
            workspace_name: "proj".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            runtime: RuntimeKind::CopilotCli,
            status: PaneStatus::Running,
            ..Default::default()
        })
        .unwrap();

    // Wire-ack #3: owner must reject Mcp { caller_pane_id } when caller_pane_id is unknown
    // or owned by a different node (not the authenticated Mesh peer).
    for spoofed_caller_pane in ["pane-unknown-spoof", "pane-remote-worker"] {
        let unauth_err = client_c
            .create_dispatch(
                "pane-remote-worker".into(),
                "spoofed caller test".into(),
                DispatchMode::Pty,
                DispatchOrigin::Mcp {
                    caller_pane_id: spoofed_caller_pane.into(),
                },
                None,
                None,
            )
            .await
            .expect_err("non-caller caller_pane_id on owner must be rejected");
        assert!(
            unauth_err.to_string().contains("unauthorized_caller_pane"),
            "expected unauthorized_caller_pane for {spoofed_caller_pane}, got {unauth_err:?}"
        );
    }

    // Mirror caller's pane onto owner (as Mesh gossip does) so ownership verification succeeds.
    engine_o
        .store
        .upsert_pane(&PaneRecord {
            id: "pane-caller-1".into(),
            server_id: caller_node_id,
            workspace_id: "ws-caller".into(),
            workspace_name: "coord".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            runtime: RuntimeKind::CopilotCli,
            status: PaneStatus::Running,
            ..Default::default()
        })
        .unwrap();

    // Long payload (> 200 chars) to verify full payload stays on owner while mirror gets preview.
    let long_payload = format!("Please verify {}", "a".repeat(320));
    let created = client_c
        .create_dispatch(
            "pane-remote-worker".into(),
            long_payload.clone(),
            DispatchMode::Pty,
            DispatchOrigin::Mcp {
                caller_pane_id: "pane-caller-1".into(),
            },
            None,
            None,
        )
        .await
        .expect("cross-node create_dispatch should succeed");

    // Wait for owner to send payload to mock runner.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(Some(d)) = engine_o.store.get_dispatch(&created.id)
            && d.status == DispatchStatus::Sent
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "owner dispatch did not reach Sent"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Owner receives TurnStarted -> Running, then TurnCompleted -> Done.
    engine_o.notify_turn_started("pane-remote-worker");
    let run_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(Some(d)) = engine_o.store.get_dispatch(&created.id)
            && d.status == DispatchStatus::Running
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < run_deadline,
            "owner dispatch did not reach Running"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    engine_o.notify_turn_completed("pane-remote-worker");

    // Caller awaits completion via event-driven AwaitDispatch.
    let (awaited, timed_out) = client_c
        .await_dispatch(vec![created.id.clone()], Some(5))
        .await
        .expect("await_dispatch on caller");
    assert!(!timed_out);
    assert_eq!(awaited.len(), 1);
    assert_eq!(awaited[0].status, DispatchStatus::Done);
    assert!(
        awaited[0]
            .output_excerpt
            .contains("remote worker finished cleanly"),
        "expected remote output excerpt, got {:?}",
        awaited[0].output_excerpt
    );

    // Caller's mirrored copy must store only the truncated preview (<= 200 chars), never full payload.
    let mirrored = engine_c
        .store
        .get_dispatch(&created.id)
        .unwrap()
        .expect("mirrored dispatch on caller");
    assert!(
        mirrored.payload.chars().count() <= MAX_DISPATCH_WIRE_PREVIEW_CHARS,
        "mirrored payload exceeded 200 chars: {}",
        mirrored.payload.chars().count()
    );
    assert!(
        engine_c
            .store
            .get_dispatch_full_payload(&created.id)
            .unwrap()
            .is_none(),
        "caller mirror must not persist full payload"
    );
    assert_eq!(
        engine_o
            .store
            .get_dispatch_full_payload(&created.id)
            .unwrap()
            .as_deref(),
        Some(long_payload.as_str()),
        "owner must persist full payload"
    );

    // Caller pane must automatically receive a feedback context entry on terminal state.
    let drained = engine_c.drain_agent_contexts("pane-caller-1");
    assert!(
        drained
            .iter()
            .any(|c| c.contains(&created.id) && c.contains("Done")),
        "expected automatic terminal feedback context in caller pane, got {drained:?}"
    );

    // Forged MeshFrame::DispatchUpdated claiming a different owner must be rejected.
    let mut forged = mirrored.clone();
    forged.status = DispatchStatus::Failed;
    forged.resolved_server_id = "some-other-node".into();
    let reply = engine_c
        .handle_mesh_frame(
            MeshFrame::DispatchUpdated {
                dispatch: Box::new(forged),
            },
            Some(&engine_o.node_id),
        )
        .await;
    assert!(
        matches!(reply, MeshFrame::Heartbeat { .. }),
        "expected Heartbeat ack (silently ignoring non-owner DispatchUpdated), got {reply:?}"
    );
    // Stored dispatch on caller must remain Done.
    assert_eq!(
        engine_c
            .store
            .get_dispatch(&created.id)
            .unwrap()
            .unwrap()
            .status,
        DispatchStatus::Done
    );

    // H1 negative E2E: a paired peer forging an unknown dispatch id with
    // `resolved_server_id = sender` and `origin = Mcp { caller_pane_id: local_victim }`
    // must be ignored with zero DB insert and zero feedback injection.
    let forged_unknown = tmate_domain::Dispatch {
        id: "dsp-e2e-forged-unknown".into(),
        origin: DispatchOrigin::Mcp {
            caller_pane_id: "pane-caller-1".into(),
        },
        mode: DispatchMode::Pty,
        resolved_pane_id: "pane-remote-worker".into(),
        resolved_server_id: engine_o.node_id.clone(),
        status: DispatchStatus::Done,
        output_excerpt: "INJECTED PROMPT".into(),
        started_at_ms: chrono::Utc::now().timestamp_millis(),
        finished_at_ms: Some(chrono::Utc::now().timestamp_millis()),
        ..Default::default()
    };
    let _ = engine_c
        .handle_mesh_frame(
            MeshFrame::DispatchUpdated {
                dispatch: Box::new(forged_unknown),
            },
            Some(&engine_o.node_id),
        )
        .await;
    assert!(
        engine_c
            .store
            .get_dispatch("dsp-e2e-forged-unknown")
            .unwrap()
            .is_none(),
        "forged unknown dispatch must not be stored"
    );
    assert!(
        engine_c.drain_agent_contexts("pane-caller-1").is_empty(),
        "forged unknown dispatch must not inject prompt into victim pane"
    );

    // M1 E2E: Team Chat @mention targeting a remote pane must reuse the placeholder dispatch_id
    // across the Mesh so the TeamMessage's embedded Dispatch card advances all the way to Done.
    let team = client_c
        .create_team(
            "CrossNodeTeam".into(),
            "remote dispatch verification".into(),
            vec![tmate_domain::TeamMember {
                id: "mem-remote-worker".into(),
                server_id: owner_node_id.clone(),
                workspace_id: "ws-owner".into(),
                pane_id: Some("pane-remote-worker".into()),
                alias: "worker".into(),
                role_label: "Worker".into(),
                local_dirty: false,
                extra: Default::default(),
            }],
        )
        .await
        .expect("create team with remote member");
    let team_msg = client_c
        .send_team_message(
            team.id.clone(),
            "@worker please verify remote card".into(),
            vec![tmate_domain::MentionTarget::Pane {
                server_id: owner_node_id.clone(),
                pane_id: "pane-remote-worker".into(),
                label: "@worker".into(),
            }],
            None,
            None,
            0,
        )
        .await
        .expect("send team message");
    assert_eq!(team_msg.dispatches.len(), 1);
    let team_dsp_id = team_msg.dispatches[0].id.clone();

    // Wait for owner to receive the forwarded CreateDispatch with the SAME dispatch_id and send it.
    let team_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(Some(d)) = engine_o.store.get_dispatch(&team_dsp_id)
            && d.status == DispatchStatus::Sent
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < team_deadline,
            "owner did not reuse placeholder team dispatch_id {team_dsp_id}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    engine_o.notify_turn_started("pane-remote-worker");
    let team_run_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(Some(d)) = engine_o.store.get_dispatch(&team_dsp_id)
            && d.status == DispatchStatus::Running
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < team_run_deadline,
            "owner team dispatch {team_dsp_id} did not reach Running"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    engine_o.notify_turn_completed("pane-remote-worker");

    let (team_awaited, team_timed_out) = client_c
        .await_dispatch(vec![team_dsp_id.clone()], Some(5))
        .await
        .expect("await remote team dispatch");
    assert!(!team_timed_out);
    assert_eq!(team_awaited.len(), 1);
    assert_eq!(team_awaited[0].status, DispatchStatus::Done);

    // Embedded TeamMessage.dispatches card on caller must ALSO reflect Done (not stuck in Queued).
    let stored_msg = engine_c
        .store
        .get_team_message(&team_msg.id)
        .unwrap()
        .expect("stored team message");
    assert_eq!(stored_msg.dispatches.len(), 1);
    assert_eq!(stored_msg.dispatches[0].id, team_dsp_id);
    assert_eq!(stored_msg.dispatches[0].status, DispatchStatus::Done);

    // M-b E2E: Non-owner mirror that missed a DispatchUpdated (stuck in Running locally while
    // owner already completed it as Done) must converge via `sync_mesh_and_refresh_caches`
    // reconciliation pull without trusting forged fields.
    let now_ms = chrono::Utc::now().timestamp_millis();
    let missed_id = "dsp-e2e-missed-update".to_string();
    let caller_stale = tmate_domain::Dispatch {
        id: missed_id.clone(),
        origin: DispatchOrigin::Cli,
        mode: DispatchMode::Pty,
        resolved_pane_id: "pane-remote-worker".into(),
        resolved_server_id: owner_node_id.clone(),
        payload: "original caller payload".into(),
        status: DispatchStatus::Running,
        started_at_ms: now_ms - 5_000,
        ..Default::default()
    };
    engine_c
        .store
        .upsert_dispatch(&caller_stale, Some("original caller payload"))
        .unwrap();
    let owner_done = tmate_domain::Dispatch {
        id: missed_id.clone(),
        origin: DispatchOrigin::Mcp {
            caller_pane_id: "pane-caller-1".into(),
        },
        mode: DispatchMode::Pty,
        resolved_pane_id: "pane-remote-worker".into(),
        resolved_server_id: "local".into(),
        payload: "tampered".into(),
        status: DispatchStatus::Done,
        output_excerpt: "owner completed while caller offline".into(),
        started_at_ms: now_ms - 5_000,
        finished_at_ms: Some(now_ms),
        ..Default::default()
    };
    engine_o
        .store
        .upsert_dispatch(&owner_done, Some("tampered"))
        .unwrap();

    // Trigger Mesh sync on caller -> spawns reconciliation pull for non-terminal remote dispatches.
    let _ = engine_c.sync_mesh_and_refresh_caches().await;
    let rec_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(Some(d)) = engine_c.store.get_dispatch(&missed_id)
            && d.status == DispatchStatus::Done
        {
            assert_eq!(d.output_excerpt, "owner completed while caller offline");
            // Immutable fields must stay preserved from caller's original record (H1 invariant).
            assert_eq!(d.origin, DispatchOrigin::Cli);
            assert_eq!(d.payload, "original caller payload");
            assert_eq!(d.resolved_server_id, owner_node_id);
            break;
        }
        assert!(
            tokio::time::Instant::now() < rec_deadline,
            "caller mirror did not reconcile missed Done update from owner"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    stop_owner.store(true, Ordering::Relaxed);
    runner_task.abort();
    let _ = client_c.shutdown_daemon().await;
    let _ = client_o.shutdown_daemon().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task_c).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task_o).await;
}
