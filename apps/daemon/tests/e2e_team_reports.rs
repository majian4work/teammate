//! Non-interrupting Team reports: delivery contract over real local IPC.
//!
//! A report never creates a dispatch or writes to any PTY; recipients come only from explicit
//! mentions or verified reply correlation; the owner keeps reports pending across restarts
//! until supported hook context or an explicit inbox take delivers them.

use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{PaneRecord, RuntimeKind, TeamMember, TeamMessageAuthor};
use tmate_protocol::{AgentHookEvent, AgentHookEventKind};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

/// Runners intentionally outlive `tmated` (zero-disruption upgrades), so the test reaps the
/// sandbox runners it spawned under `data_dir`, also when an assertion panics.
struct RunnerReaper(Vec<std::path::PathBuf>);

impl Drop for RunnerReaper {
    fn drop(&mut self) {
        for data_dir in &self.0 {
            let Ok(entries) = std::fs::read_dir(data_dir.join("runners")) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(pid) = std::fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
                else {
                    continue;
                };
                #[cfg(unix)]
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status();
                #[cfg(windows)]
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .status();
            }
        }
    }
}

struct Harness {
    engine: std::sync::Arc<TmatedEngine>,
    client: TmateClient,
    task: tokio::task::JoinHandle<Result<(), tmated::ServerError>>,
}

async fn start(data_dir: &std::path::Path, config_dir: &std::path::Path) -> Harness {
    let ipc = default_ipc_endpoint(data_dir, true);
    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_dir.to_path_buf(),
        config_dir: config_dir.to_path_buf(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();
    let task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc,
        data_dir: Some(data_dir.to_path_buf()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    Harness {
        engine,
        client,
        task,
    }
}

async fn shell_pane(client: &TmateClient, dir: &std::path::Path, name: &str) -> PaneRecord {
    std::fs::create_dir_all(dir).unwrap();
    client
        .create_pane(
            "local".into(),
            dir.to_string_lossy().to_string(),
            Some(name.into()),
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .unwrap()
}

fn member(p: &PaneRecord, alias: &str) -> TeamMember {
    TeamMember {
        id: String::new(),
        server_id: "local".into(),
        workspace_id: p.workspace_id.clone(),
        pane_id: Some(p.id.clone()),
        alias: alias.into(),
        role_label: String::new(),
        local_dirty: false,
        extra: Default::default(),
    }
}

fn author(p: &PaneRecord, label: &str) -> TeamMessageAuthor {
    TeamMessageAuthor::Member {
        server_id: "local".into(),
        pane_id: p.id.clone(),
        label: label.into(),
    }
}

async fn terminal_bytes(client: &TmateClient, pane: &PaneRecord) -> Vec<u8> {
    client
        .read_terminal(pane.id.clone(), 0)
        .await
        .unwrap_or_else(|e| panic!("reading the terminal of {} failed: {e}", pane.id))
        .data
}

/// Visible text of terminal output: CSI / OSC / other escape sequences and control bytes removed.
fn visible_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | '_' | '^') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Baseline of a freshly started shell, taken only once the shell is interactive.
///
/// Startup output alone cannot tell "quiet" from "still starting" (ConPTY clears the screen well
/// before pwsh prints its prompt). So the shell is made to run one probe command before the
/// baseline: `echo tm''ready-<nonce>` prints `tmready-<nonce>`, a string that only the shell's
/// own output (never the echoed command line) contains. Once it appears, the shell has finished
/// starting up; the baseline is taken after the prompt that follows it has been drawn and stays
/// unchanged. Later comparisons must read with [`terminal_bytes`] and never probe again.
async fn ready_terminal_baseline(client: &TmateClient, pane: &PaneRecord) -> Vec<u8> {
    static PROBES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let nonce = format!(
        "{}x{}",
        std::process::id(),
        PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let marker = format!("tmready-{nonce}");
    client
        .write_terminal(
            pane.id.clone(),
            format!("echo tm''ready-{nonce}\r").into_bytes(),
        )
        .await
        .unwrap_or_else(|e| panic!("writing the readiness probe to {} failed: {e}", pane.id));

    const STABLE_READS: u32 = 4;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut last: Option<Vec<u8>> = None;
    let mut stable = 0;
    loop {
        let bytes = terminal_bytes(client, pane).await;
        let text = visible_text(&bytes);
        let prompt_drawn = text
            .rfind(&marker)
            .is_some_and(|at| !text[at + marker.len()..].trim().is_empty());
        if prompt_drawn && last.as_ref() == Some(&bytes) {
            stable += 1;
            if stable >= STABLE_READS {
                return bytes;
            }
        } else {
            stable = 0;
        }
        last = Some(bytes);
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "shell of {} never became ready (probe output {marker:?} followed by a stable \
                 prompt); visible output: {text:?}",
                pane.id
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[tokio::test]
async fn team_reports_never_touch_pty_and_route_only_by_verified_correlation() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let _reaper = RunnerReaper(vec![data_dir.clone()]);
    let h = start(&data_dir, &config_dir).await;
    let client = &h.client;

    let alpha = shell_pane(client, &tmp.path().join("a"), "alpha").await;
    let beta = shell_pane(client, &tmp.path().join("b"), "beta").await;
    let outsider = shell_pane(client, &tmp.path().join("c"), "outsider").await;
    let team = client
        .create_team(
            "reports".into(),
            String::new(),
            vec![member(&alpha, "alpha"), member(&beta, "beta")],
        )
        .await
        .unwrap();
    let beta_before = ready_terminal_baseline(client, &beta).await;

    // 1. A mention report reaches beta's inbox without any dispatch or PTY bytes, including
    //    multi-line CJK bodies and back-to-back reports.
    let body = "@beta 构建已通过\n第二行：请稍后查看";
    let mut report_ids = Vec::new();
    for i in 0..3 {
        let msg = client
            .post_team_report(
                team.id.clone(),
                format!("{body} #{i}"),
                author(&alpha, "alpha"),
                None,
                None,
                1,
                tmate_domain::TeamPostIntent::Report,
            )
            .await
            .unwrap();
        assert!(msg.is_report());
        assert!(msg.dispatches.is_empty(), "reports must never dispatch");
        assert_eq!(msg.report_recipients, vec![beta.id.clone()]);
        report_ids.push(msg.id);
    }
    assert!(client.list_dispatches(None, None).await.unwrap().is_empty());
    tokio::time::sleep(Duration::from_millis(800)).await;
    let beta_after = terminal_bytes(client, &beta).await;
    assert!(!String::from_utf8_lossy(&beta_after).contains("构建已通过"));
    assert_eq!(
        beta_before, beta_after,
        "a report must not write a single byte to the recipient PTY"
    );
    let pending = client
        .list_team_reports(Some(team.id.clone()), Some(beta.id.clone()), false)
        .await
        .unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|d| d.message_id.clone())
            .collect::<Vec<_>>(),
        report_ids
    );

    // 2. An unaddressed report without verifiable correlation stays chat-only (no guessing).
    let chat_only = client
        .post_team_report(
            team.id.clone(),
            "status: idle".into(),
            author(&beta, "beta"),
            None,
            None,
            1,
            tmate_domain::TeamPostIntent::Report,
        )
        .await
        .unwrap();
    assert!(chat_only.report_recipients.is_empty());
    assert!(chat_only.dispatches.is_empty());

    // 3. A non-member mention target and forged authors never receive or send reports.
    let forged = client
        .post_team_report(
            team.id.clone(),
            "@alpha hi".into(),
            TeamMessageAuthor::Member {
                server_id: "node-somebody-else".into(),
                pane_id: beta.id.clone(),
                label: "beta".into(),
            },
            None,
            None,
            1,
            tmate_domain::TeamPostIntent::Report,
        )
        .await;
    assert!(forged.is_err(), "author server must match the caller node");
    let from_outsider = client
        .post_team_report(
            team.id.clone(),
            "answer".into(),
            author(&outsider, "outsider"),
            Some(report_ids[0].clone()),
            None,
            1,
            tmate_domain::TeamPostIntent::Report,
        )
        .await
        .unwrap();
    assert!(
        from_outsider.report_recipients.is_empty(),
        "unverified non-member senders stay chat-only"
    );

    // 4. A direct reply without a mention, correlated by message ID, wakes alpha's waiter
    //    event-driven and is delivered exactly once.
    let waiter_client = TmateClient::new(ClientOptions {
        ipc_endpoint: default_ipc_endpoint(&data_dir, true),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    let alpha_id = alpha.id.clone();
    let waiter = tokio::spawn(async move {
        waiter_client
            .take_team_reports(alpha_id, Some(10_000))
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    let reply = client
        .post_team_report(
            team.id.clone(),
            "收到，已处理".into(),
            author(&beta, "beta"),
            Some(report_ids[0].clone()),
            None,
            2,
            tmate_domain::TeamPostIntent::Report,
        )
        .await
        .unwrap();
    assert_eq!(reply.report_recipients, vec![alpha.id.clone()]);
    let woken = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("waiter must wake on the report event")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].message_id, reply.id);
    assert!(
        client
            .take_team_reports(alpha.id.clone(), None)
            .await
            .unwrap()
            .is_empty(),
        "delivered reports are never handed out twice"
    );

    // 5. Dispatch-ID correlation is distinct from message IDs and requires the dispatch to
    //    have been delivered to the sender pane.
    let bad = client
        .post_team_report(
            team.id.clone(),
            "done".into(),
            author(&beta, "beta"),
            None,
            Some("dsp-does-not-exist".into()),
            1,
            tmate_domain::TeamPostIntent::Report,
        )
        .await;
    assert!(bad.is_err());

    // 6. A pre-report CLI/MCP member post (no `intent`) is handled as a report even when it
    //    mentions a member below the hop limit: it never falls back to a PTY dispatch.
    let legacy_member_post = client
        .send_team_message(
            team.id.clone(),
            "@beta legacy member post".into(),
            vec![],
            Some(author(&alpha, "alpha")),
            None,
            1,
        )
        .await
        .unwrap();
    assert!(legacy_member_post.dispatches.is_empty());
    assert!(legacy_member_post.is_report());
    assert_eq!(legacy_member_post.report_recipients, vec![beta.id.clone()]);

    // Explicit member dispatch (`team post --dispatch`) keeps the dispatch path, and an
    // unaddressed report from the dispatched pane returns to the originating pane.
    let explicit = client
        .dispatch_team_message(
            team.id.clone(),
            "@beta echo explicit".into(),
            author(&alpha, "alpha"),
            None,
            1,
        )
        .await
        .unwrap();
    assert_eq!(
        explicit.dispatches.len(),
        1,
        "explicit dispatch stays available"
    );
    // Implicit active-dispatch correlation is covered by the daemon unit test
    // `unaddressed_report_returns_to_member_that_dispatched_the_active_task`.
    // A user-authored task (CLI `team send`) gives no pane to answer; never guess one.
    let user_task = client
        .send_team_message(
            team.id.clone(),
            "@beta user task".into(),
            vec![],
            None,
            None,
            0,
        )
        .await
        .unwrap();
    assert_eq!(user_task.dispatches.len(), 1);
    let user_reply = client
        .post_team_report(
            team.id.clone(),
            "user task done".into(),
            author(&beta, "beta"),
            Some(user_task.id.clone()),
            None,
            2,
            tmate_domain::TeamPostIntent::Report,
        )
        .await
        .unwrap();
    assert!(user_reply.report_recipients.is_empty());
    let dsp = explicit.dispatches[0].clone();
    let dsp_reply = client
        .post_team_report(
            team.id.clone(),
            "explicit dispatch finished".into(),
            author(&beta, "beta"),
            None,
            Some(dsp.id.clone()),
            2,
            tmate_domain::TeamPostIntent::Report,
        )
        .await
        .unwrap();
    assert_eq!(dsp_reply.report_recipients, vec![alpha.id.clone()]);
    assert_eq!(
        dsp_reply.reply_to_dispatch_id.as_deref(),
        Some(dsp.id.as_str())
    );
    assert_eq!(
        dsp_reply.reply_to_message_id.as_deref(),
        Some(explicit.id.as_str())
    );
    let wrong_pane = client
        .post_team_report(
            team.id.clone(),
            "not mine".into(),
            author(&alpha, "alpha"),
            None,
            Some(dsp.id.clone()),
            2,
            tmate_domain::TeamPostIntent::Report,
        )
        .await;
    assert!(
        wrong_pane.is_err(),
        "only the pane that received the dispatch may answer it"
    );

    // 7. Supported hook context delivers pending reports and marks them delivered only then.
    let unsupported = h.engine.process_agent_hook_event(&AgentHookEvent {
        pane_id: beta.id.clone(),
        agent_kind: "copilot".into(),
        kind: Some(AgentHookEventKind::ToolStarted),
        ..Default::default()
    });
    assert!(unsupported.additional_context.is_none());
    assert_eq!(
        client
            .list_team_reports(None, Some(beta.id.clone()), false)
            .await
            .unwrap()
            .len(),
        4,
        "events without hidden context must not consume reports"
    );

    // 8. Pending reports survive a daemon restart.
    client.shutdown_daemon().await.unwrap();
    let _ = h.task.await;
    drop(h.engine);
    let h2 = start(&data_dir, &config_dir).await;
    let pending = h2
        .client
        .list_team_reports(None, Some(beta.id.clone()), false)
        .await
        .unwrap();
    assert_eq!(pending.len(), 4, "pending reports persist across restart");

    let resp = h2.engine.process_agent_hook_event(&AgentHookEvent {
        pane_id: beta.id.clone(),
        agent_kind: "copilot".into(),
        kind: Some(AgentHookEventKind::TurnStarted),
        ..Default::default()
    });
    let ctx = resp
        .additional_context
        .expect("reports injected as hook context");
    assert!(ctx.contains("[Teammate Report]"));
    assert!(ctx.contains("构建已通过"));
    for id in &report_ids {
        assert!(ctx.contains(id.as_str()));
    }
    assert!(
        h2.client
            .list_team_reports(None, Some(beta.id.clone()), false)
            .await
            .unwrap()
            .is_empty()
    );
    let all = h2
        .client
        .list_team_reports(None, Some(beta.id.clone()), true)
        .await
        .unwrap();
    assert!(
        all.iter()
            .all(|d| d.delivered_at_ms.is_some()
                && d.delivered_via.as_deref() == Some("hook_context"))
    );
    let again = h2.engine.process_agent_hook_event(&AgentHookEvent {
        pane_id: beta.id.clone(),
        agent_kind: "copilot".into(),
        kind: Some(AgentHookEventKind::ToolFinished),
        ..Default::default()
    });
    assert!(
        again
            .additional_context
            .as_deref()
            .is_none_or(|c| !c.contains("[Teammate Report]"))
    );

    h2.client.shutdown_daemon().await.unwrap();
    let _ = h2.task.await;
}

#[tokio::test]
async fn inbox_wait_abandoned_by_the_client_leaves_reports_pending() {
    let tmp = tempdir().unwrap();
    let _reaper = RunnerReaper(vec![tmp.path().join("data")]);
    let h = start(&tmp.path().join("data"), &tmp.path().join("config")).await;
    let client = &h.client;
    let alpha = shell_pane(client, &tmp.path().join("a"), "alpha").await;
    let beta = shell_pane(client, &tmp.path().join("b"), "beta").await;
    let team = client
        .create_team(
            "inbox".into(),
            String::new(),
            vec![member(&alpha, "alpha"), member(&beta, "beta")],
        )
        .await
        .unwrap();

    // `tmate team inbox --wait` interrupted (Ctrl+C / caller timeout): its connection closes
    // while tmated is still waiting on it.
    let waiter = {
        let c = h.client.clone();
        let pane = beta.id.clone();
        tokio::spawn(async move { c.take_team_reports(pane, Some(10_000)).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    waiter.abort();
    let _ = waiter.await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    client
        .post_team_report(
            team.id.clone(),
            "@beta 等待中断后到达".into(),
            author(&alpha, "alpha"),
            None,
            None,
            1,
            tmate_domain::TeamPostIntent::Report,
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let pending = client
        .list_team_reports(None, Some(beta.id.clone()), false)
        .await
        .unwrap();
    assert_eq!(
        pending.len(),
        1,
        "an abandoned wait must not consume the report"
    );

    // The next take receives it once.
    let taken = client
        .take_team_reports(beta.id.clone(), None)
        .await
        .unwrap();
    assert_eq!(taken.len(), 1);
    assert!(
        client
            .take_team_reports(beta.id.clone(), None)
            .await
            .unwrap()
            .is_empty()
    );
    client.shutdown_daemon().await.unwrap();
    let _ = h.task.await;
}

#[tokio::test]
async fn decision_request_uses_needs_you_and_returns_answer_as_report() {
    let tmp = tempdir().unwrap();
    let _reaper = RunnerReaper(vec![tmp.path().join("data")]);
    let h = start(&tmp.path().join("data"), &tmp.path().join("config")).await;
    let client = &h.client;
    let alpha = shell_pane(client, &tmp.path().join("a"), "alpha").await;
    let beta = shell_pane(client, &tmp.path().join("b"), "beta").await;
    let team = client
        .create_team(
            "decisions".into(),
            String::new(),
            vec![member(&alpha, "alpha"), member(&beta, "beta")],
        )
        .await
        .unwrap();
    let alpha_before = ready_terminal_baseline(client, &alpha).await;
    let beta_before = ready_terminal_baseline(client, &beta).await;

    // A decision mentioning a member still only asks the user; it never dispatches.
    let question = client
        .post_team_report(
            team.id.clone(),
            "@beta 可以合并吗？".into(),
            author(&alpha, "alpha"),
            None,
            None,
            1,
            tmate_domain::TeamPostIntent::Decision,
        )
        .await
        .unwrap();
    assert_eq!(
        question.intent,
        Some(tmate_domain::TeamPostIntent::Decision)
    );
    assert!(question.dispatches.is_empty());
    assert!(question.report_recipients.is_empty());

    let mut approval = None;
    for _ in 0..60 {
        approval = client
            .list_approvals()
            .await
            .unwrap()
            .into_iter()
            .find(|a| {
                a.kind == "team_decision" && a.status == tmate_domain::ApprovalStatus::Pending
            });
        if approval.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let approval = approval.expect("decision request must appear in Needs You");
    assert!(approval.summary.contains("可以合并吗"));
    assert_eq!(
        approval.pane_id.as_deref(),
        Some(alpha.id.as_str()),
        "the card is bound to the verified asking pane"
    );
    assert!(
        client
            .list_team_reports(None, Some(alpha.id.clone()), false)
            .await
            .unwrap()
            .is_empty(),
        "no answer is delivered before the user decides"
    );
    client
        .resolve_approval(approval.id, true, approval.version)
        .await
        .unwrap();

    let answer = client
        .take_team_reports(alpha.id.clone(), Some(10_000))
        .await
        .unwrap();
    assert_eq!(answer.len(), 1);
    assert!(answer[0].body.contains("APPROVED"));
    assert_eq!(
        answer[0].reply_to_message_id.as_deref(),
        Some(question.id.as_str())
    );
    assert_eq!(answer[0].delivered_via.as_deref(), Some("inbox"));
    assert!(client.list_dispatches(None, None).await.unwrap().is_empty());
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(terminal_bytes(client, &alpha).await, alpha_before);
    assert_eq!(terminal_bytes(client, &beta).await, beta_before);

    client.shutdown_daemon().await.unwrap();
    let _ = h.task.await;
}

async fn wait_until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..80 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn cross_machine_report_reaches_remote_owner_and_only_owner_marks_delivered() {
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let start_named = |tmp: &std::path::Path, name: &str| {
        let data = tmp.join("data");
        let ipc = default_ipc_endpoint(&data, true);
        DaemonConfig {
            data_dir: data,
            config_dir: tmp.join("config"),
            ipc_endpoint: ipc,
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some(name.into()),
            runner_binary: tmated::find_sibling_runner_binary(),
            repo_root_hint: None,
        }
    };
    let _reaper = RunnerReaper(vec![tmp_a.path().join("data"), tmp_b.path().join("data")]);
    let cfg_a = start_named(tmp_a.path(), "server-a");
    let cfg_b = start_named(tmp_b.path(), "server-b");
    let client_for = |cfg: &DaemonConfig| {
        TmateClient::new(ClientOptions {
            ipc_endpoint: cfg.ipc_endpoint.clone(),
            data_dir: Some(cfg.data_dir.clone()),
            sandbox_mode: true,
            auto_spawn: false,
            daemon_binary: None,
        })
    };
    let client_a = client_for(&cfg_a);
    let client_b = client_for(&cfg_b);
    let engine_a = TmatedEngine::initialize(cfg_a).await.unwrap();
    let engine_b = TmatedEngine::initialize(cfg_b).await.unwrap();
    let task_a = tokio::spawn(run_daemon(engine_a.clone()));
    let task_b = tokio::spawn(run_daemon(engine_b.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (token, mesh_addr_a) = client_a.create_join_token().await.unwrap();
    client_b.join_peer(mesh_addr_a, token).await.unwrap();

    let alpha = shell_pane(&client_a, &tmp_a.path().join("alpha"), "alpha").await;
    let beta = shell_pane(&client_b, &tmp_b.path().join("beta"), "beta").await;
    let mut beta_member = member(&beta, "beta");
    beta_member.server_id = "server-b".into();
    let team = client_a
        .create_team(
            "cross".into(),
            String::new(),
            vec![member(&alpha, "alpha"), beta_member],
        )
        .await
        .unwrap();

    wait_until("team, panes and peers to replicate to server-b", || async {
        let _ = client_b.sync_mesh_now().await;
        let teams = client_b.list_teams().await.unwrap_or_default();
        let panes = client_b.list_panes().await.unwrap_or_default();
        teams.iter().any(|t| t.id == team.id) && panes.iter().any(|p| p.id == alpha.id)
    })
    .await;
    let alpha_before = ready_terminal_baseline(&client_a, &alpha).await;

    // beta (owned by server-b) reports to alpha (owned by server-a) with a mention.
    let msg = client_b
        .post_team_report(
            team.id.clone(),
            "@alpha 跨机构建完成".into(),
            author(&beta, "beta"),
            None,
            None,
            1,
            tmate_domain::TeamPostIntent::Report,
        )
        .await
        .unwrap();
    assert_eq!(msg.report_recipients, vec![alpha.id.clone()]);
    assert!(msg.dispatches.is_empty());

    wait_until("server-a to hold the pending report", || async {
        let _ = client_b.sync_mesh_now().await;
        client_a
            .list_team_reports(None, Some(alpha.id.clone()), false)
            .await
            .unwrap_or_default()
            .iter()
            .any(|d| d.message_id == msg.id)
    })
    .await;

    // The sender's mirror can never mark the report delivered: only the owner takes it.
    let not_owner = client_b.take_team_reports(alpha.id.clone(), None).await;
    assert!(not_owner.is_err(), "non-owner take must be rejected");

    let taken = client_a
        .take_team_reports(alpha.id.clone(), None)
        .await
        .unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].message_id, msg.id);
    assert!(
        client_a
            .take_team_reports(alpha.id.clone(), None)
            .await
            .unwrap()
            .is_empty()
    );

    wait_until("server-b to learn the owner's delivered state", || async {
        let _ = client_a.sync_mesh_now().await;
        let _ = client_b.sync_mesh_now().await;
        client_b
            .list_team_reports(None, Some(alpha.id.clone()), true)
            .await
            .unwrap_or_default()
            .iter()
            .any(|d| d.message_id == msg.id && d.delivered_at_ms.is_some())
    })
    .await;

    let alpha_after = terminal_bytes(&client_a, &alpha).await;
    assert_eq!(
        alpha_before, alpha_after,
        "cross-machine report wrote to the PTY"
    );
    assert!(
        client_a
            .list_dispatches(None, None)
            .await
            .unwrap()
            .is_empty()
    );

    // Real cross-machine explicit member dispatch: alpha (server-a) dispatches to beta
    // (server-b); server-b owns and drives the dispatch. beta then reports WITHOUT a mention
    // and without any manual sync: server-b correlates the report to its active dispatch,
    // pulls the not-yet-replicated source message if needed, and returns it to alpha.
    let task = client_a
        .dispatch_team_message(
            team.id.clone(),
            "@beta sleep 30".into(),
            author(&alpha, "alpha"),
            None,
            1,
        )
        .await
        .unwrap();
    assert_eq!(
        task.dispatches.len(),
        1,
        "explicit member dispatch still works"
    );
    let dispatch_id = task.dispatches[0].id.clone();
    wait_until("server-b to drive the forwarded dispatch", || async {
        client_b
            .list_dispatches(None, None)
            .await
            .unwrap_or_default()
            .iter()
            .any(|d| {
                d.id == dispatch_id
                    && matches!(
                        d.status,
                        tmate_domain::DispatchStatus::Sent | tmate_domain::DispatchStatus::Running
                    )
            })
    })
    .await;
    let source_was_replicated = client_b
        .list_team_messages(team.id.clone(), Some(50), None)
        .await
        .unwrap_or_default()
        .iter()
        .any(|m| m.id == task.id);
    eprintln!("source message already on server-b before the reply: {source_was_replicated}");
    // The shell is already ready: no new probe, just the bytes the first report left untouched.
    let alpha_before_reply = terminal_bytes(&client_a, &alpha).await;
    let reply = client_b
        .post_team_report(
            team.id.clone(),
            "构建完成，无提及回报".into(),
            author(&beta, "beta"),
            None,
            None,
            2,
            tmate_domain::TeamPostIntent::Report,
        )
        .await
        .unwrap();
    assert_eq!(reply.report_recipients, vec![alpha.id.clone()]);
    assert_eq!(
        reply.reply_to_dispatch_id.as_deref(),
        Some(dispatch_id.as_str())
    );
    assert_eq!(reply.reply_to_message_id.as_deref(), Some(task.id.as_str()));
    assert!(reply.dispatches.is_empty());
    wait_until("server-a to receive the unaddressed reply", || async {
        let _ = client_b.sync_mesh_now().await;
        client_a
            .list_team_reports(None, Some(alpha.id.clone()), false)
            .await
            .unwrap_or_default()
            .iter()
            .any(|d| d.message_id == reply.id)
    })
    .await;
    let taken = client_a
        .take_team_reports(alpha.id.clone(), None)
        .await
        .unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(
        taken[0].reply_to_dispatch_id.as_deref(),
        Some(dispatch_id.as_str())
    );
    assert_eq!(
        alpha_before_reply,
        terminal_bytes(&client_a, &alpha).await,
        "the unaddressed reply wrote to the lead's PTY"
    );

    client_a.shutdown_daemon().await.unwrap();
    client_b.shutdown_daemon().await.unwrap();
    let _ = task_a.await;
    let _ = task_b.await;
}

async fn pending_decisions(client: &TmateClient) -> Vec<tmate_domain::ApprovalItem> {
    client
        .list_approvals()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.kind == "team_decision" && a.status == tmate_domain::ApprovalStatus::Pending)
        .collect()
}

#[tokio::test]
async fn identical_long_decisions_keep_full_text_and_answer_their_own_question() {
    let tmp = tempdir().unwrap();
    let _reaper = RunnerReaper(vec![tmp.path().join("data")]);
    let h = start(&tmp.path().join("data"), &tmp.path().join("config")).await;
    let client = &h.client;
    let alpha = shell_pane(client, &tmp.path().join("a"), "alpha").await;
    let team = client
        .create_team(
            "long-decisions".into(),
            String::new(),
            vec![member(&alpha, "alpha")],
        )
        .await
        .unwrap();

    let tail = "END-OF-LONG-QUESTION";
    let body = format!("要不要合并？{}{tail}", "细节说明。".repeat(400));
    let mut questions = Vec::new();
    for _ in 0..2 {
        let q = client
            .post_team_report(
                team.id.clone(),
                body.clone(),
                author(&alpha, "alpha"),
                None,
                None,
                1,
                tmate_domain::TeamPostIntent::Decision,
            )
            .await
            .unwrap();
        questions.push(q.id);
    }
    assert_ne!(questions[0], questions[1]);

    wait_until("both decision cards", || async {
        pending_decisions(client).await.len() == 2
    })
    .await;
    let cards = pending_decisions(client).await;
    assert_ne!(cards[0].id, cards[1].id, "same text, distinct cards");
    for card in &cards {
        assert_eq!(card.pane_id.as_deref(), Some(alpha.id.as_str()));
        assert!(card.summary.contains(tail), "full question must be kept");
    }

    client
        .resolve_approval(cards[0].id.clone(), true, cards[0].version)
        .await
        .unwrap();
    let first = client
        .take_team_reports(alpha.id.clone(), Some(10_000))
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    assert!(first[0].body.contains("APPROVED"));
    assert_eq!(pending_decisions(client).await.len(), 1, "other card stays");

    client
        .resolve_approval(cards[1].id.clone(), false, cards[1].version)
        .await
        .unwrap();
    let second = client
        .take_team_reports(alpha.id.clone(), Some(10_000))
        .await
        .unwrap();
    assert_eq!(second.len(), 1);
    assert!(second[0].body.contains("REJECTED"));
    let mut answered: Vec<_> = [&first[0], &second[0]]
        .iter()
        .map(|r| r.reply_to_message_id.clone().unwrap())
        .collect();
    answered.sort();
    questions.sort();
    assert_eq!(answered, questions, "each answer names its own question");

    client.shutdown_daemon().await.unwrap();
    let _ = h.task.await;
}

#[tokio::test]
async fn remote_decision_is_resolved_on_its_owner_from_another_node() {
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let start_named = |tmp: &std::path::Path, name: &str| {
        let data = tmp.join("data");
        let ipc = default_ipc_endpoint(&data, true);
        DaemonConfig {
            data_dir: data,
            config_dir: tmp.join("config"),
            ipc_endpoint: ipc,
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some(name.into()),
            runner_binary: tmated::find_sibling_runner_binary(),
            repo_root_hint: None,
        }
    };
    let _reaper = RunnerReaper(vec![tmp_a.path().join("data"), tmp_b.path().join("data")]);
    let cfg_a = start_named(tmp_a.path(), "server-a");
    let cfg_b = start_named(tmp_b.path(), "server-b");
    let client_for = |cfg: &DaemonConfig| {
        TmateClient::new(ClientOptions {
            ipc_endpoint: cfg.ipc_endpoint.clone(),
            data_dir: Some(cfg.data_dir.clone()),
            sandbox_mode: true,
            auto_spawn: false,
            daemon_binary: None,
        })
    };
    let client_a = client_for(&cfg_a);
    let client_b = client_for(&cfg_b);
    let engine_a = TmatedEngine::initialize(cfg_a).await.unwrap();
    let engine_b = TmatedEngine::initialize(cfg_b).await.unwrap();
    let task_a = tokio::spawn(run_daemon(engine_a.clone()));
    let task_b = tokio::spawn(run_daemon(engine_b.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (token, mesh_addr_a) = client_a.create_join_token().await.unwrap();
    client_b.join_peer(mesh_addr_a, token).await.unwrap();

    let alpha = shell_pane(&client_a, &tmp_a.path().join("alpha"), "alpha").await;
    let beta = shell_pane(&client_b, &tmp_b.path().join("beta"), "beta").await;
    let mut beta_member = member(&beta, "beta");
    beta_member.server_id = "server-b".into();
    let team = client_a
        .create_team(
            "cross-decision".into(),
            String::new(),
            vec![member(&alpha, "alpha"), beta_member],
        )
        .await
        .unwrap();
    wait_until("team to replicate to server-b", || async {
        let _ = client_b.sync_mesh_now().await;
        client_b
            .list_teams()
            .await
            .unwrap_or_default()
            .iter()
            .any(|t| t.id == team.id)
    })
    .await;

    // beta (owned by server-b) asks; server-b owns the card and its live waiter.
    let question = client_b
        .post_team_report(
            team.id.clone(),
            "远端提问：可以发布吗？".into(),
            author(&beta, "beta"),
            None,
            None,
            1,
            tmate_domain::TeamPostIntent::Decision,
        )
        .await
        .unwrap();
    wait_until("server-a to mirror the remote card", || async {
        let _ = client_a.sync_mesh_now().await;
        let _ = client_b.sync_mesh_now().await;
        pending_decisions(&client_a).await.len() == 1
    })
    .await;
    let card = pending_decisions(&client_a).await.remove(0);
    assert_eq!(card.pane_id.as_deref(), Some(beta.id.as_str()));

    // Resolving from server-a must reach server-b's waiter, not just flip a local copy.
    let resolved = client_a
        .resolve_approval(card.id.clone(), true, card.version)
        .await
        .unwrap();
    assert_eq!(resolved.status, tmate_domain::ApprovalStatus::Approved);
    assert!(pending_decisions(&client_a).await.is_empty());
    let answer = client_b
        .take_team_reports(beta.id.clone(), Some(10_000))
        .await
        .unwrap();
    assert_eq!(answer.len(), 1);
    assert!(answer[0].body.contains("APPROVED"));
    assert_eq!(
        answer[0].reply_to_message_id.as_deref(),
        Some(question.id.as_str())
    );

    let _ = client_a.shutdown_daemon().await;
    let _ = client_b.shutdown_daemon().await;
    let _ = task_a.await;
    let _ = task_b.await;
}

#[tokio::test]
async fn bot_approval_from_another_node_updates_the_run_where_it_executes() {
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let start_named = |tmp: &std::path::Path, name: &str| {
        let data = tmp.join("data");
        let ipc = default_ipc_endpoint(&data, true);
        DaemonConfig {
            data_dir: data,
            config_dir: tmp.join("config"),
            ipc_endpoint: ipc,
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some(name.into()),
            runner_binary: tmated::find_sibling_runner_binary(),
            repo_root_hint: None,
        }
    };
    let _reaper = RunnerReaper(vec![tmp_a.path().join("data"), tmp_b.path().join("data")]);
    let cfg_a = start_named(tmp_a.path(), "server-a");
    let cfg_b = start_named(tmp_b.path(), "server-b");
    let client_for = |cfg: &DaemonConfig| {
        TmateClient::new(ClientOptions {
            ipc_endpoint: cfg.ipc_endpoint.clone(),
            data_dir: Some(cfg.data_dir.clone()),
            sandbox_mode: true,
            auto_spawn: false,
            daemon_binary: None,
        })
    };
    let client_a = client_for(&cfg_a);
    let client_b = client_for(&cfg_b);
    let engine_a = TmatedEngine::initialize(cfg_a).await.unwrap();
    let engine_b = TmatedEngine::initialize(cfg_b).await.unwrap();
    let task_a = tokio::spawn(run_daemon(engine_a.clone()));
    let task_b = tokio::spawn(run_daemon(engine_b.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (token, mesh_addr_a) = client_a.create_join_token().await.unwrap();
    client_b.join_peer(mesh_addr_a, token).await.unwrap();

    // server-b executes the run and holds it; server-a only sees the replicated card.
    let rule = tmate_domain::BotRule {
        id: "bot-gate".into(),
        name: "gate".into(),
        target_server_id: "local".into(),
        require_approval_before_push: true,
        ..Default::default()
    };
    client_b.upsert_bot_rule(rule.clone()).await.unwrap();
    let run = client_b.trigger_bot_now(rule.id.clone()).await.unwrap();
    assert_eq!(run.status, tmate_domain::BotRunStatus::NeedsApproval);
    let bot_card = |approvals: Vec<tmate_domain::ApprovalItem>| {
        approvals
            .into_iter()
            .find(|a| a.bot_run_id.as_deref() == Some(run.id.as_str()))
    };
    wait_until("server-a to mirror the bot card", || async {
        let _ = client_a.sync_mesh_now().await;
        let _ = client_b.sync_mesh_now().await;
        bot_card(client_a.list_approvals().await.unwrap_or_default()).is_some()
    })
    .await;
    let card = bot_card(client_a.list_approvals().await.unwrap()).unwrap();
    assert_eq!(
        card.executor_node_id.as_deref(),
        Some(engine_b.node_id.as_str())
    );

    let resolved = client_a
        .resolve_approval(card.id.clone(), true, card.version)
        .await
        .unwrap();
    assert_eq!(resolved.status, tmate_domain::ApprovalStatus::Approved);
    let (_, runs) = client_b.list_bots().await.unwrap();
    let stored = runs.into_iter().find(|r| r.id == run.id).unwrap();
    assert_eq!(stored.status, tmate_domain::BotRunStatus::Succeeded);
    let on_b = bot_card(client_b.list_approvals().await.unwrap()).unwrap();
    assert_eq!(on_b.status, tmate_domain::ApprovalStatus::Approved);

    let _ = client_a.shutdown_daemon().await;
    let _ = client_b.shutdown_daemon().await;
    let _ = task_a.await;
    let _ = task_b.await;
}
