//! Golden JSON snapshot & forward-compatibility guard for all L0 control-plane messages.
//!
//! Covers:
//! 1. Local IPC L0 (`protocol::l0::{L0Envelope, L0Request, L0Response}`)
//! 2. Mesh L0 (`MeshFrame::{Hello, HelloAck, Heartbeat, ControlUpgrade, ControlUpgradeAck, StageBinaryChunk, StageBinaryChunkAck, CommitBinaryUpgrade, CommitBinaryUpgradeAck, Unsupported}`)
//! 3. Runner L0 (`RunnerRequest::*` and `RunnerResponse::*`)
//!
//! Any mismatch fails with `L0 变更需走兼容窗口流程`.

use chrono::{TimeZone, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use tmate_domain::NodeId;
use tmate_protocol::l0::{
    ArtifactFileInfo, ArtifactManifest, DataDirKind, EPOCH, IncompatibleControlRow,
    IncompatibleRunnerRow, L0_STRATEGY_IN_PLACE_RELEASE, L0_STRATEGY_SELF_RESTART, L0_SUPPORTED,
    L0_VERSION, L0Envelope, L0Request, L0Response, default_control_capabilities,
};
use tmate_protocol::{
    MIN_COMPAT_PROTOCOL_VERSION, MeshFrame, PROTOCOL_VERSION, RunnerRequest, RunnerResponse,
    StagedBinaryDigest,
};

const COMPAT_PROCESS_HINT: &str = "L0 变更需走兼容窗口流程 (L0 change requires compat-window process: see AGENTS.md §2; only add optional #[serde(default)] fields, tag shims with COMPAT(sunset, scope: l0), update snapshots intentionally with UPDATE_L0_SNAPSHOTS=1, and pass cross-version tests)";

fn snapshots_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("snapshots")
        .join("l0")
}

fn assert_golden<T>(name: &str, value: &T)
where
    T: Serialize + DeserializeOwned,
{
    let dir = snapshots_dir();
    let path = dir.join(format!("{name}.json"));
    let actual = format!(
        "{}\n",
        serde_json::to_string_pretty(value)
            .expect("serialize L0 value")
            .replace("\r\n", "\n")
    );

    if std::env::var("UPDATE_L0_SNAPSHOTS").as_deref() == Ok("1") {
        std::fs::create_dir_all(&dir).expect("create snapshots/l0 dir");
        std::fs::write(&path, actual.as_bytes()).expect("write L0 snapshot");
    }

    let expected_raw = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "Missing L0 golden snapshot `{}` ({e}). {COMPAT_PROCESS_HINT}",
            path.display()
        )
    });
    let expected = expected_raw.replace("\r\n", "\n");

    // 1. Pinned golden JSON must deserialize cleanly into current HEAD type.
    let _decoded: T = serde_json::from_str(&expected).unwrap_or_else(|e| {
        panic!(
            "Failed to deserialize pinned L0 golden snapshot `{name}.json`: {e}\n{COMPAT_PROCESS_HINT}"
        )
    });

    // 2. Canonical serialization must match golden snapshot byte-for-byte.
    assert_eq!(
        actual, expected,
        "L0 golden snapshot mismatch for `{name}.json`!\n{COMPAT_PROCESS_HINT}"
    );

    // 3. Forward-compatibility: injecting an unknown field at top-level must still deserialize.
    let mut json_val: serde_json::Value =
        serde_json::from_str(&expected).expect("parse golden JSON as Value");
    if let Some(obj) = json_val.as_object_mut() {
        obj.insert(
            "future_l0_optional_field".to_string(),
            serde_json::json!("compat-check"),
        );
        let with_extra = serde_json::to_string(&json_val).expect("serialize augmented Value");
        let _decoded_extra: T = serde_json::from_str(&with_extra).unwrap_or_else(|e| {
            panic!(
                "L0 type `{name}` rejected unknown extra field (breaks forward-compat): {e}\n{COMPAT_PROCESS_HINT}"
            )
        });
    }
}

#[test]
fn l0_local_ipc_golden_snapshots_match() {
    assert_golden(
        "ipc_control_hello",
        &L0Envelope::new(
            "req-l0-hello-1",
            L0Request::ControlHello {
                l0_supported: L0_SUPPORTED,
                app_version: "0.4.0".to_string(),
                protocol_version: PROTOCOL_VERSION,
                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                control_capabilities: default_control_capabilities(),
                pid: 4242,
                data_dir_kind: DataDirKind::Prod,
            },
        ),
    );
    assert_golden(
        "ipc_control_hello_ack",
        &L0Response::ControlHelloAck {
            epoch: EPOCH,
            l0_version: L0_VERSION,
            l0_supported: L0_SUPPORTED,
            app_version: "0.4.0".to_string(),
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            control_capabilities: default_control_capabilities(),
            pid: 4242,
            data_dir_kind: DataDirKind::Prod,
        },
    );
    assert_golden(
        "ipc_control_restart",
        &L0Envelope::new(
            "req-l0-restart-1",
            L0Request::ControlRestart { server_id: None },
        ),
    );
    assert_golden(
        "ipc_control_restart_remote",
        &L0Envelope::new(
            "req-l0-restart-remote-1",
            L0Request::ControlRestart {
                server_id: Some("gpu-box".to_string()),
            },
        ),
    );
    assert_golden(
        "ipc_control_restart_result",
        &L0Response::RestartResult {
            target: "gpu-box".to_string(),
            restarted: true,
            method: "mesh".to_string(),
            mode: "graceful".to_string(),
            pid: Some(4343),
            app_version: Some("0.4.0".to_string()),
            message: "restarted tmated".to_string(),
        },
    );
    assert_golden(
        "ipc_control_shutdown",
        &L0Envelope::new(
            "req-l0-shutdown-1",
            L0Request::ControlShutdown { server_id: None },
        ),
    );
    assert_golden(
        "ipc_control_upgrade",
        &L0Envelope::new(
            "req-l0-upgrade-1",
            L0Request::ControlUpgrade {
                server_id: Some("gpu-box".to_string()),
                target_version: Some("v0.4.0".to_string()),
                artifact_url: None,
                sha256: None,
                source: Some("github_release".to_string()),
                local_bin_dir: None,
                dry_run: true,
            },
        ),
    );
    assert_golden(
        "ipc_control_upgrade_result",
        &L0Response::UpgradeResult {
            target: "gpu-box".to_string(),
            upgraded: false,
            strategy: L0_STRATEGY_IN_PLACE_RELEASE.to_string(),
            previous_version: Some("0.4.0".to_string()),
            new_version: Some("v0.4.0".to_string()),
            dry_run: true,
            message: "Dry-run validated".to_string(),
        },
    );
    assert_golden(
        "ipc_control_list_incompatible",
        &L0Envelope::new("req-l0-incompat-1", L0Request::ControlListIncompatible),
    );
    assert_golden(
        "ipc_control_upgrade_status",
        &L0Envelope::new(
            "req-l0-upg-status-1",
            L0Request::ControlUpgradeStatus {
                server_id: Some("gpu-box".to_string()),
            },
        ),
    );
    assert_golden(
        "ipc_control_upgrade_status_result",
        &L0Response::UpgradeStatus {
            target: "gpu-box".to_string(),
            has_record: true,
            phase: "completed".to_string(),
            result: "ok".to_string(),
            rolled_back: false,
            previous_version: Some("0.4.0".to_string()),
            target_version: Some("0.4.1".to_string()),
            message: "Upgrade healthy (pid 4343)".to_string(),
            started_at: Some("2026-12-20T00:00:00Z".to_string()),
            completed_at: Some("2026-12-20T00:00:05Z".to_string()),
        },
    );
    assert_golden(
        "ipc_control_rollback",
        &L0Envelope::new(
            "req-l0-rollback-1",
            L0Request::ControlRollback {
                server_id: Some("gpu-box".to_string()),
            },
        ),
    );
    assert_golden(
        "ipc_control_rollback_result",
        &L0Response::RollbackResult {
            target: "gpu-box".to_string(),
            rolled_back: true,
            restored_binaries: vec!["tmated".to_string(), "tmate-runner".to_string()],
            message: "Restored 2 binary(ies) from *.prev".to_string(),
        },
    );
    assert_golden(
        "ipc_control_diagnostics",
        &L0Envelope::new(
            "req-l0-diag-1",
            L0Request::ControlDiagnostics {
                server_id: Some("gpu-box".to_string()),
                tail_lines: Some(50),
            },
        ),
    );
    assert_golden(
        "ipc_control_diagnostics_result",
        &L0Response::Diagnostics {
            target: "gpu-box".to_string(),
            app_version: "0.4.0".to_string(),
            pid: 4242,
            uptime_secs: 3600,
            last_upgrade_result: Some("completed/ok: Upgrade healthy".to_string()),
            log_tail: vec!["INFO tmated listening".to_string()],
        },
    );
    assert_golden(
        "ipc_control_incompatible_list",
        &L0Response::IncompatibleList {
            items: vec![IncompatibleControlRow {
                server_slug: "gpu-box".to_string(),
                node_id: "node-gpu-1".to_string(),
                app_version: "0.3.9".to_string(),
                protocol_version: 1,
                min_supported_protocol: 1,
                l0_supported: [1, 1],
                mesh_addr: "10.0.0.2:7777".to_string(),
                reason: "Protocol v1 outside supported range".to_string(),
                detected_at_ms: 1744000000000,
                foreign: false,
            }],
            runners: vec![IncompatibleRunnerRow {
                runner_id: "runner-1".to_string(),
                pane_id: "pane-1".to_string(),
                pid: 9001,
                endpoint: r"\\.\pipe\tmate-runner-1".to_string(),
                app_version: "0.3.9".to_string(),
                protocol_version: 1,
                reason: "Runner protocol mismatch".to_string(),
                detected_at_ms: 1744000000000,
            }],
            ignore_incompatible: false,
            local_protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            local_app_version: "0.4.0".to_string(),
        },
    );
    assert_golden(
        "ipc_control_ok",
        &L0Response::Ok {
            message: "Restarting daemon".to_string(),
        },
    );
    assert_golden(
        "ipc_control_unsupported",
        &L0Response::Unsupported {
            message: "Unsupported L0 request".to_string(),
        },
    );
    assert_golden(
        "ipc_control_error",
        &L0Response::Error {
            code: "unauthorized".to_string(),
            message: "ACL rejected".to_string(),
        },
    );
}

#[test]
fn l0_mesh_golden_snapshots_match() {
    let ts = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    assert_golden(
        "mesh_hello",
        &MeshFrame::Hello {
            epoch: EPOCH,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            node_id: NodeId::from("node-alpha"),
            server_slug: Some("alpha".to_string()),
            server_slug_claimed: true,
            daemon_version: "0.4.0".to_string(),
            mesh_addr: "127.0.0.1:7777".to_string(),
            control_capabilities: default_control_capabilities(),
            join_token: None,
        },
    );
    assert_golden(
        "mesh_hello_ack",
        &MeshFrame::HelloAck {
            epoch: EPOCH,
            l0_version: L0_VERSION,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            app_version: "0.4.0".to_string(),
            node_id: NodeId::from("node-beta"),
            control_capabilities: default_control_capabilities(),
            assigned_server_slug: Some("beta".to_string()),
            control_only: true,
            reason: Some("L1 protocol mismatch; control-only mode active".to_string()),
        },
    );
    assert_golden(
        "mesh_heartbeat",
        &MeshFrame::Heartbeat {
            node_id: NodeId::from("node-alpha"),
            timestamp: ts,
        },
    );
    assert_golden(
        "mesh_control_upgrade",
        &MeshFrame::ControlUpgrade {
            target_version: Some("v0.4.0".to_string()),
            artifact_url: None,
            sha256: None,
            dry_run: true,
        },
    );
    assert_golden(
        "mesh_control_upgrade_ack",
        &MeshFrame::ControlUpgradeAck {
            accepted: true,
            strategy: L0_STRATEGY_IN_PLACE_RELEASE.to_string(),
            message: "Dry-run accepted".to_string(),
        },
    );
    assert_golden(
        "mesh_control_restart",
        &MeshFrame::ControlRestart {
            request_id: "req-mesh-restart-1".to_string(),
        },
    );
    assert_golden(
        "mesh_control_restart_ack",
        &MeshFrame::ControlRestartAck {
            request_id: "req-mesh-restart-1".to_string(),
            accepted: true,
            strategy: L0_STRATEGY_SELF_RESTART.to_string(),
            pid: Some(4242),
            app_version: Some("0.4.0".to_string()),
            message: "scheduled self-restart".to_string(),
        },
    );
    assert_golden(
        "mesh_control_upgrade_status",
        &MeshFrame::ControlUpgradeStatus {
            request_id: "req-mesh-upg-status-1".to_string(),
        },
    );
    assert_golden(
        "mesh_control_upgrade_status_ack",
        &MeshFrame::ControlUpgradeStatusAck {
            request_id: "req-mesh-upg-status-1".to_string(),
            accepted: true,
            has_record: true,
            phase: "completed".to_string(),
            result: "ok".to_string(),
            rolled_back: false,
            previous_version: Some("0.4.0".to_string()),
            target_version: Some("0.4.1".to_string()),
            message: "Upgrade healthy".to_string(),
            started_at: Some("2026-12-20T00:00:00Z".to_string()),
            completed_at: Some("2026-12-20T00:00:05Z".to_string()),
        },
    );
    assert_golden(
        "mesh_control_rollback",
        &MeshFrame::ControlRollback {
            request_id: "req-mesh-rollback-1".to_string(),
        },
    );
    assert_golden(
        "mesh_control_rollback_ack",
        &MeshFrame::ControlRollbackAck {
            request_id: "req-mesh-rollback-1".to_string(),
            accepted: true,
            restored_binaries: vec!["tmated".to_string()],
            message: "Restored 1 binary(ies) from *.prev".to_string(),
        },
    );
    assert_golden(
        "mesh_control_diagnostics",
        &MeshFrame::ControlDiagnostics {
            request_id: "req-mesh-diag-1".to_string(),
            tail_lines: Some(50),
        },
    );
    assert_golden(
        "mesh_control_diagnostics_ack",
        &MeshFrame::ControlDiagnosticsAck {
            request_id: "req-mesh-diag-1".to_string(),
            accepted: true,
            app_version: "0.4.0".to_string(),
            pid: 4242,
            uptime_secs: 3600,
            last_upgrade_result: Some("completed/ok: Upgrade healthy".to_string()),
            log_tail: vec!["INFO tmated listening".to_string()],
            message: "ok".to_string(),
        },
    );
    assert_golden(
        "mesh_stage_binary_chunk",
        &MeshFrame::StageBinaryChunk {
            transfer_id: "tx-1".to_string(),
            binary_name: "tmated".to_string(),
            offset: 0,
            total_size: 4,
            data: vec![1, 2, 3, 4],
        },
    );
    assert_golden(
        "mesh_stage_binary_chunk_ack",
        &MeshFrame::StageBinaryChunkAck {
            transfer_id: "tx-1".to_string(),
            bytes_written: 4,
            error: None,
        },
    );
    assert_golden(
        "mesh_commit_binary_upgrade",
        &MeshFrame::CommitBinaryUpgrade {
            transfer_id: "tx-1".to_string(),
            files: vec![StagedBinaryDigest {
                binary_name: "tmated".to_string(),
                sha256: "deadbeef".to_string(),
                total_size: 4,
            }],
            restart_daemon: true,
        },
    );
    assert_golden(
        "mesh_commit_binary_upgrade_ack",
        &MeshFrame::CommitBinaryUpgradeAck {
            succeeded: true,
            installed_dir: "/usr/local/bin".to_string(),
            new_version: Some("0.4.0".to_string()),
            restarting: true,
            error: None,
        },
    );
    assert_golden(
        "mesh_list_artifacts",
        &MeshFrame::ListArtifacts {
            request_id: "req-l0-artifacts-1".to_string(),
            version: Some("v0.4.0".to_string()),
            os: Some("linux".to_string()),
            arch: Some("x86_64".to_string()),
        },
    );
    assert_golden(
        "mesh_list_artifacts_ack",
        &MeshFrame::ListArtifactsAck {
            request_id: "req-l0-artifacts-1".to_string(),
            accepted: true,
            manifests: vec![ArtifactManifest {
                manifest_id: "running:linux-x86_64".to_string(),
                version: "0.4.0".to_string(),
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                source: "running_binaries".to_string(),
                files: vec![ArtifactFileInfo {
                    name: "tmated".to_string(),
                    sha256: "deadbeef".to_string(),
                    size: 1024,
                }],
            }],
            error: None,
        },
    );
    assert_golden(
        "mesh_fetch_artifact_chunk",
        &MeshFrame::FetchArtifactChunk {
            request_id: "req-l0-fetch-1".to_string(),
            manifest_id: "running:linux-x86_64".to_string(),
            file_name: "tmated".to_string(),
            offset: 0,
            max_len: 262144,
        },
    );
    assert_golden(
        "mesh_fetch_artifact_chunk_ack",
        &MeshFrame::FetchArtifactChunkAck {
            request_id: "req-l0-fetch-1".to_string(),
            manifest_id: "running:linux-x86_64".to_string(),
            file_name: "tmated".to_string(),
            offset: 0,
            total_size: 4,
            sha256: "deadbeef".to_string(),
            data: vec![1, 2, 3, 4],
            eof: true,
            error: None,
        },
    );
    assert_golden(
        "mesh_stage_upgrade",
        &MeshFrame::StageUpgrade {
            request_id: "req-l0-stage-1".to_string(),
            transfer_id: "tx-1".to_string(),
            files: vec![StagedBinaryDigest {
                binary_name: "tmated".to_string(),
                sha256: "deadbeef".to_string(),
                total_size: 4,
            }],
            target_version: Some("0.4.0".to_string()),
        },
    );
    assert_golden(
        "mesh_stage_upgrade_ack",
        &MeshFrame::StageUpgradeAck {
            request_id: "req-l0-stage-1".to_string(),
            transfer_id: "tx-1".to_string(),
            staged: true,
            verified_files: vec!["tmated".to_string()],
            error: None,
        },
    );
    assert_golden(
        "mesh_activate_upgrade",
        &MeshFrame::ActivateUpgrade {
            request_id: "req-l0-activate-1".to_string(),
            transfer_id: "tx-1".to_string(),
            restart_daemon: true,
        },
    );
    assert_golden(
        "mesh_activate_upgrade_ack",
        &MeshFrame::ActivateUpgradeAck {
            request_id: "req-l0-activate-1".to_string(),
            transfer_id: "tx-1".to_string(),
            activated: true,
            installed_dir: "/usr/local/bin".to_string(),
            new_version: Some("0.4.0".to_string()),
            restarting: true,
            rolled_back: false,
            error: None,
        },
    );
    assert_golden(
        "mesh_unsupported",
        &MeshFrame::Unsupported {
            message: "Connection is in L0 control-only mode".to_string(),
        },
    );
}

#[test]
fn l0_runner_golden_snapshots_match() {
    assert_golden(
        "runner_hello",
        &RunnerRequest::Hello {
            epoch: EPOCH,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            app_version: "0.4.0".to_string(),
            control_capabilities: default_control_capabilities(),
        },
    );
    assert_golden(
        "runner_hello_ack",
        &RunnerResponse::HelloAck {
            epoch: EPOCH,
            l0_version: L0_VERSION,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            app_version: "0.4.0".to_string(),
            control_capabilities: default_control_capabilities(),
            runner_id: "runner-1".to_string(),
        },
    );
    assert_golden("runner_get_info", &RunnerRequest::GetInfo);
    assert_golden(
        "runner_read_output",
        &RunnerRequest::ReadOutput {
            since_offset: 128,
            wait_ms: Some(250),
        },
    );
    assert_golden(
        "runner_write_input",
        &RunnerRequest::WriteInput {
            data: b"echo hi\n".to_vec(),
            internal: false,
            guard: None,
            write_token: None,
        },
    );
    assert_golden(
        "runner_resize",
        &RunnerRequest::Resize {
            cols: 120,
            rows: 40,
        },
    );
    assert_golden("runner_terminate", &RunnerRequest::Terminate);
    assert_golden(
        "runner_output",
        &RunnerResponse::Output {
            next_offset: 136,
            data: b"hi\r\n".to_vec(),
            exited: false,
            exit_code: None,
            working_dir: None,
            detected_agent: None,
            detected_agent_checked: false,
            last_command_exit_code: None,
            total_history_lines: None,
            history_oldest_seq: None,
            history_generation: None,
        },
    );
    assert_golden("runner_ok", &RunnerResponse::Ok);
    assert_golden(
        "runner_unsupported",
        &RunnerResponse::Unsupported {
            message: "Unknown runner request".to_string(),
        },
    );
    assert_golden(
        "runner_error",
        &RunnerResponse::Error {
            message: "PTY closed".to_string(),
        },
    );
}

#[test]
fn l0_unknown_variants_deserialize_gracefully() {
    let req: L0Request =
        serde_json::from_str(r#"{"type":"future_l0_op","extra":true}"#).expect("L0Request unknown");
    assert_eq!(req, L0Request::Unknown);

    let resp: L0Response =
        serde_json::from_str(r#"{"kind":"future_l0_ack","extra":1}"#).expect("L0Response unknown");
    assert_eq!(resp, L0Response::Unknown);

    let mesh: MeshFrame = serde_json::from_str(r#"{"type":"future_mesh_frame","extra":1}"#)
        .expect("MeshFrame unknown");
    assert!(matches!(mesh, MeshFrame::Unknown));

    let rreq: RunnerRequest = serde_json::from_str(r#"{"type":"future_runner_op","extra":1}"#)
        .expect("RunnerRequest unknown");
    assert!(matches!(rreq, RunnerRequest::Unknown));

    let rresp: RunnerResponse = serde_json::from_str(r#"{"kind":"future_runner_ack","extra":1}"#)
        .expect("RunnerResponse unknown");
    assert!(matches!(rresp, RunnerResponse::Unknown));
}

#[test]
fn l0_module_and_snapshots_contain_no_retired_lifecycle_binary_names() {
    let forbidden = ["super", "visor"].concat();
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let l0_src = std::fs::read_to_string(manifest_dir.join("src/l0.rs")).expect("read l0.rs");
    assert!(
        !l0_src.to_ascii_lowercase().contains(&forbidden),
        "crates/protocol/src/l0.rs must not reference retired lifecycle binary `{forbidden}`"
    );
    let snap_dir = snapshots_dir();
    for entry in std::fs::read_dir(&snap_dir).expect("read snapshots/l0") {
        let path = entry.expect("snapshot dir entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            let content = std::fs::read_to_string(&path).expect("read snapshot json");
            assert!(
                !content.to_ascii_lowercase().contains(&forbidden),
                "L0 snapshot {} must not contain `{forbidden}`",
                path.display()
            );
        }
    }
}

#[test]
fn daemon_src_uses_protocol_l0_strategy_constants() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let daemon_src = manifest_dir.join("../../apps/daemon/src");
    let mut stack = vec![daemon_src];
    let mut violations = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read apps/daemon/src") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).expect("read daemon source");
            for (idx, line) in src.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                if trimmed.contains("strategy: \"") || trimmed.contains("strategy == \"") {
                    violations.push(format!("{}:{}: {}", path.display(), idx + 1, trimmed));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "apps/daemon/src must use tmate_protocol::L0_STRATEGY_* constants instead of raw strategy string literals:\n{}",
        violations.join("\n")
    );
}
