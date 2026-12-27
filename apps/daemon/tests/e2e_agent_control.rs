//! End-to-end tests for Layer 1 (`POST /agent-hook`) and Layer 2 (`POST /mcp`)
//! loopback Agent Control Plane inside `tmated`.

use serde_json::{Value, json};
use std::net::SocketAddr;
use tempfile::tempdir;
use tmate_domain::{RuntimeKind, SessionRecord, SessionStatus, new_id};
use tmate_protocol::{ClientEnvelope, ClientRequest, ClientResponse, PROTOCOL_VERSION};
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

fn seed_session(engine: &TmatedEngine, id: &str, runtime: RuntimeKind) -> SessionRecord {
    let sess = SessionRecord {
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
        status: SessionStatus::Starting,
        ..Default::default()
    };
    engine.store.upsert_session(&sess).unwrap();
    sess
}

#[tokio::test]
async fn layer1_hooks_auth_status_context_and_turn_completion() {
    let tmp = tempdir().unwrap();
    let cfg = DaemonConfig {
        data_dir: tmp.path().join("data"),
        config_dir: tmp.path().join("cfg"),
        ipc_endpoint: tmp.path().join("tmated.sock").to_string_lossy().to_string(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        sandbox_mode: true,
        node_name: Some("test-node".to_string()),
        runner_binary: None,
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let ctrl = engine
        .agent_control_server
        .get()
        .expect("agent control server should be running")
        .clone();

    seed_session(&engine, "sess-copilot", RuntimeKind::CopilotCli);
    seed_session(&engine, "sess-gemini", RuntimeKind::GeminiCli);

    // 1. Missing or wrong bearer token must be rejected with 401.
    let (status, _) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-copilot&agent=copilot",
        None,
        None,
        &json!({ "hookEventName": "userPromptSubmitted" }),
    )
    .await;
    assert_eq!(status, 401);

    let (status, _) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-copilot&agent=copilot",
        Some("wrong-token"),
        None,
        &json!({ "hookEventName": "userPromptSubmitted" }),
    )
    .await;
    assert_eq!(status, 401);

    // 2. Enqueue invisible additionalContext via IPC and verify Copilot receives & drains it once.
    let resp = engine
        .handle_request(env(ClientRequest::EnqueueSessionContext {
            session_id: "sess-copilot".to_string(),
            context: "Peer bmg-dev finished cargo test".to_string(),
            source: Some("team".to_string()),
        }))
        .await;
    assert!(matches!(resp, ClientResponse::Ok { .. }));

    let (status, body) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-copilot&agent=copilot",
        Some(&ctrl.token),
        None,
        &json!({ "hookEventName": "userPromptSubmitted", "prompt": "deploy" }),
    )
    .await;
    assert_eq!(status, 200);
    let ctx_str = body["additionalContext"].as_str().unwrap_or("");
    assert!(ctx_str.contains("[Teammate Context]"));
    assert!(ctx_str.contains("Peer bmg-dev finished cargo test"));

    let s = engine.store.get_session("sess-copilot").unwrap().unwrap();
    assert_eq!(s.status, SessionStatus::Running);
    assert_eq!(s.detected_agent.as_deref(), Some("Copilot"));

    // Second TurnStarted has no leftover context.
    let (status, body2) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-copilot&agent=copilot",
        Some(&ctrl.token),
        None,
        &json!({ "hookEventName": "userPromptSubmitted" }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(body2.get("additionalContext").is_none());

    // 3. ToolStarted -> ApprovalRequested -> TurnCompleted transitions + unread_completed.
    let (status, _) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-copilot&agent=copilot",
        Some(&ctrl.token),
        None,
        &json!({ "hookEventName": "preToolUse", "toolName": "powershell" }),
    )
    .await;
    assert_eq!(status, 200);
    let s = engine.store.get_session("sess-copilot").unwrap().unwrap();
    assert_eq!(s.active_tool.as_deref(), Some("powershell"));

    let (status, _) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-copilot&agent=copilot",
        Some(&ctrl.token),
        None,
        &json!({ "hook_event_name": "PermissionRequest", "tool_name": "powershell" }),
    )
    .await;
    assert_eq!(status, 200);
    let s = engine.store.get_session("sess-copilot").unwrap().unwrap();
    assert_eq!(s.status, SessionStatus::NeedsApproval);

    let (status, _) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-copilot&agent=copilot",
        Some(&ctrl.token),
        None,
        &json!({ "hookEventName": "agentStop", "stop_reason": "end_turn" }),
    )
    .await;
    assert_eq!(status, 200);
    let s = engine.store.get_session("sess-copilot").unwrap().unwrap();
    assert_eq!(s.status, SessionStatus::Idle);
    assert_eq!(s.active_tool, None);
    assert!(s.unread_completed);

    // MarkSessionRead clears unread_completed.
    let _ = engine
        .handle_request(env(ClientRequest::MarkSessionRead {
            session_id: "sess-copilot".to_string(),
        }))
        .await;
    let s = engine.store.get_session("sess-copilot").unwrap().unwrap();
    assert!(!s.unread_completed);

    // 4. Gemini invariant: SessionStart must NOT drain context, BeforeAgent MUST drain it.
    let _ = engine
        .handle_request(env(ClientRequest::EnqueueSessionContext {
            session_id: "sess-gemini".to_string(),
            context: "Keep changes scoped to crates/domain".to_string(),
            source: None,
        }))
        .await;

    let (status, g_start) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-gemini&agent=gemini",
        Some(&ctrl.token),
        None,
        &json!({ "hook_event_name": "SessionStart" }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(g_start.get("hookSpecificOutput").is_none());

    let (status, g_before) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-gemini&agent=gemini",
        Some(&ctrl.token),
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

    ctrl.shutdown();
}

#[tokio::test]
async fn layer2_mcp_jsonrpc_lists_panes_dispatches_context_and_posts_team() {
    let tmp = tempdir().unwrap();
    let cfg = DaemonConfig {
        data_dir: tmp.path().join("data"),
        config_dir: tmp.path().join("cfg"),
        ipc_endpoint: tmp.path().join("tmated.sock").to_string_lossy().to_string(),
        mesh_listen_addr: "127.0.0.1:0".to_string(),
        sandbox_mode: true,
        node_name: Some("mcp-node".to_string()),
        runner_binary: None,
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let ctrl = engine
        .agent_control_server
        .get()
        .expect("agent control server should be running")
        .clone();

    seed_session(&engine, "sess-claude", RuntimeKind::ClaudeCode);

    // 1. initialize
    let (status, init_resp) = http_post_json(
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
        None,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "teammate-mcp");

    // 2. notifications/initialized -> 202 Accepted
    let (status, _) = http_post_json(
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
        None,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    assert_eq!(status, 202);

    // 3. tools/list -> all 4 tools present
    let (status, list_resp) = http_post_json(
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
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
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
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
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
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
    assert!(panes_text.contains("sess-claude"));

    // 5. tools/call -> tmate_dispatch_pane (context mode) + verify via /agent-hook!
    let (status, disp_resp) = http_post_json(
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
        Some(("X-Tmate-Session-Id", "sess-caller")),
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "tmate_dispatch_pane",
                "arguments": {
                    "target": "local/w1/t1/p1",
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
        ctrl.addr,
        "/agent-hook?session=sess-claude&agent=claude",
        Some(&ctrl.token),
        None,
        &json!({ "hook_event_name": "UserPromptSubmit" }),
    )
    .await;
    assert_eq!(status, 200);
    let injected = hook_resp["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or("");
    assert!(injected.contains("Please review crates/protocol/src/lib.rs"));
    assert!(injected.contains("mcp:sess-caller"));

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
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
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
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
        None,
        &json!({ "jsonrpc": "2.0", "id": 6, "method": "nonexistent/method" }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(err_resp["error"]["code"], -32601);

    ctrl.shutdown();
}

#[tokio::test]
async fn layer1_dynamic_scenario_bootstrap_and_lazy_mesh_topology() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = DaemonConfig {
        data_dir: dir.path().join("data"),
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
    let ctrl = engine
        .agent_control_server
        .get()
        .expect("agent control server should be running")
        .clone();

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
        .upsert_session(&SessionRecord {
            id: "sess-evolve".to_string(),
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
            status: SessionStatus::Running,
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

    // 1. First turn: receives interop + Self-Evolve guardrails + HANDOFF.md
    let (status, first) = http_post_json(
        ctrl.addr,
        "/agent-hook?session=sess-evolve&agent=copilot",
        Some(&ctrl.token),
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
        ctrl.addr,
        "/agent-hook?session=sess-evolve&agent=copilot",
        Some(&ctrl.token),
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
        ctrl.addr,
        "/agent-hook?session=sess-evolve&agent=copilot",
        Some(&ctrl.token),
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
        .upsert_session(&SessionRecord {
            id: "sess-silent".to_string(),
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
            status: SessionStatus::Running,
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
        ctrl.addr,
        "/agent-hook?session=sess-evolve&agent=copilot",
        Some(&ctrl.token),
        None,
        &json!({
            "hook_event_name": "userPromptSubmitted",
            "prompt": "TOP_SECRET_API_KEY_12345"
        }),
    )
    .await;
    let _ = http_post_json(
        ctrl.addr,
        "/mcp",
        Some(&ctrl.token),
        Some(("X-Tmate-Session-Id", "sess-evolve")),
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
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-evolve")
        .expect("sess-evolve should be in diagnostics");
    assert_eq!(
        connected.state,
        tmate_protocol::SessionHookHealthState::Connected
    );
    assert_eq!(connected.mcp_call_count, 1);

    let silent = snap
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-silent")
        .expect("sess-silent should be in diagnostics");
    assert_eq!(
        silent.state,
        tmate_protocol::SessionHookHealthState::SilentWarning
    );

    // Privacy invariant: serialized diagnostics must NEVER contain prompt text or tool arguments.
    let serialized = serde_json::to_string(&snap).unwrap();
    assert!(!serialized.contains("TOP_SECRET_API_KEY_12345"));
    assert!(!serialized.contains("NEVER_LOG_THIS_999"));
    assert!(serialized.contains("tmate_list_servers"));

    ctrl.shutdown();
}
