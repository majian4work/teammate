//! Golden JSON snapshot & default-field compatibility tests for L1/L3 workspace file watch
//! and invalidation wire variants (FU54).

use std::path::PathBuf;

use serde::{Serialize, de::DeserializeOwned};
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
    let actual = serde_json::to_string_pretty(value).expect("serialize golden");
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing golden snapshot {}: {e}", path.display()));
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
