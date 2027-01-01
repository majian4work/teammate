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

    // Seed a Self-Evolve session
    let evolve_dir = dir.path().join("self-evolve-worktrees").join("test-slug");
    std::fs::create_dir_all(&evolve_dir).unwrap();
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
            agent_turn_active: false,
            extra: Default::default(),
            spawn: None,
        })
        .unwrap();

    let r_evolve = TestRunner::start(&data_dir, "pane-evolve").await;
    r_evolve.attach_to(&engine).await;

    // 1. First turn: receives interop + Self-Evolve guardrails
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
            agent_turn_active: false,
            extra: Default::default(),
            spawn: None,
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
fn f3_shell_wrappers_generated_for_pwsh_bash_and_zsh() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let hooks = tmated::ensure_shell_env_hooks(&data_dir).unwrap();

    // Every generated file must stay strictly inside `data_dir`.
    assert!(hooks.zsh_dir.starts_with(&data_dir));
    assert!(hooks.bash_init.starts_with(&data_dir));
    assert!(hooks.pwsh_init.starts_with(&data_dir));

    let zsh_rc = std::fs::read_to_string(hooks.zsh_dir.join(".zshrc")).unwrap();
    let bash_rc = std::fs::read_to_string(&hooks.bash_init).unwrap();
    let pwsh_rc = std::fs::read_to_string(&hooks.pwsh_init).unwrap();

    for (label, content) in [("zsh", &zsh_rc), ("bash", &bash_rc)] {
        for needle in [
            "TMATE_NO_AGENT_WRAP",
            "TMATE_AGENT_WIRING_DIR",
            "TMATE_HOOK_URL",
            "copilot()",
            "command copilot",
            "--plugin-dir",
            "--additional-mcp-config",
            "claude()",
            "command claude",
            "--settings",
            "--mcp-config",
            "codex()",
            "command codex",
            "codex-args.txt",
            "gemini()",
            "command gemini",
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH",
        ] {
            assert!(
                content.contains(needle),
                "{label} shell init missing expected wrapper token '{needle}'"
            );
        }
    }

    for needle in [
        "TMATE_NO_AGENT_WRAP",
        "TMATE_AGENT_WIRING_DIR",
        "TMATE_HOOK_URL",
        "Get-Command -Name $Name -CommandType Application",
        "function global:copilot",
        "'--plugin-dir'",
        "'--additional-mcp-config'",
        "function global:claude",
        "'--settings'",
        "'--mcp-config'",
        "function global:codex",
        "codex-args.txt",
        "function global:gemini",
        "GEMINI_CLI_SYSTEM_DEFAULTS_PATH",
    ] {
        assert!(
            pwsh_rc.contains(needle),
            "pwsh shell init missing expected wrapper token '{needle}'"
        );
    }
}

/// Pane wiring dir with spaces and shell-significant (but path-legal) characters, so the
/// wrappers must pass each path through as one intact argument.
const WIRING_DIR_NAME: &str = "pane wiring (x) #1 'q'";

/// The `ARG=` lines a stub agent printed between `<tag><` and `<tag>>`, one per argv item.
fn argv_block(stdout: &str, tag: &str) -> Vec<String> {
    let open = format!("{tag}<");
    let close = format!("{tag}>");
    stdout
        .lines()
        .skip_while(|l| *l != open)
        .skip(1)
        .take_while(|l| *l != close)
        .filter_map(|l| l.strip_prefix("ARG=").map(str::to_string))
        .collect()
}

#[cfg(windows)]
#[test]
fn f3_pwsh_shell_wrappers_execute_end_to_end() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let state_dir = tmp.path().join(WIRING_DIR_NAME);
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    let hooks = tmated::ensure_shell_env_hooks(&data_dir).unwrap();
    let ep = tmate_agent_adapters::AgentControlEndpoints {
        hook_url: "http://127.0.0.1:43210/hook".to_string(),
        mcp_url: "http://127.0.0.1:43210/mcp".to_string(),
        token: "tok-shell-e2e".to_string(),
        pane_id: "pane-shell-1".to_string(),
        runner_bin: Some(r"C:\tmate\tmate-runner.exe".to_string()),
        state_dir: state_dir.clone(),
        skill_scope: tmate_agent_adapters::SkillScope::Standard,
        use_devcontainer: false,
    };
    let wiring =
        tmate_agent_adapters::materialize_agent_wiring(tmate_domain::RuntimeKind::LoginShell, &ep)
            .unwrap();
    assert_eq!(
        wiring.env.get("TMATE_AGENT_WIRING_DIR").map(String::as_str),
        Some(state_dir.to_string_lossy().as_ref())
    );

    // Create stub `.cmd` applications for each agent that echo their received args and env.
    for name in ["copilot", "claude", "codex", "gemini"] {
        let stub = bin_dir.join(format!("{name}.cmd"));
        std::fs::write(
            &stub,
            format!(
                "@echo off\r\necho BIN={name} GEMINI_DEFAULTS=%GEMINI_CLI_SYSTEM_DEFAULTS_PATH% ARGS=%*\r\n:next\r\nif \"%~1\"==\"\" goto :eof\r\necho ARG=%~1\r\nshift\r\ngoto next\r\n"
            ),
        )
        .unwrap();
    }

    let mut shells = Vec::new();
    if std::process::Command::new("pwsh")
        .arg("-Version")
        .output()
        .is_ok()
    {
        shells.push("pwsh");
    }
    if std::process::Command::new("powershell")
        .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
        .output()
        .is_ok()
    {
        shells.push("powershell");
    }
    assert!(
        !shells.is_empty(),
        "expected at least one of pwsh or powershell on Windows"
    );

    let ps_init = hooks.pwsh_init.to_string_lossy().replace('\'', "''");
    let script = format!(
        ". '{ps_init}'; \
         Write-Output 'COPILOT_ARGV<'; copilot --plugin-dir C:\\user\\extra --version; Write-Output 'COPILOT_ARGV>'; \
         Write-Output 'CLAUDE_ARGV<'; claude --version; Write-Output 'CLAUDE_ARGV>'; \
         Write-Output ('CODEX_WRAPPED:' + (codex --version)); \
         Write-Output ('GEMINI_WRAPPED:' + (gemini --version)); \
         $env:TMATE_NO_AGENT_WRAP = '1'; \
         Write-Output ('COPILOT_OPT_OUT:' + (copilot --version)); \
         Remove-Item Env:TMATE_NO_AGENT_WRAP; \
         Remove-Item Env:TMATE_AGENT_WIRING_DIR; \
         Write-Output ('COPILOT_NO_ENV:' + (copilot --version))"
    );

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{};{}", bin_dir.display(), orig_path);
    for shell_exe in shells {
        let output = std::process::Command::new(shell_exe)
            .args(["-NoLogo", "-NoProfile", "-Command", &script])
            .env("PATH", &test_path)
            .env("TMATE_AGENT_WIRING_DIR", &state_dir)
            .env("TMATE_HOOK_URL", "http://127.0.0.1:43210/hook")
            .env("TMATE_HOOK_TOKEN", "tok-shell-e2e")
            .env_remove("TMATE_NO_AGENT_WRAP")
            .output()
            .expect("run powershell wrapper test");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{shell_exe} wrapper test failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );

        let sd = state_dir.to_string_lossy();
        assert_eq!(
            argv_block(&stdout, "COPILOT_ARGV"),
            [
                "--plugin-dir".to_string(),
                format!(r"{sd}\copilot-plugin"),
                "--additional-mcp-config".to_string(),
                format!(r"@{sd}\mcp-config.json"),
                "--plugin-dir".to_string(),
                r"C:\user\extra".to_string(),
                "--version".to_string(),
            ],
            "{shell_exe} copilot argv"
        );
        assert_eq!(
            argv_block(&stdout, "CLAUDE_ARGV"),
            [
                "--settings".to_string(),
                format!(r"{sd}\claude-settings.json"),
                "--mcp-config".to_string(),
                format!(r"{sd}\mcp-config.json"),
                "--plugin-dir".to_string(),
                format!(r"{sd}\skills-plugin"),
                "--version".to_string(),
            ],
            "{shell_exe} claude argv"
        );

        let codex_wrapped = stdout
            .lines()
            .find(|l| l.starts_with("CODEX_WRAPPED:"))
            .expect("CODEX_WRAPPED line");
        // Assert exact single-quoted TOML values arrived intact through the `.cmd` shim
        // (no stripped quotes on either pwsh 7+ or Windows PowerShell 5.1).
        assert!(
            codex_wrapped.contains("mcp_servers.teammate.url='http://127.0.0.1:43210/mcp'"),
            "{shell_exe} codex .cmd stub received corrupted url arg: {codex_wrapped}"
        );
        assert!(
            codex_wrapped.contains("mcp_servers.teammate.bearer_token_env_var='TMATE_HOOK_TOKEN'"),
            "{shell_exe} codex .cmd stub received corrupted token arg: {codex_wrapped}"
        );
        assert!(
            codex_wrapped.contains(
                r"hooks.PreToolUse=[{hooks=[{type='command',command='C:\tmate\tmate-runner.exe hook-emit --agent codex --event PreToolUse',timeout=15}]}]"
            ),
            "{shell_exe} codex .cmd stub received corrupted PreToolUse TOML arg: {codex_wrapped}"
        );
        assert!(
            codex_wrapped.contains(
                r"hooks.Stop=[{hooks=[{type='command',command='C:\tmate\tmate-runner.exe hook-emit --agent codex --event Stop',timeout=15}]}]"
            ),
            "{shell_exe} codex .cmd stub received corrupted Stop TOML arg: {codex_wrapped}"
        );
        assert!(codex_wrapped.contains("--version"));

        let gemini_wrapped = stdout
            .lines()
            .find(|l| l.starts_with("GEMINI_WRAPPED:"))
            .expect("GEMINI_WRAPPED line");
        assert!(gemini_wrapped.contains("gemini-settings.json"));
        assert!(gemini_wrapped.contains("--version"));

        let copilot_opt_out = stdout
            .lines()
            .find(|l| l.starts_with("COPILOT_OPT_OUT:"))
            .expect("COPILOT_OPT_OUT line");
        assert!(!copilot_opt_out.contains("--plugin-dir"));
        assert!(!copilot_opt_out.contains("--additional-mcp-config"));
        assert!(copilot_opt_out.contains("--version"));

        let copilot_no_env = stdout
            .lines()
            .find(|l| l.starts_with("COPILOT_NO_ENV:"))
            .expect("COPILOT_NO_ENV line");
        assert!(!copilot_no_env.contains("--plugin-dir"));
        assert!(!copilot_no_env.contains("--additional-mcp-config"));
        assert!(copilot_no_env.contains("--version"));
    }
}

#[cfg(unix)]
#[test]
fn f3_bash_shell_wrappers_execute_end_to_end() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let state_dir = tmp.path().join(WIRING_DIR_NAME);
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    let hooks = tmated::ensure_shell_env_hooks(&data_dir).unwrap();
    let ep = tmate_agent_adapters::AgentControlEndpoints {
        hook_url: "http://127.0.0.1:43210/hook".to_string(),
        mcp_url: "http://127.0.0.1:43210/mcp".to_string(),
        token: "tok-shell-e2e".to_string(),
        pane_id: "pane-shell-1".to_string(),
        runner_bin: Some("/usr/local/bin/tmate-runner".to_string()),
        state_dir: state_dir.clone(),
        skill_scope: tmate_agent_adapters::SkillScope::Standard,
        use_devcontainer: false,
    };
    tmate_agent_adapters::materialize_agent_wiring(tmate_domain::RuntimeKind::LoginShell, &ep)
        .unwrap();

    for name in ["copilot", "claude", "codex", "gemini"] {
        let stub = bin_dir.join(name);
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho \"BIN={name} GEMINI_DEFAULTS=${{GEMINI_CLI_SYSTEM_DEFAULTS_PATH:-}} ARGS=$*\"\nfor a in \"$@\"; do printf 'ARG=%s\\n' \"$a\"; done\n"
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();
    }

    let script = format!(
        "source '{}'; \
         echo 'COPILOT_ARGV<'; copilot --plugin-dir /user/extra --version; echo 'COPILOT_ARGV>'; \
         echo 'CLAUDE_ARGV<'; claude --version; echo 'CLAUDE_ARGV>'; \
         echo \"CODEX_WRAPPED:$(codex --version)\"; \
         echo \"GEMINI_WRAPPED:$(gemini --version)\"; \
         TMATE_NO_AGENT_WRAP=1; echo \"COPILOT_OPT_OUT:$(copilot --version)\"; \
         unset TMATE_NO_AGENT_WRAP TMATE_AGENT_WIRING_DIR; echo \"COPILOT_NO_ENV:$(copilot --version)\"",
        hooks.bash_init.display()
    );
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{}", bin_dir.display(), orig_path);
    let output = std::process::Command::new("bash")
        .args(["-c", &script])
        .env("PATH", test_path)
        .env("HOME", tmp.path())
        .env("TMATE_AGENT_WIRING_DIR", &state_dir)
        .env("TMATE_HOOK_URL", "http://127.0.0.1:43210/hook")
        .env("TMATE_HOOK_TOKEN", "tok-shell-e2e")
        .env_remove("TMATE_NO_AGENT_WRAP")
        .output()
        .expect("run bash wrapper test");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "bash wrapper test failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let sd = state_dir.to_string_lossy();
    assert_eq!(
        argv_block(&stdout, "COPILOT_ARGV"),
        [
            "--plugin-dir".to_string(),
            format!("{sd}/copilot-plugin"),
            "--additional-mcp-config".to_string(),
            format!("@{sd}/mcp-config.json"),
            "--plugin-dir".to_string(),
            "/user/extra".to_string(),
            "--version".to_string(),
        ]
    );
    assert_eq!(
        argv_block(&stdout, "CLAUDE_ARGV"),
        [
            "--settings".to_string(),
            format!("{sd}/claude-settings.json"),
            "--mcp-config".to_string(),
            format!("{sd}/mcp-config.json"),
            "--plugin-dir".to_string(),
            format!("{sd}/skills-plugin"),
            "--version".to_string(),
        ]
    );
    assert!(stdout.contains("hooks.PreToolUse="));
    assert!(stdout.contains("gemini-settings.json"));
    let opt_out = stdout
        .lines()
        .find(|l| l.starts_with("COPILOT_OPT_OUT:"))
        .unwrap();
    assert!(!opt_out.contains("--plugin-dir"));
    let no_env = stdout
        .lines()
        .find(|l| l.starts_with("COPILOT_NO_ENV:"))
        .unwrap();
    assert!(!no_env.contains("--plugin-dir"));
}

#[tokio::test]
async fn mcp_dispatch_await_list_cancel_and_feedback_loop() {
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
        node_name: Some("mcp-dispatch-test".to_string()),
        runner_binary: None,
        sandbox_mode: true,
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();

    seed_session(&engine, "pane-worker", RuntimeKind::ClaudeCode);
    seed_session(&engine, "pane-boss", RuntimeKind::CopilotCli);
    let r_worker = TestRunner::start(&data_dir, "pane-worker").await;
    let r_boss = TestRunner::start(&data_dir, "pane-boss").await;
    r_worker.attach_to(&engine).await;
    r_boss.attach_to(&engine).await;

    // 1. tools/list exposes all 4 dispatch MCP tools.
    let (status, list_resp) = http_post_json(
        r_boss.addr,
        "/mcp",
        Some(&r_boss.token),
        None,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(status, 200);
    let names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "tmate_dispatch_pane",
        "tmate_await_dispatch",
        "tmate_list_dispatches",
        "tmate_cancel_dispatch",
    ] {
        assert!(names.contains(&expected), "missing MCP tool {expected}");
    }

    // 2. tmate_dispatch_pane creates a tracked Dispatch and returns dispatch_id + pane_id + addr.
    let (status, disp_resp) = http_post_json(
        r_boss.addr,
        "/mcp",
        Some(&r_boss.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "tmate_dispatch_pane",
                "arguments": {
                    "target": "pane-worker",
                    "prompt": "Audit dispatch reliability",
                    "mode": "context"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(disp_resp["result"]["isError"], false);
    let disp_json: serde_json::Value =
        serde_json::from_str(disp_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let dispatch_id = disp_json["dispatch_id"].as_str().unwrap().to_string();
    assert!(!dispatch_id.is_empty());
    assert_eq!(disp_json["pane_id"], "pane-worker");
    assert!(
        disp_json["addr"].as_str().unwrap().contains("/w1/t1/p1"),
        "expected hierarchical addr, got {:?}",
        disp_json["addr"]
    );

    // 3. tmate_list_dispatches { origin: "me" } returns the dispatch created by pane-boss.
    let (status, list_d_resp) = http_post_json(
        r_boss.addr,
        "/mcp",
        Some(&r_boss.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "tmate_list_dispatches",
                "arguments": { "origin": "me" }
            }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(list_d_resp["result"]["isError"], false);
    let list_d_text = list_d_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(list_d_text.contains(&dispatch_id));

    // 4. tmate_await_dispatch with timeout_s=1 returns timed_out=true while still non-terminal.
    let (status, timeout_resp) = http_post_json(
        r_boss.addr,
        "/mcp",
        Some(&r_boss.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "tmate_await_dispatch",
                "arguments": { "dispatch_id": dispatch_id, "timeout_s": 1 }
            }
        }),
    )
    .await;
    assert_eq!(status, 200);
    let timeout_json: serde_json::Value = serde_json::from_str(
        timeout_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(timeout_json["timed_out"], true);

    // 5. Event-driven tmate_await_dispatch wakes immediately when worker fires TurnStarted -> Stop.
    let boss_addr = r_boss.addr;
    let boss_token = r_boss.token.clone();
    let await_id = dispatch_id.clone();
    let await_task = tokio::spawn(async move {
        http_post_json(
            boss_addr,
            "/mcp",
            Some(&boss_token),
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "tmate_await_dispatch",
                    "arguments": { "dispatch_id": await_id, "timeout_s": 10 }
                }
            }),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    // Worker starts turn (consumes context -> Running) then finishes turn (Stop -> Done).
    let (status, hook_start) = http_post_json(
        r_worker.addr,
        "/hook?agent=claude",
        Some(&r_worker.token),
        None,
        &json!({ "hook_event_name": "UserPromptSubmit" }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        hook_start["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
            .contains("Audit dispatch reliability")
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (status, _) = http_post_json(
        r_worker.addr,
        "/hook?agent=claude",
        Some(&r_worker.token),
        None,
        &json!({ "hook_event_name": "Stop" }),
    )
    .await;
    assert_eq!(status, 200);

    let (status, done_resp) = tokio::time::timeout(Duration::from_secs(3), await_task)
        .await
        .expect("event-driven await_dispatch should wake promptly")
        .unwrap();
    assert_eq!(status, 200);
    let done_json: serde_json::Value =
        serde_json::from_str(done_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(done_json["timed_out"], false);
    assert_eq!(done_json["dispatches"][0]["status"], "done");

    // 6. Automatic result feedback context must be injected into pane-boss's next hook turn!
    let (status, boss_hook) = http_post_json(
        r_boss.addr,
        "/hook?agent=copilot",
        Some(&r_boss.token),
        None,
        &json!({ "hook_event_name": "userPromptSubmitted", "prompt": "check progress" }),
    )
    .await;
    assert_eq!(status, 200);
    let feedback_ctx = boss_hook["additionalContext"].as_str().unwrap_or("");
    assert!(
        feedback_ctx.contains(&dispatch_id) && feedback_ctx.contains("Done"),
        "expected automatic terminal dispatch feedback in boss pane, got: {feedback_ctx}"
    );

    // 7. Create a second dispatch and cancel it via tmate_cancel_dispatch.
    let (_, disp2_resp) = http_post_json(
        r_boss.addr,
        "/mcp",
        Some(&r_boss.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "tmate_dispatch_pane",
                "arguments": {
                    "target": "pane-worker",
                    "prompt": "Second task to cancel",
                    "mode": "context"
                }
            }
        }),
    )
    .await;
    let disp2_json: serde_json::Value =
        serde_json::from_str(disp2_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let d2_id = disp2_json["dispatch_id"].as_str().unwrap();

    let (status, cancel_resp) = http_post_json(
        r_boss.addr,
        "/mcp",
        Some(&r_boss.token),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "tmate_cancel_dispatch",
                "arguments": { "dispatch_id": d2_id }
            }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(cancel_resp["result"]["isError"], false);
    let cancel_json: serde_json::Value = serde_json::from_str(
        cancel_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cancel_json["ok"], true);
    assert_eq!(
        engine.store.get_dispatch(d2_id).unwrap().unwrap().status,
        tmate_domain::DispatchStatus::Cancelled
    );

    r_worker.shutdown();
    r_boss.shutdown();
}

/// Send one raw agent request and keep the connection, so the test decides how it ends.
async fn open_agent_request(addr: SocketAddr, path: &str, token: &str, body: &Value) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.expect("connect loopback");
    let body_bytes = serde_json::to_vec(body).unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body_bytes).await.unwrap();
    stream.flush().await.unwrap();
    stream
}

async fn pending_reports(engine: &TmatedEngine, pane_id: &str) -> usize {
    match engine
        .handle_request(env(ClientRequest::ListTeamReports {
            team_id: None,
            pane_id: Some(pane_id.to_string()),
            include_delivered: false,
        }))
        .await
    {
        ClientResponse::TeamReports(r) => r.len(),
        other => panic!("expected TeamReports, got {other:?}"),
    }
}

async fn post_report_to(engine: &TmatedEngine, team_id: &str, body: &str) {
    let resp = engine
        .handle_request(env(ClientRequest::SendTeamMessage {
            team_id: team_id.to_string(),
            body: body.to_string(),
            mentions: Vec::new(),
            author: Some(tmate_domain::TeamMessageAuthor::Member {
                server_id: "local".into(),
                pane_id: "pane-lead".into(),
                label: "lead".into(),
            }),
            reply_to_message_id: None,
            hop_depth: 1,
            intent: Some(tmate_domain::TeamPostIntent::Report),
            reply_to_dispatch_id: None,
        }))
        .await;
    assert!(
        matches!(resp, ClientResponse::TeamMessage(_)),
        "post report: {resp:?}"
    );
}

/// Real loopback TCP: an agent that abandons a hook or an inbox wait never consumes a report,
/// and a report arriving after the abandoned wait is immediately available to the next take.
#[tokio::test]
async fn abandoned_agent_connections_never_consume_team_reports() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: tmp.path().join("cfg"),
        ipc_endpoint: tmp.path().join("tmated.sock").to_string_lossy().to_string(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        sandbox_mode: true,
        node_name: Some("abandon-node".to_string()),
        runner_binary: None,
        repo_root_hint: None,
    })
    .await
    .unwrap();
    let lead = seed_session(&engine, "pane-lead", RuntimeKind::CopilotCli);
    let worker = seed_session(&engine, "pane-worker", RuntimeKind::CopilotCli);
    let members = [(&lead, "lead"), (&worker, "worker")]
        .into_iter()
        .map(|(p, alias)| tmate_domain::TeamMember {
            server_id: "local".into(),
            workspace_id: p.workspace_id.clone(),
            pane_id: Some(p.id.clone()),
            alias: alias.into(),
            ..Default::default()
        })
        .collect();
    let team_id = match engine
        .handle_request(env(ClientRequest::CreateTeam {
            name: "abandon".into(),
            description: String::new(),
            members,
        }))
        .await
    {
        ClientResponse::Team(t) => t.id,
        other => panic!("expected Team, got {other:?}"),
    };
    let runner = TestRunner::start(&data_dir, "pane-worker").await;
    runner.attach_to(&engine).await;
    let inbox_call = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": { "name": "tmate_team_inbox", "arguments": { "wait_s": 15 } }
    });

    // 1. MCP inbox wait reset by the agent before any report exists; the report that arrives
    //    afterwards is neither reserved nor consumed by the dead wait.
    let agent = open_agent_request(runner.addr, "/mcp", &runner.token, &inbox_call).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    agent.set_zero_linger().unwrap();
    drop(agent);
    tokio::time::sleep(Duration::from_millis(200)).await;
    post_report_to(&engine, &team_id, "@worker 等待被放弃后才到达").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pending_reports(&engine, "pane-worker").await, 1);
    // Not reserved by the abandoned wait: an immediate take gets it.
    let taken = match engine
        .handle_request(env(ClientRequest::TakeTeamReports {
            pane_id: "pane-worker".into(),
            wait_ms: None,
        }))
        .await
    {
        ClientResponse::TeamReports(r) => r.len(),
        other => panic!("expected TeamReports, got {other:?}"),
    };
    assert_eq!(taken, 1, "an abandoned inbox wait must release at once");

    // 2. Hook: the agent resets the connection right after sending a prompt hook while a
    //    report is pending; the report is never counted as delivered.
    post_report_to(&engine, &team_id, "@worker 钩子连接被重置").await;
    let agent = open_agent_request(
        runner.addr,
        "/hook?agent=copilot",
        &runner.token,
        &json!({ "hookEventName": "userPromptSubmitted", "prompt": "next" }),
    )
    .await;
    agent.set_zero_linger().unwrap();
    drop(agent);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        pending_reports(&engine, "pane-worker").await,
        1,
        "a reset hook connection must leave the report unread"
    );

    // 3. A healthy hook then delivers it exactly once.
    let (status, body) = http_post_json(
        runner.addr,
        "/hook?agent=copilot",
        Some(&runner.token),
        None,
        &json!({ "hookEventName": "userPromptSubmitted", "prompt": "next" }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.to_string().contains("钩子连接被重置"),
        "healthy hook gets the report: {body}"
    );
    for _ in 0..40 {
        if pending_reports(&engine, "pane-worker").await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(pending_reports(&engine, "pane-worker").await, 0);

    // 4. Bridge loss while an inbox wait is in flight: the wait stops with the bridge, so a
    //    report posted afterwards is not reserved for an agent that can no longer get it.
    let agent = open_agent_request(runner.addr, "/mcp", &runner.token, &inbox_call).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    engine.shutdown_runner_bridges();
    tokio::time::sleep(Duration::from_millis(300)).await;
    post_report_to(&engine, &team_id, "@worker 桥断开后到达").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let taken = match engine
        .handle_request(env(ClientRequest::TakeTeamReports {
            pane_id: "pane-worker".into(),
            wait_ms: None,
        }))
        .await
    {
        ClientResponse::TeamReports(r) => r.len(),
        other => panic!("expected TeamReports, got {other:?}"),
    };
    assert_eq!(taken, 1, "a dead bridge's wait must not hold the report");
    drop(agent);
    runner.shutdown();
}

/// Real loopback TCP: `close_when_done` closes a child only after the `tmate_await_children`
/// response carrying its result reached the parent agent. A parent that resets the connection
/// before the answer leaves the child open and the result unseen, so the next `any` returns it
/// again; that delivered answer closes the child and marks the result seen.
#[tokio::test]
async fn await_children_closes_close_when_done_child_only_after_response_delivery() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: tmp.path().join("cfg"),
        ipc_endpoint: tmp.path().join("tmated.sock").to_string_lossy().to_string(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        sandbox_mode: true,
        node_name: Some("close-node".to_string()),
        runner_binary: None,
        repo_root_hint: None,
    })
    .await
    .unwrap();
    seed_session(&engine, "pane-parent", RuntimeKind::CopilotCli);
    let child = PaneRecord {
        spawn: Some(Box::new(tmate_domain::PaneSpawn {
            parent_pane_id: "pane-parent".into(),
            parent_node_id: engine.node_id.clone(),
            launch_dispatch_id: Some("dsp-launch".into()),
            task_title: "task".into(),
            close_when_done: true,
            depth: 1,
            ..Default::default()
        })),
        pane_num: 2,
        ..seed_session(&engine, "pane-child", RuntimeKind::CopilotCli)
    };
    engine.store.upsert_pane(&child).unwrap();
    let mut launch = tmate_domain::Dispatch {
        id: "dsp-launch".into(),
        origin: tmate_domain::DispatchOrigin::Mcp {
            caller_pane_id: "pane-parent".into(),
        },
        resolved_pane_id: "pane-child".into(),
        resolved_server_id: "local".into(),
        payload: "task".into(),
        status: tmate_domain::DispatchStatus::Running,
        ..Default::default()
    };
    engine.store.upsert_dispatch(&launch, Some("task")).unwrap();
    let child_live = || {
        engine
            .store
            .get_pane("pane-child")
            .unwrap()
            .is_some_and(|pane| pane.status.is_live())
    };

    let runner = TestRunner::start(&data_dir, "pane-parent").await;
    runner.attach_to(&engine).await;
    let await_call = |mode: &str, timeout_s: u64| {
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "tmate_await_children",
                "arguments": { "mode": mode, "timeout_s": timeout_s }
            }
        })
    };

    // 1. The parent resets its connection while waiting; the child then finishes. The answer
    //    is built but never reaches the parent, so the child must stay open.
    let agent =
        open_agent_request(runner.addr, "/mcp", &runner.token, &await_call("any", 20)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    agent.set_zero_linger().unwrap();
    drop(agent);
    tokio::time::sleep(Duration::from_millis(200)).await;
    launch.status = tmate_domain::DispatchStatus::Done;
    launch.output_excerpt = "RESULT".into();
    engine.store.upsert_dispatch(&launch, None).unwrap();
    // Any child status change wakes the waiter.
    engine.process_agent_hook_event(&tmate_protocol::AgentHookEvent {
        pane_id: "pane-child".into(),
        agent_kind: "copilot".into(),
        kind: Some(tmate_protocol::AgentHookEventKind::TurnStarted),
        ..Default::default()
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        child_live(),
        "an undelivered await_children answer must not close the child"
    );

    // 2. The lost answer was not marked seen: `any` again returns the same result, and that
    //    delivered answer closes the child.
    let (status, body) = http_post_json(
        runner.addr,
        "/mcp",
        Some(&runner.token),
        None,
        &await_call("any", 3),
    )
    .await;
    assert_eq!(status, 200);
    let text = body.to_string();
    assert!(
        text.contains("RESULT") && text.contains(r#"\"timed_out\": false"#),
        "the undelivered result is returned again: {body}"
    );
    let mut closed = false;
    for _ in 0..60 {
        if !child_live() {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        closed,
        "a delivered answer closes the close_when_done child"
    );

    // 3. Once delivered, the same completion is not returned again.
    let (status, body) = http_post_json(
        runner.addr,
        "/mcp",
        Some(&runner.token),
        None,
        &await_call("any", 1),
    )
    .await;
    assert_eq!(status, 200);
    let text = body.to_string();
    assert!(
        !text.contains("RESULT") && text.contains(r#"\"children\": []"#),
        "a delivered and retired close_when_done child is not returned again: {body}"
    );
    runner.shutdown();
}
