//! Golden JSON snapshot & default-field compatibility tests for L1/L3 workspace file watch
//! and invalidation wire variants (FU54).

use std::path::PathBuf;

use serde::{Serialize, de::DeserializeOwned};
use tmate_domain::{
    Dispatch, DispatchMode, DispatchOrigin, DispatchStatus, MentionTarget, RuntimeKind,
    WorkspaceRecord,
};
use tmate_protocol::{ClientRequest, MeshFrame};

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
            status: None
        }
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
