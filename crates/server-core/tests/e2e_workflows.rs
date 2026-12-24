//! End-to-end integration tests exercising `TmatedEngine` + `TmateClient` over real Local IPC.

use std::process::Command;
use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{
    BotRule, BotTrigger, ConfirmationPolicy, DynamicCredentialKind, ForwardingMode, PathAlias,
    RuntimeKind, ServerStatus, WorkspaceOwnership,
};
use tmate_server_core::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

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
        runner_binary: None, // exercise inline PTY host in crate integration test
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

    // 5. Two-Zone Credentials: Dynamic toggle-only + ConfirmEveryUse live approval gate + Custom CRUD
    let creds = client
        .toggle_dynamic_credential(
            DynamicCredentialKind::SshAgent,
            true,
            Some(ConfirmationPolicy::ConfirmEveryUse),
        )
        .await
        .unwrap();
    assert!(
        creds
            .dynamic
            .iter()
            .any(|c| c.kind == DynamicCredentialKind::SshAgent && c.enabled)
    );

    // 5a-1. ConfirmEveryUse suspends until user Approves in Needs You
    let requester_ok = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    let wait_ok = tokio::spawn(async move {
        requester_ok
            .request_dynamic_credential_use(
                DynamicCredentialKind::SshAgent,
                "git push origin feat/mtls".into(),
                Some("github.com".into()),
                Some(10),
            )
            .await
    });
    let mut found_id = None;
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let pending = client.list_approvals().await.unwrap();
        if let Some(a) = pending.into_iter().find(|a| {
            a.kind == "dynamic_credential_use" && a.status == tmate_domain::ApprovalStatus::Pending
        }) {
            found_id = Some(a.id);
            break;
        }
    }
    let apr_id = found_id.expect("expected live dynamic_credential_use pending approval");
    client.resolve_approval(apr_id, true, 1).await.unwrap();
    let ok_msg = wait_ok.await.unwrap().unwrap();
    assert!(ok_msg.contains("Approved"));

    // 5a-2. ConfirmEveryUse rejects cleanly when user clicks Reject
    let requester_no = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    let wait_no = tokio::spawn(async move {
        requester_no
            .request_dynamic_credential_use(
                DynamicCredentialKind::SshAgent,
                "ssh untrusted-host".into(),
                Some("untrusted.example".into()),
                Some(10),
            )
            .await
    });
    let mut found_no_id = None;
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let pending = client.list_approvals().await.unwrap();
        if let Some(a) = pending.into_iter().find(|a| {
            a.kind == "dynamic_credential_use" && a.status == tmate_domain::ApprovalStatus::Pending
        }) {
            found_no_id = Some(a.id);
            break;
        }
    }
    let apr_no_id = found_no_id.expect("expected second dynamic_credential_use pending approval");
    client.resolve_approval(apr_no_id, false, 1).await.unwrap();
    let denied_res = wait_no.await.unwrap();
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

    let creds = client
        .upsert_custom_credential(
            "HF_TOKEN".into(),
            true,
            ForwardingMode::HttpProxyHeader,
            vec!["huggingface.co".into()],
            "Authorization".into(),
            "Bearer ".into(),
            Some("hf_e2e_top_secret_987654".into()),
        )
        .await
        .unwrap();
    assert_eq!(creds.custom.len(), 1);
    assert!(
        creds
            .secret_stored_locally
            .contains(&"HF_TOKEN".to_string())
    );
    assert!(
        creds
            .proxy_url
            .as_deref()
            .unwrap_or("")
            .starts_with("http://127.0.0.1:")
    );
    assert!(data_dir.join("secrets.vault.json").is_file());

    // 5b. Live PTY terminal redaction & `TMATE_CRED_PROXY_URL` injection!
    let sess = client
        .create_session(
            "local".into(),
            ws_root.to_string_lossy().to_string(),
            Some(ws.name.clone()),
            Some("Redaction Check".into()),
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .unwrap();
    let redaction_cmd: &[u8] = if cfg!(windows) {
        b"Write-Output \"PROXY=$env:TMATE_CRED_PROXY_URL SECRET=hf_e2e_top_secret_987654 PR=https://github.com/majian4work/teammate/pull/99\"\r\n"
    } else {
        b"echo PROXY=$TMATE_CRED_PROXY_URL SECRET=hf_e2e_top_secret_987654 PR=https://github.com/majian4work/teammate/pull/99\n"
    };
    client
        .write_terminal(sess.id.clone(), redaction_cmd.to_vec())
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
        if captured.contains("[REDACTED:HF_TOKEN]")
            && captured.contains("PROXY=http://127.0.0.1:")
            && captured.contains("pull/99")
        {
            break;
        }
    }
    assert!(
        captured.contains("PROXY=http://127.0.0.1:"),
        "expected TMATE_CRED_PROXY_URL in session env, got: {captured}"
    );
    assert!(
        captured.contains("[REDACTED:HF_TOKEN]"),
        "expected live secret redaction in terminal stream, got: {captured}"
    );
    assert!(
        !captured.contains("hf_e2e_top_secret_987654"),
        "plaintext secret leaked to terminal stream: {captured}"
    );
    let sess_id_for_pr = sess.id.clone();
    let _ = client.stop_session(sess.id).await;

    // 6. Auto-linked PR from terminal + Manual Link PR + `gh` toggle guard
    let auto_prs = client.list_prs().await.unwrap();
    let auto_pr = auto_prs
        .iter()
        .find(|p| p.repo == "majian4work/teammate" && p.number == 99)
        .expect("expected PR #99 to be auto-linked from live terminal output");
    assert_eq!(auto_pr.session_id.as_deref(), Some(sess_id_for_pr.as_str()));

    // When Dynamic GitHub CLI credential is toggled OFF, sync_prs refuses to invoke `gh` cleanly.
    client
        .toggle_dynamic_credential(DynamicCredentialKind::GithubCli, false, None)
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
    assert_eq!(launched.session.working_dir, launched.plan.worktree_path);
    let _ = client.stop_session(launched.session.id).await;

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
        .create_session(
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

    client.stop_session(sess.id).await.unwrap();
    client.shutdown_daemon().await.unwrap();
    daemon_task.await.unwrap().unwrap();
}
