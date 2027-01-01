//! L2 Daemon ↔ Runner Protocol (`tmated` ↔ `tmate-runner`).
//!
//! # Isolation & Lifetime Invariant
//! - **Process-lifetime-bound compatibility**: `tmated` must speak L2 with every live older
//!   `tmate-runner` until the last old runner exits.
//! - **Zero L1/L3 references**: this module MUST NEVER reference L1 (`ClientRequest`,
//!   `ClientResponse`, `ClientEnvelope`, `DaemonEvent`, `DaemonStatus`) or L3 (`MeshFrame`,
//!   `VersionVector`, `CausalEvent`, `ServerRecord`, `WorkspaceRecord`, `PaneRecord`,
//!   `TeamRecord`) business types. Enforced by `l2_module_never_references_l1_or_l3_types`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tmate_domain::PaneId;

use crate::{ProtocolError, read_frame, write_frame};

/// A single styled scrollback line returned by both L2 (`RunnerResponse::HistoryPage`) and L1
/// (`ClientResponse::TerminalHistoryPage`). Neutral naming shared across both layers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalHistoryLine {
    /// Absolute monotonic 0-based line sequence within the current `history_generation`
    /// (`evicted_lines + index`, increasing toward newer lines). Normal ring eviction at the
    /// scrollback limit advances `oldest_seq` without shifting existing `seq` values or bumping
    /// `history_generation`.
    pub seq: u64,
    /// Self-contained ANSI SGR-encoded line text (no trailing CR/LF).
    pub ansi: String,
    /// `true` when this visual line soft-wrapped onto the following visual line.
    #[serde(default)]
    pub wrapped: bool,
}

/// A single match location within runner-authoritative scrollback history, shared across L1/L2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalHistoryMatch {
    /// Absolute line sequence number matching [`TerminalHistoryLine::seq`].
    pub seq: u64,
    /// Inclusive 0-based start column.
    pub col_start: u16,
    /// Exclusive 0-based end column.
    pub col_end: u16,
}

/// L2 Daemon ↔ Runner requests (`tmated` → `tmate-runner`).
///
/// - Core variants are frozen and additive-only (`#[serde(default)]`) so online upgrades that bump
///   L1/L3 `PROTOCOL_VERSION` keep live terminal panes attached without terminal loss.
/// - Unknown future variants deserialize to `Unknown` and receive `RunnerResponse::Unsupported`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunnerRequest {
    Hello {
        /// Protocol epoch (`1` for Epoch 1); missing (`0`) or mismatched epoch is Foreign.
        #[serde(default)]
        epoch: u32,
        #[serde(default = "crate::l0::default_l0_supported")]
        l0_supported: [u32; 2],
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        control_capabilities: Vec<String>,
    },
    GetInfo,
    ReadOutput {
        since_offset: u64,
        /// Optional long-poll wait budget in ms (event-driven via `Notify` in `tmate-runner`).
        /// Defaults to `None` for full L0 long-compat with older runners/daemons.
        #[serde(default)]
        wait_ms: Option<u64>,
    },
    WriteInput {
        data: Vec<u8>,
        /// `true` for writes originated by Teammate itself (dispatch payloads, interrupts, idle
        /// wakeup nudges). Omitted (older daemons) means human input, so a runner never
        /// under-reports human activity.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        internal: bool,
        /// Write only if the human-input state still satisfies this guard, checked atomically
        /// with the write; otherwise nothing is written and the runner answers `InputRejected`.
        /// Sent only to runners that report `RunnerInfo::human_input`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guard: Option<HumanIdleGuard>,
        /// Caller-chosen identity of this write. Reported back as
        /// [`HumanInputStatus::last_write_token`] once this write landed in full, until the
        /// next token-carrying write, so a caller whose answer was lost can tell whether its
        /// own write landed (and, with `write_seq`, whether anything was written since).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        write_token: Option<u64>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Two-phase PTY start: `tmated` queries runner's loopback HTTP endpoint & token via
    /// `GetInfo`, materializes per-pane agent wiring, and then starts the PTY child.
    StartPty {
        program: String,
        args: Vec<String>,
        working_dir: String,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
        cols: u16,
        rows: u16,
        /// Initial runner scrollback limit (`terminal.scrollback_lines`); avoids post-start race.
        #[serde(default)]
        scrollback_lines: Option<u32>,
    },
    /// Paginated read of runner-authoritative primary-screen scrollback history.
    ReadHistory {
        /// Exclusive upper bound using the runner's absolute monotonic line `seq`
        /// (`evicted_lines + index`). Omit to read the newest page.
        #[serde(default)]
        before_seq: Option<u64>,
        limit: u32,
        #[serde(default)]
        generation: Option<u64>,
    },
    /// Full primary-screen scrollback search (excludes alternate screen).
    SearchHistory {
        query: String,
        #[serde(default)]
        case_sensitive: bool,
        #[serde(default)]
        max_matches: Option<u32>,
    },
    /// Dynamically adjust the runner's scrollback limit without restarting the PTY child.
    SetScrollbackLines {
        lines: u32,
    },
    /// Upgrade this L2 IPC stream into the long-lived bidirectional Agent HTTP Forwarding
    /// & bounded Hook Queue Drain bridge.
    AttachAgentBridge,
    Terminate,
    #[serde(other)]
    Unknown,
}

/// Frames sent from `tmate-runner` to `tmated` over an attached L2 Agent Bridge stream.
/// Runner stays 100% content-agnostic: it forwards raw HTTP heads/chunks and opaque hook bodies.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentBridgeRunnerFrame {
    HttpRequestHead {
        stream_id: u64,
        method: String,
        path: String,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        end_of_stream: bool,
    },
    HttpRequestBody {
        stream_id: u64,
        chunk: Vec<u8>,
        #[serde(default)]
        end_of_stream: bool,
    },
    HttpRequestCancel {
        stream_id: u64,
    },
    HookEvent {
        seq: u64,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        #[serde(default)]
        queued_at_ms: i64,
        #[serde(default)]
        expects_response: bool,
    },
    /// Outcome of a sync `HookEvent`: `delivered` is `true` only when the daemon's
    /// `HookResponse` arrived in time and was written to the agent. Advertised via
    /// `agent_delivery_ack`; older daemons ignore it.
    HookDelivery {
        seq: u64,
        delivered: bool,
    },
    /// Outcome of writing a forwarded HTTP response (`HttpResponseHead`/`Body`) to the agent.
    HttpDelivery {
        stream_id: u64,
        delivered: bool,
    },
    #[serde(other)]
    Unknown,
}

/// Frames sent from `tmated` to `tmate-runner` over an attached L2 Agent Bridge stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentBridgeDaemonFrame {
    HttpResponseHead {
        stream_id: u64,
        status: u16,
        reason: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        end_of_stream: bool,
    },
    HttpResponseBody {
        stream_id: u64,
        chunk: Vec<u8>,
        #[serde(default)]
        end_of_stream: bool,
    },
    HttpResponseError {
        stream_id: u64,
        status: u16,
        message: String,
    },
    HookResponse {
        seq: u64,
        status: u16,
        #[serde(default)]
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    HookAck {
        seq: u64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerInfo {
    pub runner_id: String,
    pub pane_id: PaneId,
    pub pid: u32,
    pub command: String,
    pub working_dir: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub total_bytes_written: u64,
    pub ring_start_offset: u64,
    /// Coding agent CLI currently detected in this PTY's descendant process tree
    /// (e.g. `"Copilot"`, `"OpenCode"`, `"Claude"`).
    #[serde(default)]
    pub detected_agent: Option<String>,
    #[serde(default)]
    pub runner_version: Option<String>,
    #[serde(default)]
    pub executable_path: Option<String>,
    #[serde(default)]
    pub build_mtime: Option<DateTime<Utc>>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    /// `true` when this runner maintains a live `alacritty_terminal` VT screen snapshot for
    /// zero-scrambling reconnects; defaults to `false` for older `N-1` runners.
    #[serde(default)]
    pub vt_snapshot_supported: bool,
    /// Loopback HTTP/1.1 address (`127.0.0.1:<port>`) owned by this runner for Agent MCP & Hook access.
    #[serde(default)]
    pub agent_http_addr: Option<String>,
    /// Per-runner bearer token authenticating Agent HTTP requests (immutable for runner lifetime).
    #[serde(default)]
    pub agent_token: Option<String>,
    /// Current primary-screen scrollback line count retained by this runner.
    #[serde(default)]
    pub total_history_lines: u64,
    /// Absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
    #[serde(default)]
    pub history_oldest_seq: u64,
    /// Monotonic generation incremented on resize reflow, ED3 clear (`\e[3J`), or scrollback shrink.
    #[serde(default)]
    pub history_generation: u64,
    /// Effective scrollback limit (`terminal.scrollback_lines`) on this runner.
    #[serde(default)]
    pub scrollback_limit: u32,
    /// Human PTY input activity; `None` from older runners, which cannot tell human from
    /// Teammate-internal writes (callers must then assume a human may be present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_input: Option<HumanInputStatus>,
}

/// Preconditions for a guarded `WriteInput` (idle wakeup nudges never race a human).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanIdleGuard {
    /// Refuse unless no human byte arrived for at least this long.
    pub require_human_idle_ms: u64,
    /// Refuse while a human draft is unsent.
    #[serde(default)]
    pub require_clean_draft: bool,
    /// Refuse unless the runner's PTY write counter ([`HumanInputStatus::write_seq`]) still
    /// equals this value, i.e. no other write of any origin (human or Teammate-internal)
    /// landed since the caller's previous write or status read. Binds a multi-write submit
    /// (text, then Enter) into one uninterrupted sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_write_seq: Option<u64>,
}

/// Runner-observed human input activity (survives `tmated` restarts with the runner).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanInputStatus {
    /// Milliseconds since the last human write (or since the runner started, if none).
    pub human_idle_ms: u64,
    /// Milliseconds since the last write of any origin (or since the runner started).
    pub input_idle_ms: u64,
    /// The input line may hold unsent text: a human typed (or pasted) something not yet
    /// submitted (CR/LF) or discarded (Ctrl-C/U/D), or Teammate typed text it never submitted.
    pub draft_dirty: bool,
    /// Monotonic count of PTY writes of any origin since the runner started; every
    /// `WriteInput` that reaches the PTY adds exactly one.
    #[serde(default)]
    pub write_seq: u64,
    /// `write_token` of the latest token-carrying PTY write if it landed in full, `None` if it
    /// did not (or none ever carried one, or an older runner). Writes without a token leave it
    /// unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_write_token: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum RunnerResponse {
    HelloAck {
        /// Protocol epoch (`1` for Epoch 1); missing (`0`) or mismatched epoch is Foreign.
        #[serde(default)]
        epoch: u32,
        #[serde(default = "crate::l0::default_l0_version")]
        l0_version: u32,
        #[serde(default = "crate::l0::default_l0_supported")]
        l0_supported: [u32; 2],
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        control_capabilities: Vec<String>,
        runner_id: String,
    },
    Info(Box<RunnerInfo>),
    /// A guarded `WriteInput` was refused; nothing was written. Only sent in reply to a request
    /// carrying `guard`, so older daemons never see it.
    InputRejected {
        human_input: HumanInputStatus,
    },
    Output {
        next_offset: u64,
        data: Vec<u8>,
        exited: bool,
        exit_code: Option<i32>,
        /// Live working directory observed by `tmate-runner` (from OSC 7 / OSC 9;9 or OS cwd)
        /// piggybacked on non-empty output or exit frames to avoid periodic `GetInfo` polling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
        /// Live child agent detected by `tmate-runner` when `detected_agent_checked` is true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detected_agent: Option<String>,
        /// True when `detected_agent` was evaluated on this frame (distinguishes "cleared to
        /// None" from "omitted by an older runner").
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        detected_agent_checked: bool,
        /// Exit code reported by shell integration OSC 133 D within `(since_offset, next_offset]`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_command_exit_code: Option<i32>,
        /// Present only when `total_history_lines` changed since the previous frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_history_lines: Option<u64>,
        /// Present only when `history_oldest_seq` (`evicted_lines`) changed since the previous frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_oldest_seq: Option<u64>,
        /// Present only when `history_generation` changed since the previous frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_generation: Option<u64>,
    },
    HistoryPage {
        lines: Vec<TerminalHistoryLine>,
        total_history_lines: u64,
        /// Absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
        #[serde(default)]
        oldest_seq: u64,
        history_generation: u64,
        has_more: bool,
    },
    SearchMatches {
        matches: Vec<TerminalHistoryMatch>,
        total_history_lines: u64,
        /// Absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
        #[serde(default)]
        oldest_seq: u64,
        history_generation: u64,
        truncated: bool,
    },
    Ok,
    Unsupported {
        message: String,
    },
    Error {
        message: String,
    },
    #[serde(other)]
    Unknown,
}

/// Metadata written to `<runners_dir>/<runner_id>.json` so a restarted or upgraded `tmated`
/// can rediscover and re-attach every live `tmate-runner` seamlessly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerDescriptor {
    pub runner_id: String,
    pub pane_id: String,
    pub endpoint: String,
    pub pid: u32,
    pub command: String,
    pub working_dir: String,
    #[serde(default)]
    pub agent_http_addr: Option<String>,
    #[serde(default)]
    pub agent_token: Option<String>,
}

/// Platform-abstracted L2 runner IPC stream for long-lived connections (e.g. `AttachAgentBridge`).
#[cfg(unix)]
pub type RunnerIpcStream = tokio::net::UnixStream;

/// Platform-abstracted L2 runner IPC stream for long-lived connections (e.g. `AttachAgentBridge`).
#[cfg(windows)]
pub type RunnerIpcStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Connect to a live `tmate-runner` L2 IPC endpoint.
pub async fn connect_runner_stream(endpoint: &str) -> Result<RunnerIpcStream, ProtocolError> {
    #[cfg(unix)]
    {
        Ok(tokio::net::UnixStream::connect(endpoint).await?)
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        const ERROR_PIPE_BUSY: i32 = 231;
        let mut attempts = 0u32;
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(s) => return Ok(s),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 200 => {
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Client helper used by `tmated` to send a single request to a live `tmate-runner`
/// (works seamlessly both for newly spawned runners and re-attached runners after online upgrade).
pub async fn send_runner_request(
    endpoint: &str,
    req: &RunnerRequest,
) -> Result<RunnerResponse, ProtocolError> {
    let mut stream = connect_runner_stream(endpoint).await?;
    write_frame(&mut stream, req).await?;
    let resp: RunnerResponse = read_frame(&mut stream).await?;
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_l2_variants_deserialize_gracefully() {
        let req: RunnerRequest =
            serde_json::from_str(r#"{"type":"future_l2_req","extra":1}"#).unwrap();
        assert!(matches!(req, RunnerRequest::Unknown));

        let resp: RunnerResponse = serde_json::from_str(r#"{"kind":"future_l2_resp"}"#).unwrap();
        assert!(matches!(resp, RunnerResponse::Unknown));

        let rf: AgentBridgeRunnerFrame =
            serde_json::from_str(r#"{"type":"future_bridge_req"}"#).unwrap();
        assert!(matches!(rf, AgentBridgeRunnerFrame::Unknown));

        let df: AgentBridgeDaemonFrame =
            serde_json::from_str(r#"{"type":"future_bridge_resp"}"#).unwrap();
        assert!(matches!(df, AgentBridgeDaemonFrame::Unknown));
    }

    /// Epoch 1 §2 static isolation invariant: L2 (`crates/protocol/src/l2.rs`) must never
    /// reference L1 (`ClientRequest`/`ClientResponse`/`DaemonEvent`/`DaemonStatus`) or L3
    /// (`MeshFrame`/`VersionVector`/`CausalEvent`/`ServerRecord`/`WorkspaceRecord`/`PaneRecord`/
    /// `TeamRecord`) business types.
    #[test]
    fn l2_module_never_references_l1_or_l3_types() {
        let src = include_str!("l2.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let code_only: String = prod
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let forbidden = [
            "ClientRequest",
            "ClientResponse",
            "ClientEnvelope",
            "DaemonEvent",
            "DaemonStatus",
            "MeshFrame",
            "VersionVector",
            "CausalEvent",
            "ServerRecord",
            "ServerCapabilities",
            "WorkspaceRecord",
            "PaneRecord",
            "TeamRecord",
            "TeamMessage",
            "DispatchRecord",
            "TerminalChunk",
        ];
        for token in forbidden {
            assert!(
                !code_only.contains(token),
                "crates/protocol/src/l2.rs must not reference L1/L3 type `{token}`"
            );
        }
    }
}
