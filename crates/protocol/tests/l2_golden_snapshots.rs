//! Golden JSON snapshot & forward-compatibility guard for L2 Daemon ↔ Runner messages.
//!
//! Supplements `snapshots/l0/runner_*.json` by pinning all L2-specific variants:
//! - `RunnerRequest::{StartPty, ReadHistory, SearchHistory, SetScrollbackLines, AttachAgentBridge}`
//! - `RunnerResponse::{Info, HistoryPage, SearchMatches}`
//! - `AgentBridgeRunnerFrame::*` and `AgentBridgeDaemonFrame::*`
//! - `RunnerDescriptor`

use chrono::{TimeZone, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tmate_protocol::{
    AgentBridgeDaemonFrame, AgentBridgeRunnerFrame, HumanIdleGuard, HumanInputStatus,
    RunnerDescriptor, RunnerInfo, RunnerRequest, RunnerResponse, TerminalHistoryLine,
    TerminalHistoryMatch,
};

const COMPAT_HINT: &str = "L2 wire change must remain additive-only for all live older tmate-runner processes (AGENTS.md §2). Update snapshots intentionally with UPDATE_L2_SNAPSHOTS=1.";

fn snapshots_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("snapshots")
        .join("l2")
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
            .expect("serialize L2 value")
            .replace("\r\n", "\n")
    );

    if std::env::var("UPDATE_L2_SNAPSHOTS").as_deref() == Ok("1") {
        std::fs::create_dir_all(&dir).expect("create snapshots/l2 dir");
        std::fs::write(&path, actual.as_bytes()).expect("write L2 snapshot");
    }

    let expected_raw = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "Missing L2 golden snapshot `{}` ({e}). {COMPAT_HINT}",
            path.display()
        )
    });
    let expected = expected_raw.replace("\r\n", "\n");

    let _decoded: T = serde_json::from_str(&expected).unwrap_or_else(|e| {
        panic!("Failed to deserialize pinned L2 snapshot `{name}.json`: {e}\n{COMPAT_HINT}")
    });

    assert_eq!(
        actual, expected,
        "L2 golden snapshot mismatch for `{name}.json`!\n{COMPAT_HINT}"
    );

    // Forward-compat: injecting an unknown top-level field must still deserialize cleanly.
    let mut json_val: serde_json::Value =
        serde_json::from_str(&expected).expect("parse L2 golden JSON as Value");
    if let Some(obj) = json_val.as_object_mut() {
        obj.insert(
            "future_l2_optional_field".to_string(),
            serde_json::json!("compat-check"),
        );
        let augmented = serde_json::to_string(&json_val).expect("serialize augmented Value");
        let _: T = serde_json::from_str(&augmented).unwrap_or_else(|e| {
            panic!("L2 `{name}` failed forward-compat check with unknown field: {e}")
        });
    }
}

#[test]
fn l2_runner_requests_match_golden_snapshots() {
    let mut env = BTreeMap::new();
    env.insert("TERM".to_string(), "xterm-256color".to_string());
    assert_golden(
        "runner_start_pty",
        &RunnerRequest::StartPty {
            program: "/bin/bash".into(),
            args: vec!["-l".into()],
            working_dir: "/home/dev/repo".into(),
            env,
            cols: 120,
            rows: 40,
            scrollback_lines: Some(10_000),
        },
    );
    assert_golden(
        "runner_read_history",
        &RunnerRequest::ReadHistory {
            before_seq: Some(200),
            limit: 50,
            generation: Some(3),
        },
    );
    assert_golden(
        "runner_search_history",
        &RunnerRequest::SearchHistory {
            query: "ERROR".into(),
            case_sensitive: true,
            max_matches: Some(100),
        },
    );
    assert_golden(
        "runner_set_scrollback_lines",
        &RunnerRequest::SetScrollbackLines { lines: 20_000 },
    );
    assert_golden(
        "runner_attach_agent_bridge",
        &RunnerRequest::AttachAgentBridge,
    );
    assert_golden(
        "runner_write_input_internal",
        &RunnerRequest::WriteInput {
            data: b"Check pending Teammate team reports and continue.".to_vec(),
            internal: true,
            guard: None,
            write_token: None,
        },
    );
    assert_golden(
        "runner_write_input_guarded",
        &RunnerRequest::WriteInput {
            data: b"\r".to_vec(),
            internal: true,
            guard: Some(HumanIdleGuard {
                require_human_idle_ms: 60_000,
                require_clean_draft: true,
                expected_write_seq: Some(42),
            }),
            write_token: Some(7),
        },
    );
}

/// Older daemons omit `internal` (treated as human input) and older runners omit
/// `human_input` (callers must assume a human may be present).
#[test]
fn l2_idle_wakeup_fields_default_conservatively_for_older_peers() {
    let req: RunnerRequest =
        serde_json::from_str(r#"{"type":"write_input","data":[104,105]}"#).unwrap();
    assert!(matches!(
        req,
        RunnerRequest::WriteInput {
            internal: false,
            ..
        }
    ));
    assert!(matches!(req, RunnerRequest::WriteInput { guard: None, .. }));
    let human = serde_json::to_value(RunnerRequest::WriteInput {
        data: b"hi".to_vec(),
        internal: false,
        guard: None,
        write_token: None,
    })
    .unwrap();
    assert!(
        human.get("internal").is_none()
            && human.get("guard").is_none()
            && human.get("write_token").is_none(),
        "human writes keep the N-1 wire shape"
    );
    // A guard without `require_clean_draft` (older guarded sender) only checks silence.
    let req: RunnerRequest = serde_json::from_str(
        r#"{"type":"write_input","data":[13],"internal":true,"guard":{"require_human_idle_ms":5}}"#,
    )
    .unwrap();
    assert!(matches!(
        req,
        RunnerRequest::WriteInput {
            guard: Some(HumanIdleGuard {
                require_human_idle_ms: 5,
                require_clean_draft: false,
                expected_write_seq: None,
            }),
            ..
        }
    ));

    let old_info = std::fs::read_to_string(snapshots_dir().join("runner_info.json")).unwrap();
    let RunnerResponse::Info(info) = serde_json::from_str(&old_info).unwrap() else {
        panic!("runner_info snapshot is an Info response");
    };
    assert!(info.human_input.is_none());
    // A status without `write_seq` decodes as 0; a guard without `expected_write_seq` never
    // checks the write counter.
    let st: HumanInputStatus =
        serde_json::from_str(r#"{"human_idle_ms":1,"input_idle_ms":1,"draft_dirty":false}"#)
            .unwrap();
    assert_eq!(st.write_seq, 0);
    // Older runners never report a write token: no write is ever confirmed as the caller's.
    assert_eq!(st.last_write_token, None);
    assert!(matches!(
        req,
        RunnerRequest::WriteInput {
            write_token: None,
            ..
        }
    ));
    let unguarded = serde_json::to_value(HumanIdleGuard {
        require_human_idle_ms: 1,
        require_clean_draft: true,
        expected_write_seq: None,
    })
    .unwrap();
    assert!(unguarded.get("expected_write_seq").is_none());
}

#[test]
fn l2_runner_responses_and_descriptor_match_golden_snapshots() {
    let ts = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
    assert_golden(
        "runner_info",
        &RunnerResponse::Info(Box::new(RunnerInfo {
            runner_id: "runner-1".into(),
            pane_id: "pane-1".into(),
            pid: 4242,
            command: "/bin/bash".into(),
            working_dir: "/home/dev/repo".into(),
            running: true,
            exit_code: None,
            total_bytes_written: 1024,
            ring_start_offset: 0,
            detected_agent: Some("Copilot".into()),
            runner_version: Some("0.4.0".into()),
            executable_path: Some("/home/dev/.local/bin/tmate-runner".into()),
            build_mtime: Some(ts),
            started_at: Some(ts),
            vt_snapshot_supported: true,
            agent_http_addr: Some("127.0.0.1:41001".into()),
            agent_token: Some("tok-redacted".into()),
            total_history_lines: 250,
            history_oldest_seq: 10,
            history_generation: 3,
            scrollback_limit: 10_000,
            human_input: None,
        })),
    );
    assert_golden(
        "runner_info_human_input",
        &RunnerResponse::Info(Box::new(RunnerInfo {
            runner_id: "runner-1".into(),
            pane_id: "pane-1".into(),
            pid: 4242,
            command: "copilot".into(),
            working_dir: "/home/dev/repo".into(),
            running: true,
            exit_code: None,
            total_bytes_written: 1024,
            ring_start_offset: 0,
            detected_agent: Some("Copilot".into()),
            runner_version: Some("0.4.0".into()),
            executable_path: None,
            build_mtime: None,
            started_at: Some(ts),
            vt_snapshot_supported: true,
            agent_http_addr: None,
            agent_token: None,
            total_history_lines: 0,
            history_oldest_seq: 0,
            history_generation: 0,
            scrollback_limit: 10_000,
            human_input: Some(HumanInputStatus {
                human_idle_ms: 61_000,
                input_idle_ms: 5_000,
                draft_dirty: false,
                write_seq: 41,
                last_write_token: Some(7),
            }),
        })),
    );
    assert_golden(
        "runner_input_rejected",
        &RunnerResponse::InputRejected {
            human_input: HumanInputStatus {
                human_idle_ms: 800,
                input_idle_ms: 20,
                draft_dirty: true,
                write_seq: 43,
                last_write_token: None,
            },
        },
    );
    assert_golden(
        "runner_history_page",
        &RunnerResponse::HistoryPage {
            lines: vec![TerminalHistoryLine {
                seq: 199,
                ansi: "\x1b[32mPASS\x1b[0m".into(),
                wrapped: false,
            }],
            total_history_lines: 250,
            oldest_seq: 10,
            history_generation: 3,
            has_more: true,
        },
    );
    assert_golden(
        "runner_search_matches",
        &RunnerResponse::SearchMatches {
            matches: vec![TerminalHistoryMatch {
                seq: 199,
                col_start: 0,
                col_end: 4,
            }],
            total_history_lines: 250,
            oldest_seq: 10,
            history_generation: 3,
            truncated: false,
        },
    );
    assert_golden(
        "runner_descriptor",
        &RunnerDescriptor {
            runner_id: "runner-1".into(),
            pane_id: "pane-1".into(),
            endpoint: "/tmp/runner-1.sock".into(),
            pid: 4242,
            command: "/bin/bash".into(),
            working_dir: "/home/dev/repo".into(),
            agent_http_addr: Some("127.0.0.1:41001".into()),
            agent_token: Some("tok-redacted".into()),
        },
    );
}

#[test]
fn l2_agent_bridge_frames_match_golden_snapshots() {
    assert_golden(
        "bridge_http_request_head",
        &AgentBridgeRunnerFrame::HttpRequestHead {
            stream_id: 7,
            method: "POST".into(),
            path: "/mcp".into(),
            query: Some("pane=pane-1".into()),
            headers: vec![("content-type".into(), "application/json".into())],
            end_of_stream: false,
        },
    );
    assert_golden(
        "bridge_http_request_body",
        &AgentBridgeRunnerFrame::HttpRequestBody {
            stream_id: 7,
            chunk: vec![123, 125],
            end_of_stream: true,
        },
    );
    assert_golden(
        "bridge_http_request_cancel",
        &AgentBridgeRunnerFrame::HttpRequestCancel { stream_id: 7 },
    );
    assert_golden(
        "bridge_hook_event",
        &AgentBridgeRunnerFrame::HookEvent {
            seq: 12,
            query: Some("event=PreToolUse".into()),
            headers: vec![("content-type".into(), "application/json".into())],
            body: vec![123, 125],
            queued_at_ms: 1_760_000_000_000,
            expects_response: true,
        },
    );
    assert_golden(
        "bridge_hook_delivery",
        &AgentBridgeRunnerFrame::HookDelivery {
            seq: 12,
            delivered: true,
        },
    );
    assert_golden(
        "bridge_http_delivery",
        &AgentBridgeRunnerFrame::HttpDelivery {
            stream_id: 7,
            delivered: false,
        },
    );
    assert_golden(
        "bridge_http_response_head",
        &AgentBridgeDaemonFrame::HttpResponseHead {
            stream_id: 7,
            status: 200,
            reason: "OK".into(),
            headers: vec![("content-type".into(), "text/event-stream".into())],
            end_of_stream: false,
        },
    );
    assert_golden(
        "bridge_http_response_body",
        &AgentBridgeDaemonFrame::HttpResponseBody {
            stream_id: 7,
            chunk: vec![100, 97, 116, 97],
            end_of_stream: true,
        },
    );
    assert_golden(
        "bridge_http_response_error",
        &AgentBridgeDaemonFrame::HttpResponseError {
            stream_id: 7,
            status: 502,
            message: "daemon restarting".into(),
        },
    );
    assert_golden(
        "bridge_hook_response",
        &AgentBridgeDaemonFrame::HookResponse {
            seq: 12,
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: vec![123, 125],
        },
    );
    assert_golden(
        "bridge_hook_ack",
        &AgentBridgeDaemonFrame::HookAck { seq: 12 },
    );
}
