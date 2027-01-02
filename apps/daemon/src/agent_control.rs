//! Layer 1 (Hook Processing) & Layer 2 (Embedded MCP JSON-RPC 2.0 Server) hosted inside
//! `tmated` and fed exclusively over the L2 Agent Bridge from each `tmate-runner`.
//!
//! Security model (Epoch 1 §4):
//! - `tmated` holds NO Agent HTTP listener and NO global hook token.
//! - Each `tmate-runner` owns an ephemeral loopback HTTP/1.1 port (`127.0.0.1:<port>`) and a
//!   per-runner bearer token immutable for the runner's lifetime (>= agent lifetime).
//! - Pane identity is strictly bound to the L2 runner connection (`bound_pane_id`); forgeable
//!   `X-Tmate-Pane-Id` / `?pane=` values are never trusted.

use crate::handlers::panes::PaneUpdate;
use crate::team_reports::TeamReportLease;
use crate::{DAEMON_VERSION, TmatedEngine};
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tmate_agent_adapters::{
    format_agent_hook_response, parse_raw_agent_hook_payload, supports_hidden_context_injection,
};
use tmate_domain::{
    PaneRecord, PaneStatus, RuntimeKind, TargetAddr, TeamMessageAuthor, TeamPostIntent, new_id,
};
use tmate_protocol::{
    AgentBridgeDaemonFrame, AgentBridgeRunnerFrame, AgentDiagnosticEvent, AgentDiagnosticKind,
    AgentDiagnosticsSnapshot, AgentHookEvent, AgentHookEventKind, AgentHookResponse,
    ClientEnvelope, ClientRequest, ClientResponse, PROTOCOL_VERSION, PaneHookHealth,
    PaneHookHealthState, RunnerRequest, RunnerResponse, connect_runner_stream, read_frame,
    write_frame,
};
use tokio::sync::{broadcast, mpsc};

const MAX_QUEUED_CONTEXT_PER_SESSION: usize = 16;
const MAX_DIAGNOSTIC_EVENTS: usize = 200;
const SILENT_HOOK_WARNING_SECS: i64 = 30;

#[derive(Debug, Clone)]
pub struct QueuedContextItem {
    pub source: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
struct PaneDiagnosticCounters {
    agent_kind: String,
    hook_count: u64,
    injected_count: u64,
    mcp_call_count: u64,
    error_count: u64,
    last_hook_at: Option<chrono::DateTime<Utc>>,
    last_event: Option<String>,
}

#[derive(Debug, Default)]
struct DiagnosticsState {
    total_hooks: u64,
    total_injections: u64,
    total_mcp_calls: u64,
    total_errors: u64,
    per_pane: HashMap<String, PaneDiagnosticCounters>,
    recent_events: VecDeque<AgentDiagnosticEvent>,
}

const MAX_SEEN_HOOK_SEQS_PER_RUNNER: usize = 1024;

#[derive(Default)]
struct SeenHookWindow {
    set: HashSet<u64>,
    order: VecDeque<u64>,
}

/// Ordered agent turn lifecycle event broadcast on a single FIFO channel so
/// `TurnStarted` and `TurnCompleted` for the same pane always preserve causal order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEvent {
    Started(String),
    Completed(String),
    /// The agent session ended; always follows the session's final `Completed`.
    SessionEnded(String),
}

/// In-memory Layer 1/2 runtime state held by `TmatedEngine`.
pub struct AgentControlRuntime {
    pending_context: Mutex<HashMap<String, Vec<QueuedContextItem>>>,
    bootstrapped_panes: Mutex<HashSet<String>>,
    /// Per-runner bounded deduplication window for `(runner_id, seq)` hook deliveries.
    seen_hooks: Mutex<HashMap<String, SeenHookWindow>>,
    /// Panes currently inside an active agent turn (`TurnStarted` without `TurnCompleted`).
    in_turn_panes: Mutex<HashSet<String>>,
    /// Serializes "dedupe mark + apply" of runner-delivered hooks across bridges so a duplicate
    /// delivery can never observe the mark before the first delivery has been applied.
    hook_apply_lock: Mutex<()>,
    /// Latest Copilot OSC 7501 turn state per pane for the current session; while present it is
    /// authoritative for `agent_turn_active` and hooks only fall back when it is absent.
    osc_turns: Mutex<HashMap<String, bool>>,
    diagnostics: Mutex<DiagnosticsState>,
    turn_event_tx: broadcast::Sender<TurnEvent>,
}

impl Default for AgentControlRuntime {
    fn default() -> Self {
        let (turn_event_tx, _) = broadcast::channel(512);
        Self {
            pending_context: Mutex::new(HashMap::new()),
            bootstrapped_panes: Mutex::new(HashSet::new()),
            seen_hooks: Mutex::new(HashMap::new()),
            in_turn_panes: Mutex::new(HashSet::new()),
            hook_apply_lock: Mutex::new(()),
            osc_turns: Mutex::new(HashMap::new()),
            diagnostics: Mutex::new(DiagnosticsState::default()),
            turn_event_tx,
        }
    }
}

impl AgentControlRuntime {
    /// Records `(runner_id, seq)` as processed. Returns `true` if this is the first time
    /// seeing this hook sequence number for `runner_id`, or `false` if it is a duplicate replay.
    pub fn mark_hook_seen(&self, runner_id: &str, seq: u64) -> bool {
        let mut map = self
            .seen_hooks
            .lock()
            .expect("agent_control seen_hooks lock");
        let window = map.entry(runner_id.to_string()).or_default();
        if !window.set.insert(seq) {
            return false;
        }
        window.order.push_back(seq);
        while window.order.len() > MAX_SEEN_HOOK_SEQS_PER_RUNNER {
            if let Some(oldest) = window.order.pop_front() {
                window.set.remove(&oldest);
            }
        }
        true
    }
    /// Returns `true` the first time a session triggers scenario bootstrap injection.
    pub fn claim_first_turn_bootstrap(&self, pane_id: &str) -> bool {
        let mut set = self
            .bootstrapped_panes
            .lock()
            .expect("agent_control bootstrapped_panes lock");
        set.insert(pane_id.to_string())
    }
    pub fn enqueue_context(&self, pane_id: &str, text: String, source: Option<String>) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut map = self
            .pending_context
            .lock()
            .expect("agent_control pending_context lock");
        let queue = map.entry(pane_id.to_string()).or_default();
        if queue.len() >= MAX_QUEUED_CONTEXT_PER_SESSION {
            queue.remove(0);
        }
        queue.push(QueuedContextItem {
            source: source.filter(|s| !s.trim().is_empty()),
            text: trimmed.to_string(),
        });
    }

    /// Sources of queued dispatch context per pane (`dispatch:<id>`), waiting for a turn.
    pub(crate) fn pending_dispatch_context_sources(&self) -> Vec<(String, Vec<String>)> {
        let map = self
            .pending_context
            .lock()
            .expect("agent_control pending_context lock");
        map.iter()
            .filter_map(|(pane, items)| {
                let sources: Vec<String> = items
                    .iter()
                    .filter_map(|i| i.source.clone())
                    .filter(|s| s.starts_with("dispatch:"))
                    .collect();
                (!sources.is_empty()).then(|| (pane.clone(), sources))
            })
            .collect()
    }

    pub fn drain_context(&self, pane_id: &str) -> Option<String> {
        self.drain_context_with_sources(pane_id)
            .map(|(text, _)| text)
    }

    /// Like [`Self::drain_context`], also returning the delivered items' sources.
    pub fn drain_context_with_sources(&self, pane_id: &str) -> Option<(String, Vec<String>)> {
        let items = {
            let mut map = self
                .pending_context
                .lock()
                .expect("agent_control pending_context lock");
            map.remove(pane_id)?
        };
        if items.is_empty() {
            return None;
        }
        let mut lines = vec!["[Teammate Context]".to_string()];
        let mut sources = Vec::new();
        for item in items {
            if let Some(src) = item.source {
                lines.push(format!("- ({src}) {}", item.text));
                sources.push(src);
            } else {
                lines.push(format!("- {}", item.text));
            }
        }
        Some((lines.join("\n"), sources))
    }

    pub fn notify_turn_started(&self, pane_id: &str) {
        if !pane_id.is_empty() {
            let mut set = self
                .in_turn_panes
                .lock()
                .expect("agent_control in_turn_panes lock");
            set.insert(pane_id.to_string());
        }
        let _ = self
            .turn_event_tx
            .send(TurnEvent::Started(pane_id.to_string()));
    }

    pub fn is_in_turn(&self, pane_id: &str) -> bool {
        let set = self
            .in_turn_panes
            .lock()
            .expect("agent_control in_turn_panes lock");
        set.contains(pane_id)
    }

    pub fn notify_turn_completed(&self, pane_id: &str) {
        if !pane_id.is_empty() {
            let mut set = self
                .in_turn_panes
                .lock()
                .expect("agent_control in_turn_panes lock");
            set.remove(pane_id);
        }
        let _ = self
            .turn_event_tx
            .send(TurnEvent::Completed(pane_id.to_string()));
    }

    /// The agent session ended: completes any open turn, then announces the end so per-session
    /// state (e.g. idle wakeup readiness) is not inherited by the next session.
    pub fn notify_session_ended(&self, pane_id: &str) {
        self.notify_turn_completed(pane_id);
        let _ = self
            .turn_event_tx
            .send(TurnEvent::SessionEnded(pane_id.to_string()));
    }

    /// Drop per-pane in-memory turn tracking once the pane is no longer live.
    pub fn forget_pane(&self, pane_id: &str) {
        self.in_turn_panes
            .lock()
            .expect("agent_control in_turn_panes lock")
            .remove(pane_id);
        self.clear_osc_turn(pane_id);
    }

    pub(crate) fn set_osc_turn(&self, pane_id: &str, active: bool) {
        self.osc_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pane_id.to_string(), active);
    }

    pub(crate) fn osc_turn(&self, pane_id: &str) -> Option<bool> {
        self.osc_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(pane_id)
            .copied()
    }

    /// Forget the OSC state when its Copilot session ended, a new session began, or the output
    /// stream had a gap (missed bytes may have hidden a state change).
    pub(crate) fn clear_osc_turn(&self, pane_id: &str) {
        self.osc_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pane_id);
    }

    pub fn subscribe_turn_events(&self) -> broadcast::Receiver<TurnEvent> {
        self.turn_event_tx.subscribe()
    }

    /// Record a strictly sanitized, metadata-only Layer 1 Hook or Layer 2 MCP diagnostic event.
    pub fn record_diagnostic(&self, mut ev: AgentDiagnosticEvent) {
        if ev.timestamp.is_none() {
            ev.timestamp = Some(Utc::now());
        }
        let mut diag = self.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        match ev.kind {
            AgentDiagnosticKind::Hook => {
                diag.total_hooks = diag.total_hooks.saturating_add(1);
                if ev.injected_context {
                    diag.total_injections = diag.total_injections.saturating_add(1);
                }
            }
            AgentDiagnosticKind::Mcp => {
                diag.total_mcp_calls = diag.total_mcp_calls.saturating_add(1);
            }
        }
        if !ev.ok {
            diag.total_errors = diag.total_errors.saturating_add(1);
        }

        if !ev.pane_id.is_empty() {
            let entry = diag.per_pane.entry(ev.pane_id.clone()).or_default();
            if !ev.agent_kind.is_empty() && ev.agent_kind != "unknown" {
                entry.agent_kind = ev.agent_kind.clone();
            }
            match ev.kind {
                AgentDiagnosticKind::Hook => {
                    entry.hook_count = entry.hook_count.saturating_add(1);
                    if ev.injected_context {
                        entry.injected_count = entry.injected_count.saturating_add(1);
                    }
                    entry.last_hook_at = ev.timestamp;
                    entry.last_event = Some(ev.action.clone());
                }
                AgentDiagnosticKind::Mcp => {
                    entry.mcp_call_count = entry.mcp_call_count.saturating_add(1);
                    if entry.last_event.is_none() {
                        entry.last_event = Some(ev.action.clone());
                    }
                }
            }
            if !ev.ok {
                entry.error_count = entry.error_count.saturating_add(1);
            }
        }

        if diag.recent_events.len() >= MAX_DIAGNOSTIC_EVENTS {
            diag.recent_events.pop_front();
        }
        diag.recent_events.push_back(ev);
    }

    /// Build a live, local-only Hook & MCP observability snapshot across local sessions.
    pub fn snapshot_diagnostics(
        &self,
        local_panes: &[PaneRecord],
        endpoint_active: bool,
    ) -> AgentDiagnosticsSnapshot {
        let diag = self.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        let now = Utc::now();
        let mut panes = Vec::new();
        let mut silent_warning_count = 0u64;

        for sess in local_panes {
            let counters = diag.per_pane.get(&sess.id);
            let is_active = sess.status.is_live();
            let hook_count = counters.map(|c| c.hook_count).unwrap_or(0);
            let mcp_call_count = counters.map(|c| c.mcp_call_count).unwrap_or(0);
            if !is_active && hook_count == 0 && mcp_call_count == 0 {
                continue;
            }

            let hook_capable = is_hook_capable_pane(sess);
            let age_secs = now.signed_duration_since(sess.created_at).num_seconds();
            let state = if hook_count > 0 {
                PaneHookHealthState::Connected
            } else if is_active && hook_capable && age_secs >= SILENT_HOOK_WARNING_SECS {
                silent_warning_count = silent_warning_count.saturating_add(1);
                PaneHookHealthState::SilentWarning
            } else {
                PaneHookHealthState::NoHooks
            };

            let agent_kind = counters
                .filter(|c| !c.agent_kind.is_empty())
                .map(|c| c.agent_kind.clone())
                .or_else(|| sess.detected_agent.clone())
                .unwrap_or_else(|| format!("{:?}", sess.runtime));

            panes.push(PaneHookHealth {
                pane_id: sess.id.clone(),
                title: sess.title.clone(),
                agent_kind,
                state,
                hook_count,
                injected_count: counters.map(|c| c.injected_count).unwrap_or(0),
                mcp_call_count,
                error_count: counters.map(|c| c.error_count).unwrap_or(0),
                last_hook_at: counters.and_then(|c| c.last_hook_at),
                last_event: counters.and_then(|c| c.last_event.clone()),
            });
        }

        // Newest events first, capped at 100 entries for responsive UI rendering.
        let recent_events = diag.recent_events.iter().rev().take(100).cloned().collect();

        AgentDiagnosticsSnapshot {
            endpoint_active,
            total_hooks: diag.total_hooks,
            total_injections: diag.total_injections,
            total_mcp_calls: diag.total_mcp_calls,
            total_errors: diag.total_errors,
            silent_warning_count,
            panes,
            recent_events,
        }
    }
}

fn is_hook_capable_pane(sess: &PaneRecord) -> bool {
    if matches!(
        sess.runtime,
        RuntimeKind::CopilotCli
            | RuntimeKind::ClaudeCode
            | RuntimeKind::CodexCli
            | RuntimeKind::GeminiCli
            | RuntimeKind::OpenCode
    ) {
        return true;
    }
    sess.detected_agent.as_deref().is_some_and(|a| {
        let lc = a.to_ascii_lowercase();
        lc.contains("copilot")
            || lc.contains("claude")
            || lc.contains("codex")
            || lc.contains("gemini")
            || lc.contains("opencode")
    })
}

/// Connect to a live `tmate-runner` L2 IPC endpoint, upgrade to the bidirectional Agent Bridge,
/// drain any hooks queued during a `tmated` restart, and transparently serve forwarded MCP HTTP streams.
pub async fn run_runner_agent_bridge(
    engine: Arc<TmatedEngine>,
    runner_id: String,
    pane_id: String,
    endpoint: String,
) {
    let mut stream = match connect_runner_stream(&endpoint).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(
                runner_id = %runner_id,
                pane_id = %pane_id,
                "failed to open L2 agent bridge to runner: {e}"
            );
            return;
        }
    };
    if write_frame(&mut stream, &RunnerRequest::AttachAgentBridge)
        .await
        .is_err()
    {
        return;
    }
    match read_frame::<_, RunnerResponse>(&mut stream).await {
        Ok(RunnerResponse::Ok) => {}
        _ => return,
    }

    let delivery_reports = engine
        .ensure_runner_control_caps(&endpoint)
        .await
        .iter()
        .any(|c| c == tmate_protocol::CAP_AGENT_DELIVERY_ACK);
    let waits: Option<Arc<Mutex<DeliveryWaits>>> =
        delivery_reports.then(|| Arc::new(Mutex::new(DeliveryWaits::default())));
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::unbounded_channel::<BridgeOut>();

    let write_task = async move {
        while let Some(out) = rx.recv().await {
            let written = write_frame(&mut writer, &out.frame).await.is_ok();
            // COMPAT(sunset: v0.6.0, scope: l2, reason: runners without CAP_AGENT_DELIVERY_ACK confirm on write; keep while such a runner can still be live)
            // Legacy runners only: confirm once written, else the lease returns to pending.
            if let Some(pending) = out.lease
                && written
                && !pending.cancel.is_cancelled()
            {
                pending.lease.confirm();
            }
            if !written {
                break;
            }
        }
    };

    struct PendingHttpReq {
        method: String,
        path: String,
        query: Option<String>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    // Also runs when this task is aborted (bridge replaced, daemon shutdown).
    let teardown = BridgeTeardown {
        waits: waits.clone(),
        inflight: Mutex::new(HashMap::new()),
    };
    let read_task = async {
        let mut pending_reqs: HashMap<u64, PendingHttpReq> = HashMap::new();
        while let Ok(frame) = read_frame::<_, AgentBridgeRunnerFrame>(&mut reader).await {
            match frame {
                AgentBridgeRunnerFrame::HookEvent {
                    seq,
                    query,
                    body,
                    expects_response,
                    ..
                } => {
                    // Hold the apply lock across "mark seen + apply" so a replayed duplicate on a
                    // reconnected bridge waits until the first delivery is applied (sync section).
                    let apply_guard = engine
                        .agent_control
                        .hook_apply_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let reply: BridgeOut = if !engine.agent_control.mark_hook_seen(&runner_id, seq)
                    {
                        // Duplicate snapshot replay for an already-applied (runner_id, seq).
                        if expects_response {
                            AgentBridgeDaemonFrame::HookResponse {
                                seq,
                                status: 200,
                                headers: vec![(
                                    "Content-Type".to_string(),
                                    "application/json".to_string(),
                                )],
                                body: b"{}".to_vec(),
                            }
                            .into()
                        } else {
                            AgentBridgeDaemonFrame::HookAck { seq }.into()
                        }
                    } else {
                        let hook_reply = match (expects_response, &waits) {
                            (false, _) => HookReply::Replay,
                            (true, Some(_)) => HookReply::AwaitDelivery,
                            (true, None) => HookReply::Unconfirmed,
                        };
                        let (status, headers, resp_body, lease) = handle_runner_hook_event_with(
                            &engine,
                            &pane_id,
                            query.as_deref(),
                            &body,
                            hook_reply,
                        );
                        if let (Some(lease), Some(waits)) = (lease, &waits) {
                            let mut w = waits.lock().expect("delivery waits");
                            if !w.closed {
                                w.hooks.insert(seq, lease);
                            }
                        }
                        if expects_response {
                            AgentBridgeDaemonFrame::HookResponse {
                                seq,
                                status,
                                headers,
                                body: resp_body,
                            }
                            .into()
                        } else {
                            AgentBridgeDaemonFrame::HookAck { seq }.into()
                        }
                    };
                    drop(apply_guard);
                    if tx.send(reply).is_err() {
                        break;
                    }
                }
                AgentBridgeRunnerFrame::HttpRequestHead {
                    stream_id,
                    method,
                    path,
                    query,
                    headers,
                    end_of_stream,
                } => {
                    if end_of_stream {
                        let eng = Arc::clone(&engine);
                        let pid = pane_id.clone();
                        let reply_tx = tx.clone();
                        let cancel = track_http_stream(&teardown.inflight, stream_id);
                        let waits = waits.clone();
                        tokio::spawn(async move {
                            dispatch_forwarded_http(
                                eng,
                                &pid,
                                stream_id,
                                &method,
                                &path,
                                query.as_deref(),
                                &headers,
                                &[],
                                reply_tx,
                                cancel,
                                waits,
                            )
                            .await;
                        });
                    } else {
                        pending_reqs.insert(
                            stream_id,
                            PendingHttpReq {
                                method,
                                path,
                                query,
                                headers,
                                body: Vec::new(),
                            },
                        );
                    }
                }
                AgentBridgeRunnerFrame::HttpRequestBody {
                    stream_id,
                    chunk,
                    end_of_stream,
                } => {
                    if let Some(req) = pending_reqs.get_mut(&stream_id) {
                        req.body.extend_from_slice(&chunk);
                    }
                    if end_of_stream && let Some(req) = pending_reqs.remove(&stream_id) {
                        let eng = Arc::clone(&engine);
                        let pid = pane_id.clone();
                        let reply_tx = tx.clone();
                        let cancel = track_http_stream(&teardown.inflight, stream_id);
                        let waits = waits.clone();
                        tokio::spawn(async move {
                            dispatch_forwarded_http(
                                eng,
                                &pid,
                                stream_id,
                                &req.method,
                                &req.path,
                                req.query.as_deref(),
                                &req.headers,
                                &req.body,
                                reply_tx,
                                cancel,
                                waits,
                            )
                            .await;
                        });
                    }
                }
                AgentBridgeRunnerFrame::HttpRequestCancel { stream_id } => {
                    pending_reqs.remove(&stream_id);
                    let cancel = teardown
                        .inflight
                        .lock()
                        .expect("inflight streams")
                        .remove(&stream_id);
                    if let Some(cancel) = cancel {
                        cancel.cancel();
                    }
                    if let Some(waits) = &waits {
                        waits
                            .lock()
                            .expect("delivery waits")
                            .http
                            .remove(&stream_id);
                    }
                }
                AgentBridgeRunnerFrame::HookDelivery { seq, delivered } => {
                    let lease = waits
                        .as_ref()
                        .and_then(|w| w.lock().expect("delivery waits").hooks.remove(&seq));
                    if let Some(lease) = lease
                        && delivered
                    {
                        lease.confirm();
                    }
                }
                AgentBridgeRunnerFrame::HttpDelivery {
                    stream_id,
                    delivered,
                } => {
                    let lease = waits
                        .as_ref()
                        .and_then(|w| w.lock().expect("delivery waits").http.remove(&stream_id));
                    if let Some(lease) = lease
                        && delivered
                    {
                        lease.confirm();
                    }
                }
                AgentBridgeRunnerFrame::Unknown => {}
            }
        }
    };

    tokio::select! {
        _ = write_task => {}
        _ = read_task => {}
    }
}

/// When a bridge ends no delivery report can arrive any more: stop in-flight MCP handlers
/// (inbox waits) and return every unconfirmed lease to pending at once, instead of when the
/// last long-running handler holding the shared table finishes.
pub(crate) struct BridgeTeardown {
    pub(crate) waits: Option<Arc<Mutex<DeliveryWaits>>>,
    pub(crate) inflight: Mutex<HashMap<u64, Arc<StreamCancel>>>,
}

impl Drop for BridgeTeardown {
    fn drop(&mut self) {
        let inflight =
            std::mem::take(&mut *self.inflight.lock().unwrap_or_else(|e| e.into_inner()));
        for cancel in inflight.values() {
            cancel.cancel();
        }
        if let Some(waits) = &self.waits {
            let released = waits.lock().unwrap_or_else(|e| e.into_inner()).close();
            drop(released);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_forwarded_http(
    engine: Arc<TmatedEngine>,
    bound_pane_id: &str,
    stream_id: u64,
    method: &str,
    path: &str,
    query: Option<&str>,
    headers: &[(String, String)],
    body: &[u8],
    tx: mpsc::UnboundedSender<BridgeOut>,
    cancel: Arc<StreamCancel>,
    waits: Option<Arc<Mutex<DeliveryWaits>>>,
) {
    let ctx = McpCallCtx {
        lease: std::cell::RefCell::new(None),
        cancel: Arc::clone(&cancel),
    };
    let ((status, reason, resp_headers, resp_body), lease) = MCP_CALL_CTX
        .scope(ctx, async {
            let resp = handle_runner_http_request(
                &engine,
                bound_pane_id,
                method,
                path,
                query,
                headers,
                body,
            )
            .await;
            let lease = MCP_CALL_CTX.with(|c| c.lease.borrow_mut().take());
            (resp, lease)
        })
        .await;
    let lease = match (lease, waits) {
        (Some(lease), Some(waits)) => {
            // Confirmed by the runner's `HttpDelivery`; a cancel racing with this insert
            // drops the lease either here or in the reader.
            let mut w = waits.lock().expect("delivery waits");
            if !w.closed && !cancel.is_cancelled() {
                w.http.insert(stream_id, lease);
            }
            None
        }
        (Some(lease), None) => Some(PendingConfirm { lease, cancel }),
        (None, _) => None,
    };
    let empty_body = resp_body.is_empty();
    let (head_lease, body_lease) = if empty_body {
        (lease, None)
    } else {
        (None, lease)
    };
    let _ = tx.send(BridgeOut {
        frame: AgentBridgeDaemonFrame::HttpResponseHead {
            stream_id,
            status,
            reason,
            headers: resp_headers,
            end_of_stream: empty_body,
        },
        lease: head_lease,
    });
    if !empty_body {
        let _ = tx.send(BridgeOut {
            frame: AgentBridgeDaemonFrame::HttpResponseBody {
                stream_id,
                chunk: resp_body,
                end_of_stream: true,
            },
            lease: body_lease,
        });
    }
}

/// Warning for a report that reached nobody, so the posting agent notices it.
fn chat_only_notice(msg: &tmate_domain::TeamMessage) -> Option<&'static str> {
    (msg.is_report()
        && msg.intent != Some(TeamPostIntent::Decision)
        && msg.report_recipients.is_empty())
    .then_some(
        "NOT DELIVERED to anyone: no @mention and no verifiable request to reply to, so it stays in chat only. Repost with @member or reply_to_dispatch_id to reach someone.",
    )
}

/// Longest `tmate_team_inbox` wait that still answers inside the runner's MCP budget.
pub(crate) const MCP_MAX_TAKE_WAIT_S: u64 = 20;

/// How a hook response reaches the agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookReply {
    /// Consumed in-process by the caller.
    Immediate,
    /// Replay of a queued hook: the agent already received `{}`.
    Replay,
    /// The runner reports whether the response reached the agent (`HookDelivery`).
    AwaitDelivery,
    /// Older runner without delivery reports: no Team reports are injected (the inbox and
    /// Desktop unread state still surface them).
    Unconfirmed,
}

impl HookReply {
    fn awaits_response(self) -> bool {
        self != HookReply::Replay
    }

    fn may_inject_reports(self) -> bool {
        matches!(self, HookReply::Immediate | HookReply::AwaitDelivery)
    }
}

/// Team report leases waiting for the runner's delivery report, per bridge connection.
/// Dropped (reports back to pending) when the bridge disconnects.
#[derive(Default)]
pub(crate) struct DeliveryWaits {
    hooks: HashMap<u64, TeamReportLease>,
    pub(crate) http: HashMap<u64, TeamReportLease>,
    /// The bridge is gone: late handlers drop their lease instead of parking it.
    closed: bool,
}

impl DeliveryWaits {
    fn close(&mut self) -> Vec<TeamReportLease> {
        self.closed = true;
        self.hooks
            .drain()
            .chain(self.http.drain())
            .map(|(_, lease)| lease)
            .collect()
    }
}

/// One frame for the runner plus the Team reports it hands to the agent, if any.
struct BridgeOut {
    frame: AgentBridgeDaemonFrame,
    lease: Option<PendingConfirm>,
}

impl From<AgentBridgeDaemonFrame> for BridgeOut {
    fn from(frame: AgentBridgeDaemonFrame) -> Self {
        Self { frame, lease: None }
    }
}

/// Legacy runners: confirm once the response frame was written, unless cancelled.
struct PendingConfirm {
    lease: TeamReportLease,
    cancel: Arc<StreamCancel>,
}

/// Cancellation of one forwarded MCP stream by the runner.
#[derive(Default)]
pub(crate) struct StreamCancel {
    cancelled: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl StreamCancel {
    pub(crate) fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

fn track_http_stream(
    inflight: &Mutex<HashMap<u64, Arc<StreamCancel>>>,
    stream_id: u64,
) -> Arc<StreamCancel> {
    let mut inflight = inflight.lock().expect("inflight streams");
    // Entries whose handler finished hold the only remaining reference.
    inflight.retain(|_, c| Arc::strong_count(c) > 1);
    let cancel = Arc::new(StreamCancel::default());
    inflight.insert(stream_id, Arc::clone(&cancel));
    cancel
}

/// Per forwarded MCP call: where a Team report lease is parked until the response is
/// written, and the runner's cancellation of the call.
struct McpCallCtx {
    lease: std::cell::RefCell<Option<TeamReportLease>>,
    cancel: Arc<StreamCancel>,
}

tokio::task_local! {
    static MCP_CALL_CTX: McpCallCtx;
}

/// Park `lease` on the current forwarded MCP call until its response is confirmed delivered
/// (runner `HttpDelivery`, or written for legacy runners); a lost or cancelled response drops
/// it. Several hand-offs in one MCP request share the response, so one lease. Without a
/// forwarded call there is no later delivery report: confirm now.
fn park_until_response_delivered(lease: TeamReportLease) {
    let mut slot = Some(lease);
    let _ = MCP_CALL_CTX.try_with(|c| {
        let mut parked = c.lease.borrow_mut();
        match (parked.as_mut(), slot.take()) {
            (Some(cur), Some(next)) => cur.absorb(next),
            (None, next) => *parked = next,
            (Some(_), None) => {}
        }
    });
    if let Some(lease) = slot {
        lease.confirm();
    }
}

/// Process a Layer 1 Hook event forwarded from a runner over L2.
/// Pane identity is strictly bound to `bound_pane_id` (never from `?pane=` or headers).
pub fn handle_runner_hook_event(
    engine: &TmatedEngine,
    bound_pane_id: &str,
    query: Option<&str>,
    body: &[u8],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let (status, headers, body, lease) =
        handle_runner_hook_event_with(engine, bound_pane_id, query, body, HookReply::Immediate);
    if let Some(lease) = lease {
        lease.confirm();
    }
    (status, headers, body)
}

/// Hook HTTP reply (`status`, `headers`, `body`) plus Team reports awaiting confirmation.
type HookHttpReply = (u16, Vec<(String, String)>, Vec<u8>, Option<TeamReportLease>);

/// [`handle_runner_hook_event`] for a transport that confirms injected Team reports itself.
pub(crate) fn handle_runner_hook_event_with(
    engine: &TmatedEngine,
    bound_pane_id: &str,
    query: Option<&str>,
    body: &[u8],
    reply: HookReply,
) -> HookHttpReply {
    let started = Instant::now();
    let params = parse_query_params(query);
    let agent_hint = params.get("agent").map(String::as_str);

    let raw: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(e) => {
                engine
                    .agent_control
                    .record_diagnostic(AgentDiagnosticEvent {
                        timestamp: Some(Utc::now()),
                        kind: AgentDiagnosticKind::Hook,
                        pane_id: bound_pane_id.to_string(),
                        agent_kind: agent_hint.unwrap_or("unknown").to_string(),
                        action: "parse_error".to_string(),
                        tool_name: None,
                        injected_context: false,
                        duration_ms: Some(started.elapsed().as_millis() as u64),
                        ok: false,
                        error_code: Some("invalid_json".to_string()),
                    });
                let err = serde_json::to_vec(&json!({ "error": format!("invalid json: {e}") }))
                    .unwrap_or_default();
                return (
                    400,
                    vec![("Content-Type".to_string(), "application/json".to_string())],
                    err,
                    None,
                );
            }
        }
    };

    let mut event = parse_raw_agent_hook_payload(agent_hint, Some(bound_pane_id), &raw);
    // Strictly enforce runner-bound pane identity regardless of any payload fields.
    event.pane_id = bound_pane_id.to_string();
    let (resp, lease) = engine.process_agent_hook_event_with(&event, reply);
    let action = event
        .kind
        .map(hook_kind_label)
        .unwrap_or("unknown")
        .to_string();
    let known_kind = event.kind.is_some();
    engine
        .agent_control
        .record_diagnostic(AgentDiagnosticEvent {
            timestamp: Some(Utc::now()),
            kind: AgentDiagnosticKind::Hook,
            pane_id: event.pane_id.clone(),
            agent_kind: event.agent_kind.clone(),
            action,
            tool_name: event.tool_name.clone(),
            injected_context: resp.additional_context.is_some(),
            duration_ms: Some(started.elapsed().as_millis() as u64),
            ok: resp.ok && known_kind,
            error_code: if !known_kind {
                Some("unknown_hook_event".to_string())
            } else if !resp.ok {
                Some("hook_rejected".to_string())
            } else {
                None
            },
        });
    let formatted = format_agent_hook_response(
        &event.agent_kind,
        event.kind,
        event.raw_event_name.as_deref(),
        &resp,
    );
    let bytes = serde_json::to_vec(&formatted).unwrap_or_else(|_| b"{}".to_vec());
    (
        200,
        vec![("Content-Type".to_string(), "application/json".to_string())],
        bytes,
        lease,
    )
}

/// Process a transparently forwarded HTTP request (MCP JSON-RPC) from a runner over L2.
/// Pane identity is strictly bound to `bound_pane_id` (no `X-Tmate-Pane-Id` header trust).
pub async fn handle_runner_http_request(
    engine: &Arc<TmatedEngine>,
    bound_pane_id: &str,
    method: &str,
    path: &str,
    _query: Option<&str>,
    headers: &[(String, String)],
    body: &[u8],
) -> (u16, String, Vec<(String, String)>, Vec<u8>) {
    if path != "/mcp" && !path.starts_with("/mcp/") {
        let bytes = serde_json::to_vec(&json!({ "error": format!("unknown path: {path}") }))
            .unwrap_or_default();
        return (
            404,
            "Not Found".to_string(),
            vec![("Content-Type".to_string(), "application/json".to_string())],
            bytes,
        );
    }

    if !method.eq_ignore_ascii_case("POST") {
        let bytes =
            serde_json::to_vec(&json!({ "error": "only POST is supported" })).unwrap_or_default();
        return (
            405,
            "Method Not Allowed".to_string(),
            vec![("Content-Type".to_string(), "application/json".to_string())],
            bytes,
        );
    }

    let started = Instant::now();
    let req: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            engine
                .agent_control
                .record_diagnostic(AgentDiagnosticEvent {
                    timestamp: Some(Utc::now()),
                    kind: AgentDiagnosticKind::Mcp,
                    pane_id: bound_pane_id.to_string(),
                    agent_kind: "mcp".to_string(),
                    action: "parse_error".to_string(),
                    tool_name: None,
                    injected_context: false,
                    duration_ms: Some(started.elapsed().as_millis() as u64),
                    ok: false,
                    error_code: Some("jsonrpc_parse_error".to_string()),
                });
            let bytes = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {e}") }
            }))
            .unwrap_or_default();
            return (
                400,
                "Bad Request".to_string(),
                vec![("Content-Type".to_string(), "application/json".to_string())],
                bytes,
            );
        }
    };

    let mcp_method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let mcp_tool = if mcp_method == "tools/call" {
        req.get("params")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
    } else {
        None
    };

    let resp = handle_mcp_jsonrpc(engine, req, Some(bound_pane_id)).await;
    let err_code = resp
        .as_ref()
        .and_then(|p| p.get("error"))
        .and_then(|e| e.get("code"))
        .and_then(Value::as_i64)
        .map(|c| format!("rpc_{c}"))
        .or_else(|| {
            resp.as_ref()
                .and_then(|p| p.get("result"))
                .and_then(|r| r.get("isError"))
                .and_then(Value::as_bool)
                .filter(|&is_err| is_err)
                .map(|_| "tool_error".to_string())
        });
    engine
        .agent_control
        .record_diagnostic(AgentDiagnosticEvent {
            timestamp: Some(Utc::now()),
            kind: AgentDiagnosticKind::Mcp,
            pane_id: bound_pane_id.to_string(),
            agent_kind: "mcp".to_string(),
            action: mcp_method,
            tool_name: mcp_tool,
            injected_context: false,
            duration_ms: Some(started.elapsed().as_millis() as u64),
            ok: err_code.is_none(),
            error_code: err_code,
        });

    let mut resp_headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("mcp-session-id")
            || k.eq_ignore_ascii_case("mcp-protocol-version")
        {
            resp_headers.push((k.clone(), v.clone()));
        }
    }

    match resp {
        Some(payload) => {
            let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
            resp_headers.push(("Content-Length".to_string(), bytes.len().to_string()));
            (200, "OK".to_string(), resp_headers, bytes)
        }
        None => (202, "Accepted".to_string(), resp_headers, Vec::new()),
    }
}

/// Pure owner-side hook state machine for one pane. Returns whether the record changed.
///
/// A tool event outside an active turn re-arms the turn only when the persisted record shows
/// the turn was *not* explicitly closed (see [`pane_turn_closed`]), so late tool events after an
/// explicit end never revive it, even across a daemon restart.
///
/// `osc_turn` is the current Copilot session's OSC 7501 state, if observed. It then decides
/// whether a turn is in progress, so late hooks and a missing end hook (Ctrl+C) cannot override it.
fn apply_hook_event_to_pane(
    sess: &mut PaneRecord,
    event: &AgentHookEvent,
    osc_turn: Option<bool>,
) -> bool {
    // An exited/closed pane is final: late or replayed hooks must not revive it.
    if !sess.status.is_live() {
        return false;
    }
    let turn_closed = pane_turn_closed(sess);
    let osc_turn = osc_turn.filter(|_| crate::agent_osc::is_copilot_pane(sess));
    let mut changed = false;
    if sess.detected_agent.is_none()
        && !event.agent_kind.is_empty()
        && event.agent_kind != "unknown"
    {
        sess.detected_agent = Some(display_agent_name(&event.agent_kind).to_string());
        changed = true;
    }

    match event.kind {
        Some(AgentHookEventKind::SessionStarted) => {
            // Only genuinely new sessions reach here (mid-session SessionStart such as
            // compaction is mapped to Notification). A new session waits for input; pending
            // approval / credential states are left to their own resolution events.
            if sess.status == PaneStatus::Starting || sess.status == PaneStatus::Running {
                sess.status = PaneStatus::Idle;
            }
            sess.active_tool = None;
            sess.agent_turn_active = false;
            changed = true;
        }
        Some(AgentHookEventKind::TurnStarted) => {
            sess.unread_completed = false;
            if osc_turn != Some(false) {
                sess.status = PaneStatus::Running;
                sess.agent_turn_active = true;
            } else if sess.status == PaneStatus::NeedsApproval {
                // A new turn proves the previous turn's approval prompt is gone.
                sess.status = PaneStatus::Idle;
            }
            changed = true;
        }
        Some(AgentHookEventKind::ToolStarted) => {
            if osc_turn.unwrap_or(sess.agent_turn_active || !turn_closed) {
                sess.status = PaneStatus::Running;
                sess.agent_turn_active = true;
                sess.active_tool = event.tool_name.clone();
                changed = true;
            }
        }
        Some(AgentHookEventKind::ToolFinished) => {
            if sess.agent_turn_active {
                sess.status = PaneStatus::Running;
            }
            sess.active_tool = None;
            changed = true;
        }
        Some(AgentHookEventKind::ApprovalRequested) => {
            sess.status = PaneStatus::NeedsApproval;
            if event.tool_name.is_some() {
                sess.active_tool = event.tool_name.clone();
            }
            changed = true;
        }
        Some(AgentHookEventKind::TurnCompleted) => {
            sess.active_tool = None;
            sess.unread_completed = true;
            // A still-attached background task keeps Copilot working after the turn ends, but
            // the ended turn's approval prompt is gone either way.
            if osc_turn != Some(true) {
                sess.status = PaneStatus::Idle;
                sess.agent_turn_active = false;
            } else if sess.status == PaneStatus::NeedsApproval {
                sess.status = PaneStatus::Running;
            }
            changed = true;
        }
        Some(AgentHookEventKind::SessionEnded) => {
            if sess.runtime == tmate_domain::RuntimeKind::LoginShell {
                // A manually launched agent exited back to the Login Shell; keep the
                // shell pane running and clear `detected_agent`.
                sess.detected_agent = None;
                sess.status = PaneStatus::Running;
            } else {
                sess.status = PaneStatus::Completed;
            }
            sess.active_tool = None;
            sess.agent_turn_active = false;
            changed = true;
        }
        Some(AgentHookEventKind::Notification) => {
            // A SessionStart demoted to Notification (compaction / missing source) never touches
            // an in-flight turn, but a pane still `Starting` has no turn yet: the agent is up and
            // waiting for input, as with a genuinely new session.
            let is_session_start = event
                .raw_event_name
                .as_deref()
                .and_then(tmate_agent_adapters::hooks::map_vendor_event_name)
                == Some(AgentHookEventKind::SessionStarted);
            if is_session_start && sess.status == PaneStatus::Starting && !sess.agent_turn_active {
                sess.status = PaneStatus::Idle;
                changed = true;
            }
        }
        None => {}
    }

    changed
}

/// Whether the persisted record shows the last turn boundary was an explicit end. Derived only
/// from owner-persisted fields so it survives a daemon restart:
/// - `TurnCompleted` and a genuinely new `SessionStarted` leave the pane `Idle` (or keep a
///   pending approval / credential state);
/// - `SessionEnded` back to a Login Shell (or a confirmed process exit) clears `detected_agent`.
///
/// A record still `Starting`/`Running` with a detected agent but no active turn (e.g. upgraded
/// mid-turn from a daemon that never persisted the flag) is *not* closed, so a tool event may
/// re-arm it.
fn pane_turn_closed(sess: &PaneRecord) -> bool {
    if sess.agent_turn_active {
        return false;
    }
    let agent_present = sess
        .detected_agent
        .as_deref()
        .is_some_and(|a| !a.trim().is_empty());
    let busy_status = sess.status == PaneStatus::Starting || sess.status == PaneStatus::Running;
    !(busy_status && agent_present)
}

impl TmatedEngine {
    /// Apply a normalized Layer 1 [`AgentHookEvent`] to session state, event bus,
    /// deterministic Team Chat turn completion, and invisible `additionalContext` draining.
    /// Process a hook whose response is consumed in-process (tests, direct callers): any
    /// injected Team reports are confirmed immediately.
    pub fn process_agent_hook_event(&self, event: &AgentHookEvent) -> AgentHookResponse {
        let (response, lease) = self.process_agent_hook_event_with(event, HookReply::Immediate);
        if let Some(lease) = lease {
            lease.confirm();
        }
        response
    }

    /// Process a hook and report how its response will reach the agent. Hidden context is
    /// only injected when a response is still awaited in time; Team reports injected into it
    /// are returned as a lease that the transport confirms once the response left in time.
    pub(crate) fn process_agent_hook_event_with(
        &self,
        event: &AgentHookEvent,
        reply: HookReply,
    ) -> (AgentHookResponse, Option<TeamReportLease>) {
        let mut lease = None;
        let mut response = AgentHookResponse {
            ok: true,
            ..Default::default()
        };

        if !event.pane_id.is_empty() {
            // Atomic read-modify-write on the latest record (serialized with runner probes and
            // output metadata) so a concurrent whole-record write can never revert this turn.
            if let PaneUpdate::Failed(err) = self.update_local_pane(&event.pane_id, |sess| {
                if matches!(
                    event.kind,
                    Some(AgentHookEventKind::SessionStarted | AgentHookEventKind::SessionEnded)
                ) {
                    self.agent_control.clear_osc_turn(&event.pane_id);
                }
                let osc_turn = self.agent_control.osc_turn(&event.pane_id);
                apply_hook_event_to_pane(sess, event, osc_turn)
            }) {
                tracing::warn!(pane_id = %event.pane_id, error = %err, "failed to persist agent hook state");
            }
            match event.kind {
                Some(AgentHookEventKind::TurnStarted) => {
                    self.agent_control.notify_turn_started(&event.pane_id);
                }
                Some(AgentHookEventKind::TurnCompleted) => {
                    self.agent_control.notify_turn_completed(&event.pane_id);
                }
                Some(AgentHookEventKind::SessionEnded) => {
                    self.agent_control.notify_session_ended(&event.pane_id);
                }
                _ => {}
            }
        }

        if !event.pane_id.is_empty()
            && supports_hidden_context_injection(&event.agent_kind, event.kind)
        {
            self.enqueue_dynamic_scenario_context(event);
            // A replayed hook (agent already got `{}`) keeps queued context for the next one.
            if reply.awaits_response() {
                let queued = self
                    .agent_control
                    .drain_context_with_sources(&event.pane_id)
                    .map(|(text, sources)| {
                        self.on_context_delivered(&sources);
                        text
                    });
                let reports = if reply.may_inject_reports() {
                    self.reserve_team_reports_as_context(&event.pane_id)
                        .map(|(text, l)| {
                            lease = Some(l);
                            text
                        })
                } else {
                    None
                };
                response.additional_context = match (queued, reports) {
                    (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
                    (a, b) => a.or(b),
                };
            }
        }

        self.emit_event(
            "pane.hook_event",
            &event.pane_id,
            format!(
                "Agent hook {:?} ({}) on {}",
                event.kind, event.agent_kind, event.pane_id
            ),
            json!({
                "pane_id": event.pane_id,
                "agent_kind": event.agent_kind,
                "kind": event.kind,
                "tool_name": event.tool_name,
                "summary": event.summary,
                "injected_context": response.additional_context.is_some(),
            }),
        );

        (response, lease)
    }

    /// Scenario-aware dynamic context injection (zero-noise pull-first):
    /// 1. First turn only: concise Teammate interop hint + Self-Evolve rules (when in a
    ///    Self-Evolve worktree/session).
    /// 2. Lazy Mesh freshness on `TurnStarted`: ONLY when the user prompt explicitly mentions
    ///    a remote Mesh server, attach a 1-line live status snapshot of that server.
    fn enqueue_dynamic_scenario_context(&self, event: &AgentHookEvent) {
        let Ok(Some(sess)) = self.store.get_pane(&event.pane_id) else {
            return;
        };

        if self
            .agent_control
            .claim_first_turn_bootstrap(&event.pane_id)
        {
            let interop = format!(
                "Teammate pane {} (workspace '{}'). When you need cross-server state or other panes, call MCP tmate_list_servers or tmate_list_panes on demand. Tab/pane numbers are reused after close, so resolve addresses right before acting and use pane_id (pane-...) for references kept across steps.",
                sess.addr(),
                sess.workspace_name
            );
            self.agent_control.enqueue_context(
                &event.pane_id,
                interop,
                Some("teammate-interop".to_string()),
            );

            let lower_dir = sess.working_dir.to_ascii_lowercase();
            let lower_title = sess.title.to_ascii_lowercase();
            if lower_dir.contains("self-evolve")
                || lower_title.contains("self-evolve")
                || lower_title.contains("self-improve")
            {
                self.agent_control.enqueue_context(
                    &event.pane_id,
                    "Self-Evolve guardrails: keep crate boundaries (apps/desktop & apps/ctl communicate via tmate-client only; apps/runner has no SQLite/Mesh/GUI), mark new protocol fields #[serde(default)], add en+zh-CN i18n keys, and trial daemon/protocol changes in --sandbox.".to_string(),
                    Some("self-evolve".to_string()),
                );
            }
        }

        // Lazy Mesh topology freshness: only inject when the user's prompt mentions a remote peer.
        if event.kind == Some(AgentHookEventKind::TurnStarted)
            && let Some(prompt) = event.summary.as_deref()
            && !prompt.trim().is_empty()
            && let Ok(servers) = self.store.list_servers()
        {
            let lower_prompt = prompt.to_ascii_lowercase();
            let mut mentioned = Vec::new();
            for srv in servers {
                if srv.id == "local" || srv.id == sess.server_id {
                    continue;
                }
                let id_lc = srv.id.to_ascii_lowercase();
                let name_lc = srv.display_name.to_ascii_lowercase();
                let matched_id = !id_lc.is_empty() && lower_prompt.contains(&id_lc);
                let matched_name =
                    !name_lc.is_empty() && name_lc.len() >= 3 && lower_prompt.contains(&name_lc);
                if matched_id || matched_name {
                    let agents = if srv.capabilities.detected_agents.is_empty() {
                        "none".to_string()
                    } else {
                        srv.capabilities.detected_agents.join(",")
                    };
                    mentioned.push(format!(
                        "{}={:?} ({}/{}, agents: {})",
                        srv.id, srv.status, srv.capabilities.os, srv.capabilities.arch, agents
                    ));
                }
            }
            if !mentioned.is_empty() {
                self.agent_control.enqueue_context(
                    &event.pane_id,
                    format!("Live Mesh peer status: {}", mentioned.join("; ")),
                    Some("mesh-topology".to_string()),
                );
            }
        }
    }
}

fn hook_kind_label(kind: AgentHookEventKind) -> &'static str {
    match kind {
        AgentHookEventKind::SessionStarted => "session_started",
        AgentHookEventKind::TurnStarted => "turn_started",
        AgentHookEventKind::ToolStarted => "tool_started",
        AgentHookEventKind::ToolFinished => "tool_finished",
        AgentHookEventKind::ApprovalRequested => "approval_requested",
        AgentHookEventKind::TurnCompleted => "turn_completed",
        AgentHookEventKind::SessionEnded => "session_ended",
        AgentHookEventKind::Notification => "notification",
    }
}

fn display_agent_name(slug: &str) -> &str {
    match slug.to_ascii_lowercase().as_str() {
        "copilot" => "Copilot",
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "opencode" => "OpenCode",
        _ => slug,
    }
}

// ============================================================================
// Layer 2: Embedded Loopback MCP JSON-RPC 2.0 Server (`POST /mcp`)
// ============================================================================

async fn handle_mcp_jsonrpc(
    engine: &Arc<TmatedEngine>,
    req: Value,
    caller_pane: Option<&str>,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no `id`) do not expect a JSON-RPC response body.
    if id.is_none() && method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "teammate-mcp",
                    "version": DAEMON_VERSION
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": mcp_tool_definitions()
            }
        })),
        "tools/call" => {
            let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (text, is_error) = execute_mcp_tool(engine, tool_name, &args, caller_pane).await;
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "isError": is_error
                }
            }))
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

fn mcp_tool_definitions() -> Value {
    let mut defs = json!([
        {
            "name": "tmate_list_servers",
            "description": "List live Teammate Mesh servers (local + remote servers) with their online status, OS/arch, and detected coding agents. Call on demand before cross-server operations.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "tmate_list_panes",
            "description": "List live Teammate panes across local and remote Mesh servers with their hierarchical server/w/t/p addresses and status. Tab/pane numbers are reused after close, so the process behind an address can change: resolve it (list panes/team) right before acting, and use the pane ID (pane-...) for references kept across steps.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "server_id": {
                        "type": "string",
                        "description": "Optional server_id filter (e.g. 'local' or a remote Mesh server id)."
                    }
                }
            }
        },
        {
            "name": "tmate_read_pane",
            "description": "Read the clean recent terminal output tail of a local or remote Mesh pane.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Pane hierarchical address (e.g. 'local/w1/t1/p1' or 'bmg-dev/w1/t2') or pane_id. Tab/pane numbers are reused after close, so the process behind an address can change: resolve it (list panes/team) right before acting, and use the pane ID (pane-...) for references kept across steps."
                    },
                    "lines": {
                        "type": "integer",
                        "description": "Maximum trailing lines to return (default 80, max 400)."
                    }
                },
                "required": ["target"]
            }
        },
        {
            "name": "tmate_team_post",
            "description": "Post a report into a Teammate Team Chat. Reports never type into any terminal: @mentioned members, or the member whose request you are answering, receive it as hidden context on their next turn (or via tmate_team_inbox). Unaddressed reports without a verifiable reply stay in chat only. Set dispatch=true only to deliberately hand work to @mentioned members as a tracked terminal prompt (hop guard and approval apply).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "team_id": { "type": "string", "description": "Target Team ID." },
                    "body": { "type": "string", "description": "Message body (supports @alias mentions)." },
                    "author": { "type": "string", "description": "Optional display name for the sending agent." },
                    "dispatch": { "type": "boolean", "description": "Explicitly dispatch work to @mentioned members as a terminal prompt (default false = non-interrupting report)." },
                    "decision": { "type": "boolean", "description": "Ask the user to approve or reject via Needs You; the answer returns to your pane as a report. Mutually exclusive with dispatch." },
                    "reply_to_message_id": { "type": "string", "description": "Optional Team message ID (tmsg-...) this report answers." },
                    "reply_to_dispatch_id": { "type": "string", "description": "Optional dispatch ID (dsp-...) this report answers; must have been delivered to your pane." }
                },
                "required": ["team_id", "body"]
            }
        },
        {
            "name": "tmate_team_inbox",
            "description": "Take Team reports addressed to your pane that have not been delivered yet; they are marked delivered once this response is sent. Optionally wait (event-driven, no polling) up to wait_s seconds for the next report.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wait_s": { "type": "integer", "description": "Optional seconds to wait for a report when none is pending (max 20)." }
                }
            }
        },
        {
            "name": "tmate_dispatch_pane",
            "description": "Create a tracked Dispatch to deliver context or a prompt to another Teammate pane across the Mesh. Always returns a dispatch_id along with the resolved pane_id and addr. Defaults to 'context' mode (queued additionalContext injection on next hook turn); use mode='pty' to enqueue for the pane PTY.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Pane hierarchical address (e.g. 'local/w1/t1') or pane_id. Tab/pane numbers are reused after close, so the process behind an address can change: resolve it (list panes/team) right before acting, and use the pane ID (pane-...) for references kept across steps."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Prompt or context text to deliver (max 64 KiB)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["context", "pty"],
                        "description": "Delivery mode: 'context' (invisible additionalContext queue, default) or 'pty' (queued PTY submission with delivery acknowledgement)."
                    },
                    "deadline_s": {
                        "type": "integer",
                        "description": "Optional timeout in seconds. When exceeded, the Dispatch is marked Failed(timeout) without sending Ctrl-C."
                    },
                    "parent_dispatch_id": {
                        "type": "string",
                        "description": "Optional parent dispatch_id for delegation tracking."
                    }
                },
                "required": ["target", "prompt"]
            }
        },
        {
            "name": "tmate_await_dispatch",
            "description": "Block on an event-driven wait until any specified Dispatch reaches a terminal status (Done, Failed, Cancelled) or timeout_s expires. Never polls; returns current status, output_excerpt, and duration on completion or timeout.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dispatch_id": {
                        "type": "string",
                        "description": "Single dispatch_id to wait for."
                    },
                    "dispatch_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of dispatch_ids to wait for (returns when any reaches a terminal status)."
                    },
                    "timeout_s": {
                        "type": "integer",
                        "description": "Maximum wait duration in seconds (default 60, max 600)."
                    }
                }
            }
        },
        {
            "name": "tmate_list_dispatches",
            "description": "List Dispatches with their current status, target pane_id/addr, and quiet duration.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "origin": {
                        "type": "string",
                        "enum": ["me", "all"],
                        "description": "Filter by origin: 'me' (dispatches created by this pane, default) or 'all'."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["queued", "sent", "running", "undelivered", "done", "failed", "cancelled", "active", "terminal"],
                        "description": "Optional status filter."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of dispatches to return (default 50, max 200)."
                    }
                }
            }
        },
        {
            "name": "tmate_cancel_dispatch",
            "description": "Cancel a non-terminal Dispatch by dispatch_id (removes it from queue or stops tracking).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dispatch_id": {
                        "type": "string",
                        "description": "The dispatch_id to cancel."
                    }
                },
                "required": ["dispatch_id"]
            }
        },
        {
            "name": "tmate_open_pane",
            "description": "Open a new terminal or coding-agent pane on the local server or a remote Mesh server, optionally running an initial command in its PTY.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "server_id": {
                        "type": "string",
                        "description": "Target server_id ('local' or a remote Mesh server id; defaults to 'local')."
                    },
                    "working_dir": {
                        "type": "string",
                        "description": "Working directory on the target server (defaults to '~')."
                    },
                    "runtime": {
                        "type": "string",
                        "enum": ["shell", "copilot", "opencode", "claude", "codex", "gemini", "devcontainer"],
                        "description": "Runtime to launch inside the new pane (default 'shell')."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional tab/pane display title."
                    },
                    "workspace_name": {
                        "type": "string",
                        "description": "Optional workspace display name when creating a new workspace."
                    },
                    "workspace_id": {
                        "type": "string",
                        "description": "Optional existing workspace selector ('ws-...' or 'wN') to open the new tab/pane inside. Mutually exclusive with new_workspace."
                    },
                    "new_workspace": {
                        "type": "boolean",
                        "description": "When true, always create a new workspace even if another workspace already uses the same directory. Mutually exclusive with workspace_id."
                    },
                    "tab_num": {
                        "type": "integer",
                        "description": "Optional 1-based tab number to split inside workspace_id."
                    },
                    "initial_command": {
                        "type": "string",
                        "description": "Optional command to write + submit (CR) to the newly opened pane PTY."
                    },
                    "task": {
                        "type": "string",
                        "description": "Optional task for the new child pane. Teammate sends it as a launch Dispatch once the pane is ready and returns its dispatch_id; its first line (truncated) becomes the task title and default tab title."
                    },
                    "parent": {
                        "type": "string",
                        "description": "Parent pane (pane_id or address) of the new pane; defaults to the calling pane. The parent must be on the same server as the caller. When the parent exits, its children are closed."
                    },
                    "no_parent": {
                        "type": "boolean",
                        "description": "When true, open an independent pane with no parent (it keeps running after the caller exits)."
                    },
                    "close_when_done": {
                        "type": "boolean",
                        "description": "Close the child pane automatically once its task finished and the parent received the result."
                    }
                }
            }
        },
        {
            "name": "tmate_await_children",
            "description": "Block (event-driven, never polls) until child panes of the calling pane change. mode 'any' returns children that finished, failed, exited, or are blocked (needs approval / waiting for a credential) that you have not seen yet; mode 'all' returns once every child is done. Each child has pane_id, task_title, status, output_excerpt, blocked.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["any", "all"],
                        "description": "'any' (default) or 'all'."
                    },
                    "timeout_s": {
                        "type": "integer",
                        "description": "Maximum wait duration in seconds (default 60, max 600)."
                    }
                }
            }
        },
        {
            "name": "tmate_list_children",
            "description": "List child panes of the calling pane with their task title, status, and blocked reason.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "recursive": {
                        "type": "boolean",
                        "description": "When true, include all descendants (each item carries its depth and parent_pane_id)."
                    }
                }
            }
        }
    ]);
    if let Some(arr) = defs.as_array_mut() {
        arr.extend(crate::handlers::team_mcp::team_mcp_tool_definitions());
        arr.extend(crate::handlers::todos::todo_mcp_tool_definitions());
    }
    defs
}

async fn execute_mcp_tool(
    engine: &Arc<TmatedEngine>,
    tool_name: &str,
    args: &Value,
    caller_pane: Option<&str>,
) -> (String, bool) {
    if let Some(result) =
        crate::handlers::todos::execute_todo_mcp_tool(engine, tool_name, args, caller_pane)
    {
        return result;
    }
    if let Some(result) =
        crate::handlers::team_mcp::execute_team_mcp_tool(engine, tool_name, args, caller_pane)
    {
        return result;
    }
    match tool_name {
        "tmate_list_servers" => {
            let servers = engine.store.list_servers().unwrap_or_default();
            let rows: Vec<Value> = servers
                .into_iter()
                .map(|s| {
                    json!({
                        "id": s.id,
                        "display_name": s.display_name,
                        "source": s.source,
                        "status": s.status,
                        "os": s.capabilities.os,
                        "arch": s.capabilities.arch,
                        "detected_agents": s.capabilities.detected_agents,
                        "daemon_version": s.daemon_version,
                    })
                })
                .collect();
            (
                serde_json::to_string_pretty(&json!({ "servers": rows }))
                    .unwrap_or_else(|_| "{}".to_string()),
                false,
            )
        }
        "tmate_list_panes" => {
            let server_filter = args
                .get("server_id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let sessions = engine.store.list_panes().unwrap_or_default();
            let rows: Vec<Value> = sessions
                .into_iter()
                .filter(|s| {
                    server_filter
                        .as_deref()
                        .is_none_or(|f| s.server_id.eq_ignore_ascii_case(f))
                })
                .map(|s| {
                    json!({
                        "pane_id": s.id,
                        "addr": s.addr().to_string(),
                        "server_id": s.server_id,
                        "workspace_name": s.workspace_name,
                        "title": s.title,
                        "runtime": s.runtime,
                        "detected_agent": s.detected_agent,
                        "status": s.status,
                        "active_tool": s.active_tool,
                        "unread_completed": s.unread_completed,
                        "working_dir": s.working_dir,
                    })
                })
                .collect();
            (
                serde_json::to_string_pretty(&json!({ "panes": rows }))
                    .unwrap_or_else(|_| "{}".to_string()),
                false,
            )
        }
        "tmate_read_pane" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ("missing required argument 'target'".to_string(), true);
            };
            let max_lines = args
                .get("lines")
                .and_then(Value::as_u64)
                .unwrap_or(80)
                .clamp(1, 400) as usize;
            let Some(sess) = resolve_pane_target(engine, target) else {
                return (format!("pane '{target}' not found"), true);
            };
            match engine
                .handle_request(wrap_envelope(ClientRequest::ReadTerminal {
                    pane_id: sess.id.clone(),
                    since_offset: 0,
                    wait_ms: Some(0),
                }))
                .await
            {
                ClientResponse::Terminal(chunk) => {
                    let raw = String::from_utf8_lossy(&chunk.data);
                    let cleaned = strip_ansi_sequences(&raw);
                    let all_lines: Vec<&str> = cleaned.lines().collect();
                    let start = all_lines.len().saturating_sub(max_lines);
                    let tail = all_lines[start..].join("\n");
                    (
                        serde_json::to_string_pretty(&json!({
                            "pane_id": sess.id,
                            "addr": sess.addr().to_string(),
                            "status": sess.status,
                            "exited": chunk.exited,
                            "output": tail,
                        }))
                        .unwrap_or(tail),
                        false,
                    )
                }
                ClientResponse::Error { message, .. } => (message, true),
                _ => ("unexpected response reading terminal".to_string(), true),
            }
        }
        "tmate_team_post" => {
            let Some(team_id) = args.get("team_id").and_then(Value::as_str) else {
                return ("missing required argument 'team_id'".to_string(), true);
            };
            let Some(body) = args.get("body").and_then(Value::as_str) else {
                return ("missing required argument 'body'".to_string(), true);
            };
            let author_label = args
                .get("author")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Agent")
                .to_string();
            let author = TeamMessageAuthor::Member {
                server_id: "local".to_string(),
                pane_id: caller_pane.unwrap_or("mcp").to_string(),
                label: author_label,
            };
            let dispatch = args.get("dispatch").and_then(Value::as_bool) == Some(true);
            let decision = args.get("decision").and_then(Value::as_bool) == Some(true);
            if dispatch && decision {
                return (
                    "tmate_team_post: 'dispatch' and 'decision' are mutually exclusive".to_string(),
                    true,
                );
            }
            let opt_str = |key: &str| {
                args.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            match engine
                .handle_request(wrap_envelope(ClientRequest::SendTeamMessage {
                    team_id: team_id.to_string(),
                    body: body.to_string(),
                    mentions: Vec::new(),
                    author: Some(author),
                    reply_to_message_id: opt_str("reply_to_message_id"),
                    hop_depth: 1,
                    intent: Some(if dispatch {
                        TeamPostIntent::Dispatch
                    } else if decision {
                        TeamPostIntent::Decision
                    } else {
                        TeamPostIntent::Report
                    }),
                    reply_to_dispatch_id: opt_str("reply_to_dispatch_id"),
                }))
                .await
            {
                ClientResponse::TeamMessage(msg) => {
                    let mut out = json!({
                        "message_id": msg.id,
                        "team_id": msg.team_id,
                        "dispatches": msg.dispatches.len(),
                        "report_recipients": msg.report_recipients,
                    });
                    if let Some(note) = chat_only_notice(&msg) {
                        out["notice"] = json!(note);
                    }
                    (
                        serde_json::to_string_pretty(&out).unwrap_or_else(|_| "ok".to_string()),
                        false,
                    )
                }
                ClientResponse::Error { message, .. } => (message, true),
                _ => ("unexpected response posting team message".to_string(), true),
            }
        }
        "tmate_team_inbox" => {
            let Some(pane_id) = caller_pane.filter(|p| !p.is_empty()) else {
                return (
                    "tmate_team_inbox requires a Teammate pane".to_string(),
                    true,
                );
            };
            let wait_ms = args
                .get("wait_s")
                .and_then(Value::as_u64)
                .map(|s| s.min(MCP_MAX_TAKE_WAIT_S).saturating_mul(1000));
            let cancel = MCP_CALL_CTX.try_with(|c| Arc::clone(&c.cancel)).ok();
            let take = engine.take_team_reports_leased(pane_id.to_string(), wait_ms, None);
            let (resp, lease) = match cancel {
                // The runner gave up on this call: never hand reports to an abandoned wait.
                Some(cancel) => tokio::select! {
                    r = take => r,
                    _ = cancel.cancelled() => {
                        return ("cancelled".to_string(), true);
                    }
                },
                None => take.await,
            };
            if let Some(lease) = lease {
                park_until_response_delivered(lease);
            }
            match resp {
                ClientResponse::TeamReports(reports) => (
                    serde_json::to_string_pretty(&json!({ "reports": reports }))
                        .unwrap_or_else(|_| "ok".to_string()),
                    false,
                ),
                ClientResponse::Error { message, .. } => (message, true),
                _ => ("unexpected response taking team reports".to_string(), true),
            }
        }
        "tmate_dispatch_pane" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ("missing required argument 'target'".to_string(), true);
            };
            let Some(prompt) = args.get("prompt").and_then(Value::as_str) else {
                return ("missing required argument 'prompt'".to_string(), true);
            };
            let mode_str = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("context");
            let mode = match mode_str {
                "context" => tmate_domain::DispatchMode::Context,
                "pty" => tmate_domain::DispatchMode::Pty,
                other => {
                    return (
                        format!("unsupported mode '{other}' (expected 'context' or 'pty')"),
                        true,
                    );
                }
            };
            let deadline_s = args
                .get("deadline_s")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let parent_dispatch_id = args
                .get("parent_dispatch_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let Some(sess) = resolve_pane_target(engine, target) else {
                return (format!("pane '{target}' not found"), true);
            };
            let origin = match caller_pane {
                Some(pane_id) if !pane_id.is_empty() => tmate_domain::DispatchOrigin::Mcp {
                    caller_pane_id: pane_id.to_string(),
                },
                _ => tmate_domain::DispatchOrigin::Cli,
            };

            match engine
                .handle_create_dispatch(
                    crate::dispatch::CreateDispatchParams {
                        target_pane_id: sess.id.clone(),
                        payload: prompt.to_string(),
                        mode,
                        origin,
                        deadline_s,
                        parent_dispatch_id,
                        dispatch_id: None,
                    },
                    None,
                )
                .await
            {
                ClientResponse::Dispatch(d) => (
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "dispatch_id": d.id,
                        "status": d.status,
                        "mode": mode_str,
                        "pane_id": d.resolved_pane_id,
                        "addr": if d.resolved_addr.is_empty() { sess.addr().to_string() } else { d.resolved_addr },
                        "server_id": d.resolved_server_id,
                    }))
                    .unwrap_or_else(|_| "ok".to_string()),
                    false,
                ),
                ClientResponse::Error { code, message } => (format!("{code}: {message}"), true),
                _ => ("unexpected response creating dispatch".to_string(), true),
            }
        }
        "tmate_await_dispatch" => {
            let mut ids: Vec<String> = Vec::new();
            if let Some(single) = args
                .get("dispatch_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ids.push(single.to_string());
            }
            if let Some(arr) = args.get("dispatch_ids").and_then(Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
                        && !ids.iter().any(|existing| existing == s)
                    {
                        ids.push(s.to_string());
                    }
                }
            }
            if ids.is_empty() {
                return (
                    "missing required argument 'dispatch_id' or 'dispatch_ids'".to_string(),
                    true,
                );
            }
            let timeout_s = args
                .get("timeout_s")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .map(|v| v.clamp(1, crate::dispatch::MAX_AWAIT_DISPATCH_TIMEOUT_SECS));

            match engine.handle_await_dispatch(ids, timeout_s).await {
                ClientResponse::AwaitDispatchResult {
                    dispatches,
                    timed_out,
                } => {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let items: Vec<Value> = dispatches
                        .into_iter()
                        .map(|d| {
                            let duration_ms = d
                                .finished_at_ms
                                .unwrap_or(now_ms)
                                .saturating_sub(d.started_at_ms)
                                .max(0);
                            let quiet_seconds = d
                                .last_activity_ms
                                .map(|ts| now_ms.saturating_sub(ts).max(0) / 1000);
                            json!({
                                "dispatch_id": d.id,
                                "status": d.status,
                                "mode": d.mode,
                                "pane_id": d.resolved_pane_id,
                                "addr": d.resolved_addr,
                                "duration_ms": duration_ms,
                                "quiet_seconds": quiet_seconds,
                                "output_excerpt": d.output_excerpt,
                                "error_code": d.error_code,
                                "error_message": d.error_message,
                                "exit_code": d.exit_code,
                                "no_completion_signal": d.no_completion_signal,
                            })
                        })
                        .collect();
                    (
                        serde_json::to_string_pretty(&json!({
                            "timed_out": timed_out,
                            "dispatches": items,
                        }))
                        .unwrap_or_else(|_| "ok".to_string()),
                        false,
                    )
                }
                ClientResponse::Error { code, message } => (format!("{code}: {message}"), true),
                _ => ("unexpected response awaiting dispatch".to_string(), true),
            }
        }
        "tmate_list_dispatches" => {
            let origin_filter = args.get("origin").and_then(Value::as_str).unwrap_or("me");
            let status_filter = args
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 200))
                .unwrap_or(50);

            match engine.handle_list_dispatches(None, None, Vec::new()) {
                ClientResponse::Dispatches(list) => {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let filtered: Vec<Value> = list
                        .into_iter()
                        .filter(|d| match origin_filter {
                            "all" => true,
                            _ => match (&d.origin, caller_pane) {
                                (
                                    tmate_domain::DispatchOrigin::Mcp { caller_pane_id },
                                    Some(me),
                                ) => caller_pane_id == me,
                                (_, None) => true,
                                _ => false,
                            },
                        })
                        .filter(|d| match status_filter.as_deref() {
                            None => true,
                            Some("active") => !d.status.is_terminal(),
                            Some("terminal") => d.status.is_terminal(),
                            Some("queued") => d.status == tmate_domain::DispatchStatus::Queued,
                            Some("sent") => d.status == tmate_domain::DispatchStatus::Sent,
                            Some("running") => d.status == tmate_domain::DispatchStatus::Running,
                            Some("undelivered") => {
                                d.status == tmate_domain::DispatchStatus::Undelivered
                            }
                            Some("done") => d.status == tmate_domain::DispatchStatus::Done,
                            Some("failed") => d.status == tmate_domain::DispatchStatus::Failed,
                            Some("cancelled") => {
                                d.status == tmate_domain::DispatchStatus::Cancelled
                            }
                            Some(_) => true,
                        })
                        .take(limit)
                        .map(|d| {
                            let quiet_seconds = d
                                .last_activity_ms
                                .map(|ts| now_ms.saturating_sub(ts).max(0) / 1000);
                            json!({
                                "dispatch_id": d.id,
                                "status": d.status,
                                "mode": d.mode,
                                "origin": d.origin,
                                "pane_id": d.resolved_pane_id,
                                "addr": d.resolved_addr,
                                "payload_preview": d.payload,
                                "quiet_seconds": quiet_seconds,
                                "started_at_ms": d.started_at_ms,
                                "sent_at_ms": d.sent_at_ms,
                                "acked_at_ms": d.acked_at_ms,
                                "finished_at_ms": d.finished_at_ms,
                                "error_code": d.error_code,
                                "error_message": d.error_message,
                                "no_completion_signal": d.no_completion_signal,
                            })
                        })
                        .collect();
                    (
                        serde_json::to_string_pretty(&json!({ "dispatches": filtered }))
                            .unwrap_or_else(|_| "[]".to_string()),
                        false,
                    )
                }
                ClientResponse::Error { code, message } => (format!("{code}: {message}"), true),
                _ => ("unexpected response listing dispatches".to_string(), true),
            }
        }
        "tmate_cancel_dispatch" => {
            let Some(dispatch_id) = args
                .get("dispatch_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ("missing required argument 'dispatch_id'".to_string(), true);
            };
            match engine
                .handle_cancel_dispatch(dispatch_id.to_string(), false, None)
                .await
            {
                ClientResponse::Dispatch(d) => (
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "dispatch_id": d.id,
                        "status": d.status,
                    }))
                    .unwrap_or_else(|_| "ok".to_string()),
                    false,
                ),
                ClientResponse::Ok { message } => (
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "dispatch_id": dispatch_id,
                        "message": message,
                    }))
                    .unwrap_or_else(|_| "ok".to_string()),
                    false,
                ),
                ClientResponse::Error { code, message } => (format!("{code}: {message}"), true),
                _ => ("unexpected response cancelling dispatch".to_string(), true),
            }
        }
        "tmate_open_pane" => {
            let server_id = args
                .get("server_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("local")
                .to_string();
            let explicit_working_dir = args
                .get("working_dir")
                .or_else(|| args.get("cwd"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let runtime = match args.get("runtime").and_then(Value::as_str) {
                Some(raw) => match parse_mcp_runtime(raw) {
                    Some(rt) => rt,
                    None => {
                        return (
                            format!(
                                "unsupported runtime '{raw}' (expected shell|copilot|opencode|claude|codex|gemini|devcontainer)"
                            ),
                            true,
                        );
                    }
                },
                None => RuntimeKind::LoginShell,
            };
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let workspace_name = args
                .get("workspace_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let mut workspace_id = args
                .get("workspace_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let new_workspace = args
                .get("new_workspace")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if new_workspace && workspace_id.is_some() {
                return (
                    "invalid_request: cannot specify both workspace_id and new_workspace"
                        .to_string(),
                    true,
                );
            }
            // Default MCP behavior (WORKSPACE.md §4.4): when workspace_id, working_dir, and
            // new_workspace are all omitted, open inside the caller pane's workspace on the
            // same server; when working_dir is given, fall through to CreatePane path matching.
            let working_dir = if let Some(dir) = explicit_working_dir {
                dir
            } else if workspace_id.is_none()
                && !new_workspace
                && let Some(caller_id) = caller_pane
                && let Ok(Some(caller)) = engine.store.get_pane(caller_id)
                && (engine.canonical_server_id(&server_id)
                    == engine.canonical_server_id(&caller.server_id))
            {
                if !caller.workspace_id.trim().is_empty() {
                    workspace_id = Some(caller.workspace_id.clone());
                }
                if !caller.working_dir.trim().is_empty() {
                    caller.working_dir
                } else {
                    "~".to_string()
                }
            } else {
                "~".to_string()
            };
            let tab_num = args
                .get("tab_num")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0);
            let initial_command = args
                .get("initial_command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let spawn = match mcp_spawn_request(engine, args, caller_pane) {
                Ok(spawn) => spawn,
                Err(message) => return (message, true),
            };

            match engine
                .handle_request(wrap_envelope(ClientRequest::CreatePane {
                    server_id,
                    working_dir,
                    workspace_name,
                    title,
                    runtime,
                    use_devcontainer: runtime == RuntimeKind::DevContainer,
                    aliases: Vec::new(),
                    venv: None,
                    extra_args: Vec::new(),
                    workspace_id,
                    tab_num,
                    cols: None,
                    rows: None,
                    new_workspace,
                    spawn,
                }))
                .await
            {
                ClientResponse::Pane(sess) => {
                    let mut cmd_sent = false;
                    let mut cmd_error: Option<String> = None;
                    if let Some(cmd) = initial_command {
                        match engine
                            .handle_request(wrap_envelope(ClientRequest::WriteTerminal {
                                pane_id: sess.id.clone(),
                                data: format!("{cmd}\r").into_bytes(),
                            }))
                            .await
                        {
                            ClientResponse::Ok { .. } => cmd_sent = true,
                            ClientResponse::Error { message, .. } => cmd_error = Some(message),
                            _ => {
                                cmd_error =
                                    Some("unexpected response writing initial_command".into())
                            }
                        }
                    }
                    (
                        serde_json::to_string_pretty(&json!({
                            "pane_id": sess.id,
                            "addr": sess.addr().to_string(),
                            "server_id": sess.server_id,
                            "workspace_id": sess.workspace_id,
                            "working_dir": sess.working_dir,
                            "runtime": sess.runtime,
                            "status": sess.status,
                            "initial_command_sent": cmd_sent,
                            "initial_command_error": cmd_error,
                            "parent_pane_id": sess.spawn.as_ref().map(|s| s.parent_pane_id.clone()),
                            "task_title": sess.spawn.as_ref().map(|s| s.task_title.clone()).filter(|t| !t.is_empty()),
                            "dispatch_id": sess.spawn.as_ref().and_then(|s| s.launch_dispatch_id.clone()),
                        }))
                        .unwrap_or_else(|_| "ok".to_string()),
                        false,
                    )
                }
                ClientResponse::Error { code, message }
                    if code.contains("delegation") || code.contains("parent") =>
                {
                    (format!("{code}: {message}"), true)
                }
                ClientResponse::Error { message, .. } => (message, true),
                _ => ("unexpected response creating pane".to_string(), true),
            }
        }
        "tmate_await_children" => {
            let Some(parent) = caller_pane.filter(|p| !p.trim().is_empty()) else {
                return (
                    "caller pane unknown: run from a Teammate pane".to_string(),
                    true,
                );
            };
            let all = match args.get("mode").and_then(Value::as_str).map(str::trim) {
                None | Some("") | Some("any") => false,
                Some("all") => true,
                Some(other) => return (format!("invalid mode '{other}' (expected any|all)"), true),
            };
            let timeout_s = args
                .get("timeout_s")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let res = engine.await_children(parent, all, timeout_s).await;
            match serde_json::to_string_pretty(&json!({
                "mode": if all { "all" } else { "any" },
                "timed_out": res.timed_out,
                "children": res.children,
            })) {
                Ok(text) => {
                    // Seen dedup and `close_when_done` apply only once this response reached
                    // the parent.
                    if !res.delivery.is_empty() {
                        park_until_response_delivered(TeamReportLease::children_delivered(
                            Arc::downgrade(engine),
                            res.delivery,
                        ));
                    }
                    (text, false)
                }
                Err(e) => (format!("failed to encode children: {e}"), true),
            }
        }
        "tmate_list_children" => {
            let Some(parent) = caller_pane.filter(|p| !p.trim().is_empty()) else {
                return (
                    "caller pane unknown: run from a Teammate pane".to_string(),
                    true,
                );
            };
            let recursive = args
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let children = engine.list_delegated_children(parent, recursive);
            (
                serde_json::to_string_pretty(&json!({ "children": children }))
                    .unwrap_or_else(|_| "{}".to_string()),
                false,
            )
        }
        _ => (format!("unknown tool '{tool_name}'"), true),
    }
}

/// `tmate_open_pane` delegation: parent defaults to the calling pane unless `no_parent`.
fn mcp_spawn_request(
    engine: &TmatedEngine,
    args: &Value,
    caller_pane: Option<&str>,
) -> Result<Option<tmate_protocol::PaneSpawnRequest>, String> {
    let task = args
        .get("task")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let no_parent = args
        .get("no_parent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let close_when_done = args
        .get("close_when_done")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explicit_parent = args
        .get("parent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if no_parent {
        if explicit_parent.is_some() {
            return Err("invalid_request: cannot specify both parent and no_parent".into());
        }
        if !task.is_empty() || close_when_done {
            return Err("invalid_request: task and close_when_done need a parent pane".into());
        }
        return Ok(None);
    }
    let parent_pane_id = match explicit_parent {
        Some(target) => match resolve_pane_target(engine, target) {
            Some(p) => p.id,
            None => {
                return Err(format!(
                    "unauthorized_parent_pane: parent '{target}' not found"
                ));
            }
        },
        None => match caller_pane.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => id.to_string(),
            None if task.is_empty() && !close_when_done => return Ok(None),
            None => {
                return Err(
                    "invalid_request: task needs a parent pane (run from a Teammate pane or pass parent)"
                        .into(),
                );
            }
        },
    };
    Ok(Some(tmate_protocol::PaneSpawnRequest {
        parent_pane_id,
        task,
        close_when_done,
    }))
}

fn parse_mcp_runtime(raw: &str) -> Option<RuntimeKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "shell" | "login_shell" | "loginshell" => Some(RuntimeKind::LoginShell),
        "copilot" | "copilot_cli" | "copilotcli" => Some(RuntimeKind::CopilotCli),
        "opencode" | "open_code" => Some(RuntimeKind::OpenCode),
        "claude" | "claude_code" | "claudecode" => Some(RuntimeKind::ClaudeCode),
        "codex" | "codex_cli" | "codexcli" => Some(RuntimeKind::CodexCli),
        "gemini" | "gemini_cli" | "geminicli" => Some(RuntimeKind::GeminiCli),
        "devcontainer" | "dev_container" => Some(RuntimeKind::DevContainer),
        _ => None,
    }
}

fn wrap_envelope(request: ClientRequest) -> ClientEnvelope {
    ClientEnvelope {
        protocol_version: PROTOCOL_VERSION,
        request_id: new_id("mcp"),
        idempotency_key: None,
        request,
    }
}

fn resolve_pane_target(engine: &TmatedEngine, target: &str) -> Option<PaneRecord> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Some(sess)) = engine.store.get_pane(trimmed) {
        return Some(sess);
    }
    let parsed = trimmed.parse::<TargetAddr>().ok()?;
    let sessions = engine.store.list_panes().ok()?;
    let servers = engine.store.list_servers().unwrap_or_default();
    let local_slug = engine.local_server_slug();
    let matches: Vec<PaneRecord> = sessions
        .into_iter()
        .filter(|s| {
            if !tmate_domain::server_id_matches_target(
                &s.server_id,
                &parsed.server_id,
                &local_slug,
                &engine.node_id,
                &servers,
            ) {
                return false;
            }
            if let Some(w) = parsed.workspace_num
                && s.workspace_num != w
            {
                return false;
            }
            if let Some(t) = parsed.tab_num
                && s.tab_num != t
            {
                return false;
            }
            if let Some(p) = parsed.pane_num
                && s.pane_num != p
            {
                return false;
            }
            true
        })
        .collect();
    if let Some(live) = matches.iter().find(|s| s.status.is_live()) {
        return Some(live.clone());
    }
    matches.into_iter().next()
}

fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

// ============================================================================
// Query String Parsing Helpers
// ============================================================================

fn parse_query_params(query: Option<&str>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(q) = query else {
        return out;
    };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod agent_turn_active {
        use super::*;
        use tmate_domain::RuntimeKind;

        async fn engine() -> (tempfile::TempDir, std::sync::Arc<TmatedEngine>) {
            let dir = tempfile::tempdir().expect("tempdir");
            let cfg = crate::DaemonConfig {
                data_dir: dir.path().to_path_buf(),
                config_dir: dir.path().to_path_buf(),
                ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
                mesh_listen_addr: "127.0.0.1:0".to_string(),
                sandbox_mode: true,
                node_name: Some("turn-test".to_string()),
                runner_binary: None,
                repo_root_hint: None,
            };
            let engine = TmatedEngine::initialize(cfg).await.expect("engine");
            (dir, engine)
        }

        fn seed(engine: &TmatedEngine, id: &str, runtime: RuntimeKind) {
            let pane = PaneRecord {
                id: id.to_string(),
                workspace_id: "ws-turn".to_string(),
                server_id: "local".to_string(),
                runtime,
                detected_agent: Some("Copilot".to_string()),
                status: PaneStatus::Running,
                ..Default::default()
            };
            engine.persist_local_pane(&pane).unwrap();
        }

        fn hook(engine: &TmatedEngine, pane: &str, raw: &str) {
            engine.process_agent_hook_event(&AgentHookEvent {
                pane_id: pane.to_string(),
                agent_kind: "copilot".to_string(),
                kind: tmate_agent_adapters::hooks::map_vendor_event_name(raw),
                raw_event_name: Some(raw.to_string()),
                tool_name: Some("bash".to_string()),
                ..Default::default()
            });
        }

        fn get(engine: &TmatedEngine, pane: &str) -> PaneRecord {
            engine.store.get_pane(pane).unwrap().unwrap()
        }

        #[tokio::test]
        async fn session_end_hook_completes_the_turn_then_announces_the_session_end() {
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-end", RuntimeKind::CopilotCli);
            let mut turns = engine.agent_control.subscribe_turn_events();
            hook(&engine, "pane-end", "userPromptSubmitted");
            hook(&engine, "pane-end", "sessionEnd");
            let mut seen = Vec::new();
            while let Ok(ev) = turns.try_recv() {
                seen.push(ev);
            }
            let tail: Vec<_> = seen.iter().rev().take(2).rev().cloned().collect();
            assert_eq!(
                tail,
                vec![
                    TurnEvent::Completed("pane-end".into()),
                    TurnEvent::SessionEnded("pane-end".into()),
                ],
                "{seen:?}"
            );
        }

        #[tokio::test]
        async fn turn_lifecycle_sets_and_clears_without_late_or_subagent_revival() {
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-turn", RuntimeKind::LoginShell);
            assert!(!get(&engine, "pane-turn").agent_turn_active);

            hook(&engine, "pane-turn", "userPromptSubmitted");
            let p = get(&engine, "pane-turn");
            assert!(p.agent_turn_active && p.status == PaneStatus::Running);

            hook(&engine, "pane-turn", "permissionRequest");
            let p = get(&engine, "pane-turn");
            assert!(p.agent_turn_active, "approval is still inside the turn");
            assert_eq!(p.status, PaneStatus::NeedsApproval);

            hook(&engine, "pane-turn", "subagentStop");
            assert!(
                get(&engine, "pane-turn").agent_turn_active,
                "a subagent stop must not end the main turn"
            );

            hook(&engine, "pane-turn", "agentStop");
            let p = get(&engine, "pane-turn");
            assert!(!p.agent_turn_active);
            assert_eq!(p.status, PaneStatus::Idle);

            // Late tool events after the turn ended must not revive it.
            hook(&engine, "pane-turn", "preToolUse");
            hook(&engine, "pane-turn", "postToolUse");
            let p = get(&engine, "pane-turn");
            assert!(!p.agent_turn_active);
            assert_eq!(p.status, PaneStatus::Idle);
            assert_eq!(p.active_tool, None);

            // A new agent session after a crash mid-turn starts idle.
            hook(&engine, "pane-turn", "userPromptSubmitted");
            hook(&engine, "pane-turn", "sessionStart");
            let p = get(&engine, "pane-turn");
            assert!(!p.agent_turn_active);
            assert_eq!(p.status, PaneStatus::Idle);

            // Session end back to the Login Shell clears it.
            hook(&engine, "pane-turn", "userPromptSubmitted");
            hook(&engine, "pane-turn", "sessionEnd");
            let p = get(&engine, "pane-turn");
            assert!(!p.agent_turn_active);
            assert_eq!(p.detected_agent, None);
        }

        #[tokio::test]
        async fn owner_persist_clears_flag_on_exit_or_agent_gone() {
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-exit", RuntimeKind::CopilotCli);
            seed(&engine, "pane-shell", RuntimeKind::LoginShell);
            hook(&engine, "pane-exit", "userPromptSubmitted");
            hook(&engine, "pane-shell", "userPromptSubmitted");

            let mut exited = get(&engine, "pane-exit");
            exited.status = PaneStatus::Failed;
            engine.persist_local_pane(&exited).unwrap();
            assert!(!get(&engine, "pane-exit").agent_turn_active);

            // Process scan: the agent left the Login Shell without a SessionEnded hook.
            let mut shell = get(&engine, "pane-shell");
            shell.detected_agent = None;
            engine.persist_local_pane(&shell).unwrap();
            let p = get(&engine, "pane-shell");
            assert!(!p.agent_turn_active);
            assert_eq!(p.status, PaneStatus::Running);
        }

        fn raw_hook(engine: &TmatedEngine, pane: &str, raw: serde_json::Value) {
            let event = tmate_agent_adapters::hooks::parse_raw_agent_hook_payload(
                Some("copilot"),
                Some(pane),
                &raw,
            );
            engine.process_agent_hook_event(&event);
        }

        /// Review P1-2: a mid-turn SessionStart (compaction, missing/unknown source) keeps the
        /// turn, tool and approval; a genuinely new session never clears a pending approval.
        #[tokio::test]
        async fn mid_session_start_keeps_turn_and_new_session_keeps_approval() {
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-ss", RuntimeKind::LoginShell);
            hook(&engine, "pane-ss", "userPromptSubmitted");
            hook(&engine, "pane-ss", "preToolUse");
            for raw in [
                json!({ "hook_event_name": "SessionStart", "source": "compact" }),
                json!({ "hook_event_name": "SessionStart" }),
            ] {
                raw_hook(&engine, "pane-ss", raw);
                let p = get(&engine, "pane-ss");
                assert!(
                    p.agent_turn_active,
                    "mid-turn SessionStart must not end the turn"
                );
                assert_eq!(p.active_tool.as_deref(), Some("bash"));
                assert_eq!(p.status, PaneStatus::Running);
            }
            // Tool events keep refining the still-open turn.
            hook(&engine, "pane-ss", "postToolUse");
            hook(&engine, "pane-ss", "preToolUse");
            assert_eq!(get(&engine, "pane-ss").active_tool.as_deref(), Some("bash"));

            hook(&engine, "pane-ss", "permissionRequest");
            raw_hook(
                &engine,
                "pane-ss",
                json!({ "hook_event_name": "SessionStart", "source": "compact" }),
            );
            assert_eq!(get(&engine, "pane-ss").status, PaneStatus::NeedsApproval);
            raw_hook(
                &engine,
                "pane-ss",
                json!({ "hookEventName": "sessionStart", "source": "new" }),
            );
            let p = get(&engine, "pane-ss");
            assert!(!p.agent_turn_active && p.active_tool.is_none());
            assert_eq!(
                p.status,
                PaneStatus::NeedsApproval,
                "approval is never silently dropped"
            );
        }

        /// Review P3-2 / P1-3 recovery: a tool event re-arms a turn whose start this daemon never
        /// saw (upgrade or conservative clear mid-turn), but never after an explicit turn end.
        #[tokio::test]
        async fn tool_event_rearms_unclosed_turn_but_not_after_explicit_end() {
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-rearm", RuntimeKind::LoginShell);
            // Fresh daemon (e.g. upgraded mid-turn): no TurnStarted seen, tool event arrives.
            hook(&engine, "pane-rearm", "preToolUse");
            let p = get(&engine, "pane-rearm");
            assert!(p.agent_turn_active && p.status == PaneStatus::Running);
            assert_eq!(p.active_tool.as_deref(), Some("bash"));

            hook(&engine, "pane-rearm", "agentStop");
            hook(&engine, "pane-rearm", "preToolUse");
            let p = get(&engine, "pane-rearm");
            assert!(!p.agent_turn_active, "late tool event after agentStop");
            assert_eq!(p.status, PaneStatus::Idle);

            raw_hook(
                &engine,
                "pane-rearm",
                json!({ "hookEventName": "sessionStart", "source": "new" }),
            );
            hook(&engine, "pane-rearm", "preToolUse");
            assert!(
                !get(&engine, "pane-rearm").agent_turn_active,
                "after a new session"
            );

            hook(&engine, "pane-rearm", "userPromptSubmitted");
            hook(&engine, "pane-rearm", "preToolUse");
            assert!(get(&engine, "pane-rearm").agent_turn_active);
        }

        /// Review round 3 (P2): the turn-closed guard lives in the persisted record, so a daemon
        /// restart (fresh memory, same record) after a normal turn end never lets a late
        /// ToolStarted light the pane, while a genuinely in-flight turn stays protected.
        #[tokio::test]
        async fn turn_closed_guard_survives_daemon_restart() {
            let (_dir, before) = engine().await;
            seed(&before, "pane-done", RuntimeKind::LoginShell);
            seed(&before, "pane-busy", RuntimeKind::LoginShell);
            hook(&before, "pane-done", "userPromptSubmitted");
            hook(&before, "pane-done", "agentStop");
            hook(&before, "pane-busy", "userPromptSubmitted");
            let done = get(&before, "pane-done");
            let busy = get(&before, "pane-busy");
            assert!(!done.agent_turn_active && busy.agent_turn_active);

            // Restarted daemon: same persisted records, no in-memory hook history.
            let (_dir2, after) = engine().await;
            after.persist_local_pane(&done).unwrap();
            after.persist_local_pane(&busy).unwrap();

            hook(&after, "pane-done", "preToolUse");
            let p = get(&after, "pane-done");
            assert!(!p.agent_turn_active, "late ToolStarted after restart");
            assert!(p.active_tool.is_none());
            assert_eq!(p.status, PaneStatus::Idle);

            hook(&after, "pane-busy", "preToolUse");
            let p = get(&after, "pane-busy");
            assert!(p.agent_turn_active, "in-flight turn survives restart");
            assert_eq!(p.active_tool.as_deref(), Some("bash"));
            hook(&after, "pane-busy", "agentStop");
            assert!(!get(&after, "pane-busy").agent_turn_active);

            // Agent left the Login Shell before the restart: a late tool event stays dark.
            hook(&after, "pane-busy", "userPromptSubmitted");
            hook(&after, "pane-busy", "sessionEnd");
            hook(&after, "pane-busy", "preToolUse");
            assert!(!get(&after, "pane-busy").agent_turn_active);
        }

        /// Review round 3 (P3): a SessionStart without a recognised source still moves a pane
        /// that is `Starting` to `Idle` (agent up, waiting for input) without opening a turn.
        #[tokio::test]
        async fn sourceless_session_start_settles_starting_pane() {
            let (_dir, engine) = engine().await;
            let mut pane = PaneRecord {
                id: "pane-start".to_string(),
                workspace_id: "ws-turn".to_string(),
                server_id: "local".to_string(),
                runtime: RuntimeKind::CopilotCli,
                status: PaneStatus::Starting,
                ..Default::default()
            };
            engine.persist_local_pane(&pane).unwrap();
            raw_hook(
                &engine,
                "pane-start",
                json!({ "hook_event_name": "SessionStart" }),
            );
            let p = get(&engine, "pane-start");
            assert_eq!(p.status, PaneStatus::Idle);
            assert!(!p.agent_turn_active);

            pane.id = "pane-approve".to_string();
            pane.status = PaneStatus::NeedsApproval;
            engine.persist_local_pane(&pane).unwrap();
            raw_hook(
                &engine,
                "pane-approve",
                json!({ "hook_event_name": "SessionStart" }),
            );
            assert_eq!(
                get(&engine, "pane-approve").status,
                PaneStatus::NeedsApproval
            );
        }

        /// Closing a pane drops its machine-local turn / scan tracking.
        #[tokio::test]
        async fn closing_pane_forgets_in_memory_tracking() {
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-forget", RuntimeKind::LoginShell);
            hook(&engine, "pane-forget", "userPromptSubmitted");
            engine
                .agent_scan_seen
                .lock()
                .unwrap()
                .insert("pane-forget".into(), String::new());
            assert!(engine.agent_control.is_in_turn("pane-forget"));
            let mut closed = get(&engine, "pane-forget");
            closed.status = PaneStatus::Completed;
            engine.persist_local_pane(&closed).unwrap();
            assert!(!engine.agent_control.is_in_turn("pane-forget"));
            assert!(
                !engine
                    .agent_scan_seen
                    .lock()
                    .unwrap()
                    .contains_key("pane-forget")
            );
        }

        /// Review P2-B: late or replayed hooks never revive a closed / exited pane.
        #[tokio::test]
        async fn late_hooks_never_revive_a_closed_pane() {
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-closed", RuntimeKind::LoginShell);
            let mut closed = get(&engine, "pane-closed");
            closed.status = PaneStatus::Completed;
            closed.runner_socket = None;
            engine.persist_local_pane(&closed).unwrap();
            let before = get(&engine, "pane-closed");
            for raw in [
                "userPromptSubmitted",
                "preToolUse",
                "permissionRequest",
                "postToolUse",
                "agentStop",
                "sessionStart",
                "sessionEnd",
            ] {
                hook(&engine, "pane-closed", raw);
            }
            let after = get(&engine, "pane-closed");
            assert_eq!(after.status, PaneStatus::Completed);
            assert_eq!(after.version, before.version);
            assert!(!after.agent_turn_active && after.active_tool.is_none());
            assert!(!after.unread_completed);
        }

        fn osc(engine: &TmatedEngine, pane: &str, state: crate::agent_osc::CopilotOscState) {
            engine.apply_copilot_osc_state(pane, state);
        }

        #[tokio::test]
        async fn copilot_osc_decides_turn_over_late_and_missing_hooks() {
            use crate::agent_osc::CopilotOscState::*;
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-osc", RuntimeKind::LoginShell);

            // Manual prompt: OSC alone lights the indicator (no hook needed).
            osc(&engine, "pane-osc", Working);
            let p = get(&engine, "pane-osc");
            assert!(p.agent_turn_active && p.status == PaneStatus::Running);
            hook(&engine, "pane-osc", "preToolUse");
            assert_eq!(
                get(&engine, "pane-osc").active_tool.as_deref(),
                Some("bash")
            );

            // Ctrl+C on a foreground tool: Copilot omits agentStop but reports idle.
            osc(&engine, "pane-osc", Idle);
            let p = get(&engine, "pane-osc");
            assert!(!p.agent_turn_active && p.active_tool.is_none());
            assert_eq!(p.status, PaneStatus::Idle);

            // Late hooks from the interrupted turn cannot relight it.
            hook(&engine, "pane-osc", "preToolUse");
            hook(&engine, "pane-osc", "userPromptSubmitted");
            let p = get(&engine, "pane-osc");
            assert!(
                !p.agent_turn_active && p.active_tool.is_none(),
                "late hooks"
            );
            assert_eq!(p.status, PaneStatus::Idle);

            // Attached background task: the turn ends (or is interrupted) but Copilot stays
            // working until the task finishes.
            osc(&engine, "pane-osc", Working);
            hook(&engine, "pane-osc", "agentStop");
            let p = get(&engine, "pane-osc");
            assert!(p.agent_turn_active, "background task still attached");
            assert!(p.unread_completed && p.active_tool.is_none());
            osc(&engine, "pane-osc", Done);
            assert!(!get(&engine, "pane-osc").agent_turn_active);

            // Approval keeps priority while blocked, and is left to its own resolution.
            osc(&engine, "pane-osc", Working);
            hook(&engine, "pane-osc", "permissionRequest");
            osc(&engine, "pane-osc", Blocked);
            let p = get(&engine, "pane-osc");
            assert!(p.agent_turn_active && p.status == PaneStatus::NeedsApproval);
            osc(&engine, "pane-osc", Error);
            let p = get(&engine, "pane-osc");
            assert!(!p.agent_turn_active && p.status == PaneStatus::NeedsApproval);
        }

        #[tokio::test]
        async fn trusted_turn_boundary_hooks_clear_stale_approval_under_osc() {
            use crate::agent_osc::CopilotOscState::*;
            let (_dir, engine) = engine().await;

            // Approval denied, agentStop arrives before OSC idle: the ended turn's approval goes.
            seed(&engine, "pane-ap1", RuntimeKind::LoginShell);
            osc(&engine, "pane-ap1", Working);
            hook(&engine, "pane-ap1", "permissionRequest");
            assert_eq!(get(&engine, "pane-ap1").status, PaneStatus::NeedsApproval);
            hook(&engine, "pane-ap1", "agentStop");
            let p = get(&engine, "pane-ap1");
            assert_eq!(p.status, PaneStatus::Running, "attached task keeps it busy");
            assert!(p.agent_turn_active);
            osc(&engine, "pane-ap1", Idle);
            let p = get(&engine, "pane-ap1");
            assert_eq!(p.status, PaneStatus::Idle);
            assert!(!p.agent_turn_active);

            // Interrupted approval with OSC already idle: the next turn's start hook clears it
            // without lighting the turn (OSC still decides busy/idle).
            seed(&engine, "pane-ap2", RuntimeKind::LoginShell);
            osc(&engine, "pane-ap2", Working);
            hook(&engine, "pane-ap2", "permissionRequest");
            osc(&engine, "pane-ap2", Idle);
            assert_eq!(get(&engine, "pane-ap2").status, PaneStatus::NeedsApproval);
            hook(&engine, "pane-ap2", "userPromptSubmitted");
            let p = get(&engine, "pane-ap2");
            assert_eq!(p.status, PaneStatus::Idle);
            assert!(!p.agent_turn_active);

            // A pending approval inside the current turn survives OSC updates.
            seed(&engine, "pane-ap3", RuntimeKind::LoginShell);
            osc(&engine, "pane-ap3", Working);
            hook(&engine, "pane-ap3", "permissionRequest");
            osc(&engine, "pane-ap3", Blocked);
            osc(&engine, "pane-ap3", Working);
            assert_eq!(get(&engine, "pane-ap3").status, PaneStatus::NeedsApproval);
        }

        #[tokio::test]
        async fn cleared_osc_authority_lets_hooks_end_a_stuck_turn() {
            use crate::agent_osc::CopilotOscState::*;
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-gap", RuntimeKind::LoginShell);
            osc(&engine, "pane-gap", Working);
            // OSC idle lost in an output gap; the pump drops the cached authority.
            engine.agent_control.clear_osc_turn("pane-gap");
            hook(&engine, "pane-gap", "agentStop");
            let p = get(&engine, "pane-gap");
            assert!(!p.agent_turn_active);
            assert_eq!(p.status, PaneStatus::Idle);
        }

        #[tokio::test]
        async fn hooks_fall_back_until_osc_seen_and_again_after_new_session() {
            use crate::agent_osc::CopilotOscState::*;
            let (_dir, engine) = engine().await;
            seed(&engine, "pane-fb", RuntimeKind::LoginShell);

            // No OSC yet (older Copilot, or state not seen since daemon start): hooks decide.
            hook(&engine, "pane-fb", "userPromptSubmitted");
            assert!(get(&engine, "pane-fb").agent_turn_active);
            hook(&engine, "pane-fb", "agentStop");
            assert!(!get(&engine, "pane-fb").agent_turn_active);

            osc(&engine, "pane-fb", Idle);
            hook(&engine, "pane-fb", "userPromptSubmitted");
            assert!(
                !get(&engine, "pane-fb").agent_turn_active,
                "OSC is authoritative once seen"
            );

            // A new Copilot session forgets the previous session's OSC state.
            hook(&engine, "pane-fb", "sessionStart");
            assert_eq!(engine.agent_control.osc_turn("pane-fb"), None);
            hook(&engine, "pane-fb", "userPromptSubmitted");
            assert!(get(&engine, "pane-fb").agent_turn_active);

            // Copilot leaving the shell also forgets it; a non-Copilot pane ignores OSC.
            osc(&engine, "pane-fb", Working);
            hook(&engine, "pane-fb", "sessionEnd");
            let p = get(&engine, "pane-fb");
            assert!(p.detected_agent.is_none() && !p.agent_turn_active);
            assert_eq!(engine.agent_control.osc_turn("pane-fb"), None);
            osc(&engine, "pane-fb", Working);
            assert!(!get(&engine, "pane-fb").agent_turn_active);
            assert_eq!(engine.agent_control.osc_turn("pane-fb"), None);
        }

        #[tokio::test]
        async fn osc_state_is_not_persisted_across_daemon_restart() {
            use crate::agent_osc::CopilotOscState::*;
            let (_dir, first) = engine().await;
            seed(&first, "pane-rs", RuntimeKind::LoginShell);
            osc(&first, "pane-rs", Working);
            let busy = get(&first, "pane-rs");

            // Restarted daemon: same persisted record, no in-memory OSC state.
            let (_dir2, after) = engine().await;
            after.persist_local_pane(&busy).unwrap();
            // After a restart the in-flight turn persists and hooks are the fallback until
            // Copilot reports its next state.
            assert!(get(&after, "pane-rs").agent_turn_active);
            assert_eq!(after.agent_control.osc_turn("pane-rs"), None);
            hook(&after, "pane-rs", "agentStop");
            assert!(!get(&after, "pane-rs").agent_turn_active);
            osc(&after, "pane-rs", Working);
            hook(&after, "pane-rs", "agentStop");
            assert!(get(&after, "pane-rs").agent_turn_active);
        }
    }

    #[test]
    fn mcp_tool_definitions_expose_core_mesh_tools() {
        let defs = mcp_tool_definitions();
        let arr = defs
            .as_array()
            .expect("tool definitions should be an array");
        let names: Vec<&str> = arr
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str))
            .collect();
        assert!(names.contains(&"tmate_open_pane"));
        assert!(names.contains(&"tmate_list_servers"));
        for tool in crate::handlers::todos::TODO_MCP_TOOLS
            .into_iter()
            .chain(crate::handlers::team_mcp::TEAM_MCP_TOOLS)
        {
            assert!(names.contains(&tool), "{tool} missing");
        }
        assert!(names.contains(&"tmate_dispatch_pane"));
        assert!(names.contains(&"tmate_await_dispatch"));
        assert!(names.contains(&"tmate_list_dispatches"));
        assert!(names.contains(&"tmate_cancel_dispatch"));
        assert!(names.contains(&"tmate_await_children"));
        assert!(names.contains(&"tmate_list_children"));
    }

    #[test]
    fn every_mcp_tool_named_by_the_bundled_collab_skill_exists() {
        let defs = mcp_tool_definitions();
        let names: Vec<&str> = defs
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str))
            .collect();
        let skill = tmate_agent_adapters::skills::BUNDLED_SKILLS
            .iter()
            .find(|s| s.name == "teammate")
            .expect("bundled collab skill");
        let mut mentioned = 0;
        for (start, _) in skill.content.match_indices("`tmate_") {
            let rest = &skill.content[start + 1..];
            let tool = &rest[..rest.find('`').unwrap()];
            assert!(names.contains(&tool), "skill names unknown MCP tool {tool}");
            mentioned += 1;
        }
        assert!(mentioned >= 10, "only {mentioned} tools mentioned");
    }

    #[test]
    fn mcp_tool_descriptions_enforce_canonical_terminology_and_reuse_guidance() {
        const BANNED: &[&str] = &[
            "session", "sessions", "node", "nodes", "machine", "machines", "peer", "peers",
        ];
        fn collect_descriptions<'a>(val: &'a Value, path: &str, out: &mut Vec<(String, &'a str)>) {
            match val {
                Value::Object(map) => {
                    if let Some(desc) = map.get("description").and_then(Value::as_str) {
                        out.push((path.to_string(), desc));
                    }
                    for (k, v) in map {
                        let next = if path.is_empty() {
                            k.clone()
                        } else {
                            format!("{path}.{k}")
                        };
                        collect_descriptions(v, &next, out);
                    }
                }
                Value::Array(arr) => {
                    for (idx, item) in arr.iter().enumerate() {
                        let label = item
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| idx.to_string());
                        collect_descriptions(item, &label, out);
                    }
                }
                _ => {}
            }
        }

        let defs = mcp_tool_definitions();
        let mut descs = Vec::new();
        collect_descriptions(&defs, "", &mut descs);
        assert!(!descs.is_empty());

        let mut violations = Vec::new();
        for (path, desc) in &descs {
            for word in desc
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
            {
                let lower = word.to_ascii_lowercase();
                if BANNED.contains(&lower.as_str()) {
                    violations.push(format!("{path}: banned word '{word}' in \"{desc}\""));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "MCP tool descriptions must use canonical Server/Pane terminology:\n{}",
            violations.join("\n")
        );

        for tool_name in ["tmate_read_pane", "tmate_dispatch_pane"] {
            let has_guidance = descs.iter().any(|(path, desc)| {
                path.starts_with(tool_name)
                    && desc.contains("Tab/pane numbers are reused after close")
            });
            assert!(
                has_guidance,
                "{tool_name} must warn agents that tab/pane numbers are reused after close"
            );
        }
    }

    #[test]
    fn daemon_events_and_user_strings_use_canonical_pane_terminology() {
        fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read daemon src dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    collect_rs_files(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        let src_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        files.sort();
        const BANNED_LITERALS: &[&str] = &[
            "\"session.created\"",
            "\"session.created_remote\"",
            "\"session.stopped\"",
            "\"session.restored\"",
            "\"session_inactive\"",
            "\"sessions_deleted\"",
            "Stopped session ",
            "session {pane_id} not found",
            "session {pane_id} has no live runner",
            "orphaned local session",
            "orphaned session",
            "remote session(s)",
            "incompatible runner {} (session",
            "Auto-linked PR {} from session",
            "Launched Self-Evolve session",
            "workspaces, {sess_deleted} sessions",
            "workspaces & {} sessions",
        ];
        fn strip_cfg_test_mod(content: &str) -> &str {
            let mut offset = 0usize;
            let mut lines = content.split_inclusive('\n').peekable();
            while let Some(line) = lines.next() {
                if line.trim_end_matches(['\r', '\n']) == "#[cfg(test)]"
                    && lines.peek().is_some_and(|next| next.starts_with("mod "))
                {
                    return &content[..offset];
                }
                offset += line.len();
            }
            content
        }

        let mut violations = Vec::new();
        let mut saw_lib_prod = false;
        for path in files {
            let content = std::fs::read_to_string(&path).expect("read daemon rs");
            let prod = strip_cfg_test_mod(&content);
            let rel = path
                .strip_prefix(&src_dir)
                .unwrap_or(&path)
                .display()
                .to_string()
                .replace('\\', "/");
            if rel == "lib.rs" {
                assert!(
                    prod.contains("fn handle_request_inner"),
                    "strip_cfg_test_mod truncated daemon src/lib.rs before production code (retained {}/{} bytes)",
                    prod.len(),
                    content.len()
                );
                saw_lib_prod = true;
            } else if !content.contains("#[cfg(test)]\nmod ")
                && !content.contains("#[cfg(test)]\r\nmod ")
            {
                assert!(
                    prod.len() * 100 >= content.len() * 80,
                    "strip_cfg_test_mod unexpectedly truncated src/{rel} ({}/{} bytes)",
                    prod.len(),
                    content.len()
                );
            }
            for needle in BANNED_LITERALS {
                if prod.contains(needle) {
                    violations.push(format!("src/{rel}: {needle}"));
                }
            }
        }
        assert!(
            saw_lib_prod,
            "daemon static guard must scan src/lib.rs production code"
        );
        assert!(
            violations.is_empty(),
            "apps/daemon/src/lib.rs must not emit legacy Session terminology:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn parse_mcp_runtime_handles_aliases_and_rejects_unknown() {
        assert_eq!(parse_mcp_runtime("shell"), Some(RuntimeKind::LoginShell));
        assert_eq!(parse_mcp_runtime("Copilot"), Some(RuntimeKind::CopilotCli));
        assert_eq!(
            parse_mcp_runtime("claude_code"),
            Some(RuntimeKind::ClaudeCode)
        );
        assert_eq!(parse_mcp_runtime("codex"), Some(RuntimeKind::CodexCli));
        assert_eq!(parse_mcp_runtime("gemini"), Some(RuntimeKind::GeminiCli));
        assert_eq!(parse_mcp_runtime("opencode"), Some(RuntimeKind::OpenCode));
        assert_eq!(
            parse_mcp_runtime("devcontainer"),
            Some(RuntimeKind::DevContainer)
        );
        assert_eq!(parse_mcp_runtime("invalid_runtime"), None);
    }
}
