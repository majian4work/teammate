//! Multi-node Peer-to-Peer Mesh integration test:
//! Spins up TWO real `tmated` nodes (`server-a` and `server-b`), pairs them via join token,
//! and verifies that a client connected ONLY to `server-a` can:
//! 1. See `server-b` online via Mesh gossip,
//! 2. Launch a live PTY Login Shell session on `server-b`, write input, and read output over Mesh,
//! 3. Browse single-level directory files & read file previews from `server-b` over Mesh,
//! 4. Execute `HandoffWorkspace` from `server-a` to `server-b`, transmitting uncommitted Git patches
//!    + root files across the Mesh and materializing them directly on `server-b`'s disk!

use std::process::Command;
use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{
    BotRule, BotTrigger, ForwardingMode, MemoryKind, RuntimeKind, ServerStatus, WorkspaceOwnership,
};
use tmate_server_core::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn two_node_mesh_remote_pty_workspace_inspector_and_handoff() {
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();

    let data_a = tmp_a.path().join("data");
    let cfg_a = tmp_a.path().join("config");
    let ipc_a = default_ipc_endpoint(&data_a, true);

    let data_b = tmp_b.path().join("data");
    let cfg_b = tmp_b.path().join("config");
    let ipc_b = default_ipc_endpoint(&data_b, true);

    let engine_a = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_a.clone(),
        config_dir: cfg_a,
        ipc_endpoint: ipc_a.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("server-a".into()),
        runner_binary: None,
        repo_root_hint: None,
    })
    .await
    .unwrap();

    let engine_b = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_b.clone(),
        config_dir: cfg_b,
        ipc_endpoint: ipc_b.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("server-b".into()),
        runner_binary: None,
        repo_root_hint: None,
    })
    .await
    .unwrap();

    let task_a = tokio::spawn(run_daemon(engine_a.clone()));
    let task_b = tokio::spawn(run_daemon(engine_b.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let client_a = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc_a,
        data_dir: Some(data_a),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    let client_b = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc_b,
        data_dir: Some(data_b.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    // 1. Pair `server-b` -> `server-a` over Mutual TLS using a short-lived Mesh join token
    let st_a = client_a.status().await.unwrap();
    assert!(st_a.mesh_tls, "expected Mesh listener to enforce mTLS");
    let (token, mesh_addr_a) = client_a.create_join_token().await.unwrap();
    client_b
        .join_peer(mesh_addr_a.clone(), token)
        .await
        .unwrap();

    // Unpaired rogue mTLS client attempting ForwardRequest MUST be rejected!
    let rogue_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
    let rogue_transport = tmate_mesh_transport::TlsMeshTransport::new(rogue_id.clone()).unwrap();
    let (rogue_reply, _) = rogue_transport
        .send_and_recv_pinned(
            &mesh_addr_a,
            Some(&st_a.node_id),
            &tmate_protocol::MeshFrame::ForwardRequest {
                origin_node_id: rogue_id.node_id,
                request: Box::new(tmate_protocol::ClientRequest::ListSessions),
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(rogue_reply, tmate_protocol::MeshFrame::Reject { .. }),
        "expected unpaired mTLS node to be rejected, got: {rogue_reply:?}"
    );

    let servers_seen_by_a = client_a.list_servers().await.unwrap();
    let srv_b = servers_seen_by_a
        .iter()
        .find(|s| s.id == "server-b")
        .expect("server-a should see paired peer server-b");
    assert_eq!(srv_b.status, ServerStatus::Online);
    assert!(srv_b.mesh_addr.is_some());

    // Confirm server-b did NOT overwrite its own `local` record and sees `server-a`
    let servers_seen_by_b = client_b.list_servers().await.unwrap();
    assert!(servers_seen_by_b.iter().any(|s| s.id == "local"));
    assert!(servers_seen_by_b.iter().any(|s| s.id == "server-a"));

    // 2. Prepare a remote directory on `server-b` and create a remote PTY session via `client_a` ONLY!
    let remote_dir = tmp_b.path().join("remote-project");
    std::fs::create_dir_all(remote_dir.join("docs")).unwrap();
    std::fs::write(remote_dir.join("docs/README.md"), "# Hello from Server B\n").unwrap();

    let shell_args: Vec<String> = if cfg!(windows) {
        vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "Write-Output MESH_REMOTE_PTY_VERIFIED; $line = Read-Host; Write-Output $line".into(),
        ]
    } else {
        vec!["-c".into(), "echo MESH_REMOTE_PTY_VERIFIED && cat".into()]
    };
    let remote_sess = client_a
        .create_session(
            "server-b".into(),
            remote_dir.to_string_lossy().to_string(),
            Some("remote-project".into()),
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            shell_args,
        )
        .await
        .unwrap();
    assert_eq!(remote_sess.server_id, "server-b");

    let mut out = String::new();
    let max_banner_polls = if cfg!(windows) { 100 } else { 30 };
    for _ in 0..max_banner_polls {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let chunk = client_a
            .read_terminal(remote_sess.id.clone(), 0)
            .await
            .unwrap();
        out = String::from_utf8_lossy(&chunk.data).into_owned();
        if out.contains("MESH_REMOTE_PTY_VERIFIED") {
            break;
        }
    }
    assert!(
        out.contains("MESH_REMOTE_PTY_VERIFIED"),
        "expected remote PTY banner over Mesh, got: {out:?}"
    );

    let input_line: &[u8] = if cfg!(windows) {
        b"ECHO_THROUGH_MESH\r\n"
    } else {
        b"ECHO_THROUGH_MESH\n"
    };
    client_a
        .write_terminal(remote_sess.id.clone(), input_line.to_vec())
        .await
        .unwrap();

    let max_echo_polls = if cfg!(windows) { 60 } else { 25 };
    for _ in 0..max_echo_polls {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let chunk = client_a
            .read_terminal(remote_sess.id.clone(), 0)
            .await
            .unwrap();
        out = String::from_utf8_lossy(&chunk.data).into_owned();
        if out.contains("ECHO_THROUGH_MESH") {
            break;
        }
    }
    assert!(
        out.contains("ECHO_THROUGH_MESH"),
        "expected remote PTY input echo over Mesh, got: {out:?}"
    );

    // 3. Remote Workspace Inspector (`Files` single-level browse + safe file preview) over Mesh!
    let top_entries = client_a
        .list_workspace_files(
            remote_dir.to_string_lossy().to_string(),
            Some("server-b".into()),
            Some("".into()),
            Some(50),
        )
        .await
        .unwrap();
    assert!(
        top_entries
            .iter()
            .any(|e| e.relative_path == "docs" && e.is_dir)
    );

    let md = client_a
        .read_workspace_file(
            remote_dir.to_string_lossy().to_string(),
            Some("server-b".into()),
            "docs/README.md".into(),
        )
        .await
        .unwrap();
    assert!(md.content.contains("Hello from Server B"));

    client_a.stop_session(remote_sess.id).await.unwrap();

    // 4. Real over-the-Mesh `HandoffWorkspace` from `server-a` -> `server-b`!
    let ws_a_root = tmp_a.path().join("ml-workspace");
    std::fs::create_dir_all(&ws_a_root).unwrap();
    std::fs::write(ws_a_root.join("AGENTS.md"), "# Handed off over Mesh\n").unwrap();
    let repo = ws_a_root.join("trainer");
    std::fs::create_dir_all(&repo).unwrap();
    Command::new("git")
        .current_dir(&repo)
        .args(["init", "-q"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&repo)
        .args(["config", "user.email", "t@t"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&repo)
        .args(["config", "user.name", "T"])
        .status()
        .unwrap();
    std::fs::write(repo.join("train.py"), "EPOCHS = 1\n").unwrap();
    Command::new("git")
        .current_dir(&repo)
        .args(["add", "."])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&repo)
        .args(["commit", "-qm", "init"])
        .status()
        .unwrap();
    std::fs::write(repo.join("train.py"), "EPOCHS = 10\n").unwrap();
    std::fs::write(repo.join("wip_notes.txt"), "untracked wip\n").unwrap();

    let ws_a = client_a
        .scan_workspace(
            "local".into(),
            ws_a_root.to_string_lossy().to_string(),
            None,
        )
        .await
        .unwrap();

    // 4a. Layer 1 Agent Memory: Hindsight is strictly OFF by default, secrets are auto-redacted,
    // and saved workspace notes are automatically packaged into `HANDOFF.md` on server switch!
    let mem_cfg = client_a.get_memory_config().await.unwrap();
    assert!(!mem_cfg.hindsight.enabled);

    let saved = client_a
        .remember_note(
            ws_a.name.clone(),
            MemoryKind::Decision,
            "Use AWQ 4-bit quantization; never leak ghp_1234567890abcdef1234567890abcdef1234"
                .into(),
            vec!["gpu".into()],
        )
        .await
        .unwrap();
    assert!(!saved.content.contains("ghp_123456"));
    assert!(saved.content.contains("[REDACTED:github_token]"));

    let recalled = client_a
        .recall_memory(Some(ws_a.name.clone()), "AWQ quantization".into(), Some(5))
        .await
        .unwrap();
    assert_eq!(recalled.len(), 1);

    let handoff = client_a
        .handoff_workspace(ws_a.id.clone(), "server-b".into(), None)
        .await
        .unwrap();
    assert!(handoff.source_marked_read_only);
    assert_eq!(handoff.patches_packaged, 1);

    // Verify files AND scrubbed `HANDOFF.md` materialized on `server-b`'s actual data directory!
    let target_on_b = std::path::PathBuf::from(&handoff.target_path);
    assert!(
        target_on_b.starts_with(&data_b),
        "expected handoff to materialize on server-b's disk ({}), got {}",
        data_b.display(),
        target_on_b.display()
    );
    assert!(target_on_b.join("AGENTS.md").is_file());
    assert!(target_on_b.join("trainer/wip_notes.txt").is_file());
    let handoff_md = std::fs::read_to_string(target_on_b.join("HANDOFF.md")).unwrap();
    assert!(handoff_md.contains("# Teammate Handoff"));
    assert!(handoff_md.contains("AWQ 4-bit quantization"));
    assert!(!handoff_md.contains("ghp_123456"));

    // Source workspace on `server-a` must be Read-Only Archive
    let ws_after = client_a
        .list_workspaces()
        .await
        .unwrap()
        .into_iter()
        .find(|w| w.id == ws_a.id)
        .unwrap();
    assert_eq!(ws_after.ownership, WorkspaceOwnership::HandedOffReadOnly);

    // 5. Bi-directional causal anti-entropy sync: PR & Needs You Approval created on `server-a`
    //    replicate cleanly to `server-b` via `sync_mesh_now()`!
    client_a
        .link_pr(
            "majian4work/teammate".into(),
            108,
            "Replicated PR across Mesh".into(),
            "feat/mesh-sync".into(),
            Some(ws_a.id.clone()),
            None,
        )
        .await
        .unwrap();
    client_a
        .upsert_bot_rule(BotRule {
            id: "bot-mesh".into(),
            name: "Mesh Approval Gate".into(),
            enabled: false,
            trigger: BotTrigger::Manual,
            target_server_id: "local".into(),
            require_approval_before_push: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let bot_run = client_a.trigger_bot_now("bot-mesh".into()).await.unwrap();

    let sync_rep = client_a.sync_mesh_now().await.unwrap();
    assert_eq!(sync_rep.peers_online, 1);
    assert!(sync_rep.events_pushed >= 1);

    let prs_on_b = client_b.list_prs().await.unwrap();
    assert!(
        prs_on_b
            .iter()
            .any(|p| p.repo == "majian4work/teammate" && p.number == 108),
        "expected PR #108 to replicate to server-b, got: {prs_on_b:?}"
    );
    let approvals_on_b = client_b.list_approvals().await.unwrap();
    assert!(
        approvals_on_b
            .iter()
            .any(|a| a.bot_run_id.as_deref() == Some(bot_run.id.as_str())),
        "expected Needs You approval to replicate to server-b, got: {approvals_on_b:?}"
    );

    // 5b. Cross-machine zero-plaintext Credential Forwarding Relay over Mesh:
    //     `server-a` stores `HF_TOKEN` strictly in its local 0600 vault.
    //     `server-b` receives ONLY metadata (ZERO plaintext on disk), yet an HTTP request sent to
    //     `server-b`'s loopback credential proxy transparently relays via Mesh to `server-a`,
    //     which injects the Authorization header strictly in memory!
    client_a
        .upsert_custom_credential(
            "HF_TOKEN".into(),
            true,
            ForwardingMode::HttpProxyHeader,
            vec!["127.0.0.1".into()],
            "Authorization".into(),
            "Bearer ".into(),
            Some("hf_mesh_zero_plaintext_secret_99".into()),
        )
        .await
        .unwrap();
    client_a.sync_mesh_now().await.unwrap();

    // Confirm `server-b` received metadata ONLY and has ZERO local secret vault file.
    let creds_b = client_b.list_credentials().await.unwrap();
    assert!(creds_b.custom.iter().any(|c| c.name == "HF_TOKEN"));
    assert!(creds_b.secret_stored_locally.is_empty());
    assert!(!data_b.join("secrets.vault.json").exists());

    // Start a mock upstream server echoing back its incoming Authorization header.
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        let (mut sock, _) = upstream.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = sock.read(&mut buf).await.unwrap();
        let req = String::from_utf8_lossy(&buf[..n]);
        let auth = req
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
            .unwrap_or("NO_AUTH")
            .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            auth.len(),
            auth
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let proxy_url_b = creds_b.proxy_url.expect("server-b proxy running");
    let proxy_host_port = proxy_url_b.strip_prefix("http://").unwrap();
    let mut proxy_sock = TcpStream::connect(proxy_host_port).await.unwrap();
    let http_req = format!(
        "GET /v1/models HTTP/1.1\r\nHost: {proxy_host_port}\r\nX-Tmate-Target: http://{upstream_addr}/v1/models\r\nConnection: close\r\n\r\n"
    );
    proxy_sock.write_all(http_req.as_bytes()).await.unwrap();
    let mut raw_resp = Vec::new();
    proxy_sock.read_to_end(&mut raw_resp).await.unwrap();
    let resp_text = String::from_utf8_lossy(&raw_resp);
    assert!(
        resp_text.contains("Bearer hf_mesh_zero_plaintext_secret_99"),
        "expected remote Mesh credential relay to inject secret from server-a, got: {resp_text}"
    );
    upstream_task.await.unwrap();

    // 5b. Mesh OTA binary upgrade: stream multi-chunk (>1 MiB) binaries over mTLS from
    //     `server-a` to `server-b`, verify SHA-256 and atomic installation into `data_b/bin`.
    let ota_src_dir = tmp_a.path().join("ota-src");
    std::fs::create_dir_all(&ota_src_dir).unwrap();
    let payload_tmated = vec![0x7au8; 1_250_000]; // > 1 MiB to exercise multi-chunk transfer
    let payload_runner = b"#!/bin/sh\necho runner-ota-ok\n".to_vec();
    let tmated_name = if cfg!(windows) {
        "tmated.exe"
    } else {
        "tmated"
    };
    let runner_name = if cfg!(windows) {
        "tmate-runner.exe"
    } else {
        "tmate-runner"
    };
    std::fs::write(ota_src_dir.join(tmated_name), &payload_tmated).unwrap();
    std::fs::write(ota_src_dir.join(runner_name), &payload_runner).unwrap();

    let ota_out = client_a
        .upgrade_node(
            "server-b".to_string(),
            tmate_protocol::UpdateSource::Auto,
            Some(ota_src_dir.to_string_lossy().to_string()),
            None,
        )
        .await
        .unwrap();
    assert!(
        ota_out.succeeded,
        "expected Mesh OTA upgrade to succeed: {ota_out:?}"
    );
    assert_eq!(ota_out.method, "mesh_local_copy");
    let installed_tmated = data_b.join("bin").join(tmated_name);
    let installed_runner = data_b.join("bin").join(runner_name);
    assert_eq!(std::fs::read(&installed_tmated).unwrap(), payload_tmated);
    assert_eq!(std::fs::read(&installed_runner).unwrap(), payload_runner);

    // 6. Heartbeat liveness: shut down `server-b` and verify `server-a` detects it as Offline!
    client_b.shutdown_daemon().await.unwrap();
    task_b.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let offline_rep = client_a.sync_mesh_now().await.unwrap();
    assert_eq!(offline_rep.peers_offline, 1);
    let srv_b_after = client_a
        .list_servers()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == "server-b")
        .unwrap();
    assert_eq!(srv_b_after.status, ServerStatus::Offline);

    client_a.shutdown_daemon().await.unwrap();
    task_a.await.unwrap().unwrap();
}
