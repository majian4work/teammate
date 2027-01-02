//! Read-only Team MCP tools (`tmate_team_list`, `tmate_team_messages`). Posting and the report
//! inbox stay in `agent_control`; these only read what the Desktop Team Chat already shows.

use serde_json::{Value, json};
use tmate_domain::{Team, TeamMessage, TeamMessageAuthor};

use crate::*;

pub(crate) const TEAM_MCP_TOOLS: [&str; 2] = ["tmate_team_list", "tmate_team_messages"];

const DEFAULT_MESSAGES: u64 = 20;
const MAX_MESSAGES: u64 = 100;

pub(crate) fn team_mcp_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "tmate_team_list",
            "description": "List Teams with their members: alias, role, pane_id, live address and pane status. The member bound to your own pane is marked you=true. Addresses are reused after close: keep pane_id for later references.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "tmate_team_messages",
            "description": "Read recent Team Chat messages of a Team, oldest first. Returns next_before_ms when older messages may exist; pass it back as before_ms for the previous page.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "team_id": { "type": "string", "description": "Team ID (team-...)." },
                    "limit": { "type": "integer", "description": "Messages to return (default 20, 1-100)." },
                    "before_ms": { "type": "integer", "description": "Only messages created before this Unix time in milliseconds (paging cursor)." }
                },
                "required": ["team_id"]
            }
        }),
    ]
}

fn team_row(engine: &TmatedEngine, team: &Team, caller: Option<&str>) -> Value {
    let members: Vec<Value> = team
        .members
        .iter()
        .map(|m| {
            let mut row = json!({
                "alias": m.alias,
                "server_id": m.server_id,
                "workspace_id": m.workspace_id,
            });
            let obj = row.as_object_mut().expect("object");
            if !m.role_label.is_empty() {
                obj.insert("role".into(), json!(m.role_label));
            }
            if let Some(pane_id) = m.pane_id.as_deref().filter(|p| !p.is_empty()) {
                obj.insert("pane_id".into(), json!(pane_id));
                if let Some(pane) = engine.store.get_pane(pane_id).ok().flatten() {
                    obj.insert("addr".into(), json!(pane.addr().to_string()));
                    obj.insert("status".into(), json!(pane.status));
                }
                if caller == Some(pane_id) {
                    obj.insert("you".into(), json!(true));
                }
            }
            row
        })
        .collect();
    let mut row = json!({
        "team_id": team.id,
        "name": team.name,
        "members": members,
    });
    if !team.description.is_empty() {
        row["description"] = json!(team.description);
    }
    row
}

fn message_row(msg: &TeamMessage) -> Value {
    let mut row = json!({
        "id": msg.id,
        "body": msg.body,
        "created_at_ms": msg.created_at_ms,
    });
    let obj = row.as_object_mut().expect("object");
    match &msg.author {
        TeamMessageAuthor::User => {
            obj.insert("author".into(), json!("user"));
        }
        TeamMessageAuthor::System => {
            obj.insert("author".into(), json!("system"));
        }
        TeamMessageAuthor::Member { pane_id, label, .. } => {
            let label = if label.is_empty() { "agent" } else { label };
            obj.insert("author".into(), json!(label));
            obj.insert("author_pane_id".into(), json!(pane_id));
        }
    }
    if let Some(intent) = msg.intent {
        obj.insert("intent".into(), json!(intent));
    }
    for (key, value) in [
        ("reply_to_message_id", msg.reply_to_message_id.as_ref()),
        ("reply_to_dispatch_id", msg.reply_to_dispatch_id.as_ref()),
    ] {
        if let Some(v) = value {
            obj.insert(key.into(), json!(v));
        }
    }
    if !msg.dispatches.is_empty() {
        let dispatches: Vec<Value> = msg
            .dispatches
            .iter()
            .map(|d| {
                json!({
                    "dispatch_id": d.id,
                    "pane_id": d.resolved_pane_id,
                    "addr": d.resolved_addr,
                    "status": d.status,
                })
            })
            .collect();
        obj.insert("dispatches".into(), json!(dispatches));
    }
    row
}

/// Execute a `tmate_team_*` read tool; `None` when `tool_name` is not one of them.
pub(crate) fn execute_team_mcp_tool(
    engine: &TmatedEngine,
    tool_name: &str,
    args: &Value,
    caller_pane: Option<&str>,
) -> Option<(String, bool)> {
    if !TEAM_MCP_TOOLS.contains(&tool_name) {
        return None;
    }
    let pretty = |v: Value| serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".into());
    Some(match tool_name {
        "tmate_team_list" => match engine.handle_list_teams() {
            ClientResponse::Teams(teams) => {
                let caller = caller_pane.filter(|p| !p.is_empty());
                let rows: Vec<Value> = teams.iter().map(|t| team_row(engine, t, caller)).collect();
                (pretty(json!({ "teams": rows })), false)
            }
            ClientResponse::Error { message, .. } => (message, true),
            _ => ("unexpected response listing teams".to_string(), true),
        },
        "tmate_team_messages" => {
            let Some(team_id) = args
                .get("team_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Some(("missing required argument 'team_id'".to_string(), true));
            };
            let limit = match args.get("limit") {
                None | Some(Value::Null) => DEFAULT_MESSAGES,
                Some(v) => match v.as_u64().filter(|n| (1..=MAX_MESSAGES).contains(n)) {
                    Some(n) => n,
                    None => {
                        return Some((
                            format!("invalid limit {v} (integer 1-{MAX_MESSAGES})"),
                            true,
                        ));
                    }
                },
            };
            let before_ms = match args.get("before_ms") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_i64().filter(|n| *n > 0) {
                    Some(n) => Some(n),
                    None => {
                        return Some((
                            format!("invalid before_ms {v} (positive Unix time in milliseconds)"),
                            true,
                        ));
                    }
                },
            };
            if engine.store.get_team(team_id).ok().flatten().is_none() {
                return Some((format!("team '{team_id}' not found"), true));
            }
            match engine.handle_list_team_messages(
                team_id.to_string(),
                Some(limit as usize),
                before_ms,
            ) {
                ClientResponse::TeamMessages(msgs) => {
                    // Storage already returns the newest page in chronological order.
                    let mut out = json!({
                        "team_id": team_id,
                        "messages": msgs.iter().map(message_row).collect::<Vec<_>>(),
                    });
                    if msgs.len() as u64 == limit
                        && let Some(oldest) = msgs.first()
                    {
                        out["next_before_ms"] = json!(oldest.created_at_ms);
                    }
                    (pretty(out), false)
                }
                ClientResponse::Error { message, .. } => (message, true),
                _ => (
                    "unexpected response reading team messages".to_string(),
                    true,
                ),
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonConfig;
    use tmate_domain::{PaneRecord, PaneStatus, TeamMember, TeamPostIntent};

    async fn test_engine() -> (tempfile::TempDir, std::sync::Arc<TmatedEngine>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("team-mcp-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        (dir, engine)
    }

    fn seed_team(engine: &TmatedEngine) {
        engine
            .persist_local_pane(&PaneRecord {
                id: "pane-win".into(),
                workspace_id: "ws-win".into(),
                server_id: "local".into(),
                workspace_num: 2,
                tab_num: 3,
                pane_num: 1,
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_team(&Team {
                id: "team-dev".into(),
                name: "dev".into(),
                members: vec![
                    TeamMember {
                        id: "tm-win".into(),
                        server_id: "local".into(),
                        workspace_id: "ws-win".into(),
                        pane_id: Some("pane-win".into()),
                        alias: "dev-win".into(),
                        role_label: "Coder".into(),
                        ..Default::default()
                    },
                    TeamMember {
                        id: "tm-lead".into(),
                        server_id: "local".into(),
                        workspace_id: "ws-lead".into(),
                        alias: "lead".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })
            .unwrap();
    }

    fn seed_messages(engine: &TmatedEngine, n: i64) {
        for i in 1..=n {
            engine
                .store
                .upsert_team_message(&TeamMessage {
                    id: format!("tmsg-{i:03}"),
                    team_id: "team-dev".into(),
                    author: if i % 2 == 0 {
                        TeamMessageAuthor::User
                    } else {
                        TeamMessageAuthor::Member {
                            server_id: "local".into(),
                            pane_id: "pane-win".into(),
                            label: "dev-win".into(),
                        }
                    },
                    body: format!("message {i}"),
                    created_at_ms: 1_000 * i,
                    intent: Some(TeamPostIntent::Report),
                    ..Default::default()
                })
                .unwrap();
        }
    }

    fn call(engine: &TmatedEngine, tool: &str, args: Value, caller: Option<&str>) -> Value {
        let (text, is_error) = execute_team_mcp_tool(engine, tool, &args, caller).expect("tool");
        assert!(!is_error, "{tool} failed: {text}");
        serde_json::from_str(&text).unwrap()
    }

    fn call_err(engine: &TmatedEngine, tool: &str, args: Value) -> String {
        let (text, is_error) = execute_team_mcp_tool(engine, tool, &args, None).expect("tool");
        assert!(is_error, "{tool} unexpectedly succeeded: {text}");
        text
    }

    fn bodies(out: &Value) -> Vec<String> {
        out["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["body"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn team_list_resolves_member_addresses_and_marks_the_caller() {
        let (_dir, engine) = test_engine().await;
        seed_team(&engine);
        assert!(execute_team_mcp_tool(&engine, "tmate_team_post", &json!({}), None).is_none());
        let out = call(&engine, "tmate_team_list", json!({}), Some("pane-win"));
        let team = &out["teams"][0];
        assert_eq!(team["team_id"], "team-dev");
        let win = &team["members"][0];
        assert_eq!(win["alias"], "dev-win");
        assert_eq!(win["role"], "Coder");
        assert_eq!(win["pane_id"], "pane-win");
        assert_eq!(win["addr"], "local/w2/t3/p1");
        assert_eq!(win["you"], true);
        let lead = &team["members"][1];
        assert_eq!(lead["alias"], "lead");
        assert!(lead.get("pane_id").is_none() && lead.get("addr").is_none());
        assert!(lead.get("you").is_none());

        let other = call(&engine, "tmate_team_list", json!({}), Some("pane-other"));
        assert!(other["teams"][0]["members"][0].get("you").is_none());
    }

    #[tokio::test]
    async fn team_messages_page_oldest_first_with_a_cursor() {
        let (_dir, engine) = test_engine().await;
        seed_team(&engine);
        seed_messages(&engine, 25);

        let page = call(
            &engine,
            "tmate_team_messages",
            json!({ "team_id": "team-dev" }),
            None,
        );
        let got = bodies(&page);
        assert_eq!(got.len(), 20, "default limit is 20");
        assert_eq!(got.first().unwrap(), "message 6");
        assert_eq!(got.last().unwrap(), "message 25");
        assert_eq!(page["next_before_ms"], 6_000);
        let first = &page["messages"][0];
        assert_eq!(first["author"], "user");
        assert_eq!(first["intent"], "report");
        assert_eq!(page["messages"][1]["author"], "dev-win");
        assert_eq!(page["messages"][1]["author_pane_id"], "pane-win");

        let older = call(
            &engine,
            "tmate_team_messages",
            json!({ "team_id": "team-dev", "before_ms": 6_000, "limit": 100 }),
            None,
        );
        assert_eq!(
            bodies(&older),
            (1..=5).map(|i| format!("message {i}")).collect::<Vec<_>>()
        );
        assert!(older.get("next_before_ms").is_none(), "last page");

        let small = call(
            &engine,
            "tmate_team_messages",
            json!({ "team_id": "team-dev", "limit": 1 }),
            None,
        );
        assert_eq!(bodies(&small), vec!["message 25"]);
    }

    #[tokio::test]
    async fn team_messages_reject_bad_arguments_and_unknown_teams() {
        let (_dir, engine) = test_engine().await;
        seed_team(&engine);
        assert!(call_err(&engine, "tmate_team_messages", json!({})).contains("team_id"));
        assert!(
            call_err(&engine, "tmate_team_messages", json!({ "team_id": "  " }))
                .contains("team_id")
        );
        for limit in [json!(0), json!(101), json!(-1), json!("5"), json!(2.5)] {
            let err = call_err(
                &engine,
                "tmate_team_messages",
                json!({ "team_id": "team-dev", "limit": limit }),
            );
            assert!(err.contains("invalid limit"), "{limit}: {err}");
        }
        for before in [json!(0), json!(-5), json!("now")] {
            let err = call_err(
                &engine,
                "tmate_team_messages",
                json!({ "team_id": "team-dev", "before_ms": before }),
            );
            assert!(err.contains("invalid before_ms"), "{before}: {err}");
        }
        let err = call_err(
            &engine,
            "tmate_team_messages",
            json!({ "team_id": "team-missing" }),
        );
        assert!(err.contains("team 'team-missing' not found"), "{err}");
    }
}
