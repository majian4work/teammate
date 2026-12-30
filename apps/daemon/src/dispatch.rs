//! Owner-authoritative Dispatch state machine, per-pane FIFO queue, live pre-send checks,
//! event-driven `AwaitDispatch`, Mesh mirror replication, and MCP result feedback injection.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use tmate_domain::{
    Dispatch, DispatchMode, DispatchOrigin, DispatchStatus, MAX_DISPATCH_EXCERPT_BYTES,
    MAX_DISPATCH_PAYLOAD_BYTES, MentionTarget, PaneId, PaneRecord, PaneStatus, RuntimeKind,
    TeamKind, new_id, truncate_dispatch_payload_preview,
};
use tmate_protocol::{ClientRequest, ClientResponse, MeshFrame, RunnerRequest, RunnerResponse};
use tokio::sync::{broadcast, watch};

use crate::team::{canonicalize_server_id, clean_output_excerpt, format_prompt_for_pty};
use crate::{TmatedEngine, err_resp};

/// Default acknowledgement timeout (30 s) before a `Sent` PTY agent dispatch is marked
/// `Undelivered` (non-terminal; a late `TurnStarted` still promotes it to `Running`).
pub const DEFAULT_DISPATCH_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum `timeout_s` allowed for `AwaitDispatch` (10 minutes).
pub const MAX_AWAIT_DISPATCH_TIMEOUT_SECS: u32 = 600;

/// Delay before a Shell dispatch with no OSC 133 D completion signal is tagged
/// `no_completion_signal = true` (it stays `Running` — never guessed as `Done`).
const SHELL_NO_SIGNAL_NOTICE_SECS: u64 = 5;

#[derive(Debug, Clone)]
pub(crate) struct QueuedDispatch {
    pub dispatch_id: String,
    pub pane_id: PaneId,
    pub full_payload: String,
    pub mode: DispatchMode,
    pub require_agent: bool,
    pub is_shell_target: bool,
    pub deadline_s: Option<u32>,
    pub started_at_ms: i64,
}

pub(crate) struct DispatchRuntime {
    /// Currently active dispatch per `pane_id` -> `(dispatch_id, cancel_tx)`.
    active: BTreeMap<String, (String, watch::Sender<bool>)>,
    /// FIFO queue of waiting dispatches per `pane_id`.
    queues: BTreeMap<String, VecDeque<QueuedDispatch>>,
    /// Broadcast channel emitting `dispatch_id` on every local or mirrored state transition.
    updated_tx: broadcast::Sender<String>,
    /// Tracks terminal dispatches whose MCP feedback context has already been injected locally.
    feedback_sent: HashSet<String>,
    /// Configurable ack timeout (default 30s; overridable in tests).
    ack_timeout: Duration,
}

impl Default for DispatchRuntime {
    fn default() -> Self {
        let (updated_tx, _) = broadcast::channel(512);
        Self {
            active: BTreeMap::new(),
            queues: BTreeMap::new(),
            updated_tx,
            feedback_sent: HashSet::new(),
            ack_timeout: DEFAULT_DISPATCH_ACK_TIMEOUT,
        }
    }
}

impl DispatchRuntime {
    pub(crate) fn subscribe_updates(&self) -> broadcast::Receiver<String> {
        self.updated_tx.subscribe()
    }

    pub(crate) fn notify_updated(&self, dispatch_id: &str) {
        let _ = self.updated_tx.send(dispatch_id.to_string());
    }

    pub(crate) fn claim_feedback_once(&mut self, dispatch_id: &str) -> bool {
        if self.feedback_sent.len() > 2048 {
            self.feedback_sent.clear();
        }
        self.feedback_sent.insert(dispatch_id.to_string())
    }

    #[cfg(test)]
    pub(crate) fn set_ack_timeout_for_test(&mut self, timeout: Duration) {
        self.ack_timeout = timeout;
    }
}

impl TmatedEngine {
    /// Create a new `Dispatch` record for a target pane (used by L1 `CreateDispatch`,
    /// MCP `tmate_dispatch_pane`, and forwarded cross-machine requests).
    ///
    /// `forwarded_peer_node_id`: `Some(peer_id)` when arriving via authenticated Mesh
    /// `ForwardRequest`, or `None` for local L1/MCP calls. Caller identity is ALWAYS derived
    /// from this authenticated context — never self-reported by the request.
    pub(crate) async fn handle_create_dispatch(
        &self,
        target_pane_id: PaneId,
        payload: String,
        mode: DispatchMode,
        origin: DispatchOrigin,
        deadline_s: Option<u32>,
        parent_dispatch_id: Option<String>,
        forwarded_peer_node_id: Option<&str>,
    ) -> ClientResponse {
        let payload_trimmed = payload.trim().to_string();
        if payload_trimmed.is_empty() {
            return ClientResponse::Error {
                code: "empty_payload".into(),
                message: "Dispatch payload cannot be empty".into(),
            };
        }
        if payload_trimmed.len() > MAX_DISPATCH_PAYLOAD_BYTES {
            return ClientResponse::Error {
                code: "payload_too_large".into(),
                message: format!(
                    "Dispatch payload exceeds maximum size of {} bytes",
                    MAX_DISPATCH_PAYLOAD_BYTES
                ),
            };
        }

        let Some(pane) = self.store.get_pane(&target_pane_id).ok().flatten() else {
            return ClientResponse::Error {
                code: "pane_not_found".into(),
                message: format!("Pane '{target_pane_id}' not found"),
            };
        };

        // Determine the expected caller node from authenticated transport (never from request).
        let caller_node_id = forwarded_peer_node_id.unwrap_or(self.node_id.as_str());

        // If the target pane lives on a remote peer and this is a local request, forward to
        // its owner server so the owner remains the single source of truth.
        let owner_server_id = canonicalize_server_id(&pane.server_id, &self.node_id);
        let is_local_owner = pane.server_id == "local" || owner_server_id == self.node_id;
        if !is_local_owner {
            if forwarded_peer_node_id.is_some() {
                return ClientResponse::Error {
                    code: "not_pane_owner".into(),
                    message: format!(
                        "Pane '{target_pane_id}' is owned by '{owner_server_id}', not this node"
                    ),
                };
            }
            let Some(peer_addr) = self.peer_mesh_addr(&pane.server_id) else {
                return ClientResponse::Error {
                    code: "peer_offline".into(),
                    message: format!("Owner server '{}' has no Mesh address", pane.server_id),
                };
            };
            let forwarded = ClientRequest::CreateDispatch {
                target_pane_id,
                payload: payload_trimmed,
                mode,
                origin,
                deadline_s,
                parent_dispatch_id,
            };
            let resp = self.forward_request_to_peer(&peer_addr, forwarded).await;
            if let ClientResponse::Dispatch(ref d) = resp {
                // Mirror sanitized record locally (full payload stays strictly on owner).
                let _ = self.store.upsert_dispatch(d, None);
                self.emit_dispatch_updated(d);
            }
            return resp;
        }

        // Owner-side caller verification for `origin = Mcp { caller_pane_id }`:
        // verify that `caller_pane_id` actually belongs to the authenticated requesting node.
        if let DispatchOrigin::Mcp { ref caller_pane_id } = origin {
            if caller_pane_id.trim().is_empty() {
                return ClientResponse::Error {
                    code: "unauthorized_caller_pane".into(),
                    message: "MCP dispatch requires a non-empty caller_pane_id".into(),
                };
            }
            let Some(caller_pane) = self.store.get_pane(caller_pane_id).ok().flatten() else {
                return ClientResponse::Error {
                    code: "unauthorized_caller_pane".into(),
                    message: format!("Caller pane '{caller_pane_id}' not found"),
                };
            };
            let caller_pane_owner = canonicalize_server_id(&caller_pane.server_id, &self.node_id);
            if caller_pane_owner != caller_node_id {
                return ClientResponse::Error {
                    code: "unauthorized_caller_pane".into(),
                    message: format!(
                        "Caller pane '{caller_pane_id}' belongs to '{caller_pane_owner}', not '{caller_node_id}'"
                    ),
                };
            }
        }

        // Pre-flight target kind classification.
        let (require_agent, is_shell_target) = self.classify_dispatch_target(&pane, mode, &origin);

        // Live pre-send check before accepting the dispatch if the pane is already dead or
        // clearly not running an agent when an agent is required.
        if let Err((code, message)) = self.verify_live_target(&pane, require_agent).await {
            return ClientResponse::Error { code, message };
        }

        let now = Utc::now().timestamp_millis();
        let resolved_addr = self.resolve_pane_display_addr(&pane);
        let message_id = match &origin {
            DispatchOrigin::TeamMessage { message_id, .. } => message_id.clone(),
            _ => String::new(),
        };
        let dispatch = Dispatch {
            id: new_id("dsp"),
            message_id,
            origin,
            mode,
            target: MentionTarget::Pane {
                server_id: owner_server_id.clone(),
                pane_id: pane.id.clone(),
                label: resolved_addr.clone(),
            },
            resolved_pane_id: pane.id.clone(),
            resolved_server_id: owner_server_id,
            resolved_addr,
            payload: truncate_dispatch_payload_preview(&payload_trimmed),
            status: DispatchStatus::Queued,
            output_excerpt: String::new(),
            started_at_ms: now,
            sent_at_ms: None,
            acked_at_ms: None,
            last_activity_ms: None,
            finished_at_ms: None,
            deadline_s,
            parent_dispatch_id,
            error_code: None,
            error_message: None,
            exit_code: None,
            no_completion_signal: false,
        };

        if let Err(e) = self
            .store
            .upsert_dispatch(&dispatch, Some(&payload_trimmed))
        {
            return err_resp("create_dispatch", e);
        }
        self.broadcast_owner_dispatch_update(&dispatch);

        self.enqueue_dispatch_job(QueuedDispatch {
            dispatch_id: dispatch.id.clone(),
            pane_id: pane.id.clone(),
            full_payload: payload_trimmed,
            mode,
            require_agent,
            is_shell_target,
            deadline_s,
            started_at_ms: now,
        });

        ClientResponse::Dispatch(Box::new(dispatch.wire_sanitized()))
    }

    /// Create and enqueue a `Dispatch` originating from a `TeamMessage` `@mention`.
    /// Called by `handle_send_team_message` on the message-handling daemon; if the target
    /// pane is on a remote peer, it forwards creation to the target pane's owner server.
    pub(crate) async fn start_team_message_dispatch(
        &self,
        team_kind: Option<TeamKind>,
        dispatch: Dispatch,
        full_payload: String,
    ) {
        let Some(pane) = self
            .store
            .get_pane(&dispatch.resolved_pane_id)
            .ok()
            .flatten()
        else {
            let mut failed = dispatch;
            failed.status = DispatchStatus::Failed;
            failed.finished_at_ms = Some(Utc::now().timestamp_millis());
            failed.error_code = Some("pane_not_found".into());
            failed.error_message = Some(format!(
                "Target pane '{}' not found",
                failed.resolved_pane_id
            ));
            let _ = self.store.upsert_dispatch(&failed, None);
            self.emit_dispatch_updated(&failed);
            return;
        };

        let owner_server_id = canonicalize_server_id(&pane.server_id, &self.node_id);
        let is_local_owner = pane.server_id == "local" || owner_server_id == self.node_id;
        if !is_local_owner {
            // Remote owner drives the state machine and pushes `MeshFrame::DispatchUpdated`.
            let Some(peer_addr) = self.peer_mesh_addr(&pane.server_id) else {
                let mut failed = dispatch;
                failed.status = DispatchStatus::Failed;
                failed.finished_at_ms = Some(Utc::now().timestamp_millis());
                failed.error_code = Some("peer_offline".into());
                failed.error_message = Some(format!(
                    "Owner server '{}' has no Mesh address",
                    pane.server_id
                ));
                let _ = self.store.upsert_dispatch(&failed, None);
                self.emit_dispatch_updated(&failed);
                return;
            };
            let forwarded = ClientRequest::CreateDispatch {
                target_pane_id: pane.id.clone(),
                payload: full_payload,
                mode: dispatch.mode,
                origin: dispatch.origin.clone(),
                deadline_s: dispatch.deadline_s,
                parent_dispatch_id: dispatch.parent_dispatch_id.clone(),
            };
            match self.forward_request_to_peer(&peer_addr, forwarded).await {
                ClientResponse::Dispatch(remote_d) => {
                    // Replace the placeholder dispatch id with the owner-authoritative record
                    // in our local mirror if needed.
                    let _ = self.store.upsert_dispatch(&remote_d, None);
                    self.emit_dispatch_updated(&remote_d);
                }
                ClientResponse::Error { code, message } => {
                    let mut failed = dispatch;
                    failed.status = DispatchStatus::Failed;
                    failed.finished_at_ms = Some(Utc::now().timestamp_millis());
                    failed.error_code = Some(code);
                    failed.error_message = Some(message);
                    let _ = self.store.upsert_dispatch(&failed, None);
                    self.emit_dispatch_updated(&failed);
                }
                _ => {}
            }
            return;
        }

        let is_shell_target = matches!(team_kind, Some(TeamKind::Shell))
            || (team_kind.is_none() && !pane.is_agent_pane());
        let require_agent = matches!(team_kind, Some(TeamKind::Agent))
            || (!is_shell_target && pane.is_agent_pane());

        if let Err(e) = self.store.upsert_dispatch(&dispatch, Some(&full_payload)) {
            tracing::warn!(error = %e, dispatch_id = %dispatch.id, "failed to persist team dispatch");
            return;
        }
        self.broadcast_owner_dispatch_update(&dispatch);

        self.enqueue_dispatch_job(QueuedDispatch {
            dispatch_id: dispatch.id.clone(),
            pane_id: dispatch.resolved_pane_id.clone(),
            full_payload,
            mode: dispatch.mode,
            require_agent,
            is_shell_target,
            deadline_s: dispatch.deadline_s,
            started_at_ms: dispatch.started_at_ms,
        });
    }

    pub(crate) async fn handle_await_dispatch(
        &self,
        dispatch_ids: Vec<String>,
        timeout_s: Option<u32>,
    ) -> ClientResponse {
        if dispatch_ids.is_empty() {
            return ClientResponse::Error {
                code: "invalid_argument".into(),
                message: "dispatch_ids cannot be empty".into(),
            };
        }
        let clamped_secs = timeout_s
            .unwrap_or(60)
            .clamp(1, MAX_AWAIT_DISPATCH_TIMEOUT_SECS);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(clamped_secs));

        // Subscribe BEFORE checking storage to eliminate missed-wakeup races.
        let mut rx = {
            let rt = self
                .dispatch_runtime
                .lock()
                .expect("dispatch runtime mutex poisoned");
            rt.subscribe_updates()
        };

        let snapshot = |ids: &[String]| -> Vec<Dispatch> {
            ids.iter()
                .filter_map(|id| {
                    self.store
                        .get_dispatch(id)
                        .ok()
                        .flatten()
                        .map(|d| d.wire_sanitized())
                })
                .collect()
        };

        let initial = snapshot(&dispatch_ids);
        if initial.is_empty() {
            return ClientResponse::Error {
                code: "dispatch_not_found".into(),
                message: format!("No matching dispatches found for {:?}", dispatch_ids),
            };
        }
        if initial.iter().any(|d| d.status.is_terminal()) {
            return ClientResponse::AwaitDispatchResult {
                dispatches: initial,
                timed_out: false,
            };
        }

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return ClientResponse::AwaitDispatchResult {
                    dispatches: snapshot(&dispatch_ids),
                    timed_out: true,
                };
            }
            tokio::select! {
                _ = tokio::time::sleep(remaining) => {
                    return ClientResponse::AwaitDispatchResult {
                        dispatches: snapshot(&dispatch_ids),
                        timed_out: true,
                    };
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(updated_id) if dispatch_ids.iter().any(|id| id == &updated_id) => {
                            let cur = snapshot(&dispatch_ids);
                            if cur.iter().any(|d| d.status.is_terminal()) {
                                return ClientResponse::AwaitDispatchResult {
                                    dispatches: cur,
                                    timed_out: false,
                                };
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let cur = snapshot(&dispatch_ids);
                            if cur.iter().any(|d| d.status.is_terminal()) {
                                return ClientResponse::AwaitDispatchResult {
                                    dispatches: cur,
                                    timed_out: false,
                                };
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            return ClientResponse::AwaitDispatchResult {
                                dispatches: snapshot(&dispatch_ids),
                                timed_out: true,
                            };
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn handle_list_dispatches(
        &self,
        origin_pane_id: Option<PaneId>,
        status: Option<DispatchStatus>,
    ) -> ClientResponse {
        match self
            .store
            .list_dispatches(origin_pane_id.as_deref(), status, 200)
        {
            Ok(list) => {
                ClientResponse::Dispatches(list.into_iter().map(|d| d.wire_sanitized()).collect())
            }
            Err(e) => err_resp("list_dispatches", e),
        }
    }

    pub(crate) async fn handle_cancel_dispatch(
        &self,
        dispatch_id: String,
        interrupt_and_send: bool,
        forwarded_peer_node_id: Option<&str>,
    ) -> ClientResponse {
        // If this dispatch is owned by a remote peer and called locally, forward cancel to owner.
        if forwarded_peer_node_id.is_none()
            && let Ok(Some(existing)) = self.store.get_dispatch(&dispatch_id)
        {
            let owner = canonicalize_server_id(&existing.resolved_server_id, &self.node_id);
            if owner != self.node_id
                && existing.resolved_server_id != "local"
                && let Some(peer_addr) = self.peer_mesh_addr(&existing.resolved_server_id)
            {
                let resp = self
                    .forward_request_to_peer(
                        &peer_addr,
                        ClientRequest::CancelDispatch {
                            dispatch_id: dispatch_id.clone(),
                            interrupt_and_send,
                        },
                    )
                    .await;
                if let ClientResponse::Dispatch(ref d) = resp {
                    let _ = self.store.upsert_dispatch(d, None);
                    self.emit_dispatch_updated(d);
                }
                return resp;
            }
        }

        let mut cancelled_pane: Option<String> = None;
        let mut removed_from_queue = false;
        let mut promoted_queued_id: Option<String> = None;
        let mut interrupted_active_id: Option<String> = None;

        {
            let mut rt = self
                .dispatch_runtime
                .lock()
                .expect("dispatch runtime mutex poisoned");
            // 1. Check queued dispatches first.
            let mut matched_pane_id: Option<String> = None;
            for (pane_id, q) in &mut rt.queues {
                if let Some(pos) = q.iter().position(|p| p.dispatch_id == dispatch_id) {
                    if !interrupt_and_send {
                        q.remove(pos);
                        removed_from_queue = true;
                    } else if let Some(item) = q.remove(pos) {
                        promoted_queued_id = Some(item.dispatch_id.clone());
                        q.push_front(item);
                        matched_pane_id = Some(pane_id.clone());
                    }
                    break;
                }
            }
            if let Some(pane_id) = matched_pane_id
                && let Some((active_id, cancel_tx)) = rt.active.get(&pane_id)
            {
                interrupted_active_id = Some(active_id.clone());
                let _ = cancel_tx.send(true);
                cancelled_pane = Some(pane_id);
            }
            // 2. Check active dispatches.
            if !removed_from_queue && promoted_queued_id.is_none() && cancelled_pane.is_none() {
                for (pane_id, (active_id, cancel_tx)) in &rt.active {
                    if active_id == &dispatch_id {
                        let _ = cancel_tx.send(true);
                        cancelled_pane = Some(pane_id.clone());
                        break;
                    }
                }
            }
        }

        if interrupt_and_send && let Some(pid) = cancelled_pane {
            let _ = self.handle_write_terminal(pid, vec![0x03], false).await;
        }

        let now = Utc::now().timestamp_millis();
        if let Some(promoted_id) = promoted_queued_id {
            if let Some(active_id) = interrupted_active_id {
                self.mark_dispatch_terminal(
                    &active_id,
                    DispatchStatus::Cancelled,
                    None,
                    None,
                    None,
                    None,
                    now,
                );
            }
            if let Ok(Some(d)) = self.store.get_dispatch(&promoted_id) {
                return ClientResponse::Dispatch(Box::new(d.wire_sanitized()));
            }
        }

        if let Some(d) = self.mark_dispatch_terminal(
            &dispatch_id,
            DispatchStatus::Cancelled,
            None,
            None,
            None,
            None,
            now,
        ) {
            return ClientResponse::Dispatch(Box::new(d.wire_sanitized()));
        }

        ClientResponse::Error {
            code: "dispatch_not_found".into(),
            message: format!("Dispatch '{dispatch_id}' not found"),
        }
    }

    /// Apply an inbound `MeshFrame::DispatchUpdated` after verifying `peer_node_id` is the
    /// authoritative owner (`dispatch.resolved_server_id`).
    pub(crate) fn handle_incoming_dispatch_updated(
        &self,
        dispatch: Dispatch,
        authenticated_peer_node_id: Option<&str>,
    ) {
        let Some(sender_node_id) = authenticated_peer_node_id else {
            tracing::warn!(
                dispatch_id = %dispatch.id,
                "dropping MeshFrame::DispatchUpdated without authenticated peer identity"
            );
            return;
        };
        let expected_owner = canonicalize_server_id(&dispatch.resolved_server_id, &self.node_id);
        if expected_owner != sender_node_id {
            tracing::warn!(
                dispatch_id = %dispatch.id,
                sender = %sender_node_id,
                expected_owner = %expected_owner,
                "dropping MeshFrame::DispatchUpdated from non-owner peer"
            );
            return;
        }
        let sanitized = dispatch.wire_sanitized();
        if let Err(e) = self.store.upsert_dispatch(&sanitized, None) {
            tracing::warn!(error = %e, dispatch_id = %sanitized.id, "failed to mirror dispatch");
            return;
        }
        self.emit_dispatch_updated(&sanitized);
        if sanitized.status.is_terminal() {
            self.maybe_inject_mcp_feedback(&sanitized);
        }
    }

    fn classify_dispatch_target(
        &self,
        pane: &PaneRecord,
        mode: DispatchMode,
        origin: &DispatchOrigin,
    ) -> (bool, bool) {
        if let DispatchOrigin::TeamMessage { team_id, .. } = origin
            && let Ok(Some(team)) = self.store.get_team(team_id)
        {
            return match team.kind {
                Some(TeamKind::Agent) => (true, false),
                Some(TeamKind::Shell) => (false, true),
                None => {
                    let is_agent = pane.is_agent_pane();
                    (is_agent, !is_agent)
                }
            };
        }
        if mode == DispatchMode::Context {
            return (true, false);
        }
        let is_agent = pane.is_agent_pane();
        (is_agent, !is_agent)
    }

    /// Live pre-send check against the target pane and its live `tmate-runner` process tree.
    async fn verify_live_target(
        &self,
        pane: &PaneRecord,
        require_agent: bool,
    ) -> Result<(), (String, String)> {
        if matches!(
            pane.status,
            PaneStatus::Completed | PaneStatus::Failed | PaneStatus::UnknownOffline
        ) {
            return Err((
                "pane_not_running".into(),
                format!(
                    "Target pane '{}' is not running ({:?})",
                    pane.id, pane.status
                ),
            ));
        }

        let Some(endpoint) = pane.runner_socket.as_deref() else {
            return Err((
                "runner_offline".into(),
                format!("Target pane '{}' has no live runner", pane.id),
            ));
        };

        let info =
            match tmate_protocol::send_runner_request(endpoint, &RunnerRequest::GetInfo).await {
                Ok(RunnerResponse::Info(info)) => info,
                Ok(_) => {
                    return Err((
                        "runner_offline".into(),
                        format!("Target pane '{}' runner returned unexpected info", pane.id),
                    ));
                }
                Err(e) => {
                    return Err((
                        "runner_offline".into(),
                        format!("Target pane '{}' runner is unreachable: {e}", pane.id),
                    ));
                }
            };

        if !info.running {
            return Err((
                "pane_not_running".into(),
                format!("Target pane '{}' process has already exited", pane.id),
            ));
        }

        if require_agent && info.detected_agent.is_none() {
            // Live process-tree check found no known agent process (e.g. agent exited back to
            // a LoginShell). Reject explicitly rather than dumping prompts into a plain shell.
            return Err((
                "target_not_agent".into(),
                "Target pane is not currently running a coding agent (may have exited back to shell)"
                    .into(),
            ));
        }

        Ok(())
    }

    pub(crate) fn resolve_pane_display_addr(&self, pane: &PaneRecord) -> String {
        let slug = self.display_server_slug(&pane.server_id);
        format!(
            "{}/w{}/t{}/p{}",
            slug, pane.workspace_num, pane.tab_num, pane.pane_num
        )
    }

    fn enqueue_dispatch_job(&self, job: QueuedDispatch) {
        let pane_id = job.pane_id.clone();
        let should_start = {
            let mut rt = self
                .dispatch_runtime
                .lock()
                .expect("dispatch runtime mutex poisoned");
            rt.queues.entry(pane_id.clone()).or_default().push_back(job);
            !rt.active.contains_key(&pane_id)
        };
        if should_start {
            self.start_next_dispatch_for_pane(pane_id);
        }
    }

    fn start_next_dispatch_for_pane(&self, pane_id: String) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let next = {
            let mut rt = self
                .dispatch_runtime
                .lock()
                .expect("dispatch runtime mutex poisoned");
            if rt.active.contains_key(&pane_id) {
                return;
            }
            let Some(item) = rt.queues.get_mut(&pane_id).and_then(|q| q.pop_front()) else {
                rt.queues.remove(&pane_id);
                return;
            };
            let (cancel_tx, cancel_rx) = watch::channel(false);
            rt.active
                .insert(pane_id.clone(), (item.dispatch_id.clone(), cancel_tx));
            (item, cancel_rx)
        };

        tokio::spawn(async move {
            let (job, cancel_rx) = next;
            engine.run_owner_dispatch(job, cancel_rx).await;

            {
                let mut rt = engine
                    .dispatch_runtime
                    .lock()
                    .expect("dispatch runtime mutex poisoned");
                rt.active.remove(&pane_id);
            }
            engine.start_next_dispatch_for_pane(pane_id);
        });
    }

    async fn run_owner_dispatch(
        self: &Arc<Self>,
        job: QueuedDispatch,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        let pane_id = job.pane_id.clone();
        let dispatch_id = job.dispatch_id.clone();
        let deadline_instant = job.deadline_s.map(|secs| {
            let elapsed_ms = (Utc::now().timestamp_millis() - job.started_at_ms).max(0) as u64;
            let total_ms = u64::from(secs).saturating_mul(1000);
            tokio::time::Instant::now() + Duration::from_millis(total_ms.saturating_sub(elapsed_ms))
        });

        // 1. If the target agent pane is currently mid-turn (received TurnStarted without
        //    TurnCompleted), wait in the per-pane queue until that turn finishes so we never
        //    inject keystrokes into a busy agent's prompt.
        if !job.is_shell_target && job.mode == DispatchMode::Pty {
            let mut turn_done_rx = self.agent_control.subscribe_turn_completed();
            while self.agent_control.is_in_turn(&pane_id) {
                if *cancel_rx.borrow() {
                    self.mark_dispatch_terminal(
                        &dispatch_id,
                        DispatchStatus::Cancelled,
                        None,
                        None,
                        None,
                        None,
                        Utc::now().timestamp_millis(),
                    );
                    return;
                }
                let deadline_fut = async {
                    match deadline_instant {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() {
                            self.mark_dispatch_terminal(
                                &dispatch_id,
                                DispatchStatus::Cancelled,
                                None,
                                None,
                                None,
                                None,
                                Utc::now().timestamp_millis(),
                            );
                            return;
                        }
                    }
                    _ = deadline_fut => {
                        self.mark_dispatch_terminal(
                            &dispatch_id,
                            DispatchStatus::Failed,
                            None,
                            Some("timeout".into()),
                            Some("Dispatch exceeded deadline while waiting for target turn".into()),
                            None,
                            Utc::now().timestamp_millis(),
                        );
                        return;
                    }
                    recv = turn_done_rx.recv() => {
                        match recv {
                            Ok(done_pid) if done_pid == pane_id => break,
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        }

        // 2. Live pre-send check right at send time (prevents D5 stale agent status).
        let Some(pane) = self.store.get_pane(&pane_id).ok().flatten() else {
            self.mark_dispatch_terminal(
                &dispatch_id,
                DispatchStatus::Failed,
                None,
                Some("pane_not_found".into()),
                Some(format!("Target pane '{pane_id}' no longer exists")),
                None,
                Utc::now().timestamp_millis(),
            );
            return;
        };
        if let Err((code, message)) = self.verify_live_target(&pane, job.require_agent).await {
            if code == "runner_offline" || code == "pane_not_running" {
                let mut dead_sess = pane;
                dead_sess.status = PaneStatus::Completed;
                dead_sess.updated_at = Utc::now();
                let _ = self.store.upsert_pane(&dead_sess);
                self.prune_closed_pane_from_teams(&pane_id);
            }
            self.mark_dispatch_terminal(
                &dispatch_id,
                DispatchStatus::Failed,
                None,
                Some(code),
                Some(message),
                None,
                Utc::now().timestamp_millis(),
            );
            return;
        }

        // Subscribe to agent hooks BEFORE writing/enqueueing so we never miss fast TurnStarted/TurnCompleted.
        let mut turn_started_rx = self.agent_control.subscribe_turn_started();
        let mut turn_done_rx = self.agent_control.subscribe_turn_completed();

        // Capture current PTY cursor before writing so output excerpt contains only this turn.
        let mut cursor = match self
            .handle_read_terminal(pane_id.clone(), u64::MAX, Some(0), false)
            .await
        {
            ClientResponse::Terminal(chunk) => chunk.next_offset,
            _ => 0,
        };

        // 3. Deliver payload (PTY bracketed-paste write or Context queue injection).
        let sent_now = Utc::now().timestamp_millis();
        match job.mode {
            DispatchMode::Pty => {
                let bytes = format_prompt_for_pty(&job.full_payload);
                if let ClientResponse::Error { code, message } = self
                    .handle_write_terminal(pane_id.clone(), bytes, false)
                    .await
                {
                    if message.contains("has no live runner")
                        && let Ok(Some(mut dead_sess)) = self.store.get_pane(&pane_id)
                    {
                        dead_sess.status = PaneStatus::Completed;
                        dead_sess.updated_at = Utc::now();
                        let _ = self.store.upsert_pane(&dead_sess);
                        self.prune_closed_pane_from_teams(&pane_id);
                    }
                    self.mark_dispatch_terminal(
                        &dispatch_id,
                        DispatchStatus::Failed,
                        None,
                        Some(code),
                        Some(format!("Dispatch write failed: {message}")),
                        None,
                        Utc::now().timestamp_millis(),
                    );
                    return;
                }
            }
            DispatchMode::Context => {
                let src = Some(format!("dispatch:{dispatch_id}"));
                self.agent_control
                    .enqueue_context(&pane_id, job.full_payload.clone(), src);
            }
        }

        // Transition Queued -> Sent (or Running immediately for Shell targets).
        let mut current_status = if job.is_shell_target {
            DispatchStatus::Running
        } else {
            DispatchStatus::Sent
        };
        self.update_dispatch_record(&dispatch_id, |d| {
            d.status = current_status;
            d.sent_at_ms = Some(sent_now);
            d.last_activity_ms = Some(sent_now);
            if job.is_shell_target {
                d.acked_at_ms = Some(sent_now);
            }
        });

        // 4. Event-driven wait loop:
        //    - Agent targets: Sent --(TurnStarted)--> Running --(TurnCompleted)--> Done
        //      (30s ack timeout -> Undelivered for Pty mode only; late TurnStarted recovers to Running;
        //       Context mode has no ack timeout).
        //    - Shell targets: OSC 133 D (exit_code) > process exit. Never guessed via quiet timeout.
        let ack_timeout = {
            let rt = self
                .dispatch_runtime
                .lock()
                .expect("dispatch runtime mutex poisoned");
            rt.ack_timeout
        };
        let ack_deadline = if !job.is_shell_target && job.mode == DispatchMode::Pty {
            Some(tokio::time::Instant::now() + ack_timeout)
        } else {
            None
        };
        let shell_signal_notice_at = if job.is_shell_target {
            Some(tokio::time::Instant::now() + Duration::from_secs(SHELL_NO_SIGNAL_NOTICE_SECS))
        } else {
            None
        };

        let mut tail_buf: Vec<u8> = Vec::new();
        let mut last_activity_persisted = Instant::now();
        let mut shell_no_signal_marked = false;
        let mut consecutive_errors = 0u32;

        loop {
            if *cancel_rx.borrow() {
                let excerpt = clean_output_excerpt(&tail_buf, &job.full_payload);
                self.mark_dispatch_terminal(
                    &dispatch_id,
                    DispatchStatus::Cancelled,
                    Some(excerpt),
                    None,
                    None,
                    None,
                    Utc::now().timestamp_millis(),
                );
                return;
            }

            let ack_timer = async {
                if current_status == DispatchStatus::Sent
                    && let Some(dl) = ack_deadline
                {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let deadline_timer = async {
                match deadline_instant {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let shell_notice_timer = async {
                if job.is_shell_target
                    && !shell_no_signal_marked
                    && let Some(at) = shell_signal_notice_at
                {
                    tokio::time::sleep_until(at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            let read_fut = self.handle_read_terminal(pane_id.clone(), cursor, Some(350), false);

            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        let excerpt = clean_output_excerpt(&tail_buf, &job.full_payload);
                        self.mark_dispatch_terminal(
                            &dispatch_id,
                            DispatchStatus::Cancelled,
                            Some(excerpt),
                            None,
                            None,
                            None,
                            Utc::now().timestamp_millis(),
                        );
                        return;
                    }
                }
                _ = deadline_timer => {
                    // Explicitly do NOT send Ctrl+C on deadline timeout.
                    let excerpt = clean_output_excerpt(&tail_buf, &job.full_payload);
                    self.mark_dispatch_terminal(
                        &dispatch_id,
                        DispatchStatus::Failed,
                        Some(excerpt),
                        Some("timeout".into()),
                        Some(format!("Dispatch exceeded deadline of {}s", job.deadline_s.unwrap_or(0))),
                        None,
                        Utc::now().timestamp_millis(),
                    );
                    return;
                }
                _ = ack_timer => {
                    if current_status == DispatchStatus::Sent {
                        current_status = DispatchStatus::Undelivered;
                        self.update_dispatch_record(&dispatch_id, |d| {
                            d.status = DispatchStatus::Undelivered;
                            d.error_code = Some("ack_timeout".into());
                            d.error_message = Some(
                                "No TurnStarted acknowledgement received within 30s".into(),
                            );
                        });
                    }
                }
                _ = shell_notice_timer => {
                    if job.is_shell_target && !shell_no_signal_marked {
                        shell_no_signal_marked = true;
                        self.update_dispatch_record(&dispatch_id, |d| {
                            d.no_completion_signal = true;
                        });
                    }
                }
                Ok(started_pid) = turn_started_rx.recv(), if !job.is_shell_target => {
                    if started_pid == pane_id
                        && matches!(current_status, DispatchStatus::Sent | DispatchStatus::Undelivered)
                    {
                        current_status = DispatchStatus::Running;
                        let ack_now = Utc::now().timestamp_millis();
                        self.update_dispatch_record(&dispatch_id, |d| {
                            d.status = DispatchStatus::Running;
                            d.acked_at_ms = Some(ack_now);
                            d.last_activity_ms = Some(ack_now);
                            d.error_code = None;
                            d.error_message = None;
                        });
                    }
                }
                Ok(done_pid) = turn_done_rx.recv(), if !job.is_shell_target => {
                    if done_pid == pane_id {
                        // Drain any trailing PTY bytes buffered right before the Stop hook fired.
                        if let ClientResponse::Terminal(chunk) = self
                            .handle_read_terminal(pane_id.clone(), cursor, Some(50), false)
                            .await
                            && !chunk.data.is_empty()
                        {
                            append_tail_bytes(&mut tail_buf, &chunk.data, MAX_DISPATCH_EXCERPT_BYTES);
                        }
                        let excerpt = clean_output_excerpt(&tail_buf, &job.full_payload);
                        self.mark_dispatch_terminal(
                            &dispatch_id,
                            DispatchStatus::Done,
                            Some(excerpt),
                            None,
                            None,
                            None,
                            Utc::now().timestamp_millis(),
                        );
                        return;
                    }
                }
                resp = read_fut => {
                    match resp {
                        ClientResponse::Terminal(chunk) => {
                            consecutive_errors = 0;
                            if !chunk.data.is_empty() {
                                append_tail_bytes(&mut tail_buf, &chunk.data, MAX_DISPATCH_EXCERPT_BYTES);
                                if last_activity_persisted.elapsed() >= Duration::from_secs(2) {
                                    last_activity_persisted = Instant::now();
                                    let act_now = Utc::now().timestamp_millis();
                                    self.update_dispatch_record(&dispatch_id, |d| {
                                        d.last_activity_ms = Some(act_now);
                                    });
                                }
                            }
                            cursor = chunk.next_offset;

                            // Shell target completion: OSC 133 D > process exit.
                            if job.is_shell_target
                                && let Some(cmd_exit) = chunk.last_command_exit_code
                            {
                                let excerpt = clean_output_excerpt(&tail_buf, &job.full_payload);
                                self.mark_dispatch_terminal(
                                    &dispatch_id,
                                    DispatchStatus::Done,
                                    Some(excerpt),
                                    None,
                                    None,
                                    Some(cmd_exit),
                                    Utc::now().timestamp_millis(),
                                );
                                return;
                            }

                            if chunk.exited {
                                let excerpt = clean_output_excerpt(&tail_buf, &job.full_payload);
                                if job.is_shell_target {
                                    let ok = chunk.exit_code.unwrap_or(0) == 0;
                                    self.mark_dispatch_terminal(
                                        &dispatch_id,
                                        if ok { DispatchStatus::Done } else { DispatchStatus::Failed },
                                        Some(excerpt),
                                        (!ok).then(|| "process_exited".into()),
                                        (!ok).then(|| format!("Shell exited with code {:?}", chunk.exit_code)),
                                        chunk.exit_code,
                                        Utc::now().timestamp_millis(),
                                    );
                                } else {
                                    self.mark_dispatch_terminal(
                                        &dispatch_id,
                                        DispatchStatus::Failed,
                                        Some(excerpt),
                                        Some("pane_exited".into()),
                                        Some("Target pane exited before completing dispatch".into()),
                                        chunk.exit_code,
                                        Utc::now().timestamp_millis(),
                                    );
                                }
                                return;
                            }
                        }
                        ClientResponse::Error { message, .. } => {
                            consecutive_errors += 1;
                            if consecutive_errors >= 3 {
                                let excerpt = clean_output_excerpt(&tail_buf, &job.full_payload);
                                self.mark_dispatch_terminal(
                                    &dispatch_id,
                                    DispatchStatus::Failed,
                                    Some(excerpt),
                                    Some("runner_offline".into()),
                                    Some(message),
                                    None,
                                    Utc::now().timestamp_millis(),
                                );
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn update_dispatch_record<F>(&self, dispatch_id: &str, f: F) -> Option<Dispatch>
    where
        F: FnOnce(&mut Dispatch),
    {
        let mut d = self.store.get_dispatch(dispatch_id).ok().flatten()?;
        if d.status.is_terminal() {
            return Some(d);
        }
        f(&mut d);
        if self.store.upsert_dispatch(&d, None).is_ok() {
            self.broadcast_owner_dispatch_update(&d);
            Some(d)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn mark_dispatch_terminal(
        &self,
        dispatch_id: &str,
        status: DispatchStatus,
        output_excerpt: Option<String>,
        error_code: Option<String>,
        error_message: Option<String>,
        exit_code: Option<i32>,
        finished_at_ms: i64,
    ) -> Option<Dispatch> {
        let mut d = self.store.get_dispatch(dispatch_id).ok().flatten()?;
        if d.status.is_terminal() {
            return Some(d);
        }
        d.status = status;
        d.finished_at_ms = Some(finished_at_ms);
        if let Some(ex) = output_excerpt {
            d.output_excerpt = ex;
        }
        if error_code.is_some() {
            d.error_code = error_code;
        }
        if error_message.is_some() {
            d.error_message = error_message;
        }
        if exit_code.is_some() {
            d.exit_code = exit_code;
        }
        if self.store.upsert_dispatch(&d, None).is_err() {
            return None;
        }
        // Replicate parent TeamMessage if applicable.
        if !d.message_id.is_empty()
            && let Ok(Some(msg)) = self.store.get_team_message(&d.message_id)
        {
            self.replicate_team_message(&msg);
        }
        self.broadcast_owner_dispatch_update(&d);
        self.maybe_inject_mcp_feedback(&d);
        Some(d)
    }

    fn emit_dispatch_updated(&self, dispatch: &Dispatch) {
        let sanitized = dispatch.wire_sanitized();
        let team_id = match &sanitized.origin {
            DispatchOrigin::TeamMessage { team_id, .. } => Some(team_id.as_str()),
            _ => None,
        };
        let mut payload = serde_json::json!({ "dispatch": sanitized });
        if let Some(tid) = team_id {
            payload["team_id"] = serde_json::json!(tid);
        }
        self.emit_event(
            "dispatch.updated",
            &sanitized.id,
            format!("Dispatch {} {:?}", sanitized.id, sanitized.status),
            payload,
        );
        let rt = self
            .dispatch_runtime
            .lock()
            .expect("dispatch runtime mutex poisoned");
        rt.notify_updated(&sanitized.id);
    }

    fn broadcast_owner_dispatch_update(&self, dispatch: &Dispatch) {
        let sanitized = dispatch.wire_sanitized();
        self.emit_dispatch_updated(&sanitized);

        // Push owner-authoritative update to all paired online Mesh peers.
        let mesh = self.mesh.clone();
        let local_node_id = self.node_id.clone();
        let peers: Vec<tmate_domain::ServerRecord> = self
            .store
            .list_servers()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| {
                s.id != "local"
                    && s.node_id.as_deref() != Some(local_node_id.as_str())
                    && s.mesh_addr.is_some()
            })
            .collect();
        if peers.is_empty() {
            return;
        }
        let frame = MeshFrame::DispatchUpdated {
            dispatch: Box::new(sanitized),
        };
        tokio::spawn(async move {
            for peer in peers {
                if let Some(addr) = peer.mesh_addr.as_deref() {
                    let _ = mesh.send_frame(addr, &frame).await;
                }
            }
        });
    }

    /// When a `Dispatch` originating from `Mcp { caller_pane_id }` reaches a terminal state,
    /// inject a concise summary context into `caller_pane_id` on the node that owns that pane.
    fn maybe_inject_mcp_feedback(&self, dispatch: &Dispatch) {
        if !dispatch.status.is_terminal() {
            return;
        }
        let DispatchOrigin::Mcp { ref caller_pane_id } = dispatch.origin else {
            return;
        };
        let Some(caller_pane) = self.store.get_pane(caller_pane_id).ok().flatten() else {
            return;
        };
        let caller_owner = canonicalize_server_id(&caller_pane.server_id, &self.node_id);
        if caller_pane.server_id != "local" && caller_owner != self.node_id {
            return;
        }
        let should_inject = {
            let mut rt = self
                .dispatch_runtime
                .lock()
                .expect("dispatch runtime mutex poisoned");
            rt.claim_feedback_once(&dispatch.id)
        };
        if !should_inject {
            return;
        }

        let dur_ms = dispatch
            .finished_at_ms
            .unwrap_or_else(|| Utc::now().timestamp_millis())
            .saturating_sub(dispatch.started_at_ms)
            .max(0);
        let dur_str = format_duration_short(dur_ms);
        let status_label = match dispatch.status {
            DispatchStatus::Done => "Done",
            DispatchStatus::Failed => "Failed",
            DispatchStatus::Cancelled => "Cancelled",
            _ => "Finished",
        };
        let target_label = if !dispatch.resolved_addr.is_empty() {
            dispatch.resolved_addr.as_str()
        } else {
            dispatch.resolved_pane_id.as_str()
        };
        let detail = if let Some(ref err) = dispatch.error_message {
            format!("error: {err}")
        } else if !dispatch.output_excerpt.is_empty() {
            let preview: String = dispatch.output_excerpt.chars().take(400).collect();
            format!("excerpt: {preview}")
        } else {
            "no output".to_string()
        };
        let summary = format!(
            "[teammate] dispatch {} → {}: {} ({}), {}",
            dispatch.id, target_label, status_label, dur_str, detail
        );
        self.agent_control.enqueue_context(
            caller_pane_id,
            summary,
            Some(format!("dispatch:{}", dispatch.id)),
        );
    }
}

fn append_tail_bytes(buf: &mut Vec<u8>, chunk: &[u8], cap: usize) {
    if chunk.len() >= cap {
        buf.clear();
        buf.extend_from_slice(&chunk[chunk.len() - cap..]);
        return;
    }
    let total = buf.len() + chunk.len();
    if total > cap {
        let drop = total - cap;
        buf.drain(..drop);
    }
    buf.extend_from_slice(chunk);
}

fn format_duration_short(ms: i64) -> String {
    let secs = (ms / 1000).max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Ensure `RuntimeKind` stays imported if needed for future checks.
#[allow(dead_code)]
fn _runtime_is_shell(rt: RuntimeKind) -> bool {
    rt == RuntimeKind::LoginShell
}
