//! Non-interrupting Team reports (`docs/design/DECISIONS.md`, "Non-interrupting Team Replies
//! and Reliable Delivery").
//!
//! A report is a Team post that never types into, pastes into, or submits a terminal. Each
//! verified recipient pane gets a durable [`TeamReportDelivery`] keyed by
//! `(message_id, recipient_pane_id)`. The record replicates as the `"team_report"` causal
//! entity so the recipient's owner `tmated` receives it after disconnects and restarts. Only
//! that owner hands it to the agent, through supported hook context or an explicit
//! `TakeTeamReports` waiter, and then marks it delivered.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::Utc;
use tmate_domain::{
    DispatchOrigin, MAX_DISPATCH_PAYLOAD_BYTES, PaneId, PaneRecord, Team, TeamId, TeamMessage,
    TeamMessageAuthor, TeamPostIntent, TeamReportDelivery, new_id,
};
use tmate_protocol::ClientResponse;
use tokio::sync::Notify;

use crate::team::{member_matches_pane, parse_mentions_from_body_strict, resolve_mention_targets};
use crate::{TmatedEngine, err_resp};

pub(crate) const TEAM_REPORT_ENTITY: &str = "team_report";
/// Upper bound for one `TakeTeamReports` wait.
const MAX_TAKE_WAIT: Duration = Duration::from_secs(600);
/// Per-report body cap inside hook context; the full text stays in Team history.
const MAX_HOOK_REPORT_CHARS: usize = 8 * 1024;
/// Delivered reports are kept this long for Desktop/CLI history views, then pruned.
const TEAM_DECISION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DELIVERED_VIA_HOOK_CONTEXT: &str = "hook_context";
const DELIVERED_VIA_INBOX: &str = "inbox";
const DELIVERED_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Default)]
pub(crate) struct TeamReportRuntime {
    /// Wakes `TakeTeamReports` waiters whenever a locally owned report becomes pending.
    notify: Notify,
    /// Serializes take/mark-delivered so hook context and waiters never deliver twice.
    take_lock: Mutex<()>,
    /// Highest `causal_events.rowid` already materialized (0 = full rescan on start).
    causal_cursor: Mutex<i64>,
    sync_kick_in_flight: AtomicBool,
}

/// Explicit or verified reply correlation supplied by the sender.
#[derive(Default)]
pub(crate) struct ReportCorrelation {
    pub reply_to_message_id: Option<String>,
    pub reply_to_dispatch_id: Option<String>,
}

fn find_member_for_pane(team: &Team, pane: &PaneRecord) -> bool {
    team.members.iter().any(|m| member_matches_pane(m, pane))
}

fn error(code: &str, message: impl Into<String>) -> ClientResponse {
    ClientResponse::Error {
        code: code.into(),
        message: message.into(),
    }
}

impl TmatedEngine {
    /// Handle `SendTeamMessage { intent: Report }`. Never creates a dispatch or touches a PTY.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_send_team_report(
        &self,
        team_id: TeamId,
        body: String,
        author: Option<TeamMessageAuthor>,
        correlation: ReportCorrelation,
        hop_depth: u32,
        intent: TeamPostIntent,
        forwarded_peer_node_id: Option<&str>,
    ) -> ClientResponse {
        let Some(team) = self.store.get_team(&team_id).ok().flatten() else {
            return error("team_not_found", format!("Team '{team_id}' not found"));
        };
        let body = body.trim().to_string();
        if body.is_empty() {
            return error("empty_message", "Team message body cannot be empty");
        }
        if body.len() > MAX_DISPATCH_PAYLOAD_BYTES {
            return error(
                "payload_too_large",
                format!("Team report exceeds maximum size of {MAX_DISPATCH_PAYLOAD_BYTES} bytes"),
            );
        }

        // The authenticated transport decides which node may author the report.
        let caller_node = forwarded_peer_node_id.unwrap_or(self.node_id.as_str());
        let mut author = author.unwrap_or(TeamMessageAuthor::User);
        let mut sender_pane: Option<PaneRecord> = None;
        if let TeamMessageAuthor::Member {
            server_id, pane_id, ..
        } = &mut author
        {
            if server_id.trim().is_empty() || server_id == "local" {
                *server_id = caller_node.to_string();
            }
            let claimed = self.resolve_owner_node_id(server_id);
            if claimed != caller_node {
                return error(
                    "unauthorized_author",
                    format!("Author server '{claimed}' does not match caller '{caller_node}'"),
                );
            }
            *server_id = claimed;
            if let Some(pane) = self.store.get_pane(pane_id).ok().flatten()
                && self.resolve_owner_node_id(&pane.server_id) == caller_node
                && find_member_for_pane(&team, &pane)
            {
                sender_pane = Some(pane);
            }
        }
        let sender_pane_id = sender_pane.as_ref().map(|p| p.id.clone());

        let sessions = self.store.list_panes().unwrap_or_default();
        let workspaces = self.store.list_workspaces().unwrap_or_default();
        let servers = self.store.list_servers().unwrap_or_default();
        let mentions = match parse_mentions_from_body_strict(
            &body,
            &team,
            &sessions,
            &workspaces,
            &servers,
            &self.node_id,
        ) {
            Ok(parsed) => parsed,
            Err(ambiguous) => {
                let details: Vec<String> = ambiguous
                    .iter()
                    .map(|a| format!("@{} ({})", a.token, a.candidates.join(", ")))
                    .collect();
                return error(
                    "ambiguous_mention",
                    format!("Ambiguous mention: {}", details.join("; ")),
                );
            }
        };

        let isolated = self.load_isolated_server_ids();
        let mut reply_to_message_id = correlation.reply_to_message_id;
        let mut reply_to_dispatch_id = correlation.reply_to_dispatch_id;
        let mut recipients: Vec<PaneRecord> = Vec::new();
        if !mentions.is_empty() {
            recipients = resolve_mention_targets(&mentions, &team, &sessions)
                .into_iter()
                .map(|(_, pane)| pane)
                .collect();
        } else {
            match self.correlated_report_recipient(
                &team,
                sender_pane_id.as_deref(),
                &mut reply_to_message_id,
                &mut reply_to_dispatch_id,
            ) {
                Ok(Some(pane)) => recipients.push(pane),
                Ok(None) => {}
                Err(resp) => return *resp,
            }
        }
        // Only verified member panes (or the human user) may address another agent's context.
        // A decision request addresses the user (Needs You), never another pane.
        if (matches!(author, TeamMessageAuthor::Member { .. }) && sender_pane.is_none())
            || intent == TeamPostIntent::Decision
        {
            recipients.clear();
        }
        recipients.retain(|p| {
            sender_pane_id.as_deref() != Some(p.id.as_str())
                && !self.is_pane_isolated_in(&isolated, p)
                && find_member_for_pane(&team, p)
        });
        recipients.dedup_by(|a, b| a.id == b.id);

        let now = Utc::now().timestamp_millis();
        let msg = TeamMessage {
            id: new_id("tmsg"),
            team_id: team_id.clone(),
            author,
            body,
            mentions,
            dispatches: Vec::new(),
            reply_to_message_id,
            hop_depth,
            created_at_ms: now,
            intent: Some(intent),
            report_recipients: recipients.iter().map(|p| p.id.clone()).collect(),
            reply_to_dispatch_id,
            extra: Default::default(),
        };
        if let Err(e) = self.store.upsert_team_message(&msg) {
            return err_resp("send_team_message", e);
        }
        self.replicate_team_message(&msg);

        for pane in &recipients {
            let delivery = TeamReportDelivery {
                message_id: msg.id.clone(),
                team_id: team_id.clone(),
                recipient_pane_id: pane.id.clone(),
                recipient_server_id: self.resolve_owner_node_id(&pane.server_id),
                author: msg.author.clone(),
                body: msg.body.clone(),
                reply_to_message_id: msg.reply_to_message_id.clone(),
                reply_to_dispatch_id: msg.reply_to_dispatch_id.clone(),
                created_at_ms: now,
                delivered_at_ms: None,
                delivered_via: None,
                extra: Default::default(),
            };
            self.record_team_report(&delivery);
        }

        if intent == TeamPostIntent::Decision {
            self.spawn_team_decision(&team, &msg, sender_pane_id);
        }

        ClientResponse::TeamMessage(Box::new(msg))
    }

    /// Ask the user through the existing Needs You approval card, then return the answer to
    /// the asking pane as a System report (never typed into its terminal).
    fn spawn_team_decision(&self, team: &Team, msg: &TeamMessage, asker_pane: Option<String>) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let excerpt: String = msg.body.chars().take(300).collect();
        let summary = format!(
            "Team '{}' decision request from {}: {}",
            team.name,
            author_label(&msg.author),
            excerpt
        );
        let team_id = team.id.clone();
        let question_id = msg.id.clone();
        tokio::spawn(async move {
            let answer = engine
                .request_interactive_approval(
                    &engine.node_id,
                    "team_decision",
                    summary,
                    TEAM_DECISION_TIMEOUT,
                )
                .await;
            engine.record_team_decision_answer(&team_id, &question_id, asker_pane, answer);
        });
    }

    pub(crate) fn record_team_decision_answer(
        &self,
        team_id: &str,
        question_id: &str,
        asker_pane: Option<String>,
        answer: Result<bool, String>,
    ) {
        let verdict = match &answer {
            Ok(true) => "APPROVED by the user".to_string(),
            Ok(false) => "REJECTED by the user".to_string(),
            Err(e) => format!("NOT ANSWERED ({e}); do not assume approval"),
        };
        let body = format!("Decision request {question_id}: {verdict}.");
        let Some(team) = self.store.get_team(team_id).ok().flatten() else {
            return;
        };
        let recipient = asker_pane
            .and_then(|pid| self.store.get_pane(&pid).ok().flatten())
            .filter(|p| find_member_for_pane(&team, p));
        let now = Utc::now().timestamp_millis();
        let msg = TeamMessage {
            id: new_id("tmsg"),
            team_id: team_id.to_string(),
            author: TeamMessageAuthor::System,
            body: body.clone(),
            mentions: Vec::new(),
            dispatches: Vec::new(),
            reply_to_message_id: Some(question_id.to_string()),
            hop_depth: 0,
            created_at_ms: now,
            intent: Some(TeamPostIntent::Report),
            report_recipients: recipient.iter().map(|p| p.id.clone()).collect(),
            reply_to_dispatch_id: None,
            extra: Default::default(),
        };
        if self.store.upsert_team_message(&msg).is_err() {
            return;
        }
        self.replicate_team_message(&msg);
        if let Some(pane) = recipient {
            self.record_team_report(&TeamReportDelivery {
                message_id: msg.id.clone(),
                team_id: team_id.to_string(),
                recipient_pane_id: pane.id.clone(),
                recipient_server_id: self.resolve_owner_node_id(&pane.server_id),
                author: TeamMessageAuthor::System,
                body,
                reply_to_message_id: Some(question_id.to_string()),
                reply_to_dispatch_id: None,
                created_at_ms: now,
                delivered_at_ms: None,
                delivered_via: None,
                extra: Default::default(),
            });
        }
    }

    /// Resolve the single recipient of an unaddressed report from explicit reply IDs or the
    /// dispatch the sender pane is currently processing. Never guesses a lead or the most
    /// recent sender: without verifiable correlation the report stays chat-only.
    fn correlated_report_recipient(
        &self,
        team: &Team,
        sender_pane_id: Option<&str>,
        reply_to_message_id: &mut Option<String>,
        reply_to_dispatch_id: &mut Option<String>,
    ) -> Result<Option<PaneRecord>, Box<ClientResponse>> {
        let dispatch_id = match reply_to_dispatch_id.clone() {
            Some(id) => Some(id),
            None if reply_to_message_id.is_none() => sender_pane_id.and_then(|pid| {
                let rt = self
                    .dispatch_runtime
                    .lock()
                    .expect("dispatch runtime mutex poisoned");
                rt.active_dispatch_for_pane(pid)
            }),
            None => None,
        };

        if let Some(dispatch_id) = dispatch_id {
            let Some(d) = self.store.get_dispatch(&dispatch_id).ok().flatten() else {
                return Err(Box::new(error(
                    "invalid_reply_correlation",
                    format!("Dispatch '{dispatch_id}' not found"),
                )));
            };
            if sender_pane_id != Some(d.resolved_pane_id.as_str()) {
                return Err(Box::new(error(
                    "invalid_reply_correlation",
                    format!("Dispatch '{dispatch_id}' was not delivered to the sender pane"),
                )));
            }
            *reply_to_dispatch_id = Some(d.id.clone());
            let origin_pane = match &d.origin {
                DispatchOrigin::TeamMessage {
                    team_id,
                    message_id,
                } if team_id == &team.id => {
                    reply_to_message_id.get_or_insert_with(|| message_id.clone());
                    self.store
                        .get_team_message(message_id)
                        .ok()
                        .flatten()
                        .and_then(|m| member_author_pane(&m.author))
                }
                DispatchOrigin::Mcp { caller_pane_id } => Some(caller_pane_id.clone()),
                _ => None,
            };
            return Ok(origin_pane.and_then(|pid| self.store.get_pane(&pid).ok().flatten()));
        }

        if let Some(message_id) = reply_to_message_id.as_deref() {
            let Some(parent) = self
                .store
                .get_team_message(message_id)
                .ok()
                .flatten()
                .filter(|m| m.team_id == team.id)
            else {
                return Err(Box::new(error(
                    "invalid_reply_correlation",
                    format!("Message '{message_id}' not found in team '{}'", team.id),
                )));
            };
            return Ok(member_author_pane(&parent.author)
                .and_then(|pid| self.store.get_pane(&pid).ok().flatten()));
        }
        Ok(None)
    }

    /// Persist and replicate one delivery created on this node, then wake local waiters or
    /// nudge Mesh sync toward a remote owner.
    fn record_team_report(&self, delivery: &TeamReportDelivery) {
        match self.store.merge_team_report(delivery, false) {
            Ok(Some(stored)) => {
                self.append_team_report_event(&stored);
                self.announce_team_report(&stored);
                if stored.recipient_server_id != self.node_id {
                    self.kick_mesh_sync();
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, key = %delivery.key(), "persist team report"),
        }
    }

    fn append_team_report_event(&self, delivery: &TeamReportDelivery) {
        if let Ok(json) = serde_json::to_string(delivery) {
            let _ = self.store.append_local_causal_event(
                &self.node_id,
                TEAM_REPORT_ENTITY,
                &delivery.key(),
                &json,
            );
        }
    }

    fn announce_team_report(&self, delivery: &TeamReportDelivery) {
        if delivery.is_pending() {
            self.team_reports.notify.notify_waiters();
        }
        self.emit_event(
            "team.report_updated",
            &delivery.recipient_pane_id,
            format!(
                "Team report {} for {} is {}",
                delivery.message_id,
                delivery.recipient_pane_id,
                if delivery.is_pending() {
                    "pending"
                } else {
                    "delivered"
                }
            ),
            serde_json::json!({
                "team_id": delivery.team_id,
                "message_id": delivery.message_id,
                "pane_id": delivery.recipient_pane_id,
                "pending": delivery.is_pending(),
            }),
        );
    }

    fn kick_mesh_sync(&self) {
        if self
            .team_reports
            .sync_kick_in_flight
            .swap(true, Ordering::SeqCst)
        {
            return;
        }
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            self.team_reports
                .sync_kick_in_flight
                .store(false, Ordering::SeqCst);
            return;
        };
        tokio::spawn(async move {
            let _ = engine.sync_mesh_background().await;
            engine
                .team_reports
                .sync_kick_in_flight
                .store(false, Ordering::SeqCst);
        });
    }

    /// Whether this node is the authoritative owner of `pane_id`'s inbox.
    fn owns_report_pane(&self, pane_id: &str) -> bool {
        self.store
            .get_pane(pane_id)
            .ok()
            .flatten()
            .is_some_and(|p| self.resolve_owner_node_id(&p.server_id) == self.node_id)
    }

    /// Hand all pending reports of a locally owned pane to the caller and mark them delivered.
    pub(crate) fn take_team_reports(&self, pane_id: &str, via: &str) -> Vec<TeamReportDelivery> {
        if pane_id.is_empty() || !self.owns_report_pane(pane_id) {
            return Vec::new();
        }
        let _guard = self
            .team_reports
            .take_lock
            .lock()
            .expect("team report take lock");
        let pending: Vec<TeamReportDelivery> = self
            .store
            .list_team_reports()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.recipient_pane_id == pane_id && d.is_pending())
            .collect();
        let now = Utc::now().timestamp_millis();
        let mut taken = Vec::with_capacity(pending.len());
        for mut d in pending {
            d.delivered_at_ms = Some(now);
            d.delivered_via = Some(via.to_string());
            if let Ok(Some(stored)) = self.store.merge_team_report(&d, true) {
                self.append_team_report_event(&stored);
                self.announce_team_report(&stored);
                taken.push(stored);
            }
        }
        taken
    }

    /// Format pending reports as hidden hook context (`[Teammate Report]`) and mark them
    /// delivered. Called only from hooks that support hidden context injection.
    pub(crate) fn take_team_reports_as_context(&self, pane_id: &str) -> Option<String> {
        let reports = self.take_team_reports(pane_id, DELIVERED_VIA_HOOK_CONTEXT);
        if reports.is_empty() {
            return None;
        }
        Some(format_reports_for_context(&reports))
    }

    pub(crate) async fn handle_take_team_reports(
        &self,
        pane_id: PaneId,
        wait_ms: Option<u64>,
        forwarded_peer_node_id: Option<&str>,
    ) -> ClientResponse {
        if forwarded_peer_node_id.is_some() {
            return error(
                "not_supported_remote",
                "Team reports can only be taken on the pane owner",
            );
        }
        if !self.owns_report_pane(&pane_id) {
            return error(
                "not_pane_owner",
                format!("Pane '{pane_id}' is not owned by this node"),
            );
        }
        let wait = Duration::from_millis(wait_ms.unwrap_or(0)).min(MAX_TAKE_WAIT);
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let notified = self.team_reports.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let taken = self.take_team_reports(&pane_id, DELIVERED_VIA_INBOX);
            if !taken.is_empty() || tokio::time::Instant::now() >= deadline {
                return ClientResponse::TeamReports(taken);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return ClientResponse::TeamReports(
                    self.take_team_reports(&pane_id, DELIVERED_VIA_INBOX),
                );
            }
        }
    }

    pub(crate) fn handle_list_team_reports(
        &self,
        team_id: Option<TeamId>,
        pane_id: Option<PaneId>,
        include_delivered: bool,
    ) -> ClientResponse {
        match self.store.list_team_reports() {
            Ok(all) => ClientResponse::TeamReports(
                all.into_iter()
                    .filter(|d| team_id.as_ref().is_none_or(|t| &d.team_id == t))
                    .filter(|d| pane_id.as_ref().is_none_or(|p| &d.recipient_pane_id == p))
                    .filter(|d| include_delivered || d.is_pending())
                    .collect(),
            ),
            Err(e) => err_resp("list_team_reports", e),
        }
    }

    /// Materialize replicated `"team_report"` causal events received from peers.
    ///
    /// Pending records are accepted only from the node that authored them, and the
    /// delivered transition only from the recipient pane's owner. Runs on start (full scan,
    /// which also picks up events stored while this node ran a pre-report build) and after
    /// every inbound Mesh apply.
    pub(crate) fn reconcile_team_report_events(&self) {
        let mut cursor = self
            .team_reports
            .causal_cursor
            .lock()
            .expect("team report cursor lock");
        let Ok(events) = self
            .store
            .list_causal_events_of_type_after(TEAM_REPORT_ENTITY, *cursor)
        else {
            return;
        };
        for (rowid, ev) in events {
            *cursor = (*cursor).max(rowid);
            if ev.origin_node_id == self.node_id {
                continue;
            }
            let Ok(delivery) = serde_json::from_str::<TeamReportDelivery>(&ev.payload_json) else {
                continue;
            };
            if delivery.key() != ev.entity_id {
                continue;
            }
            let accept_delivered = delivery.delivered_at_ms.is_some()
                && self.resolve_owner_node_id(&delivery.recipient_server_id) == ev.origin_node_id;
            if delivery.delivered_at_ms.is_some() && !accept_delivered {
                continue;
            }
            if !accept_delivered
                && !self.report_author_matches_origin(&delivery, &ev.origin_node_id)
            {
                tracing::warn!(
                    key = %delivery.key(),
                    origin = %ev.origin_node_id,
                    "ignored team report whose author does not match its origin node"
                );
                continue;
            }
            if let Ok(Some(stored)) = self.store.merge_team_report(&delivery, accept_delivered) {
                self.announce_team_report(&stored);
            }
        }
    }

    fn report_author_matches_origin(&self, d: &TeamReportDelivery, origin: &str) -> bool {
        let Some(team) = self.store.get_team(&d.team_id).ok().flatten() else {
            return false;
        };
        let recipient_is_member = self
            .store
            .get_pane(&d.recipient_pane_id)
            .ok()
            .flatten()
            .is_some_and(|p| find_member_for_pane(&team, &p));
        let author_ok = match &d.author {
            TeamMessageAuthor::Member { server_id, .. } => {
                self.resolve_owner_node_id(server_id) == origin
            }
            TeamMessageAuthor::User | TeamMessageAuthor::System => true,
        };
        recipient_is_member && author_ok
    }

    /// Startup maintenance: full causal rescan and retention pruning.
    pub(crate) fn init_team_reports(&self) {
        *self
            .team_reports
            .causal_cursor
            .lock()
            .expect("team report cursor lock") = 0;
        self.reconcile_team_report_events();
        let known: std::collections::HashSet<String> = self
            .store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.id)
            .collect();
        let gone: std::collections::HashSet<String> = self
            .store
            .list_team_reports()
            .unwrap_or_default()
            .into_iter()
            .map(|d| d.recipient_pane_id)
            .filter(|pid| !known.contains(pid))
            .collect();
        let _ = self.store.prune_team_reports(
            Utc::now().timestamp_millis() - DELIVERED_RETENTION_MS,
            &gone,
        );
    }
}

fn member_author_pane(author: &TeamMessageAuthor) -> Option<String> {
    match author {
        TeamMessageAuthor::Member { pane_id, .. } if !pane_id.is_empty() => Some(pane_id.clone()),
        _ => None,
    }
}

fn author_label(author: &TeamMessageAuthor) -> String {
    match author {
        TeamMessageAuthor::User => "user".into(),
        TeamMessageAuthor::System => "system".into(),
        TeamMessageAuthor::Member { label, pane_id, .. } => {
            if label.trim().is_empty() {
                pane_id.clone()
            } else {
                label.clone()
            }
        }
    }
}

pub(crate) fn format_reports_for_context(reports: &[TeamReportDelivery]) -> String {
    let mut lines = vec![
        "[Teammate Report] Team members replied while you were working (not typed by the user):"
            .to_string(),
    ];
    for r in reports {
        let mut refs = vec![format!("message {}", r.message_id)];
        if let Some(d) = &r.reply_to_dispatch_id {
            refs.push(format!("reply to {d}"));
        }
        let mut body: String = r.body.chars().take(MAX_HOOK_REPORT_CHARS).collect();
        if body.len() < r.body.len() {
            body.push_str(" … (truncated; full text: tmate team messages)");
        }
        lines.push(format!(
            "- from {} in team {} ({}): {}",
            author_label(&r.author),
            r.team_id,
            refs.join(", "),
            body
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonConfig;
    use tmate_domain::{CausalEvent, HlcTimestamp, PaneStatus, RuntimeKind, TeamMember};

    async fn engine() -> (tempfile::TempDir, std::sync::Arc<TmatedEngine>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = TmatedEngine::initialize(DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("reports-test".to_string()),
            runner_binary: crate::find_sibling_runner_binary(),
            repo_root_hint: None,
        })
        .await
        .expect("engine");
        (dir, engine)
    }

    fn pane(id: &str, server: &str) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            workspace_id: format!("ws-{id}"),
            server_id: server.into(),
            runtime: RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            ..Default::default()
        }
    }

    fn remote_event(origin: &str, seq: u64, d: &TeamReportDelivery) -> CausalEvent {
        CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: seq,
            hlc: HlcTimestamp {
                wall_ms: d.created_at_ms + seq as i64,
                logical: 0,
                node_id: origin.into(),
            },
            entity_type: TEAM_REPORT_ENTITY.into(),
            entity_id: d.key(),
            payload_json: serde_json::to_string(d).unwrap(),
            extra: Default::default(),
        }
    }

    #[tokio::test]
    async fn replicated_reports_accept_pending_from_author_node_and_delivered_from_owner_only() {
        let (_dir, engine) = engine().await;
        let local = pane("pane-local", "local");
        let remote = pane("pane-remote", "node-peer");
        engine.store.upsert_pane(&local).unwrap();
        engine.store.upsert_pane(&remote).unwrap();
        let member = |p: &PaneRecord| TeamMember {
            server_id: p.server_id.clone(),
            workspace_id: p.workspace_id.clone(),
            pane_id: Some(p.id.clone()),
            alias: p.id.clone(),
            ..Default::default()
        };
        engine
            .store
            .upsert_team(&Team {
                id: "team-r".into(),
                name: "r".into(),
                members: vec![member(&local), member(&remote)],
                ..Default::default()
            })
            .unwrap();

        let report = |mid: &str, author_server: &str, delivered: Option<i64>| TeamReportDelivery {
            message_id: mid.into(),
            team_id: "team-r".into(),
            recipient_pane_id: local.id.clone(),
            recipient_server_id: engine.node_id.clone(),
            author: TeamMessageAuthor::Member {
                server_id: author_server.into(),
                pane_id: remote.id.clone(),
                label: "peer".into(),
            },
            body: "done".into(),
            created_at_ms: 1_000,
            delivered_at_ms: delivered,
            ..Default::default()
        };

        // A pending report whose author does not belong to the origin node is ignored.
        let forged = report("tmsg-forged", "node-other", None);
        engine
            .store
            .apply_remote_causal_event(&remote_event("node-peer", 1, &forged))
            .unwrap();
        // A genuine pending report from the author's node is materialized for the owner.
        let genuine = report("tmsg-genuine", "node-peer", None);
        engine
            .store
            .apply_remote_causal_event(&remote_event("node-peer", 2, &genuine))
            .unwrap();
        // A delivered transition from a node that does not own the recipient is ignored.
        let fake_delivered = report("tmsg-genuine", "node-peer", Some(2_000));
        engine
            .store
            .apply_remote_causal_event(&remote_event("node-peer", 3, &fake_delivered))
            .unwrap();
        engine.reconcile_team_report_events();

        let all = engine.store.list_team_reports().unwrap();
        assert_eq!(all.len(), 1, "forged author must not create a report");
        assert_eq!(all[0].message_id, "tmsg-genuine");
        assert!(all[0].is_pending(), "only the owner may mark delivered");

        // The owner (this node) delivers it exactly once via hook context.
        let ctx = engine.take_team_reports_as_context(&local.id).unwrap();
        assert!(ctx.contains("tmsg-genuine") && ctx.contains("from peer"));
        assert!(engine.take_team_reports_as_context(&local.id).is_none());

        // Re-scanning the same events after a restart never resurrects a delivered report.
        engine.init_team_reports();
        assert!(
            engine
                .take_team_reports(&local.id, DELIVERED_VIA_INBOX)
                .is_empty()
        );
    }

    #[test]
    fn hook_context_truncates_long_bodies_and_names_the_reply() {
        let body = "长".repeat(MAX_HOOK_REPORT_CHARS + 10);
        let ctx = format_reports_for_context(&[TeamReportDelivery {
            message_id: "tmsg-1".into(),
            team_id: "team-1".into(),
            recipient_pane_id: "pane-1".into(),
            author: TeamMessageAuthor::User,
            body,
            reply_to_dispatch_id: Some("dsp-1".into()),
            ..Default::default()
        }]);
        assert!(ctx.contains("reply to dsp-1"));
        assert!(ctx.contains("truncated"));
        assert!(ctx.chars().count() < MAX_HOOK_REPORT_CHARS + 400);
    }

    #[tokio::test]
    async fn unaddressed_report_returns_to_member_that_dispatched_the_active_task() {
        let (_dir, engine) = engine().await;
        let lead = pane("pane-lead", "local");
        let dev = pane("pane-dev", "local");
        engine.store.upsert_pane(&lead).unwrap();
        engine.store.upsert_pane(&dev).unwrap();
        let member = |p: &PaneRecord| TeamMember {
            server_id: p.server_id.clone(),
            workspace_id: p.workspace_id.clone(),
            pane_id: Some(p.id.clone()),
            alias: p.id.clone(),
            ..Default::default()
        };
        engine
            .store
            .upsert_team(&Team {
                id: "team-d".into(),
                name: "d".into(),
                members: vec![member(&lead), member(&dev)],
                ..Default::default()
            })
            .unwrap();
        let task_msg = |id: &str, author: TeamMessageAuthor| TeamMessage {
            id: id.into(),
            team_id: "team-d".into(),
            author,
            body: "@pane-dev task".into(),
            mentions: vec![],
            dispatches: vec![],
            reply_to_message_id: None,
            hop_depth: 1,
            created_at_ms: 1,
            intent: Some(TeamPostIntent::Dispatch),
            report_recipients: vec![],
            reply_to_dispatch_id: None,
            extra: Default::default(),
        };
        let lead_author = TeamMessageAuthor::Member {
            server_id: engine.node_id.clone(),
            pane_id: lead.id.clone(),
            label: "lead".into(),
        };
        let dev_author = TeamMessageAuthor::Member {
            server_id: "local".into(),
            pane_id: dev.id.clone(),
            label: "dev".into(),
        };
        engine
            .store
            .upsert_team_message(&task_msg("tmsg-lead", lead_author))
            .unwrap();
        engine
            .store
            .upsert_team_message(&task_msg("tmsg-user", TeamMessageAuthor::User))
            .unwrap();
        let dispatch = |id: &str, mid: &str| tmate_domain::Dispatch {
            id: id.into(),
            resolved_pane_id: dev.id.clone(),
            origin: tmate_domain::DispatchOrigin::TeamMessage {
                team_id: "team-d".into(),
                message_id: mid.into(),
            },
            ..Default::default()
        };
        engine
            .store
            .upsert_dispatch(&dispatch("dsp-lead", "tmsg-lead"), None)
            .unwrap();
        engine
            .store
            .upsert_dispatch(&dispatch("dsp-user", "tmsg-user"), None)
            .unwrap();

        let post = || {
            engine.handle_send_team_report(
                "team-d".into(),
                "progress without a mention".into(),
                Some(dev_author.clone()),
                ReportCorrelation::default(),
                3,
                TeamPostIntent::Report,
                None,
            )
        };
        engine
            .dispatch_runtime
            .lock()
            .unwrap()
            .set_active_for_test(&dev.id, "dsp-lead");
        let ClientResponse::TeamMessage(m) = post().await else {
            panic!("report rejected")
        };
        assert_eq!(m.report_recipients, vec![lead.id.clone()]);
        assert_eq!(m.reply_to_dispatch_id.as_deref(), Some("dsp-lead"));
        assert_eq!(m.reply_to_message_id.as_deref(), Some("tmsg-lead"));

        // A task typed by the user (CLI `team send`) has no originating pane: chat only.
        engine
            .dispatch_runtime
            .lock()
            .unwrap()
            .set_active_for_test(&dev.id, "dsp-user");
        let ClientResponse::TeamMessage(m) = post().await else {
            panic!("report rejected")
        };
        assert!(m.report_recipients.is_empty());
        assert!(
            engine
                .store
                .list_team_reports()
                .unwrap()
                .iter()
                .all(|d| d.recipient_pane_id == lead.id),
            "never guesses a recipient for user-originated work"
        );
    }
}
