//! End-to-end tests for runner-hosted Layer 1 (`POST /hook`) and Layer 2 (`POST /mcp`)
//! Agent Control Plane bridged over L2 IPC to `tmated`, including `tmated` restart continuity.

use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tmate_domain::{PaneRecord, PaneStatus, RuntimeKind, new_id};
use tmate_protocol::{
    ClientEnvelope, ClientRequest, ClientResponse, PROTOCOL_VERSION, RunnerDescriptor,
    RunnerRequest, RunnerResponse, send_runner_request,
};
use tmate_runner::{AgentBridgeConfig, PtyPaneHost, run_runner_ipc_server};
use tmated::{DaemonConfig, TmatedEngine};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn env(request: ClientRequest) -> ClientEnvelope {
    ClientEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request_id: new_id("req"),
        idempotency_key: None,
        request,
    }
}

struct TestRunner {
    runner_id: String,
    pane_id: String,
    endpoint: String,
    addr: SocketAddr,
    token: String,
    host: Arc<PtyPaneHost>,
    ipc_task: tokio::task::JoinHandle<()>,
}

impl TestRunner {
    async fn start(data_dir: &Path, pane_id: &str) -> Self {
        let runner_id = new_id("runner");
        let endpoint = if cfg!(windows) {
            format!(r"\\.\pipe\tmate-e2e-{runner_id}")
        } else {
            format!("/tmp/tm-e2e-{runner_id}.sock")
        };
        let runners_dir = data_dir.join("runners");
        std::fs::create_dir_all(&runners_dir).unwrap();
        let desc_path = runners_dir.join(format!("{runner_id}.json"));

        let host = Arc::new(
            PtyPaneHost::new_pending(
                runner_id.clone(),
                pane_id.to_string(),
                data_dir.to_path_buf(),
                80,
                24,
                AgentBridgeConfig::default(),
            )
            .expect("create pending runner host"),
        );

        let addr = host.agent_bridge().addr();
        let token = host.agent_bridge().token().to_string();

        let desc = RunnerDescriptor {
            runner_id: runner_id.clone(),
            pane_id: pane_id.to_string(),
            endpoint: endpoint.clone(),
            pid: std::process::id(),
            command: "test-agent".to_string(),
            working_dir: data_dir.to_string_lossy().to_string(),
            agent_http_addr: Some(addr.to_string()),
            agent_token: Some(token.clone()),
        };
        std::fs::write(&desc_path, serde_json::to_vec_pretty(&desc).unwrap()).unwrap();

        let ep = endpoint.clone();
        let host_for_ipc = Arc::clone(&host);
        let ipc_task = tokio::spawn(async move {
            let _ = run_runner_ipc_server(host_for_ipc, &ep, None).await;
        });

        // Wait until the runner IPC server accepts GetInfo.
        let mut ready = false;
        for _ in 0..50 {
            if let Ok(RunnerResponse::Info(_)) =
                send_runner_request(&endpoint, &RunnerRequest::GetInfo).await
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready, "test runner IPC failed to become ready");

        Self {
            runner_id,
            pane_id: pane_id.to_string(),
            endpoint,
            addr,
            token,
            host,
            ipc_task,
        }
    }

    async fn attach_to(&self, engine: &TmatedEngine) {
        engine.attach_runner_agent_bridge(
            self.runner_id.clone(),
            self.pane_id.clone(),
            self.endpoint.clone(),
        );
        // Wait briefly for the L2 AttachAgentBridge handshake to complete.
        for _ in 0..50 {
            if engine.has_active_runner_bridge() {
                tokio::time::sleep(Duration::from_millis(25)).await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn shutdown(self) {
        self.host.agent_bridge().shutdown();
        self.ipc_task.abort();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.endpoint);
    }
}

async fn http_post_json(
    addr: SocketAddr,
    path: &str,
    token: Option<&str>,
    extra_header: Option<(&str, &str)>,
    body: &Value,
) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.expect("connect loopback");
    let body_bytes = serde_json::to_vec(body).unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body_bytes.len()
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if let Some((k, v)) = extra_header {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).await.unwrap();
    stream.write_all(&body_bytes).await.unwrap();
    stream.flush().await.unwrap();

    let mut resp_bytes = Vec::new();
    stream.read_to_end(&mut resp_bytes).await.unwrap();
    let resp_str = String::from_utf8_lossy(&resp_bytes);
    let (head, body_str) = resp_str.split_once("\r\n\r\n").unwrap_or((&resp_str, ""));
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let parsed = if body_str.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body_str).unwrap_or_else(|_| json!({ "_raw": body_str }))
    };
    (status, parsed)
}

fn seed_session(engine: &TmatedEngine, id: &str, runtime: RuntimeKind) -> PaneRecord {
    let sess = PaneRecord {
        id: id.to_string(),
        title: format!("Agent {id}"),
        workspace_id: "ws-1".to_string(),
        workspace_name: "teammate".to_string(),
        workspace_num: 1,
        tab_num: 1,
        pane_num: 1,
        server_id: "local".to_string(),
        working_dir: "/tmp/teammate".to_string(),
        runtime,
        agent_label: "copilot-cli".to_string(),
        status: PaneStatus::Starting,
        ..Default::default()
    };
    engine.store.upsert_pane(&sess).unwrap();
    sess
}

#[tokio::test]
async fn layer1_hooks_auth_status_context_and_turn_completion() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: tmp.path().join("cfg"),
        ipc_endpoint: tmp.path().join("tmated.sock").to_string_lossy().to_string(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        sandbox_mode: true,
        node_name: Some("test-node".to_string()),
        runner_binary: None,
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();

    seed_session(&engine, "pane-copilot", RuntimeKind::CopilotCli);
    seed_session(&engine, "pane-gemini", RuntimeKind::GeminiCli);

    let r_copilot = TestRunner::start(&data_dir, "pane-copilot").await;
    let r_gemini = TestRunner::start(&data_dir, "pane-gemini").await;
    r_copilot.attach_to(&engine).await;
    r_gemini.attach_to(&engine).await;

    // 1. Missing or wrong bearer token must be rejected with 401.
    let (status, _) = http_post_json(
        r_copilot.addr,
        "/hook?agent=copilot",
        None,
        None,
        &json!({ "hookEventName": "userPromptSubmitted" }),
    )
    .await;
    assert_eq!(status, 401);

    let (status, _) = http_post_json(
        r_copilot.addr,
        "/hook?agent=copilot",
        Some("wrong-token"),
        None,
        &json!({ "hookEventName": "userPromptSubmitted" }),
    )
    .await;
    assert_eq!(status, 401);

    // 2. Enqueue invisible additionalContext via IPC and verify Copilot receives & drains it once.
    // Also pass forged X-Tmate-Pane-Id and ?pane= to verify runner/daemon strictly bind to pane-copilot.
    let resp = engine
        .handle_request(env(ClientRequest::EnqueuePaneContext {
            pane_id: "pane-copilot".to_string(),
            context: "Peer bmg-dev finished cargo test".to_string(),
            source: Some("team".to_string()),
        }))
        .await;
    assert!(matches!(resp, ClientResponse::Ok { .. }));

    let (status, body) = http_post_json(
        r_copilot.addr,
        "/hook?agent=copilot&pane=pane-gemini",
        Some(&r_copilot.token),
        Some(("X-Tmate-Pane-Id", "pane-gemini")),
        &json!({ "hookEventName": "userPromptSubmitted", "prompt": "deploy" }),
    )
    .await;
    assert_eq!(status, 200);
    let ctx_str = body["additionalContext"].as_str().unwrap_or("");
    assert!(ctx_str.contains("[Teammate Context]"));
    assert!(ctx_str.contains("Peer bmg-dev finished cargo test"));

    let s = engine.store.get_pane("pane-copilot").unwrap().unwrap();
    assert_eq!(s.status, PaneStatus::Running);
    assert_eq!(s.detected_agent.as_deref(), Some("Copilot"));
    // Forged pane-gemini must NOT have been mutated.
    let g_untouched = engine.store.get_pane("pane-gemini").unwrap().unwrap();
    assert_eq!(g_untouched.status, PaneStatus::Starting);

    // Second TurnStarted has no leftover context.
    let (status, body2) = http_post_json(
        r_copilot.addr,
        "/hook?agent=copilot",
        Some(&r_copilot.token),
        None,
        &json!({ "hookEventName": "userPromptSubmitted" }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(body2.get("additionalContext").is_none());

    // 3. ToolStarted -> ApprovalRequested -> TurnCompleted transitions + unread_completed.
    let (status, _) = http_post_json(
        r_copilot.addr,
        "/hook?agent=copilot",
        Some(&r_copilot.token),
        None,
        &json!({ "hookEventName": "preToolUse", "toolName": "powershell" }),
    )
    .await;
    assert_eq!(status, 200);
    let s = engine.store.get_pane("pane-copilot").unwrap().unwrap();
    assert_eq!(s.active_tool.as_deref(), Some("powershell"));

    let (status, _) = http_post_json(
        r_copilot.addr,
        "/hook?agent=copilot",
        Some(&r_copilot.token),
        None,
        &json!({ "hook_event_name": "PermissionRequest", "tool_name": "powershell" }),
    )
    .await;
    assert_eq!(status, 200);
    let s = engine.store.get_pane("pane-copilot").unwrap().unwrap();
    assert_eq!(s.status, PaneStatus::NeedsApproval);

    let (status, _) = http_post_json(
        r_copilot.addr,
        "/hook?agent=copilot",
        Some(&r_copilot.token),
        None,
        &json!({ "hookEventName": "agentStop", "stop_reason": "end_turn" }),
    )
    .await;
    assert_eq!(status, 200);
    let s = engine.store.get_pane("pane-copilot").unwrap().unwrap();
    assert_eq!(s.status, PaneStatus::Idle);
    assert_eq!(s.active_tool, None);
    assert!(s.unread_completed);

    // MarkPaneRead clears unread_completed.
    let _ = engine
        .handle_request(env(ClientRequest::MarkPaneRead {
            pane_id: "pane-copilot".to_string(),
        }))
        .await;
    let s = engine.store.get_pane("pane-copilot").unwrap().unwrap();
    assert!(!s.unread_completed);

    // 4. Gemini invariant: SessionStart must NOT drain context, BeforeAgent MUST drain it.
    let _ = engine
        .handle_request(env(ClientRequest::EnqueuePaneContext {
            pane_id: "pane-gemini".to_string(),
            context: "Keep changes scoped to crates/domain".to_string(),
            source: None,
        }))
        .await;

    let (status, g_start) = http_post_json(
        r_gemini.addr,
        "/hook?agent=gemini",
        Some(&r_gemini.token),
        None,
        &json!({ "hook_event_name": "SessionStart" }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(g_start.get("hookSpecificOutput").is_none());

    let (status, g_before) = http_post_json(
        r_gemini.addr,
        "/hook?agent=gemini",
        Some(&r_gemini.token),
        None,
        &json!({ "hook_event_name": "BeforeAgent" }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        g_before["hookSpecificOutput"]["hookEventName"],
        "BeforeAgent"
    );
    assert!(
        g_before["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
            .contains("Keep changes scoped to crates/domain")
    );

    r_copilot.shutdown();
    r_gemini.shutdown();
}

#[tokio::test]
async fn layer2_mcp_jsonrpc_lists_panes_dispatches_context_and_posts_team() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: tmp.path().join("cfg"),
        ipc_endpoint: tmp.path().join("tmated.sock").to_string_lossy().to_string(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        sandbox_mode: true,
        node_name: Some("mcp-node".to_string()),
        runner_binary: None,
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();

    seed_session(&engine, "pane-claude", RuntimeKind::ClaudeCode);
    seed_session(&engine, "pane-caller", RuntimeKind::CopilotCli);
    let r_claude = TestRunner::start(&data_dir, "pane-claude").await;
    let r_caller = TestRunner::start(&data_dir, "pane-caller").await;
    r_claude.attach_to(&engine).await;
    r_caller.attach_to(&engine).await;

    // 1. initialize
    let (status, init_resp) = http_post_json(
        r_claude.addr,
        "/mcp",
        Some(&r_claude.token),
        None,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "teammate-mcp");

    // 2. notifications/initialized -> 202 Accepted
    let (status, _) = http_post_json(
        r_claude.addr,
        "/mcp",
        Some(&r_claude.token),
        None,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    assert_eq!(status, 202);

    // 3. tools/list -> all 5 tools present
    let (status, list_resp) = http_post_json(
        r_claude.addr,
        "/mcp",
        Some(&r_claude.token),
        None,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(status, 200);
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(names.contains(&"tmate_list_servers"));
    assert!(names.contains(&"tmate_list_panes"));
    assert!(names.contains(&"tmate_read_pane"));
    assert!(names.contains(&"tmate_team_post"));
    assert!(names.contains(&"tmate_dispatch_pane"));

    // 3b. tools/call -> tmate_list_servers
    let (status, srv_resp) = http_post_json(
        r_claude.addr,
        "/mcp",
        Some(&r_claude.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": { "name": "tmate_list_servers", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(srv_resp["result"]["isError"], false);
    assert!(
        srv_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("\"local\"")
    );

    // 4. tools/call -> tmate_list_panes
    let (status, panes_resp) = http_post_json(
        r_claude.addr,
        "/mcp",
        Some(&r_claude.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "tmate_list_panes", "arguments": { "server_id": "local" } }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(panes_resp["result"]["isError"], false);
    let panes_text = panes_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(panes_text.contains("local/w1/t1/p1"));
    assert!(panes_text.contains("pane-claude"));

    // 5. tools/call -> tmate_dispatch_pane (context mode) from pane-caller's runner!
    // Forging `X-Tmate-Pane-Id: pane-evil` must be ignored; source must be `mcp:pane-caller`.
    let (status, disp_resp) = http_post_json(
        r_caller.addr,
        "/mcp",
        Some(&r_caller.token),
        Some(("X-Tmate-Pane-Id", "pane-evil")),
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "tmate_dispatch_pane",
                "arguments": {
                    "target": "pane-claude",
                    "prompt": "Please review crates/protocol/src/lib.rs",
                    "mode": "context"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(disp_resp["result"]["isError"], false);

    let (status, hook_resp) = http_post_json(
        r_claude.addr,
        "/hook?agent=claude",
        Some(&r_claude.token),
        None,
        &json!({ "hook_event_name": "UserPromptSubmit" }),
    )
    .await;
    assert_eq!(status, 200);
    let injected = hook_resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or("");
    assert!(injected.contains("Please review crates/protocol/src/lib.rs"));
    assert!(injected.contains("mcp:pane-caller"));
    assert!(!injected.contains("pane-evil"));

    // 6. tools/call -> tmate_team_post
    let team_id = match engine
        .handle_request(env(ClientRequest::CreateTeam {
            name: "Core".to_string(),
            description: "Test team".to_string(),
            members: Vec::new(),
        }))
        .await
    {
        ClientResponse::Team(t) => t.id,
        other => panic!("expected Team, got {other:?}"),
    };
    let (status, post_resp) = http_post_json(
        r_claude.addr,
        "/mcp",
        Some(&r_claude.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "tmate_team_post",
                "arguments": {
                    "team_id": team_id,
                    "body": "Build green on bmg-dev",
                    "author": "Claude"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(post_resp["result"]["isError"], false);
    assert!(
        post_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("message_id")
    );

    // 7. Unknown JSON-RPC method -> -32601
    let (status, err_resp) = http_post_json(
        r_claude.addr,
        "/mcp",
        Some(&r_claude.token),
        None,
        &json!({ "jsonrpc": "2.0", "id": 6, "method": "nonexistent/method" }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(err_resp["error"]["code"], -32601);

    r_claude.shutdown();
    r_caller.shutdown();
}

#[tokio::test]
async fn layer1_dynamic_scenario_bootstrap_and_lazy_mesh_topology() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: dir.path().join("config"),
        ipc_endpoint: dir
            .path()
            .join("tmated.sock")
            .to_string_lossy()
            .into_owned(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        node_name: Some("local-test".to_string()),
        runner_binary: None,
        sandbox_mode: true,
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();

    // Seed a remote Mesh peer `bmg-dev`
    let mut remote = tmate_domain::ServerRecord {
        id: "bmg-dev".to_string(),
        display_name: "bmg-dev".to_string(),
        status: tmate_domain::ServerStatus::Online,
        ..Default::default()
    };
    remote.capabilities.os = "linux".to_string();
    remote.capabilities.arch = "x86_64".to_string();
    remote.capabilities.detected_agents = vec!["copilot".to_string()];
    engine.store.upsert_server(&remote).unwrap();

    // Seed a Self-Evolve session with HANDOFF.md in its working_dir
    let evolve_dir = dir.path().join("self-evolve-worktrees").join("test-slug");
    std::fs::create_dir_all(&evolve_dir).unwrap();
    std::fs::write(
        evolve_dir.join("HANDOFF.md"),
        "Handoff summary: finish Layer 2 MCP tests.",
    )
    .unwrap();
    let now = chrono::Utc::now();
    engine
        .store
        .upsert_pane(&PaneRecord {
            id: "pane-evolve".to_string(),
            title: "Self-Evolve · teammate".to_string(),
            workspace_id: "ws-evolve".to_string(),
            workspace_name: "teammate".to_string(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".to_string(),
            working_dir: evolve_dir.to_string_lossy().into_owned(),
            task_folder_path: None,
            runtime: RuntimeKind::CopilotCli,
            agent_label: "copilot".to_string(),
            use_devcontainer: false,
            status: PaneStatus::Running,
            runner_id: None,
            runner_socket: None,
            attached_aliases: Vec::new(),
            selected_venv: None,
            created_at: now,
            updated_at: now,
            version: 1,
            detected_agent: Some("Copilot".to_string()),
            runner_version: None,
            runner_pid: None,
            runner_vt_snapshot: None,
            runner_started_at: None,
            runner_build_mtime: None,
            active_tool: None,
            unread_completed: false,
        })
        .unwrap();

    let r_evolve = TestRunner::start(&data_dir, "pane-evolve").await;
    r_evolve.attach_to(&engine).await;

    // 1. First turn: receives interop + Self-Evolve guardrails + HANDOFF.md
    let (status, first) = http_post_json(
        r_evolve.addr,
        "/hook?agent=copilot",
        Some(&r_evolve.token),
        None,
        &json!({ "hook_event_name": "userPromptSubmitted", "prompt": "Check crate boundaries" }),
    )
    .await;
    assert_eq!(status, 200);
    let ctx1 = first["additionalContext"].as_str().unwrap_or("");
    assert!(ctx1.contains("tmate_list_servers"));
    assert!(ctx1.contains("Self-Evolve guardrails"));
    assert!(ctx1.contains("finish Layer 2 MCP tests"));
    assert!(
        !ctx1.contains("bmg-dev"),
        "ordinary prompt must not inject remote peer noise"
    );

    // 2. Second turn (ordinary local prompt): zero noise!
    let (status, second) = http_post_json(
        r_evolve.addr,
        "/hook?agent=copilot",
        Some(&r_evolve.token),
        None,
        &json!({ "hook_event_name": "userPromptSubmitted", "prompt": "Run cargo test locally" }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        second.get("additionalContext").is_none(),
        "ordinary subsequent prompt should inject zero extra context, got {second}"
    );

    // 3. Third turn (mentions remote peer `bmg-dev`): lazy 1-line Mesh status injected!
    let (status, third) = http_post_json(
        r_evolve.addr,
        "/hook?agent=copilot",
        Some(&r_evolve.token),
        None,
        &json!({ "hook_event_name": "userPromptSubmitted", "prompt": "Can you check build on bmg-dev?" }),
    )
    .await;
    assert_eq!(status, 200);
    let ctx3 = third["additionalContext"].as_str().unwrap_or("");
    assert!(ctx3.contains("Live Mesh peer status"));
    assert!(ctx3.contains("bmg-dev=Online"));

    // 4. Verify Layer 1 local diagnostics: counts, silent-hook warning, and strict privacy!
    let old_created = chrono::Utc::now() - chrono::Duration::seconds(90);
    engine
        .store
        .upsert_pane(&PaneRecord {
            id: "pane-silent".to_string(),
            title: "Silent Copilot".to_string(),
            workspace_id: "ws-evolve".to_string(),
            workspace_name: "teammate".to_string(),
            workspace_num: 1,
            tab_num: 2,
            pane_num: 1,
            server_id: "local".to_string(),
            working_dir: evolve_dir.to_string_lossy().into_owned(),
            task_folder_path: None,
            runtime: RuntimeKind::CopilotCli,
            agent_label: "copilot".to_string(),
            use_devcontainer: false,
            status: PaneStatus::Running,
            runner_id: None,
            runner_socket: None,
            attached_aliases: Vec::new(),
            selected_venv: None,
            created_at: old_created,
            updated_at: old_created,
            version: 1,
            detected_agent: Some("Copilot".to_string()),
            runner_version: None,
            runner_pid: None,
            runner_vt_snapshot: None,
            runner_started_at: None,
            runner_build_mtime: None,
            active_tool: None,
            unread_completed: false,
        })
        .unwrap();

    // Also fire one MCP call + one secret-containing prompt hook to verify metadata-only sanitization.
    let _ = http_post_json(
        r_evolve.addr,
        "/hook?agent=copilot",
        Some(&r_evolve.token),
        None,
        &json!({
            "hook_event_name": "userPromptSubmitted",
            "prompt": "TOP_SECRET_API_KEY_12345"
        }),
    )
    .await;
    let _ = http_post_json(
        r_evolve.addr,
        "/mcp",
        Some(&r_evolve.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": { "name": "tmate_list_servers", "arguments": { "secret": "NEVER_LOG_THIS_999" } }
        }),
    )
    .await;

    let snap = match engine
        .handle_request(env(ClientRequest::GetAgentDiagnostics))
        .await
    {
        ClientResponse::AgentDiagnostics(s) => s,
        other => panic!("expected AgentDiagnostics, got {other:?}"),
    };
    assert!(snap.endpoint_active);
    assert!(snap.total_hooks >= 4);
    assert!(snap.total_injections >= 2);
    assert_eq!(snap.total_mcp_calls, 1);
    assert_eq!(snap.silent_warning_count, 1);

    let connected = snap
        .panes
        .iter()
        .find(|s| s.pane_id == "pane-evolve")
        .expect("pane-evolve should be in diagnostics");
    assert_eq!(
        connected.state,
        tmate_protocol::PaneHookHealthState::Connected
    );
    assert_eq!(connected.mcp_call_count, 1);

    let silent = snap
        .panes
        .iter()
        .find(|s| s.pane_id == "pane-silent")
        .expect("pane-silent should be in diagnostics");
    assert_eq!(
        silent.state,
        tmate_protocol::PaneHookHealthState::SilentWarning
    );

    // Privacy invariant: serialized diagnostics must NEVER contain prompt text or tool arguments.
    let serialized = serde_json::to_string(&snap).unwrap();
    assert!(!serialized.contains("TOP_SECRET_API_KEY_12345"));
    assert!(!serialized.contains("NEVER_LOG_THIS_999"));
    assert!(serialized.contains("tmate_list_servers"));

    r_evolve.shutdown();
}

#[tokio::test]
async fn runner_hosted_agent_continuity_survives_tmated_restart() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let cfg_dir = dir.path().join("config");
    let ipc = dir
        .path()
        .join("tmated.sock")
        .to_string_lossy()
        .into_owned();

    let make_cfg = || DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: cfg_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        node_name: Some("continuity-node".to_string()),
        runner_binary: None,
        sandbox_mode: true,
        repo_root_hint: None,
    };

    // 1. Start engine1, seed pane-cont, start its live runner (descriptor written under data_dir/runners).
    let engine1 = TmatedEngine::initialize(make_cfg()).await.unwrap();
    seed_session(&engine1, "pane-cont", RuntimeKind::CopilotCli);
    let runner = TestRunner::start(&data_dir, "pane-cont").await;
    runner.attach_to(&engine1).await;

    // Confirm hooks + MCP work against the runner's loopback URL & token before restart.
    let (s, _) = http_post_json(
        runner.addr,
        "/hook?agent=copilot",
        Some(&runner.token),
        None,
        &json!({ "hookEventName": "userPromptSubmitted", "prompt": "before restart" }),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        engine1.store.get_pane("pane-cont").unwrap().unwrap().status,
        PaneStatus::Running
    );

    let (s, init) = http_post_json(
        runner.addr,
        "/mcp",
        Some(&runner.token),
        None,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(init["result"]["serverInfo"]["name"], "teammate-mcp");

    // 2. Simulate tmated restart: drop engine1 (closes its L2 bridge while runner stays alive!).
    engine1.shutdown_runner_bridges();
    drop(engine1);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 3. While tmated is offline:
    //    - POST /hook returns 200 {} immediately and queues the event in runner's FIFO buffer.
    let (s, hook_offline) = http_post_json(
        runner.addr,
        "/hook?agent=copilot",
        Some(&runner.token),
        None,
        &json!({ "hookEventName": "agentStop", "stop_reason": "end_turn" }),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(hook_offline, json!({}));

    //    - POST /mcp is held by the runner waiting for tmated to re-attach (same URL & token!).
    let addr = runner.addr;
    let tok = runner.token.clone();
    let held_mcp = tokio::spawn(async move {
        http_post_json(
            addr,
            "/mcp",
            Some(&tok),
            None,
            &json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": {} }),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !held_mcp.is_finished(),
        "MCP request should be held while tmated is offline"
    );

    // 4. Start engine2 on the SAME data_dir: reattach_existing_runners() reconnects L2 Agent Bridge!
    let engine2 = TmatedEngine::initialize(make_cfg()).await.unwrap();

    // 5. Held MCP request completes with 200 OK using the OLD URL and OLD token!
    let (mcp_status, mcp_body) = tokio::time::timeout(Duration::from_secs(5), held_mcp)
        .await
        .expect("held MCP request should resolve after tmated restart")
        .unwrap();
    assert_eq!(mcp_status, 200);
    let tools = mcp_body["result"]["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|t| t["name"].as_str() == Some("tmate_list_panes"))
    );

    // 6. Queued agentStop hook was drained in FIFO order and applied in engine2!
    let mut drained_applied = false;
    for _ in 0..40 {
        let p = engine2.store.get_pane("pane-cont").unwrap().unwrap();
        if p.status == PaneStatus::Idle && p.unread_completed {
            drained_applied = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        drained_applied,
        "queued hook emitted during tmated outage must be drained and applied after re-attach"
    );

    runner.shutdown();
}

#[tokio::test]
async fn in_flight_mcp_restart_returns_minus_32000_without_double_execution_and_hooks_dedupe() {
    use tmate_protocol::{AgentBridgeRunnerFrame, connect_runner_stream, read_frame, write_frame};

    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let cfg_dir = dir.path().join("config");
    let ipc = dir
        .path()
        .join("tmated.sock")
        .to_string_lossy()
        .into_owned();

    let make_cfg = || DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: cfg_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        node_name: Some("inflight-node".to_string()),
        runner_binary: None,
        sandbox_mode: true,
        repo_root_hint: None,
    };

    // Prepare team + pane in the shared SQLite store via engine0, then close engine0.
    let team_id = {
        let engine0 = TmatedEngine::initialize(make_cfg()).await.unwrap();
        seed_session(&engine0, "pane-inflight", RuntimeKind::CopilotCli);
        match engine0
            .handle_request(env(ClientRequest::CreateTeam {
                name: "OnceOnly".to_string(),
                description: "Non-idempotent MCP test".to_string(),
                members: Vec::new(),
            }))
            .await
        {
            ClientResponse::Team(t) => t.id,
            other => panic!("expected Team, got {other:?}"),
        }
    };

    let runner = TestRunner::start(&data_dir, "pane-inflight").await;

    // Connect a mock "tmated #1" L2 bridge that receives the delivered tool call and then
    // crashes (drops the stream) before writing any response.
    let mut mock_daemon1 = connect_runner_stream(&runner.endpoint).await.unwrap();
    write_frame(&mut mock_daemon1, &RunnerRequest::AttachAgentBridge)
        .await
        .unwrap();
    assert!(matches!(
        read_frame::<_, RunnerResponse>(&mut mock_daemon1)
            .await
            .unwrap(),
        RunnerResponse::Ok
    ));

    let addr = runner.addr;
    let tok = runner.token.clone();
    let tid = team_id.clone();
    let call_task = tokio::spawn(async move {
        http_post_json(
            addr,
            "/mcp",
            Some(&tok),
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 77,
                "method": "tools/call",
                "params": {
                    "name": "tmate_team_post",
                    "arguments": {
                        "team_id": tid,
                        "body": "must-not-run-twice",
                        "author": "Copilot"
                    }
                }
            }),
        )
        .await
    });

    // Confirm mock daemon #1 actually received the full request (head + body), then drop it!
    let first: AgentBridgeRunnerFrame = read_frame(&mut mock_daemon1).await.unwrap();
    let head_eos = match first {
        AgentBridgeRunnerFrame::HttpRequestHead { end_of_stream, .. } => end_of_stream,
        other => panic!("expected HttpRequestHead, got {other:?}"),
    };
    if !head_eos {
        let second: AgentBridgeRunnerFrame = read_frame(&mut mock_daemon1).await.unwrap();
        assert!(matches!(
            second,
            AgentBridgeRunnerFrame::HttpRequestBody {
                end_of_stream: true,
                ..
            }
        ));
    }
    drop(mock_daemon1);

    // Start real engine2 on the same data_dir (re-attaches to runner).
    let engine2 = TmatedEngine::initialize(make_cfg()).await.unwrap();

    // Client must receive -32000 ("request outcome unknown") rather than replaying to engine2.
    let (status, resp) = tokio::time::timeout(Duration::from_secs(3), call_task)
        .await
        .expect("in-flight MCP call should finish with -32000")
        .unwrap();
    assert_eq!(status, 503);
    assert_eq!(resp["id"], 77);
    assert_eq!(resp["error"]["code"], -32000);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("request outcome unknown")
    );

    // Give engine2 a moment and verify the non-idempotent team message was NOT executed on engine2.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let msgs = match engine2
        .handle_request(env(ClientRequest::ListTeamMessages {
            team_id: team_id.clone(),
            limit: Some(20),
            before_ms: None,
        }))
        .await
    {
        ClientResponse::TeamMessages(m) => m,
        other => panic!("expected TeamMessages, got {other:?}"),
    };
    assert!(
        msgs.is_empty(),
        "already-delivered MCP tool call must NOT be replayed onto restarted tmated: {msgs:?}"
    );

    // Hook (runner_id, seq) deduplication check on AgentControlRuntime.
    assert!(engine2.mark_hook_seen(&runner.runner_id, 1));
    assert!(
        !engine2.mark_hook_seen(&runner.runner_id, 1),
        "duplicate (runner_id, seq) must be deduped"
    );
    assert!(engine2.mark_hook_seen(&runner.runner_id, 2));
    assert!(engine2.mark_hook_seen("other-runner", 1));

    runner.shutdown();
}

#[test]
fn f2_merge_loopback_no_proxy_merges_and_dedupes_only_when_proxy_active() {
    use std::collections::BTreeMap;

    // 1. No proxy vars -> NO_PROXY untouched.
    let mut env_vars = BTreeMap::new();
    let inherited = BTreeMap::new();
    tmated::merge_loopback_no_proxy(&mut env_vars, &inherited);
    assert!(!env_vars.contains_key("NO_PROXY"));
    assert!(!env_vars.contains_key("no_proxy"));

    // 2. HTTPS_PROXY in inherited env + existing NO_PROXY -> merged, deduped, both cases set.
    let mut env_vars = BTreeMap::new();
    env_vars.insert(
        "no_proxy".to_string(),
        "internal.local, 127.0.0.1".to_string(),
    );
    let mut inherited = BTreeMap::new();
    inherited.insert(
        "HTTPS_PROXY".to_string(),
        "http://corp-proxy:8080".to_string(),
    );
    inherited.insert(
        "NO_PROXY".to_string(),
        "corp.example.com,LOCALHOST".to_string(),
    );

    tmated::merge_loopback_no_proxy(&mut env_vars, &inherited);
    let expected = "corp.example.com,LOCALHOST,internal.local,127.0.0.1,::1";
    assert_eq!(env_vars.get("NO_PROXY").map(String::as_str), Some(expected));
    assert_eq!(env_vars.get("no_proxy").map(String::as_str), Some(expected));

    // 3. all_proxy in pane env_vars alone also triggers loopback NO_PROXY merge.
    let mut env_vars = BTreeMap::new();
    env_vars.insert(
        "all_proxy".to_string(),
        "socks5://10.0.0.1:1080".to_string(),
    );
    tmated::merge_loopback_no_proxy(&mut env_vars, &BTreeMap::new());
    assert_eq!(
        env_vars.get("NO_PROXY").map(String::as_str),
        Some("localhost,127.0.0.1,::1")
    );
    assert_eq!(
        env_vars.get("no_proxy").map(String::as_str),
        Some("localhost,127.0.0.1,::1")
    );
}

#[test]
fn f3_sandbox_and_custom_data_dir_never_install_global_copilot_hook() {
    let tmp = tempdir().unwrap();

    // Production default config -> allowed.
    let prod = DaemonConfig::default_paths(false);
    assert!(prod.should_install_global_copilot_hook());

    // Sandbox config (even with default sandbox path or default prod path) -> forbidden.
    let sandbox_default = DaemonConfig::default_paths(true);
    assert!(!sandbox_default.should_install_global_copilot_hook());

    let mut sandbox_on_prod_dir = DaemonConfig::default_paths(false);
    sandbox_on_prod_dir.sandbox_mode = true;
    assert!(!sandbox_on_prod_dir.should_install_global_copilot_hook());

    // Non-sandbox with custom/temp data_dir -> forbidden.
    let mut custom_dir = DaemonConfig::default_paths(false);
    custom_dir.data_dir = tmp.path().join("custom-data");
    assert!(!custom_dir.should_install_global_copilot_hook());
}
