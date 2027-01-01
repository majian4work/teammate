//! Golden JSON snapshot & default-field compatibility tests for L1/L3 workspace file watch
//! and invalidation wire variants (FU54).

use std::path::PathBuf;

use serde::{Serialize, de::DeserializeOwned};
use tmate_domain::{
    Dispatch, DispatchMode, DispatchOrigin, DispatchStatus, MentionTarget, PaneRecord, PaneSpawn,
    PaneStatus, RuntimeKind, TeamMessage, TeamMessageAuthor, TeamPostIntent, TeamReportDelivery,
    WorkspaceRecord,
};
use tmate_protocol::{ClientRequest, ClientResponse, MeshFrame, PaneSpawnRequest};

fn snapshots_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("snapshots")
        .join("l1_l3")
}

fn assert_golden<T>(name: &str, value: &T)
where
    T: Serialize + DeserializeOwned,
{
    let path = snapshots_dir().join(format!("{name}.json"));
    let actual = serde_json::to_string_pretty(value)
        .expect("serialize golden")
        .replace("\r\n", "\n");
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing golden snapshot {}: {e}", path.display()))
        .replace("\r\n", "\n");
    assert_eq!(
        actual.trim(),
        expected.trim(),
        "golden snapshot mismatch for {name}"
    );
    let _roundtrip: T =
        serde_json::from_str(&expected).unwrap_or_else(|e| panic!("parse {name} failed: {e}"));
}

#[test]
fn l1_and_l3_workspace_file_watch_golden_snapshots_match() {
    assert_golden(
        "l1_watch_workspace_files",
        &ClientRequest::WatchWorkspaceFiles {
            workspace_id: "ws-alpha".into(),
            working_dir: "/tmp/demo".into(),
            server_id: Some("local".into()),
            rel_dir: "src/components".into(),
            viewer_id: "viewer-1".into(),
            viewer_node_id: Some("node-viewer".into()),
            lease_secs: Some(60),
        },
    );

    assert_golden(
        "l1_unwatch_workspace_files",
        &ClientRequest::UnwatchWorkspaceFiles {
            workspace_id: "ws-alpha".into(),
            server_id: Some("local".into()),
            rel_dir: "src/components".into(),
            viewer_id: "viewer-1".into(),
            viewer_node_id: Some("node-viewer".into()),
        },
    );

    assert_golden(
        "l3_mesh_workspace_files_changed",
        &MeshFrame::WorkspaceFilesChanged {
            workspace_id: "ws-alpha".into(),
            rel_dir: "src/components".into(),
        },
    );
}

#[test]
fn l1_and_l3_workspace_file_watch_minimal_defaults_deserialize() {
    let req: ClientRequest =
        serde_json::from_str(r#"{"type":"watch_workspace_files","workspace_id":"ws-1"}"#)
            .expect("minimal WatchWorkspaceFiles should deserialize with defaults");
    match req {
        ClientRequest::WatchWorkspaceFiles {
            workspace_id,
            working_dir,
            server_id,
            rel_dir,
            viewer_id,
            viewer_node_id,
            lease_secs,
        } => {
            assert_eq!(workspace_id, "ws-1");
            assert!(working_dir.is_empty());
            assert!(server_id.is_none());
            assert!(rel_dir.is_empty());
            assert!(viewer_id.is_empty());
            assert!(viewer_node_id.is_none());
            assert!(lease_secs.is_none());
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let unwatch: ClientRequest = serde_json::from_str(r#"{"type":"unwatch_workspace_files"}"#)
        .expect("minimal UnwatchWorkspaceFiles should deserialize with defaults");
    assert!(matches!(
        unwatch,
        ClientRequest::UnwatchWorkspaceFiles { .. }
    ));

    let frame: MeshFrame = serde_json::from_str(r#"{"type":"workspace_files_changed"}"#)
        .expect("minimal WorkspaceFilesChanged should deserialize with defaults");
    assert!(matches!(
        frame,
        MeshFrame::WorkspaceFilesChanged {
            workspace_id,
            rel_dir
        } if workspace_id.is_empty() && rel_dir.is_empty()
    ));
}

#[test]
fn l1_and_l3_dispatch_golden_snapshots_match() {
    assert_golden(
        "l1_create_dispatch",
        &ClientRequest::CreateDispatch {
            target_pane_id: "pane-target".into(),
            payload: "run cargo test".into(),
            mode: DispatchMode::Pty,
            origin: DispatchOrigin::Mcp {
                caller_pane_id: "pane-caller".into(),
            },
            deadline_s: Some(300),
            parent_dispatch_id: Some("dsp-parent".into()),
            dispatch_id: None,
        },
    );

    assert_golden(
        "l1_await_dispatch",
        &ClientRequest::AwaitDispatch {
            dispatch_ids: vec!["dsp-1".into(), "dsp-2".into()],
            timeout_s: Some(120),
        },
    );

    assert_golden(
        "l1_list_dispatches",
        &ClientRequest::ListDispatches {
            origin_pane_id: Some("pane-caller".into()),
            status: Some(DispatchStatus::Running),
            dispatch_ids: Vec::new(),
        },
    );

    assert_golden(
        "l1_cancel_dispatch",
        &ClientRequest::CancelDispatch {
            dispatch_id: "dsp-1".into(),
            interrupt_and_send: false,
        },
    );

    assert_golden(
        "l3_mesh_dispatch_updated",
        &MeshFrame::DispatchUpdated {
            dispatch: Box::new(Dispatch {
                id: "dsp-1".into(),
                message_id: "tmsg-1".into(),
                origin: DispatchOrigin::TeamMessage {
                    team_id: "team-1".into(),
                    message_id: "tmsg-1".into(),
                },
                mode: DispatchMode::Pty,
                target: MentionTarget::Pane {
                    server_id: "node-owner".into(),
                    pane_id: "pane-target".into(),
                    label: "bmg-dev/w1/t1/p1".into(),
                },
                resolved_pane_id: "pane-target".into(),
                resolved_server_id: "node-owner".into(),
                resolved_addr: "bmg-dev/w1/t1/p1".into(),
                payload: "run cargo test".into(),
                status: DispatchStatus::Running,
                output_excerpt: String::new(),
                started_at_ms: 1_700_000_000_000,
                sent_at_ms: Some(1_700_000_000_100),
                acked_at_ms: Some(1_700_000_000_500),
                last_activity_ms: Some(1_700_000_001_000),
                finished_at_ms: None,
                deadline_s: Some(300),
                parent_dispatch_id: None,
                error_code: None,
                error_message: None,
                exit_code: None,
                no_completion_signal: false,
                extra: Default::default(),
                blocked_reason: None,
            }),
        },
    );
}

#[test]
fn l1_and_l3_dispatch_minimal_defaults_deserialize() {
    let req: ClientRequest = serde_json::from_str(
        r#"{"type":"create_dispatch","target_pane_id":"pane-1","payload":"hi"}"#,
    )
    .expect("minimal CreateDispatch should deserialize with defaults");
    match req {
        ClientRequest::CreateDispatch {
            target_pane_id,
            payload,
            mode,
            origin,
            deadline_s,
            parent_dispatch_id,
            dispatch_id,
        } => {
            assert_eq!(target_pane_id, "pane-1");
            assert_eq!(payload, "hi");
            assert_eq!(mode, DispatchMode::Pty);
            assert_eq!(origin, DispatchOrigin::Cli);
            assert!(deadline_s.is_none());
            assert!(parent_dispatch_id.is_none());
            assert!(dispatch_id.is_none());
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let await_req: ClientRequest = serde_json::from_str(r#"{"type":"await_dispatch"}"#)
        .expect("minimal AwaitDispatch should deserialize with defaults");
    assert!(matches!(
        await_req,
        ClientRequest::AwaitDispatch {
            dispatch_ids,
            timeout_s
        } if dispatch_ids.is_empty() && timeout_s.is_none()
    ));

    let list_req: ClientRequest = serde_json::from_str(r#"{"type":"list_dispatches"}"#)
        .expect("minimal ListDispatches should deserialize with defaults");
    assert!(matches!(
        list_req,
        ClientRequest::ListDispatches {
            origin_pane_id: None,
            status: None,
            dispatch_ids,
        } if dispatch_ids.is_empty()
    ));

    let cancel_req: ClientRequest =
        serde_json::from_str(r#"{"type":"cancel_dispatch","dispatch_id":"dsp-1"}"#)
            .expect("minimal CancelDispatch should deserialize with defaults");
    assert!(matches!(
        cancel_req,
        ClientRequest::CancelDispatch {
            dispatch_id,
            interrupt_and_send: false
        } if dispatch_id == "dsp-1"
    ));

    let frame: MeshFrame = serde_json::from_str(r#"{"type":"dispatch_updated"}"#)
        .expect("minimal DispatchUpdated should deserialize with defaults");
    assert!(matches!(frame, MeshFrame::DispatchUpdated { .. }));
}

#[test]
fn l1_and_l3_workspace_container_golden_snapshots_and_n_minus_1_compat() {
    assert_golden(
        "l1_create_pane_new_workspace",
        &ClientRequest::CreatePane {
            server_id: "local".into(),
            working_dir: "~".into(),
            workspace_name: None,
            title: None,
            runtime: RuntimeKind::LoginShell,
            use_devcontainer: false,
            aliases: Vec::new(),
            venv: None,
            extra_args: Vec::new(),
            workspace_id: None,
            tab_num: None,
            cols: None,
            rows: None,
            new_workspace: true,
            spawn: None,
        },
    );

    assert_golden(
        "l3_workspace_record_lead_pane",
        &WorkspaceRecord {
            id: "ws-alpha".into(),
            workspace_num: 1,
            name: "teammate".into(),
            primary_server_id: "node-owner".into(),
            root_path: "/home/dev/teammate".into(),
            lead_pane_id: Some("pane-lead-1".into()),
            updated_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
            ..Default::default()
        },
    );

    // N-1 client omitting `new_workspace` defaults cleanly to `false`.
    let legacy_create: ClientRequest = serde_json::from_str(
        r#"{"type":"create_pane","server_id":"local","working_dir":"~","workspace_name":null,"title":null,"runtime":"login_shell","use_devcontainer":false,"aliases":[],"venv":null}"#,
    )
    .expect("legacy CreatePane without new_workspace");
    assert!(matches!(
        legacy_create,
        ClientRequest::CreatePane {
            new_workspace: false,
            ..
        }
    ));

    // N-1 peer omitting `lead_pane_id` defaults to `None`; unknown future fields survive roundtrip via `extra`.
    let future_ws: WorkspaceRecord = serde_json::from_str(
        r#"{"id":"ws-1","workspace_num":1,"name":"demo","primary_server_id":"node-1","root_path":"/tmp","future_l3_field":"keep-me"}"#,
    )
    .expect("WorkspaceRecord with future field");
    assert_eq!(future_ws.lead_pane_id, None);
    let reserialized = serde_json::to_string(&future_ws).unwrap();
    assert!(
        reserialized.contains("\"future_l3_field\":\"keep-me\""),
        "N-1 relay must preserve unknown L3 fields via extra"
    );
}

fn team_report_delivery() -> TeamReportDelivery {
    TeamReportDelivery {
        message_id: "tmsg-1".into(),
        team_id: "team-1".into(),
        recipient_pane_id: "pane-lead".into(),
        recipient_server_id: "node-a".into(),
        author: TeamMessageAuthor::Member {
            server_id: "node-b".into(),
            pane_id: "pane-dev".into(),
            label: "dev".into(),
        },
        body: "build green".into(),
        reply_to_message_id: Some("tmsg-0".into()),
        reply_to_dispatch_id: Some("dsp-0".into()),
        created_at_ms: 1_700_000_000_000,
        delivered_at_ms: None,
        delivered_via: None,
        extra: Default::default(),
    }
}

#[test]
fn l1_and_l3_team_report_golden_snapshots_match() {
    assert_golden(
        "l1_send_team_message_report",
        &ClientRequest::SendTeamMessage {
            team_id: "team-1".into(),
            body: "build green".into(),
            mentions: Vec::new(),
            author: Some(TeamMessageAuthor::Member {
                server_id: "local".into(),
                pane_id: "pane-dev".into(),
                label: "dev".into(),
            }),
            reply_to_message_id: None,
            hop_depth: 3,
            intent: Some(TeamPostIntent::Report),
            reply_to_dispatch_id: Some("dsp-0".into()),
        },
    );
    assert_golden(
        "l1_take_team_reports",
        &ClientRequest::TakeTeamReports {
            pane_id: "pane-lead".into(),
            wait_ms: Some(30_000),
        },
    );
    assert_golden(
        "l1_list_team_reports",
        &ClientRequest::ListTeamReports {
            team_id: Some("team-1".into()),
            pane_id: None,
            include_delivered: false,
        },
    );
    assert_golden("l3_team_report_delivery", &team_report_delivery());
}

#[test]
fn l1_and_l3_team_report_minimal_defaults_and_n_minus_1_compat() {
    // An N-1 client's SendTeamMessage carries no intent; the daemon treats member-authored
    // ones as reports and only user-authored ones as legacy dispatches.
    let legacy: ClientRequest =
        serde_json::from_str(r#"{"type":"send_team_message","team_id":"team-1","body":"@dev go"}"#)
            .expect("legacy SendTeamMessage");
    assert!(matches!(
        legacy,
        ClientRequest::SendTeamMessage {
            intent: None,
            reply_to_dispatch_id: None,
            ..
        }
    ));
    // Requests without new fields serialize exactly as before (no new keys for N-1 peers).
    let json = serde_json::to_value(&legacy).unwrap();
    assert!(json.get("intent").is_none());
    assert!(json.get("reply_to_dispatch_id").is_none());

    // Unknown future intents never fall back to the interrupting dispatch path.
    let future: ClientRequest = serde_json::from_str(
        r#"{"type":"send_team_message","team_id":"t","body":"b","intent":"handoff_v9"}"#,
    )
    .expect("unknown intent");
    match future {
        ClientRequest::SendTeamMessage {
            intent: Some(intent),
            ..
        } => assert!(intent.is_report()),
        other => panic!("unexpected: {other:?}"),
    }
    let decision: tmate_domain::TeamPostIntent = serde_json::from_str("\"decision\"").unwrap();
    assert_eq!(decision, tmate_domain::TeamPostIntent::Decision);
    assert!(decision.is_report(), "decision requests never dispatch");
    let delivered: TeamReportDelivery = serde_json::from_str(
        r#"{"message_id":"m","recipient_pane_id":"p","delivered_at_ms":5,"delivered_via":"inbox"}"#,
    )
    .unwrap();
    assert_eq!(delivered.delivered_via.as_deref(), Some("inbox"));
    assert!(!delivered.is_pending());

    let take: ClientRequest =
        serde_json::from_str(r#"{"type":"take_team_reports","pane_id":"pane-1"}"#).unwrap();
    assert!(matches!(
        take,
        ClientRequest::TakeTeamReports { wait_ms: None, .. }
    ));
    let list: ClientRequest = serde_json::from_str(r#"{"type":"list_team_reports"}"#).unwrap();
    assert!(matches!(
        list,
        ClientRequest::ListTeamReports {
            team_id: None,
            pane_id: None,
            include_delivered: false
        }
    ));

    // N-1 TeamMessage JSON has no report fields; the old reader keeps unknown ones in `extra`.
    let old_msg: TeamMessage =
        serde_json::from_str(r#"{"id":"tmsg-1","team_id":"team-1","body":"hi","created_at_ms":1}"#)
            .unwrap();
    assert!(old_msg.intent.is_none() && old_msg.report_recipients.is_empty());
    assert!(!old_msg.is_report());

    // Payloads from a newer node survive a round-trip with unknown fields preserved.
    let mut newer = serde_json::to_value(team_report_delivery()).unwrap();
    newer["future_field"] = serde_json::json!({"x": 1});
    let parsed: TeamReportDelivery = serde_json::from_value(newer).unwrap();
    assert_eq!(
        parsed.extra.get("future_field"),
        Some(&serde_json::json!({"x": 1}))
    );
    let minimal: TeamReportDelivery = serde_json::from_str(r#"{"message_id":"tmsg-1"}"#).unwrap();
    assert!(minimal.is_pending());
}

#[test]
fn l3_ssh_agent_relay_golden_snapshots_match() {
    assert_golden(
        "l3_ssh_agent_relay",
        &MeshFrame::SshAgentRelay {
            conn_id: "sshc-1".into(),
            seq: 3,
            msg: vec![11],
        },
    );
    assert_golden(
        "l3_ssh_agent_relay_result",
        &MeshFrame::SshAgentRelayResult {
            conn_id: "sshc-1".into(),
            seq: 3,
            msg: vec![5],
        },
    );
    assert_golden(
        "l3_ssh_agent_close",
        &MeshFrame::SshAgentClose {
            conn_id: "sshc-1".into(),
        },
    );
    for ty in [
        "ssh_agent_relay",
        "ssh_agent_relay_result",
        "ssh_agent_close",
    ] {
        let frame: MeshFrame = serde_json::from_str(&format!(r#"{{"type":"{ty}"}}"#))
            .unwrap_or_else(|e| panic!("minimal {ty} must deserialize: {e}"));
        assert!(format!("{frame:?}").contains("conn_id: \"\""));
    }
}

fn spawned_pane_record() -> PaneRecord {
    PaneRecord {
        id: "pane-child".into(),
        server_id: "node-owner".into(),
        workspace_id: "ws-alpha".into(),
        workspace_num: 1,
        tab_num: 2,
        pane_num: 1,
        title: "Fix the flaky test".into(),
        runtime: RuntimeKind::CopilotCli,
        status: PaneStatus::Running,
        created_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        updated_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        spawn: Some(Box::new(PaneSpawn {
            parent_pane_id: "pane-parent".into(),
            parent_node_id: "node-parent".into(),
            launch_dispatch_id: Some("dsp-launch".into()),
            task_title: "Fix the flaky test".into(),
            close_when_done: true,
            depth: 1,
            extra: Default::default(),
        })),
        ..Default::default()
    }
}

#[test]
fn l1_pane_response_keeps_its_wire_shape() {
    // `ClientResponse::Pane` carries its record boxed; the box must stay invisible on the wire.
    let pane = spawned_pane_record();
    let response = ClientResponse::Pane(Box::new(pane.clone()));
    assert_golden("l1_response_pane", &response);
    let json = serde_json::to_value(&response).expect("serialize response");
    assert_eq!(json["kind"], "pane");
    assert_eq!(
        json["data"],
        serde_json::to_value(&pane).expect("serialize pane")
    );
    let parsed: ClientResponse = serde_json::from_value(json).expect("parse response");
    let ClientResponse::Pane(parsed) = parsed else {
        panic!("expected a pane response");
    };
    assert_eq!(
        serde_json::to_value(&*parsed).unwrap(),
        serde_json::to_value(&pane).unwrap()
    );
}

#[test]
fn l1_and_l3_delegation_golden_snapshots_and_n_minus_1_compat() {
    assert_golden(
        "l1_create_pane_spawn",
        &ClientRequest::CreatePane {
            server_id: "local".into(),
            working_dir: "~/repo".into(),
            workspace_name: None,
            title: None,
            runtime: RuntimeKind::CopilotCli,
            use_devcontainer: false,
            aliases: Vec::new(),
            venv: None,
            extra_args: Vec::new(),
            workspace_id: Some("ws-alpha".into()),
            tab_num: None,
            cols: None,
            rows: None,
            new_workspace: false,
            spawn: Some(PaneSpawnRequest {
                parent_pane_id: "pane-parent".into(),
                task: "Fix the flaky test\nDetails follow".into(),
                close_when_done: true,
            }),
        },
    );
    assert_golden("l3_pane_record_spawn", &spawned_pane_record());
    assert_golden(
        "l3_mesh_dispatch_updated_blocked",
        &MeshFrame::DispatchUpdated {
            dispatch: Box::new(Dispatch {
                id: "dsp-launch".into(),
                origin: DispatchOrigin::Mcp {
                    caller_pane_id: "pane-parent".into(),
                },
                mode: DispatchMode::Pty,
                resolved_pane_id: "pane-child".into(),
                resolved_server_id: "node-owner".into(),
                status: DispatchStatus::Running,
                started_at_ms: 1_700_000_000_000,
                blocked_reason: Some("needs_approval: bash".into()),
                ..Default::default()
            }),
        },
    );

    // N-1 records without the new fields default cleanly.
    let legacy_pane: PaneRecord =
        serde_json::from_str(r#"{"id":"pane-1","server_id":"local"}"#).expect("legacy PaneRecord");
    assert!(legacy_pane.spawn.is_none());
    assert!(
        !serde_json::to_string(&legacy_pane)
            .unwrap()
            .contains("spawn"),
        "absent spawn is not emitted for N-1 peers"
    );
    let legacy_dispatch: Dispatch =
        serde_json::from_str(r#"{"id":"dsp-1","status":"running"}"#).expect("legacy Dispatch");
    assert_eq!(legacy_dispatch.blocked_reason, None);
    assert!(
        !serde_json::to_string(&legacy_dispatch)
            .unwrap()
            .contains("blocked_reason")
    );

    // Unknown future fields inside `spawn` survive an N-1 relay.
    let future: PaneRecord = serde_json::from_str(
        r#"{"id":"pane-c","server_id":"node-1","spawn":{"parent_pane_id":"pane-p","parent_node_id":"node-p","task_title":"t","depth":2,"future_spawn_field":"keep-me"},"future_pane_field":1}"#,
    )
    .expect("PaneRecord with future spawn field");
    let spawn = future.spawn.as_deref().expect("spawn parsed");
    assert_eq!(spawn.depth, 2);
    assert!(!spawn.close_when_done);
    let reserialized = serde_json::to_string(&future).unwrap();
    assert!(reserialized.contains("\"future_spawn_field\":\"keep-me\""));
    assert!(reserialized.contains("\"future_pane_field\":1"));
}

fn todo_item() -> tmate_domain::TodoItem {
    tmate_domain::TodoItem {
        id: "todo-0123456789ab".into(),
        title: "Wire todo sync".into(),
        status: tmate_domain::TodoStatus::InProgress,
        priority: tmate_domain::TodoPriority::P1,
        note: Some("see TODO_PANEL.md".into()),
        assignee_pane_id: Some("pane-dev".into()),
        assignee_label: Some("dev-linux".into()),
        workspace_id: Some("ws-abc".into()),
        team_id: Some("team-1".into()),
        created_by_pane_id: Some("pane-lead".into()),
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_500,
        deleted: false,
        extra: Default::default(),
    }
}

#[test]
fn l1_and_l3_todo_golden_snapshots_match() {
    assert_golden(
        "l1_list_todos",
        &ClientRequest::ListTodos {
            team_id: Some("team-1".into()),
            workspace_id: None,
            assignee: Some("@dev-linux".into()),
            include_done: true,
        },
    );
    assert_golden(
        "l1_create_todo",
        &ClientRequest::CreateTodo {
            title: "Wire todo sync".into(),
            priority: Some(tmate_domain::TodoPriority::P0),
            note: Some("phase 1".into()),
            assignee_pane_id: None,
            assignee_label: Some("dev-linux".into()),
            workspace_id: Some("ws-abc".into()),
            team_id: Some("team-1".into()),
        },
    );
    assert_golden(
        "l1_update_todo",
        &ClientRequest::UpdateTodo {
            id: "todo-0123456789ab".into(),
            title: None,
            status: Some(tmate_domain::TodoStatus::Done),
            priority: None,
            note: Some(String::new()),
            assignee_pane_id: None,
            assignee_label: None,
            workspace_id: None,
            team_id: None,
        },
    );
    assert_golden(
        "l1_delete_todo",
        &ClientRequest::DeleteTodo {
            id: "todo-0123456789ab".into(),
        },
    );
    let mut item = todo_item();
    item.extra
        .insert("future_field".into(), serde_json::json!({"x": 1}));
    assert_golden("l3_todo_item", &item);
}

#[test]
fn l1_and_l3_todo_minimal_defaults_and_n_minus_1_compat() {
    let list: ClientRequest = serde_json::from_str(r#"{"type":"list_todos"}"#).unwrap();
    assert!(matches!(
        list,
        ClientRequest::ListTodos {
            team_id: None,
            workspace_id: None,
            assignee: None,
            include_done: false
        }
    ));
    let create: ClientRequest =
        serde_json::from_str(r#"{"type":"create_todo","title":"t"}"#).unwrap();
    assert!(matches!(
        create,
        ClientRequest::CreateTodo {
            priority: None,
            assignee_pane_id: None,
            ..
        }
    ));
    let update: ClientRequest =
        serde_json::from_str(r#"{"type":"update_todo","id":"todo-1"}"#).unwrap();
    assert!(matches!(
        update,
        ClientRequest::UpdateTodo {
            title: None,
            status: None,
            ..
        }
    ));
    assert!(serde_json::from_str::<ClientRequest>(r#"{"type":"create_todo"}"#).is_err());

    // Minimal payload from any peer decodes with safe defaults.
    let minimal: tmate_domain::TodoItem =
        serde_json::from_str(r#"{"id":"todo-1","title":"t"}"#).unwrap();
    assert_eq!(minimal.status, tmate_domain::TodoStatus::Pending);
    assert_eq!(minimal.priority, tmate_domain::TodoPriority::P2);
    assert!(!minimal.deleted && minimal.assignee_pane_id.is_none());

    // Unknown fields from a newer node survive a relay round-trip.
    let mut newer = serde_json::to_value(todo_item()).unwrap();
    newer["future_field"] = serde_json::json!({"x": 1});
    let parsed: tmate_domain::TodoItem = serde_json::from_value(newer.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), newer);
}
