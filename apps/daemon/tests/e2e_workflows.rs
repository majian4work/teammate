//! End-to-end integration tests exercising `TmatedEngine` + `TmateClient` over real Local IPC.

use std::process::Command;
use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{
    BotRule, BotTrigger, DynamicCredentialKind, PathAlias, RuntimeKind, ServerStatus,
    WorkspaceOwnership,
};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

#[tokio::test]
async fn full_ipc_workflow_workspaces_creds_bots_handoff_and_self_evolve() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    // Seed an isolated temporary Teammate git repo for Self-Evolve worktree testing.
    let self_repo = tmp.path().join("teammate-src");
    std::fs::create_dir_all(&self_repo).unwrap();
    std::fs::write(self_repo.join("AGENTS.md"), "# Test AGENTS\n").unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "test@teammate.local"],
        vec!["config", "user.name", "Teammate Test"],
        vec!["add", "."],
        vec!["commit", "-m", "init"],
    ] {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&self_repo)
                .args(&args)
                .status()
                .unwrap()
                .success()
        );
    }

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: Some(self_repo.clone()),
    };

    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    // 1. Daemon status & server listing
    let st = client.status().await.unwrap();
    assert!(st.sandbox_mode);
    assert!(st.online_servers >= 1);

    // 2. Add custom server (saved strictly to Teammate servers.toml) & build GitHub Releases plan
    let added = client
        .add_custom_server(
            "gpu-lab".into(),
            "GPU Lab".into(),
            "10.0.0.88".into(),
            Some("ml".into()),
            Some(22),
            None,
            Some("/srv/ws".into()),
        )
        .await
        .unwrap();
    assert_eq!(added.status, ServerStatus::NotInitialized);
    assert!(config_dir.join("servers.toml").is_file());

    let plan = client
        .build_bootstrap_plan(
            "gpu-lab".into(),
            "linux".into(),
            "x86_64".into(),
            Some("v0.1.0".into()),
        )
        .await
        .unwrap();
    assert!(
        plan.archive_url
            .contains("github.com/majian4work/teammate/releases")
    );
    assert!(!plan.manual_desktop_scp_commands.is_empty());
    assert!(!plan.manual_direct_commands.is_empty());

    // 3. Configure Server-Local Path Alias (never synced) on `local`
    let weights_dir = tmp.path().join("local-weights");
    std::fs::create_dir_all(&weights_dir).unwrap();
    std::fs::write(weights_dir.join("model.bin"), b"weights").unwrap();
    let updated_local = client
        .set_server_aliases(
            "local".into(),
            vec![PathAlias {
                name: "models".into(),
                local_path: weights_dir.to_string_lossy().to_string(),
                read_only: true,
                description: "Local NVMe weights".into(),
                extra: Default::default(),
            }],
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(updated_local.path_aliases.len(), 1);

    // 4. Multi-Repo Workspace scan (auto-checkpoint defaults OFF) + Handoff + Remote Verify
    let ws_root = tmp.path().join("rag-platform");
    std::fs::create_dir_all(&ws_root).unwrap();
    std::fs::write(ws_root.join("AGENTS.md"), "# Multi-repo rules\n").unwrap();
    let repo_dir = ws_root.join("inference");
    std::fs::create_dir_all(&repo_dir).unwrap();
    Command::new("git")
        .current_dir(&repo_dir)
        .args(["init", "-q"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&repo_dir)
        .args(["config", "user.email", "t@t"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&repo_dir)
        .args(["config", "user.name", "T"])
        .status()
        .unwrap();
    std::fs::write(repo_dir.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    Command::new("git")
        .current_dir(&repo_dir)
        .args(["add", "."])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&repo_dir)
        .args(["commit", "-qm", "init"])
        .status()
        .unwrap();
    std::fs::write(repo_dir.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();

    let ws = client
        .scan_workspace("local".into(), ws_root.to_string_lossy().to_string(), None)
        .await
        .unwrap();
    assert!(!ws.auto_checkpoint_enabled);
    assert_eq!(ws.repos.len(), 1);

    // 4b. Workspace inspector RPCs (single-level dir browse, safe Read, Multi-Repo Git Diff)
    let files = client
        .list_workspace_files(
            ws_root.to_string_lossy().to_string(),
            None,
            Some("".into()),
            Some(100),
        )
        .await
        .unwrap();
    assert!(
        files
            .iter()
            .any(|f| f.relative_path == "AGENTS.md" && !f.is_dir)
    );
    assert!(
        files
            .iter()
            .any(|f| f.relative_path == "inference" && f.is_dir)
    );
    assert!(!files.iter().any(|f| f.relative_path.contains('/')));
    let sub_files = client
        .list_workspace_files(
            ws_root.to_string_lossy().to_string(),
            None,
            Some("inference".into()),
            Some(100),
        )
        .await
        .unwrap();
    assert!(
        sub_files
            .iter()
            .any(|f| f.relative_path == "inference/lib.rs")
    );
    let preview = client
        .read_workspace_file(
            ws_root.to_string_lossy().to_string(),
            None,
            "AGENTS.md".into(),
        )
        .await
        .unwrap();
    assert!(preview.content.contains("Multi-repo rules"));
    let diffs = client
        .get_workspace_diff(ws_root.to_string_lossy().to_string(), None)
        .await
        .unwrap();
    assert!(diffs.iter().any(|d| d.repo == "inference"
        && d.relative_path == "lib.rs"
        && d.diff_text.contains("+pub fn v() -> u32 { 2 }")));

    // 4c. Dev Container detection & inspection (JSONC with comments & loopback ports)
    std::fs::create_dir_all(ws_root.join(".devcontainer")).unwrap();
    std::fs::write(
        ws_root.join(".devcontainer/devcontainer.json"),
        r#"{
            // GPU devcontainer
            "name": "RAG GPU",
            "image": "rust:1.85-bookworm",
            "forwardPorts": [8080, 8888]
        }"#,
    )
    .unwrap();
    let dc_info = client
        .inspect_devcontainer(ws_root.to_string_lossy().to_string(), None)
        .await
        .unwrap();
    assert!(dc_info.detected);
    assert_eq!(dc_info.image, "rust:1.85-bookworm");
    assert_eq!(dc_info.forward_ports, vec![8080, 8888]);

    let rv = client
        .remote_verify(ws.id.clone(), "gpu-lab".into(), "cargo test".into())
        .await
        .unwrap();
    assert!(!rv.source_marked_read_only);
    assert_eq!(rv.patches_packaged, 1);

    let handoff = client
        .handoff_workspace(ws.id.clone(), "gpu-lab".into(), None)
        .await
        .unwrap();
    assert!(handoff.source_marked_read_only);
    assert_eq!(handoff.patches_packaged, 1);
    let refreshed_ws = client
        .list_workspaces()
        .await
        .unwrap()
        .into_iter()
        .find(|w| w.id == ws.id)
        .unwrap();
    assert_eq!(
        refreshed_ws.ownership,
        WorkspaceOwnership::HandedOffReadOnly
    );

    // 5. Dynamic Credentials: On/Off toggle only (no confirmation policy or custom credentials)
    let creds = client
        .toggle_dynamic_credential(DynamicCredentialKind::SshAgent, true)
        .await
        .unwrap();
    assert!(
        creds
            .dynamic
            .iter()
            .any(|c| c.kind == DynamicCredentialKind::SshAgent && c.enabled)
    );

    let ok_msg = client
        .request_dynamic_credential_use(
            DynamicCredentialKind::SshAgent,
            "git push origin feat/mtls".into(),
            Some("github.com".into()),
            Some(10),
        )
        .await
        .unwrap();
    assert!(ok_msg.contains("Allowed"));

    client
        .toggle_dynamic_credential(DynamicCredentialKind::SshAgent, false)
        .await
        .unwrap();
    let denied_res = client
        .request_dynamic_credential_use(
            DynamicCredentialKind::SshAgent,
            "ssh untrusted-host".into(),
            Some("untrusted.example".into()),
            Some(10),
        )
        .await;
    assert!(denied_res.is_err());

    let audit_entries = client.list_audit_log(30).await.unwrap();
    assert!(
        audit_entries
            .iter()
            .any(|e| e.action == "credential.dynamic_use")
    );
    assert!(
        audit_entries
            .iter()
            .any(|e| e.action == "credential.dynamic_denied")
    );

    // 5b. Live PTY terminal stream & automatic PR URL detection
    let sess = client
        .create_pane(
            "local".into(),
            ws_root.to_string_lossy().to_string(),
            Some(ws.name.clone()),
            Some("PR Detect Check".into()),
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .unwrap();
    let pr_cmd: &[u8] = if cfg!(windows) {
        b"Write-Output \"PR=https://github.com/majian4work/teammate/pull/99\"\r\n"
    } else {
        b"echo PR=https://github.com/majian4work/teammate/pull/99\n"
    };
    client
        .write_terminal(sess.id.clone(), pr_cmd.to_vec())
        .await
        .unwrap();
    let mut captured = String::new();
    let mut offset = 0u64;
    let max_polls = if cfg!(windows) { 80 } else { 25 };
    for _ in 0..max_polls {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let chunk = client.read_terminal(sess.id.clone(), offset).await.unwrap();
        offset = chunk.next_offset;
        let chunk_str = String::from_utf8_lossy(&chunk.data);
        if chunk_str.contains("\x1b[6n") {
            let _ = client
                .write_terminal(sess.id.clone(), b"\x1b[1;1R".to_vec())
                .await;
        }
        captured.push_str(&chunk_str);
        if captured.contains("pull/99") {
            break;
        }
    }
    let sess_id_for_pr = sess.id.clone();
    let _ = client.stop_pane(sess.id).await;

    // 6. Auto-linked PR from terminal + Manual Link PR + `gh` toggle guard
    let auto_prs = client.list_prs().await.unwrap();
    let auto_pr = auto_prs
        .iter()
        .find(|p| p.repo == "majian4work/teammate" && p.number == 99)
        .expect("expected PR #99 to be auto-linked from live terminal output");
    assert_eq!(auto_pr.pane_id.as_deref(), Some(sess_id_for_pr.as_str()));

    // When Dynamic GitHub CLI credential is toggled OFF, sync_prs refuses to invoke `gh` cleanly.
    client
        .toggle_dynamic_credential(DynamicCredentialKind::GithubCli, false)
        .await
        .unwrap();
    let blocked_sync = client.sync_prs(None).await.unwrap();
    assert_eq!(blocked_sync.prs_updated, 0);
    assert!(
        blocked_sync
            .warning
            .as_deref()
            .unwrap_or("")
            .contains("OFF")
    );

    let pr = client
        .link_pr(
            "majian4work/teammate".into(),
            7,
            "Wire workspace handoff".into(),
            "feat/handoff".into(),
            Some(ws.id.clone()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(pr.repo, "majian4work/teammate");

    let rule = BotRule {
        id: "bot-test".into(),
        name: "Nightly check".into(),
        enabled: false,
        trigger: BotTrigger::Schedule {
            cron: "*/5 * * * *".into(),
        },
        target_server_id: "local".into(),
        precheck_command: Some("exit 1".into()),
        instructions_md: "Check regressions".into(),
        require_approval_before_push: true,
        ..Default::default()
    };
    client.upsert_bot_rule(rule).await.unwrap();
    let bot_run = client.trigger_bot_now("bot-test".into()).await.unwrap();
    assert_eq!(bot_run.rule_id, "bot-test");
    assert_eq!(bot_run.status, tmate_domain::BotRunStatus::NeedsApproval);

    // Triggering a Bot with `require_approval_before_push` creates a pending Needs You item!
    let approvals = client.list_approvals().await.unwrap();
    let apr = approvals
        .iter()
        .find(|a| a.bot_run_id.as_deref() == Some(bot_run.id.as_str()))
        .expect("expected pending approval item linked to bot run");
    assert_eq!(apr.version, 1);

    let resolved = client
        .resolve_approval(apr.id.clone(), true, 1)
        .await
        .unwrap();
    assert_eq!(resolved.status, tmate_domain::ApprovalStatus::Approved);
    assert_eq!(resolved.version, 2);

    // Stale CAS version MUST be rejected cleanly (single-winner across Mesh/clients).
    let conflict = client.resolve_approval(apr.id.clone(), false, 1).await;
    assert!(conflict.is_err());

    // Linked BotRun should now be promoted to Succeeded.
    let (_rules, runs) = client.list_bots().await.unwrap();
    let updated_run = runs.iter().find(|r| r.id == bot_run.id).unwrap();
    assert_eq!(updated_run.status, tmate_domain::BotRunStatus::Succeeded);

    client.delete_bot_rule("bot-test".into()).await.unwrap();
    let (rules_after, _) = client.list_bots().await.unwrap();
    assert!(rules_after.iter().all(|r| r.id != "bot-test"));

    // 7. Self-Evolve plan + real isolated worktree creation & live session launch
    let ui_plan = client
        .plan_self_evolve(
            "Add hide-draft filter to PR panel".into(),
            RuntimeKind::CopilotCli,
            "local".into(),
        )
        .await
        .unwrap();
    assert_eq!(ui_plan.trial_mode, "preview_build");

    let daemon_plan = client
        .plan_self_evolve(
            "Add new sqlite index to tmated protocol".into(),
            RuntimeKind::CopilotCli,
            "local".into(),
        )
        .await
        .unwrap();
    assert_eq!(daemon_plan.trial_mode, "isolated_sandbox_daemon");

    let launched = client
        .launch_self_evolve(
            "Add compact badge to sidebar".into(),
            RuntimeKind::LoginShell,
            "local".into(),
        )
        .await
        .unwrap();
    assert!(launched.worktree_created);
    assert!(
        std::path::Path::new(&launched.plan.worktree_path)
            .join(".git")
            .exists()
    );
    assert!(std::path::Path::new(&launched.brief_path).is_file());
    assert_eq!(launched.pane.working_dir, launched.plan.worktree_path);
    let _ = client.stop_pane(launched.pane.id).await;

    // 8. Launch a real Login Shell session with local alias projected into `.tm/models`
    let alias_shell_args: Vec<String> = if cfg!(windows) {
        vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "Write-Output SHELL_ALIAS_OK; Get-ChildItem .tm\\models".into(),
        ]
    } else {
        vec!["-c".into(), "echo SHELL_ALIAS_OK && ls .tm/models".into()]
    };
    let sess = client
        .create_pane(
            "local".into(),
            ws_root.to_string_lossy().to_string(),
            Some("rag-platform".into()),
            None,
            RuntimeKind::LoginShell,
            false,
            vec!["models".into()],
            None,
            alias_shell_args,
        )
        .await
        .unwrap();
    assert!(ws_root.join(".tm/models/model.bin").exists());
    let mut output = String::new();
    let max_alias_polls = if cfg!(windows) { 100 } else { 30 };
    for _ in 0..max_alias_polls {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let chunk = client.read_terminal(sess.id.clone(), 0).await.unwrap();
        output = String::from_utf8_lossy(&chunk.data).into_owned();
        if output.contains("SHELL_ALIAS_OK") && output.contains("model.bin") {
            break;
        }
    }
    assert!(
        output.contains("SHELL_ALIAS_OK"),
        "unexpected terminal output: {output:?}"
    );
    assert!(
        output.contains("model.bin"),
        "alias symlink missing in shell output: {output:?}"
    );

    client.stop_pane(sess.id).await.unwrap();
    client.shutdown_daemon().await.unwrap();
    daemon_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn user_visible_daemon_and_cli_outputs_never_expose_node_ids() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);
    let ws_root = tmp.path().join("demo-ws");
    std::fs::create_dir_all(&ws_root).unwrap();

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("audit-pc".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    };

    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    // Create a workspace + pane + team + stop pane to populate all user-visible views.
    let shell_args: Vec<String> = if cfg!(windows) {
        vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "Write-Output OK".into(),
        ]
    } else {
        vec!["-c".into(), "echo OK".into()]
    };
    let pane = client
        .create_pane(
            "local".into(),
            ws_root.to_string_lossy().to_string(),
            Some("demo-ws".into()),
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            shell_args,
        )
        .await
        .unwrap();
    let _ = client
        .create_team("Audit Team".into(), String::new(), vec![])
        .await;
    let _ = client.stop_pane(pane.id.clone()).await;

    // 1. Daemon events must use server_slug, never `node-`.
    let mut events = Vec::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        client.stream_events(0, |ev| {
            events.push(ev);
            events.len() < 2
        }),
    )
    .await;
    assert!(!events.is_empty());
    for ev in &events {
        assert!(
            !ev.summary.contains("node-"),
            "event summary leaked node-id: {}",
            ev.summary
        );
        if let Some(addr) = ev.payload.get("addr").and_then(|v| v.as_str()) {
            assert!(
                !addr.contains("node-"),
                "event payload.addr leaked node-id: {addr}"
            );
        }
    }

    // 2. Daemon error messages must not echo raw `node-` IDs back to users.
    let forget_err = client
        .forget_incompatible_peer("node-deadbeef1234".into())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !forget_err.contains("node-"),
        "forget_incompatible_peer error leaked node-id: {forget_err}"
    );

    // 3. Locate the sibling `tmate` CLI binary in `target/<profile>` and verify its human text outputs contain no `node-`.
    let exe_name = if cfg!(windows) { "tmate.exe" } else { "tmate" };
    let cli_bin = std::env::current_exe().ok().and_then(|p| {
        p.ancestors()
            .skip(1)
            .take(5)
            .map(|dir| dir.join(exe_name))
            .find(|cand| cand.is_file())
    });
    if let Some(bin) = cli_bin {
        for args in [
            vec!["status"],
            vec!["servers", "ls"],
            vec!["workspaces", "ls"],
            vec!["panes", "ls"],
            vec!["team", "ls"],
            vec!["events", "--count", "2"],
        ] {
            let out = tokio::process::Command::new(&bin)
                .arg("--ipc")
                .arg(&ipc)
                .args(&args)
                .output()
                .await
                .expect("failed to run tmate CLI");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "tmate {args:?} failed: stdout={stdout} stderr={stderr}"
            );
            assert!(
                !stdout.contains("node-"),
                "tmate {args:?} stdout leaked node-id:\n{stdout}"
            );
            assert!(
                !stderr.contains("node-"),
                "tmate {args:?} stderr leaked node-id:\n{stderr}"
            );
        }
    }

    client.shutdown_daemon().await.unwrap();
    daemon_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn team_chain_approval_gates_cross_hop_dispatch_and_canonicalizes_node_id() {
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
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let node_id = engine.node_id.clone();

    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    // 1. Verify newly scanned workspaces and created sessions store canonical node_id (not "local").
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();
    let scanned_a = client
        .scan_workspace(
            "local".into(),
            ws_a.to_string_lossy().to_string(),
            Some("alpha".into()),
        )
        .await
        .unwrap();
    assert_eq!(scanned_a.primary_server_id, node_id);

    let sess_a = client
        .create_pane(
            "local".into(),
            ws_a.to_string_lossy().to_string(),
            Some("alpha".into()),
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(sess_a.server_id, node_id);

    let sess_b = client
        .create_pane(
            "local".into(),
            ws_b.to_string_lossy().to_string(),
            Some("beta".into()),
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(sess_b.server_id, node_id);

    // 2. Create Team with both workspaces and enable require_chain_approval.
    let team = client
        .create_team(
            "strict-team".into(),
            "chain approval test".into(),
            vec![
                tmate_domain::TeamMember {
                    id: String::new(),
                    server_id: "local".into(),
                    workspace_id: sess_a.workspace_id.clone(),
                    pane_id: Some(sess_a.id.clone()),
                    alias: "alpha".into(),
                    role_label: "Coder".into(),
                    synced_generation: 0,
                    local_dirty: false,
                    extra: Default::default(),
                },
                tmate_domain::TeamMember {
                    id: String::new(),
                    server_id: "local".into(),
                    workspace_id: sess_b.workspace_id.clone(),
                    pane_id: Some(sess_b.id.clone()),
                    alias: "beta".into(),
                    role_label: "Reviewer".into(),
                    synced_generation: 0,
                    local_dirty: false,
                    extra: Default::default(),
                },
            ],
        )
        .await
        .unwrap();
    assert!(!team.require_chain_approval);

    let updated = client
        .update_team(team.id.clone(), None, None, None, None, Some(true))
        .await
        .unwrap();
    assert!(updated.require_chain_approval);

    // 3. Send a cross-hop Member @beta message (hop_depth = 1) -> must create a pending team_chain approval.
    let msg = client
        .send_team_message(
            team.id.clone(),
            "@beta please review".into(),
            vec![],
            Some(tmate_domain::TeamMessageAuthor::Member {
                server_id: "local".into(),
                pane_id: sess_a.id.clone(),
                label: "alpha".into(),
            }),
            None,
            1,
        )
        .await
        .unwrap();
    assert_eq!(msg.dispatches.len(), 1);
    let dispatch_id = msg.dispatches[0].id.clone();

    let mut pending_apr = None;
    for _ in 0..30 {
        let approvals = client.list_approvals().await.unwrap();
        if let Some(a) = approvals
            .into_iter()
            .find(|a| a.kind == "team_chain" && a.status == tmate_domain::ApprovalStatus::Pending)
        {
            pending_apr = Some(a);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let apr = pending_apr.expect("expected pending team_chain approval card");
    assert_eq!(apr.server_id, node_id);

    // 4. Reject the approval -> dispatch transitions to Cancelled cleanly.
    client
        .resolve_approval(apr.id, false, apr.version)
        .await
        .unwrap();

    let mut cancelled = false;
    for _ in 0..30 {
        let msgs = client
            .list_team_messages(team.id.clone(), Some(10), None)
            .await
            .unwrap();
        if let Some(d) = msgs
            .iter()
            .flat_map(|m| m.dispatches.iter())
            .find(|d| d.id == dispatch_id)
            && d.status == tmate_domain::DispatchStatus::Cancelled
        {
            cancelled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(cancelled, "rejected chain dispatch should be Cancelled");

    let _ = client.stop_pane(sess_a.id).await;
    let _ = client.stop_pane(sess_b.id).await;
    client.shutdown_daemon().await.unwrap();
    daemon_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn protocol_compatibility_isolates_incompatible_entities_and_queues_compatible_upgrades() {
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
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();

    // 1. Incoming Mesh Hello from an authenticated & paired peer with an incompatible protocol
    //    version -> recorded & isolated, kept open in L0 control-only mode!
    let incompat_tok = engine.mesh.create_join_token_for(Some("legacy-gpu".into()));
    let hello_ack = engine
        .mesh
        .handle_incoming_authenticated(
            tmate_protocol::MeshFrame::Hello {
                epoch: tmate_protocol::EPOCH,
                l0_supported: tmate_protocol::L0_SUPPORTED,
                protocol_version: 99,
                min_supported_protocol: 99,
                node_id: "node-incompat-peer".into(),
                server_slug: Some("legacy-gpu".into()),
                server_slug_claimed: false,
                daemon_version: "0.0.1".into(),
                mesh_addr: "127.0.0.1:49999".into(),
                control_capabilities: tmate_protocol::default_control_capabilities(),
                join_token: Some(incompat_tok),
            },
            Some("node-incompat-peer"),
        )
        .unwrap();
    assert!(matches!(
        hello_ack,
        tmate_protocol::MeshFrame::HelloAck {
            control_only: true,
            ..
        }
    ));

    // 2. Incoming Mesh Hello with compatible protocol but older app version (with valid join token) -> accepted & queued for auto-upgrade!
    let compat_tok = engine.mesh.create_join_token_for(Some("older-box".into()));
    let compat_ack = engine
        .mesh
        .handle_incoming_authenticated(
            tmate_protocol::MeshFrame::Hello {
                epoch: tmate_protocol::EPOCH,
                l0_supported: tmate_protocol::L0_SUPPORTED,
                protocol_version: tmate_protocol::PROTOCOL_VERSION,
                min_supported_protocol: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                node_id: "node-older-compat".into(),
                server_slug: Some("older-box".into()),
                server_slug_claimed: false,
                daemon_version: "0.1.0".into(),
                mesh_addr: "127.0.0.1:49998".into(),
                control_capabilities: tmate_protocol::default_control_capabilities(),
                join_token: Some(compat_tok),
            },
            Some("node-older-compat"),
        )
        .unwrap();
    match compat_ack {
        tmate_protocol::MeshFrame::HelloAck {
            protocol_version,
            min_supported_protocol,
            app_version,
            control_only: false,
            ..
        } => {
            assert_eq!(protocol_version, tmate_protocol::PROTOCOL_VERSION);
            assert_eq!(
                min_supported_protocol,
                tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION
            );
            assert!(!app_version.is_empty());
        }
        other => panic!("expected HelloAck(control_only=false), got {other:?}"),
    }
    let upgrade_candidates = engine.mesh.take_upgrade_candidates();
    assert!(upgrade_candidates.iter().any(|id| id == "older-box"));

    // 3. Record an incompatible local runner & verify strict isolation via IPC client.
    engine.record_incompatible_runner(tmate_protocol::IncompatibleRunnerInfo {
        runner_id: "run-old-1".into(),
        pane_id: "pane-old-1".into(),
        pid: 0,
        endpoint: "dead-endpoint".into(),
        protocol_version: 99,
        app_version: "0.0.1".into(),
        reason: "incompatible protocol version 99".into(),
        detected_at_ms: 1,
    });

    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc,
        data_dir: Some(data_dir),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let status = client.status().await.unwrap();
    assert_eq!(status.incompatible_count, 2);
    assert!(!status.ignore_incompatible);

    // Incompatible peer must NEVER appear in ListServers.
    let servers = client.list_servers().await.unwrap();
    assert!(servers.iter().all(|s| s.id != "legacy-gpu"));
    assert!(servers.iter().any(|s| s.id == "older-box"));

    // Diagnostics RPC returns both isolated entities.
    let report = client.list_incompatible_entities().await.unwrap();
    assert_eq!(report.peers.len(), 1);
    assert_eq!(report.runners.len(), 1);
    assert_eq!(report.peers[0].node_id, "node-incompat-peer");
    assert_eq!(report.runners[0].pane_id, "pane-old-1");

    // Ignore Incompatible & Continue policy persists on the daemon.
    let updated = client.set_incompatible_policy(true).await.unwrap();
    assert!(updated.ignore_incompatible);

    // Cleanup runner & forget peer remove both cleanly.
    client
        .cleanup_incompatible_runner("pane-old-1".into())
        .await
        .unwrap();
    client
        .forget_incompatible_peer("node-incompat-peer".into())
        .await
        .unwrap();
    let cleared = client.list_incompatible_entities().await.unwrap();
    assert_eq!(cleared.total_count(), 0);

    client.shutdown_daemon().await.unwrap();
    daemon_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn auto_restores_orphaned_sessions_after_reboot_but_not_user_closed() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    let ws_live_dir = tmp.path().join("ws-live");
    let ws_closed_dir = tmp.path().join("ws-closed");
    let ws_gone_dir = tmp.path().join("ws-gone");
    std::fs::create_dir_all(&ws_live_dir).unwrap();
    std::fs::create_dir_all(&ws_closed_dir).unwrap();
    std::fs::create_dir_all(&ws_gone_dir).unwrap();

    let runner_bin = tmated::find_sibling_runner_binary();

    // Phase 1: Start daemon, create 3 sessions, user-close 1 of them, simulate reboot by
    // stopping the other 2 runners out-of-band (leaving their SQLite rows as `Running`),
    // and delete `ws_gone_dir` to test missing-directory cleanup.
    let (live_sess, closed_sess_id, gone_sess_id, old_live_runner_id) = {
        let cfg = DaemonConfig {
            data_dir: data_dir.clone(),
            config_dir: config_dir.clone(),
            ipc_endpoint: ipc.clone(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: None,
            runner_binary: runner_bin.clone(),
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let daemon_task = tokio::spawn(run_daemon(engine.clone()));
        tokio::time::sleep(Duration::from_millis(120)).await;

        let client = TmateClient::new(ClientOptions {
            ipc_endpoint: ipc.clone(),
            data_dir: Some(data_dir.clone()),
            sandbox_mode: true,
            auto_spawn: false,
            daemon_binary: None,
        });

        let s_live = client
            .create_pane(
                "local".into(),
                ws_live_dir.to_string_lossy().to_string(),
                Some("live-ws".into()),
                Some("keep-me".into()),
                RuntimeKind::LoginShell,
                false,
                vec![],
                None,
                vec![],
            )
            .await
            .unwrap();
        let s_closed = client
            .create_pane(
                "local".into(),
                ws_closed_dir.to_string_lossy().to_string(),
                Some("closed-ws".into()),
                Some("user-closed".into()),
                RuntimeKind::LoginShell,
                false,
                vec![],
                None,
                vec![],
            )
            .await
            .unwrap();
        let s_gone = client
            .create_pane(
                "local".into(),
                ws_gone_dir.to_string_lossy().to_string(),
                Some("gone-ws".into()),
                Some("deleted-dir".into()),
                RuntimeKind::LoginShell,
                false,
                vec![],
                None,
                vec![],
            )
            .await
            .unwrap();

        // Explicit user close for s_closed.
        client.stop_pane(s_closed.id.clone()).await.unwrap();

        // Simulate OS reboot: terminate the underlying runners directly WITHOUT calling
        // StopPane so SQLite still records s_live and s_gone as `Running`.
        for sock in [
            s_live.runner_socket.as_deref(),
            s_gone.runner_socket.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let _ = tmate_protocol::send_runner_request(
                sock,
                &tmate_protocol::RunnerRequest::Terminate,
            )
            .await;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;

        client.shutdown_daemon().await.unwrap();
        daemon_task.await.unwrap().unwrap();

        // Delete ws_gone_dir while the machine is "down".
        let _ = std::fs::remove_dir_all(&ws_gone_dir);

        (
            s_live.clone(),
            s_closed.id.clone(),
            s_gone.id.clone(),
            s_live.runner_id.clone(),
        )
    };

    // Phase 2: Boot a fresh daemon against the same SQLite store (simulating post-reboot boot).
    let cfg2 = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: runner_bin.clone(),
        repo_root_hint: None,
    };
    let engine2 = TmatedEngine::initialize(cfg2).await.unwrap();
    let daemon_task2 = tokio::spawn(run_daemon(engine2.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client2 = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let sessions = client2.list_panes().await.unwrap();
    let restored = sessions
        .iter()
        .find(|s| s.id == live_sess.id)
        .expect("orphaned Running session must still exist");
    let closed = sessions
        .iter()
        .find(|s| s.id == closed_sess_id)
        .expect("user-closed session must still exist");
    let gone = sessions
        .iter()
        .find(|s| s.id == gone_sess_id)
        .expect("deleted-dir session must still exist");

    // 1. User-closed session MUST remain Completed and NEVER auto-restore.
    assert_eq!(closed.status, tmate_domain::PaneStatus::Completed);

    // 2. Deleted-directory session MUST transition to Completed without recreating the dir.
    assert_eq!(gone.status, tmate_domain::PaneStatus::Completed);
    assert!(!ws_gone_dir.exists());

    // 3. Orphaned Running session with existing directory MUST be auto-restored in place!
    assert_eq!(restored.status, tmate_domain::PaneStatus::Running);
    assert_eq!(restored.workspace_id, live_sess.workspace_id);
    assert_eq!(restored.workspace_num, live_sess.workspace_num);
    assert_eq!(restored.tab_num, live_sess.tab_num);
    assert_eq!(restored.pane_num, live_sess.pane_num);
    assert_eq!(restored.title, "keep-me");
    assert_ne!(
        restored.runner_id, old_live_runner_id,
        "restored session should be backed by a brand-new tmate-runner"
    );

    // Verify reading terminal with a stale pre-reboot offset (50_000) succeeds cleanly.
    let chunk = client2
        .read_terminal(restored.id.clone(), 50_000)
        .await
        .unwrap();
    assert!(!chunk.exited);

    // Clean up restored runner & daemon.
    client2.stop_pane(restored.id.clone()).await.unwrap();
    client2.shutdown_daemon().await.unwrap();
    daemon_task2.await.unwrap().unwrap();
}

fn read_runner_process_pid(data_dir: &std::path::Path, runner_id: &str) -> u32 {
    let path = data_dir.join("runners").join(format!("{runner_id}.json"));
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read runner descriptor {}: {e}", path.display()));
    let desc: tmate_protocol::RunnerDescriptor =
        serde_json::from_str(&raw).expect("parse RunnerDescriptor");
    assert!(desc.pid > 0, "runner descriptor must record a valid OS PID");
    desc.pid
}

fn force_kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("invoke taskkill");
        assert!(status.success(), "taskkill /F /PID {pid} failed: {status}");
    }
    #[cfg(unix)]
    {
        let status = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .expect("invoke kill -9");
        assert!(status.success(), "kill -9 {pid} failed: {status}");
    }
}

#[tokio::test]
async fn p0_2_r6_killed_live_runner_auto_restores_and_rate_limits_to_exited() {
    let runner_bin = tmated::find_sibling_runner_binary()
        .expect("tmate-runner binary must be built before running R6 e2e test");
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ws_dir = tmp.path().join("ws-crash");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let ipc = default_ipc_endpoint(&data_dir, true);

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: Some(runner_bin),
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let mut events_rx = engine.subscribe_internal_events();
    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    // No L1 subscriber connected: always-on L2 pump must detect the killed runner and auto-restore.
    let created = client
        .create_pane(
            "local".into(),
            ws_dir.to_string_lossy().to_string(),
            Some("ws-crash".into()),
            Some("crash-test".into()),
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .unwrap();
    let pane_id = created.id.clone();
    let orig_addr = (created.workspace_num, created.tab_num, created.pane_num);
    let mut current_runner_id = created.runner_id.clone().expect("initial runner_id");
    let mut current_socket = created
        .runner_socket
        .clone()
        .expect("initial runner_socket");
    let mut current_pid = read_runner_process_pid(&data_dir, &current_runner_id);

    // First 3 forced runner kills within 60s MUST auto-restore in place with the same pane id/addr
    // and MUST NOT emit `pane.exited`.
    for attempt in 1..=3 {
        force_kill_pid(current_pid);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_restored = false;
        while !saw_restored {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for pane.restored on crash attempt {attempt}"
            );
            if let Ok(Ok(ev)) = tokio::time::timeout(remaining, events_rx.recv()).await
                && ev.entity_id == pane_id
            {
                assert_ne!(
                    ev.event_type, "pane.exited",
                    "crash attempt {attempt} must auto-restore instead of emitting pane.exited"
                );
                if ev.event_type == "pane.restored" {
                    saw_restored = true;
                }
            }
        }

        let stored = engine
            .store
            .get_pane(&pane_id)
            .unwrap()
            .expect("pane must remain in store");
        assert_eq!(stored.id, pane_id);
        assert_eq!(
            (stored.workspace_num, stored.tab_num, stored.pane_num),
            orig_addr
        );
        assert_eq!(stored.status, tmate_domain::PaneStatus::Running);
        let next_runner_id = stored.runner_id.clone().expect("restored runner_id");
        let next_socket = stored
            .runner_socket
            .clone()
            .expect("restored runner_socket");
        assert_ne!(next_runner_id, current_runner_id);
        assert_ne!(next_socket, current_socket);

        let info = tmate_protocol::send_runner_request(
            &next_socket,
            &tmate_protocol::RunnerRequest::GetInfo,
        )
        .await
        .expect("restored runner must respond to GetInfo");
        match info {
            tmate_protocol::RunnerResponse::Info(i) => assert!(i.running),
            other => panic!("unexpected GetInfo response: {other:?}"),
        }
        let next_pid = read_runner_process_pid(&data_dir, &next_runner_id);
        assert_ne!(next_pid, current_pid);

        current_runner_id = next_runner_id;
        current_socket = next_socket;
        current_pid = next_pid;
    }

    // 4th forced kill within 60s hits MAX_RESTORES_PER_WINDOW=3 -> MUST give up, mark Failed,
    // and emit `pane.exited`.
    force_kill_pid(current_pid);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_exited = false;
    while !saw_exited {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for pane.exited after crash-loop rate limit"
        );
        if let Ok(Ok(ev)) = tokio::time::timeout(remaining, events_rx.recv()).await
            && ev.entity_id == pane_id
            && ev.event_type == "pane.exited"
        {
            saw_exited = true;
        }
    }

    let final_pane = engine.store.get_pane(&pane_id).unwrap().unwrap();
    assert_eq!(final_pane.status, tmate_domain::PaneStatus::Failed);

    client.shutdown_daemon().await.unwrap();
    daemon_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn p0_2_r6_normal_shell_exit_does_not_trigger_restore() {
    let runner_bin = tmated::find_sibling_runner_binary()
        .expect("tmate-runner binary must be built before running R6 e2e test");
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ws_dir = tmp.path().join("ws-normal-exit");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let ipc = default_ipc_endpoint(&data_dir, true);

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: Some(runner_bin),
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let mut events_rx = engine.subscribe_internal_events();
    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let shell_args: Vec<String> = if cfg!(windows) {
        vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "Start-Sleep -Milliseconds 300; exit 0".into(),
        ]
    } else {
        vec!["-c".into(), "sleep 0.3; exit 0".into()]
    };
    let created = client
        .create_pane(
            "local".into(),
            ws_dir.to_string_lossy().to_string(),
            Some("ws-normal-exit".into()),
            Some("normal-exit".into()),
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            shell_args,
        )
        .await
        .unwrap();
    let pane_id = created.id.clone();
    let orig_runner_id = created.runner_id.clone();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_exited = false;
    while !saw_exited {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for pane.exited after normal shell exit"
        );
        if let Ok(Ok(ev)) = tokio::time::timeout(remaining, events_rx.recv()).await
            && ev.entity_id == pane_id
        {
            assert_ne!(
                ev.event_type, "pane.restored",
                "normal shell exit must never trigger auto-restore"
            );
            if ev.event_type == "pane.exited" {
                saw_exited = true;
            }
        }
    }

    // Wait briefly to ensure no delayed restore occurs.
    let settle_until = tokio::time::Instant::now() + Duration::from_millis(600);
    while tokio::time::Instant::now() < settle_until {
        let rem = settle_until.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem, events_rx.recv()).await {
            Ok(Ok(ev)) if ev.entity_id == pane_id => {
                assert_ne!(
                    ev.event_type, "pane.restored",
                    "normal shell exit must never trigger delayed auto-restore"
                );
            }
            _ => break,
        }
    }

    let final_pane = engine.store.get_pane(&pane_id).unwrap().unwrap();
    assert_eq!(final_pane.status, tmate_domain::PaneStatus::Completed);
    assert_eq!(final_pane.runner_id, orig_runner_id);

    // Clean up the exited runner process so the test never leaks a live `tmate-runner`.
    if let Some(sock) = created.runner_socket.as_deref() {
        let _ =
            tmate_protocol::send_runner_request(sock, &tmate_protocol::RunnerRequest::Terminate)
                .await;
    }

    client.shutdown_daemon().await.unwrap();
    daemon_task.await.unwrap().unwrap();
}
