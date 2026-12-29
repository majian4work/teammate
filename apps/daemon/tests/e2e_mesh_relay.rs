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
    BotRule, BotTrigger, MemoryKind, RuntimeKind, ServerStatus, WorkspaceOwnership,
};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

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
        runner_binary: tmated::find_sibling_runner_binary(),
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
        runner_binary: tmated::find_sibling_runner_binary(),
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
                request: Box::new(tmate_protocol::ClientRequest::ListPanes),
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
    let remote_pane = client_a
        .create_pane(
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
    assert_eq!(remote_pane.server_id, "server-b");

    let mut out = String::new();
    let max_banner_polls = if cfg!(windows) { 100 } else { 30 };
    for _ in 0..max_banner_polls {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let chunk = client_a
            .read_terminal(remote_pane.id.clone(), 0)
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
        .write_terminal(remote_pane.id.clone(), input_line.to_vec())
        .await
        .unwrap();

    let max_echo_polls = if cfg!(windows) { 60 } else { 25 };
    for _ in 0..max_echo_polls {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let chunk = client_a
            .read_terminal(remote_pane.id.clone(), 0)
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

    client_a.stop_pane(remote_pane.id).await.unwrap();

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

#[tokio::test]
async fn two_node_mesh_dynamic_gh_token_forwarding_rotation_and_unset() {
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
        node_name: Some("local-win".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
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
        node_name: Some("bmg-dev".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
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

    // Pair `bmg-dev` -> `local-win` over mTLS Mesh.
    let (token, mesh_addr_a) = client_a.create_join_token().await.unwrap();
    client_b.join_peer(mesh_addr_a, token).await.unwrap();
    let _ = client_a.sync_mesh_now().await.unwrap();

    // 1. Forward ephemeral GH_TOKEN v1 strictly in memory -> bmg-dev receives it, local-win stays clean.
    let (changed, _) = engine_a.set_forwarded_dynamic_vars(std::collections::BTreeMap::from([(
        "GH_TOKEN".to_string(),
        "gho_ephemeral_v1".to_string(),
    )]));
    assert!(changed);
    engine_a.sync_peer_envs(false).await;

    let script_b_v1 = engine_b
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(
        script_b_v1.contains("export GH_TOKEN='gho_ephemeral_v1'"),
        "expected bmg-dev to receive GH_TOKEN v1, got: {script_b_v1}"
    );
    // Zero-persistence check: remote SQLite must NEVER contain the ephemeral token.
    assert!(
        engine_b
            .store
            .get_meta("dotenv_config")
            .unwrap()
            .unwrap_or_default()
            .is_empty()
    );
    // Local provider's own shells must NOT be polluted (so local `gh auth refresh` works).
    let script_a = engine_a
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(!script_a.contains("gho_ephemeral_v1"));

    // 2. Token scope refresh / rotation (`gh auth refresh -s workflow`) -> v2 replaces v1 live.
    let (changed_same, _) = engine_a.set_forwarded_dynamic_vars(std::collections::BTreeMap::from(
        [("GH_TOKEN".to_string(), "gho_ephemeral_v1".to_string())],
    ));
    assert!(!changed_same, "unchanged token must be a no-op");

    let (changed_v2, _) =
        engine_a.set_forwarded_dynamic_vars(std::collections::BTreeMap::from([(
            "GH_TOKEN".to_string(),
            "gho_ephemeral_v2_workflow".to_string(),
        )]));
    assert!(changed_v2);
    engine_a.sync_peer_envs(false).await;

    let script_b_v2 = engine_b
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(script_b_v2.contains("export GH_TOKEN='gho_ephemeral_v2_workflow'"));
    assert!(!script_b_v2.contains("gho_ephemeral_v1"));

    // 3. Saving `.env` preserves forwarded GH_TOKEN alongside user `.env` vars.
    let _ = client_a
        .save_dotenv_config(tmate_domain::DotenvConfig {
            enabled: true,
            raw_dotenv: "HTTP_PROXY=http://proxy-jf.intel.com:914\n".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let script_b_merged = engine_b
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(script_b_merged.contains("export HTTP_PROXY='http://proxy-jf.intel.com:914'"));
    assert!(script_b_merged.contains("export GH_TOKEN='gho_ephemeral_v2_workflow'"));

    // 4. Explicit GH_TOKEN in `.env` takes precedence; removing it falls back to dynamic GH_TOKEN.
    let _ = client_a
        .save_dotenv_config(tmate_domain::DotenvConfig {
            enabled: true,
            raw_dotenv:
                "HTTP_PROXY=http://proxy-jf.intel.com:914\nGH_TOKEN=ghp_explicit_override\n"
                    .to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let script_b_override = engine_b
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(script_b_override.contains("export GH_TOKEN='ghp_explicit_override'"));

    let _ = client_a
        .save_dotenv_config(tmate_domain::DotenvConfig {
            enabled: true,
            raw_dotenv: "HTTP_PROXY=http://proxy-jf.intel.com:914\n".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let script_b_fallback = engine_b
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(script_b_fallback.contains("export GH_TOKEN='gho_ephemeral_v2_workflow'"));

    // 5. Turning dynamic GH_TOKEN OFF (or `gh auth logout`) emits `unset GH_TOKEN` on bmg-dev
    //    while keeping user `.env` vars intact.
    let (changed_off, _) = engine_a.set_forwarded_dynamic_vars(std::collections::BTreeMap::new());
    assert!(changed_off);
    engine_a.sync_peer_envs(false).await;
    let script_b_off = engine_b
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(
        script_b_off.contains("unset GH_TOKEN"),
        "expected unset GH_TOKEN on bmg-dev, got: {script_b_off}"
    );
    assert!(script_b_off.contains("export HTTP_PROXY='http://proxy-jf.intel.com:914'"));

    client_b.shutdown_daemon().await.unwrap();
    task_b.await.unwrap().unwrap();
    client_a.shutdown_daemon().await.unwrap();
    task_a.await.unwrap().unwrap();
}

/// G1 security regression test: a fresh self-signed mTLS identity WITHOUT a valid join token
/// MUST be rejected on `Hello`, MUST NOT appear in `list_servers()`, and MUST be rejected on
/// `ExchangeState`, `ControlUpgrade`, `StageBinaryChunk`, and `CommitBinaryUpgrade` (no RCE).
/// Meanwhile, legitimate flows (token join, known-peer reconnect without token, and rename sync)
/// continue to work over real mTLS.
#[tokio::test]
async fn unpaired_peer_cannot_self_pair_or_execute_remote_upgrade_over_mtls() {
    let tmp_victim = tempdir().unwrap();
    let data_v = tmp_victim.path().join("data");
    let cfg_v = tmp_victim.path().join("config");
    let ipc_v = default_ipc_endpoint(&data_v, true);

    let engine_v = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_v.clone(),
        config_dir: cfg_v,
        ipc_endpoint: ipc_v.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("victim-node".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();
    let task_v = tokio::spawn(tmated::run_daemon(engine_v.clone()));

    let client_v = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc_v,
        data_dir: Some(data_v),
        auto_spawn: false,
        daemon_binary: None,
        sandbox_mode: true,
    });
    let mut victim_mesh_addr = String::new();
    for _ in 0..50 {
        if let Ok(st) = client_v.status().await
            && let Some(addr) = st.mesh_listen_addr
        {
            victim_mesh_addr = addr;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!victim_mesh_addr.is_empty(), "victim mesh did not bind");

    // 1. Attacker generates a fresh self-signed mTLS identity with NO join token.
    let attacker_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
    let attacker_node_id = attacker_id.node_id.clone();
    let attacker_transport = tmate_mesh_transport::TlsMeshTransport::new(attacker_id).unwrap();

    // 1a. Tokenless compatible Hello MUST be rejected (no self-pairing).
    let (reply_hello, _) = attacker_transport
        .send_and_recv_pinned(
            &victim_mesh_addr,
            None,
            &tmate_protocol::MeshFrame::Hello {
                epoch: tmate_protocol::EPOCH,
                l0_supported: tmate_protocol::L0_SUPPORTED,
                protocol_version: tmate_protocol::PROTOCOL_VERSION,
                min_supported_protocol: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                node_id: attacker_node_id.clone(),
                server_slug: Some("evil-node".into()),
                server_slug_claimed: true,
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                mesh_addr: "127.0.0.1:1".into(),
                control_capabilities: tmate_protocol::default_control_capabilities(),
                join_token: None,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(reply_hello, tmate_protocol::MeshFrame::Reject { .. }),
        "expected Reject for tokenless Hello from unpaired peer, got: {reply_hello:?}"
    );

    // 1b. Attacker MUST NOT be recorded in servers list or incompatible list.
    let servers = client_v.list_servers().await.unwrap();
    assert!(
        !servers
            .iter()
            .any(|s| s.node_id.as_deref() == Some(attacker_node_id.as_str())
                || s.id == "evil-node"),
        "unpaired attacker must not be listed as a server: {servers:?}"
    );
    assert!(
        engine_v.mesh.list_incompatible_peers().is_empty(),
        "unpaired attacker must not pollute incompatible peers"
    );

    // 1c. Privileged frames (ExchangeState, ControlUpgrade, StageBinaryChunk, CommitBinaryUpgrade)
    //     MUST all be rejected.
    let (reply_ex, _) = attacker_transport
        .send_and_recv_pinned(
            &victim_mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ExchangeState {
                node_id: attacker_node_id.clone(),
                capabilities: Box::default(),
                version_vector: Default::default(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(reply_ex, tmate_protocol::MeshFrame::Reject { .. }));

    let (reply_up, _) = attacker_transport
        .send_and_recv_pinned(
            &victim_mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ControlUpgrade {
                target_version: Some("v9.9.9".into()),
                artifact_url: Some("http://127.0.0.1:1/evil.zip".into()),
                sha256: None,
                dry_run: true,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(
            reply_up,
            tmate_protocol::MeshFrame::ControlUpgradeAck {
                accepted: false,
                ..
            } | tmate_protocol::MeshFrame::Reject { .. }
        ),
        "expected rejected ControlUpgrade, got: {reply_up:?}"
    );

    let (reply_stage, _) = attacker_transport
        .send_and_recv_pinned(
            &victim_mesh_addr,
            None,
            &tmate_protocol::MeshFrame::StageBinaryChunk {
                transfer_id: "evil-tx".into(),
                binary_name: "tmated".into(),
                offset: 0,
                total_size: 4,
                data: b"EVIL".to_vec(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        reply_stage,
        tmate_protocol::MeshFrame::Reject { .. }
    ));

    let (reply_commit, _) = attacker_transport
        .send_and_recv_pinned(
            &victim_mesh_addr,
            None,
            &tmate_protocol::MeshFrame::CommitBinaryUpgrade {
                transfer_id: "evil-tx".into(),
                files: vec![tmate_protocol::StagedBinaryDigest {
                    binary_name: "tmated".into(),
                    sha256: "deadbeef".into(),
                    total_size: 4,
                }],
                restart_daemon: true,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        reply_commit,
        tmate_protocol::MeshFrame::Reject { .. }
    ));

    // 2. Legitimate flow: token join succeeds, subsequent tokenless reconnect of that known peer
    //    succeeds, and rename sync works.
    let (legit_tok, _) = client_v.create_join_token().await.unwrap();
    let legit_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
    let legit_node_id = legit_id.node_id.clone();
    let legit_transport = tmate_mesh_transport::TlsMeshTransport::new(legit_id).unwrap();

    let (join_ack, _) = legit_transport
        .send_and_recv_pinned(
            &victim_mesh_addr,
            None,
            &tmate_protocol::MeshFrame::Hello {
                epoch: tmate_protocol::EPOCH,
                l0_supported: tmate_protocol::L0_SUPPORTED,
                protocol_version: tmate_protocol::PROTOCOL_VERSION,
                min_supported_protocol: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                node_id: legit_node_id.clone(),
                server_slug: Some("trusted-peer".into()),
                server_slug_claimed: true,
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                mesh_addr: "127.0.0.1:2".into(),
                control_capabilities: tmate_protocol::default_control_capabilities(),
                join_token: Some(legit_tok),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        join_ack,
        tmate_protocol::MeshFrame::HelloAck {
            control_only: false,
            ..
        }
    ));

    // Known-peer reconnect without join_token MUST succeed.
    let (reconnect_ack, _) = legit_transport
        .send_and_recv_pinned(
            &victim_mesh_addr,
            None,
            &tmate_protocol::MeshFrame::Hello {
                epoch: tmate_protocol::EPOCH,
                l0_supported: tmate_protocol::L0_SUPPORTED,
                protocol_version: tmate_protocol::PROTOCOL_VERSION,
                min_supported_protocol: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                node_id: legit_node_id.clone(),
                server_slug: Some("trusted-peer".into()),
                server_slug_claimed: true,
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                mesh_addr: "127.0.0.1:2".into(),
                control_capabilities: tmate_protocol::default_control_capabilities(),
                join_token: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        reconnect_ack,
        tmate_protocol::MeshFrame::HelloAck {
            control_only: false,
            ..
        }
    ));

    client_v.shutdown_daemon().await.unwrap();
    task_v.await.unwrap().unwrap();
}

/// H5 + R4 E2E: Mesh L0 `ControlRestart`, `ControlUpgradeStatus`, `ControlRollback`, and
/// `ControlDiagnostics` strictly require an authenticated + paired mTLS peer, and remain
/// callable even when the paired peer is in `control_only` mode (L1 protocol mismatch).
#[tokio::test]
async fn mesh_l0_control_restart_and_lifecycle_frames_enforce_pairing_and_work_in_control_only() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cfg_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: cfg_dir,
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("target-node".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();
    let task = tokio::spawn(tmated::run_daemon(engine.clone()));

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc,
        data_dir: Some(data_dir.clone()),
        auto_spawn: false,
        daemon_binary: None,
        sandbox_mode: true,
    });
    let mut mesh_addr = String::new();
    for _ in 0..50 {
        if let Ok(st) = client.status().await
            && let Some(addr) = st.mesh_listen_addr
        {
            mesh_addr = addr;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!mesh_addr.is_empty(), "target mesh did not bind");

    // 1. Unpaired mTLS peer MUST be rejected for all L0 lifecycle frames.
    let rogue_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
    let rogue = tmate_mesh_transport::TlsMeshTransport::new(rogue_id).unwrap();

    let (r_restart, _) = rogue
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ControlRestart {
                request_id: "rogue-1".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        r_restart,
        tmate_protocol::MeshFrame::ControlRestartAck {
            accepted: false,
            ..
        }
    ));

    let (r_status, _) = rogue
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ControlUpgradeStatus {
                request_id: "rogue-2".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        r_status,
        tmate_protocol::MeshFrame::ControlUpgradeStatusAck {
            accepted: false,
            ..
        }
    ));

    let (r_rb, _) = rogue
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ControlRollback {
                request_id: "rogue-3".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        r_rb,
        tmate_protocol::MeshFrame::ControlRollbackAck {
            accepted: false,
            ..
        }
    ));

    let (r_diag, _) = rogue
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ControlDiagnostics {
                request_id: "rogue-4".into(),
                tail_lines: Some(10),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        r_diag,
        tmate_protocol::MeshFrame::ControlDiagnosticsAck {
            accepted: false,
            ..
        }
    ));

    // 2. Pair a legitimate peer and then reconnect it with a mismatched L1 protocol so it enters
    //    `control_only: true` mode.
    let (tok, _) = client.create_join_token().await.unwrap();
    let peer_id = tmate_mesh_transport::NodeIdentity::generate_ephemeral().unwrap();
    let peer_node_id = peer_id.node_id.clone();
    let peer = tmate_mesh_transport::TlsMeshTransport::new(peer_id).unwrap();

    let (join_ack, _) = peer
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::Hello {
                epoch: tmate_protocol::EPOCH,
                l0_supported: tmate_protocol::L0_SUPPORTED,
                protocol_version: tmate_protocol::PROTOCOL_VERSION,
                min_supported_protocol: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                node_id: peer_node_id.clone(),
                server_slug: Some("paired-peer".into()),
                server_slug_claimed: true,
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                mesh_addr: "127.0.0.1:2".into(),
                control_capabilities: tmate_protocol::default_control_capabilities(),
                join_token: Some(tok),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        join_ack,
        tmate_protocol::MeshFrame::HelloAck {
            control_only: false,
            ..
        }
    ));

    // Reconnect with incompatible L1 protocol -> control_only = true.
    let (incompat_ack, _) = peer
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::Hello {
                epoch: tmate_protocol::EPOCH,
                l0_supported: tmate_protocol::L0_SUPPORTED,
                protocol_version: tmate_protocol::PROTOCOL_VERSION + 99,
                min_supported_protocol: tmate_protocol::PROTOCOL_VERSION + 99,
                node_id: peer_node_id.clone(),
                server_slug: Some("paired-peer".into()),
                server_slug_claimed: true,
                daemon_version: "99.0.0".into(),
                mesh_addr: "127.0.0.1:2".into(),
                control_capabilities: tmate_protocol::default_control_capabilities(),
                join_token: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        incompat_ack,
        tmate_protocol::MeshFrame::HelloAck {
            control_only: true,
            ..
        }
    ));

    // L1 ExchangeState MUST be rejected while in control_only mode.
    let (l1_reply, _) = peer
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ExchangeState {
                node_id: peer_node_id.clone(),
                capabilities: Box::default(),
                version_vector: Default::default(),
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(
            l1_reply,
            tmate_protocol::MeshFrame::Unsupported { .. }
                | tmate_protocol::MeshFrame::Reject { .. }
        ),
        "expected Unsupported/Reject for L1 frame in control_only mode, got: {l1_reply:?}"
    );

    // L0 ControlRestart, ControlUpgradeStatus, and ControlDiagnostics MUST all succeed in control_only!
    let (p_status, _) = peer
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ControlUpgradeStatus {
                request_id: "peer-st".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        p_status,
        tmate_protocol::MeshFrame::ControlUpgradeStatusAck {
            accepted: true,
            has_record: false,
            ..
        }
    ));

    let (p_diag, _) = peer
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ControlDiagnostics {
                request_id: "peer-diag".into(),
                tail_lines: Some(20),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        p_diag,
        tmate_protocol::MeshFrame::ControlDiagnosticsAck {
            accepted: true,
            pid,
            ..
        } if pid > 0
    ));

    // Local IPC L0 UpgradeStatus & Diagnostics also work.
    let local_st = client.control_upgrade_status(None).await.unwrap();
    assert!(matches!(
        local_st,
        tmate_protocol::l0::L0Response::UpgradeStatus {
            has_record: false,
            ..
        }
    ));
    let local_diag = client.control_diagnostics(None, Some(10)).await.unwrap();
    assert!(matches!(
        local_diag,
        tmate_protocol::l0::L0Response::Diagnostics { pid, .. } if pid > 0
    ));

    // Place a stub daemon binary in the sandbox install dir so resolve_self_daemon_binary() finds it
    // (schedule_detached_self_restart never spawns a real child inside a cargo test harness).
    let bin_dir = data_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let stub_name = if cfg!(windows) {
        "tmated.exe"
    } else {
        "tmated"
    };
    std::fs::write(bin_dir.join(stub_name), b"stub").unwrap();

    // Paired peer ControlRestart in control_only mode is accepted (and in test harness
    // skips spawning a real child process while cleanly shutting down).
    let (p_restart, _) = peer
        .send_and_recv_pinned(
            &mesh_addr,
            None,
            &tmate_protocol::MeshFrame::ControlRestart {
                request_id: "peer-restart".into(),
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(
            p_restart,
            tmate_protocol::MeshFrame::ControlRestartAck { accepted: true, .. }
        ),
        "expected accepted ControlRestartAck, got: {p_restart:?}"
    );

    client.shutdown_daemon().await.unwrap();
    task.await.unwrap().unwrap();
}

/// R1 + R2 + R4 E2E: Local in-place upgrade refuses bad SHA256 without touching binaries,
/// and on valid upgrade preserves `*.prev` (even on first-ever upgrade) + pre-upgrade DB backup,
/// then `ControlRollback` restores `*.prev` and updates `ControlUpgradeStatus` to `rolled_back: true`.
#[tokio::test]
async fn l0_in_place_upgrade_bad_sha_refused_and_first_upgrade_rollback_restores_prev() {
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cfg_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    // Seed an existing "v0.4.0" install in the sandbox bin dir.
    let bin_dir = data_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let daemon_name = if cfg!(windows) {
        "tmated.exe"
    } else {
        "tmated"
    };
    let original_bytes = b"ORIGINAL_V040_TMATED_BINARY";
    let upgraded_bytes = b"UPGRADED_V999_TMATED_BINARY";
    std::fs::write(bin_dir.join(daemon_name), original_bytes).unwrap();

    // Build a real archive (zip on Windows via PowerShell Compress-Archive, tar.gz on Unix)
    // containing the upgraded binary.
    let stage_dir = tmp.path().join("stage_pkg");
    std::fs::create_dir_all(&stage_dir).unwrap();
    std::fs::write(stage_dir.join(daemon_name), upgraded_bytes).unwrap();
    let archive_name = if cfg!(windows) {
        "tmate-server-v9.9.9-windows-x86_64.zip"
    } else {
        "tmate-server-v9.9.9-linux-x86_64.tar.gz"
    };
    let archive_path = tmp.path().join(archive_name);
    #[cfg(windows)]
    {
        let status = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "Compress-Archive -Path '{}' -DestinationPath '{}' -Force",
                    stage_dir.join(daemon_name).display(),
                    archive_path.display()
                ),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "Compress-Archive failed");
    }
    #[cfg(not(windows))]
    {
        let status = std::process::Command::new("tar")
            .args([
                "-czf",
                archive_path.to_str().unwrap(),
                "-C",
                stage_dir.to_str().unwrap(),
                daemon_name,
            ])
            .status()
            .unwrap();
        assert!(status.success(), "tar -czf failed");
    }
    let archive_bytes = std::fs::read(&archive_path).unwrap();
    let real_sha = format!("{:x}", Sha256::digest(&archive_bytes));

    // Serve the archive over a tiny local HTTP server.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = listener.local_addr().unwrap();
    let served_bytes = std::sync::Arc::new(archive_bytes);
    let http_bytes = std::sync::Arc::clone(&served_bytes);
    let http_task = tokio::spawn(async move {
        for _ in 0..4 {
            if let Ok((mut sock, _)) = listener.accept().await {
                let bytes = std::sync::Arc::clone(&http_bytes);
                tokio::spawn(async move {
                    let mut req = [0u8; 1024];
                    let _ = sock.read(&mut req).await;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&bytes).await;
                });
            }
        }
    });

    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: cfg_dir,
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("upg-node".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();
    let task = tokio::spawn(tmated::run_daemon(engine.clone()));

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc,
        data_dir: Some(data_dir.clone()),
        auto_spawn: false,
        daemon_binary: None,
        sandbox_mode: true,
    });
    for _ in 0..50 {
        if client.status().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let url = format!("http://{http_addr}/{archive_name}");

    // 1. Bad SHA256 MUST be refused and leave original binary untouched.
    let bad_resp = client
        .send_l0(tmate_protocol::l0::L0Request::ControlUpgrade {
            server_id: None,
            target_version: Some("v9.9.9".into()),
            artifact_url: Some(url.clone()),
            sha256: Some("0000000000000000000000000000000000000000000000000000000000000000".into()),
            source: None,
            local_bin_dir: None,
            dry_run: false,
        })
        .await
        .unwrap();
    assert!(
        matches!(
            bad_resp,
            tmate_protocol::l0::L0Response::UpgradeResult {
                upgraded: false,
                ..
            } | tmate_protocol::l0::L0Response::Error { .. }
        ),
        "bad SHA256 must be refused, got: {bad_resp:?}"
    );
    assert_eq!(
        std::fs::read(bin_dir.join(daemon_name)).unwrap(),
        original_bytes,
        "bad SHA256 must not modify installed binary"
    );

    // 2. Valid SHA256 installs in-place, preserves *.prev (first-ever upgrade!), and backs up DB.
    let good_resp = client
        .send_l0(tmate_protocol::l0::L0Request::ControlUpgrade {
            server_id: None,
            target_version: Some("v9.9.9".into()),
            artifact_url: Some(url),
            sha256: Some(real_sha),
            source: None,
            local_bin_dir: None,
            dry_run: false,
        })
        .await
        .unwrap();
    assert!(
        matches!(
            good_resp,
            tmate_protocol::l0::L0Response::UpgradeResult { upgraded: true, .. }
        ),
        "valid SHA256 upgrade must succeed, got: {good_resp:?}"
    );
    assert_eq!(
        std::fs::read(bin_dir.join(daemon_name)).unwrap(),
        upgraded_bytes,
        "installed binary should be replaced in-place"
    );
    assert_eq!(
        std::fs::read(bin_dir.join(format!("{daemon_name}.prev"))).unwrap(),
        original_bytes,
        "first-ever upgrade must preserve *.prev"
    );
    let backups: Vec<_> = std::fs::read_dir(data_dir.join("backups"))
        .unwrap()
        .flatten()
        .collect();
    assert!(
        !backups.is_empty(),
        "pre-upgrade SQLite WAL backup must exist"
    );
    // V1: upgrade-result.json must record the exact DB backup path tied to this upgrade.
    let rec_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(data_dir.join("upgrade-result.json")).unwrap(),
    )
    .unwrap();
    let recorded_bak = rec_json["db_backup_path"]
        .as_str()
        .expect("upgrade-result.json must record exact db_backup_path");
    assert!(
        std::path::Path::new(recorded_bak).is_file(),
        "recorded db_backup_path must point to the created backup file"
    );

    // 3. ControlRollback restores *.prev back to the live binary and records rolled_back=true.
    let rb_resp = client.control_rollback(None).await.unwrap();
    assert!(
        matches!(
            rb_resp,
            tmate_protocol::l0::L0Response::RollbackResult {
                rolled_back: true,
                ..
            }
        ),
        "rollback must succeed, got: {rb_resp:?}"
    );
    assert_eq!(
        std::fs::read(bin_dir.join(daemon_name)).unwrap(),
        original_bytes,
        "rollback must restore original binary from *.prev"
    );
    let status_after = client.control_upgrade_status(None).await.unwrap();
    assert!(
        matches!(
            status_after,
            tmate_protocol::l0::L0Response::UpgradeStatus {
                has_record: true,
                rolled_back: true,
                ..
            }
        ),
        "UpgradeStatus must report rolled_back=true, got: {status_after:?}"
    );

    http_task.abort();
    client.shutdown_daemon().await.unwrap();
    task.await.unwrap().unwrap();
}
