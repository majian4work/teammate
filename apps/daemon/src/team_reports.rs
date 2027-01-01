//! Non-interrupting Team reports (`docs/design/DECISIONS.md`, "Non-interrupting Team Replies
//! and Reliable Delivery").
//!
//! A report is a Team post that never types into, pastes into, or submits a terminal. Each
//! verified recipient pane gets a durable [`TeamReportDelivery`] keyed by
//! `(message_id, recipient_pane_id)`. The record replicates as the `"team_report"` causal
//! entity so the recipient's owner `tmated` receives it after disconnects and restarts. Only
//! that owner hands it to the agent, through supported hook context or an explicit
//! `TakeTeamReports` waiter, and then marks it delivered.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use chrono::Utc;
use tmate_domain::{
    ApprovalStatus, CausalEvent, DispatchOrigin, MAX_DISPATCH_PAYLOAD_BYTES, PaneId, PaneRecord,
    Team, TeamId, TeamMessage, TeamMessageAuthor, TeamPostIntent, TeamReportDelivery, new_id,
};
use tmate_protocol::ClientResponse;
use tokio::sync::Notify;

use crate::team::{member_matches_pane, parse_mentions_from_body_strict, resolve_mention_targets};
use crate::{TmatedEngine, err_resp};

pub(crate) const TEAM_REPORT_ENTITY: &str = tmate_storage::TEAM_REPORT_ENTITY_TYPE;
/// Upper bound for one `TakeTeamReports` wait.
const MAX_TAKE_WAIT: Duration = Duration::from_secs(600);
/// Per-report body cap inside hook context; the full text stays in Team history.
const MAX_HOOK_REPORT_CHARS: usize = 8 * 1024;
/// Delivered reports are kept this long for Desktop/CLI history views, then pruned.
const TEAM_DECISION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DELIVERED_VIA_HOOK_CONTEXT: &str = "hook_context";
const DELIVERED_VIA_INBOX: &str = "inbox";
const DELIVERED_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Replicated events waiting for their team/pane mirror or a retry after a storage error.
const MAX_DEFERRED_EVENTS: usize = 4096;
const RETRY_BASE: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// How long the sender's owner waits for one Mesh pull when a reply's source message has not
/// replicated yet (e.g. a cross-machine dispatch arrived before its Team message).
const SOURCE_MESSAGE_SYNC_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct TeamReportRuntime {
    /// Wakes `TakeTeamReports` waiters whenever a locally owned report becomes pending.
    notify: Notify,
    /// Serializes take/mark-delivered so hook context and waiters never deliver twice.
    take_lock: Mutex<()>,
    reconcile: Mutex<ReconcileState>,
    /// A backoff retry is scheduled after a transient storage error.
    retry_scheduled: AtomicBool,
    retry_attempt: AtomicU32,
    /// Single-flight Mesh pull shared by remote-recipient kicks and reply correlation.
    mesh_pull: Mutex<MeshPullState>,
    mesh_pull_done: Notify,
    /// Reports handed to a transport but not yet confirmed (see [`TeamReportLease`]).
    reserved: Mutex<std::collections::HashSet<String>>,
}

/// Coalesces concurrent Mesh pull requests: at most one pull runs, and requests arriving
/// while it runs share exactly one follow-up pull. Waiters time out without cancelling it.
#[derive(Default)]
struct MeshPullState {
    started: u64,
    completed: u64,
    running: bool,
    rerun: bool,
}

/// Progress of materializing `"team_report"` causal events.
///
/// The cursor only covers events that were applied or permanently rejected; events whose
/// team/pane mirror has not arrived yet, or whose write failed, stay in `deferred` and are
/// retried on the next Mesh apply / sync cycle (missing data) or by a backoff timer (storage
/// error) without blocking later events. A restart rescans everything (idempotent merges).
#[derive(Default)]
struct ReconcileState {
    cursor: i64,
    deferred: BTreeMap<i64, CausalEvent>,
    /// Events whose recipient is not (yet) a member of a present team, keyed by team id. They
    /// are retried only after that team's record changes, never on every sync cycle.
    parked: BTreeMap<String, ParkedTeam>,
    /// Deferred set overflowed: the next pass rescans from the start instead.
    rescan: bool,
}

struct ParkedTeam {
    seen_updated_at_ms: i64,
    events: BTreeMap<i64, CausalEvent>,
}

impl ReconcileState {
    fn waiting(&self) -> usize {
        self.deferred.len() + self.parked.values().map(|p| p.events.len()).sum::<usize>()
    }
}

/// Per-pass memo so one reconcile pass looks each tombstone up at most once.
#[derive(Default)]
struct ReconcilePass {
    tombstones: std::collections::HashMap<(&'static str, String, Option<String>), bool>,
    /// Reports whose delivered transition this pass skipped as expired history.
    expired_delivered: std::collections::HashSet<String>,
}

/// Outcome of materializing one replicated report event.
#[derive(Debug, PartialEq, Eq)]
enum EventOutcome {
    Applied,
    /// Malformed, forged or stale: never retried.
    Rejected,
    /// Team or recipient pane mirror not present (yet).
    MissingData,
    /// The team is present but does not list the recipient: wait for a newer team record.
    AwaitMembership {
        team_id: String,
        team_updated_at_ms: i64,
    },
    /// Transient storage failure.
    StorageError,
}

/// Reports reserved for one hand-off to an agent (hook response, inbox reply).
///
/// [`TeamReportLease::confirm`] records them delivered; dropping the lease without
/// confirming returns them to pending, so a lost or late response never consumes a report.
/// Confirmation means the response left `tmated` in time, not that the agent read it:
/// delivery is at least once per hand-off attempt, never claimed exactly once.
#[must_use = "dropping a lease returns its reports to pending"]
pub(crate) struct TeamReportLease {
    engine: std::sync::Weak<TmatedEngine>,
    reports: Vec<TeamReportDelivery>,
    /// `await_children` effects (seen dedup, `close_when_done`) of the results this response
    /// carries: applied only on confirmation, never when the response is lost.
    children: Vec<crate::delegation::ChildrenDelivery>,
    settled: bool,
    /// The native receiver this lease hands its reports to stays live (no PTY nudge for the
    /// pane) until the hand-off settles; dropped after the reservation is released.
    native: Option<crate::idle_wakeup::NativeChannelGuard>,
}

impl std::fmt::Debug for TeamReportLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeamReportLease")
            .field("reports", &self.reports.len())
            .field("children", &self.children.len())
            .field("settled", &self.settled)
            .finish()
    }
}

impl TeamReportLease {
    pub(crate) fn reports(&self) -> &[TeamReportDelivery] {
        &self.reports
    }

    /// A lease carrying no reports, only `await_children` effects to apply on confirmation.
    pub(crate) fn children_delivered(
        engine: std::sync::Weak<TmatedEngine>,
        delivery: crate::delegation::ChildrenDelivery,
    ) -> Self {
        Self {
            engine,
            reports: Vec::new(),
            children: vec![delivery],
            settled: false,
            native: None,
        }
    }

    /// Merge another hand-off of the same response into this lease (one confirmation).
    pub(crate) fn absorb(&mut self, mut other: TeamReportLease) {
        other.settled = true;
        self.reports.append(&mut other.reports);
        self.children.append(&mut other.children);
        if self.native.is_none() {
            self.native = other.native.take();
        }
    }

    /// Durably record the reserved reports as delivered (one transaction each: a failed
    /// write leaves that report pending for the next hand-off).
    pub(crate) fn confirm(mut self) -> Vec<TeamReportDelivery> {
        self.settled = true;
        let Some(engine) = self.engine.upgrade() else {
            return Vec::new();
        };
        let mut stored = Vec::with_capacity(self.reports.len());
        for d in &self.reports {
            match engine.commit_team_report(None, std::slice::from_ref(d), true) {
                Ok(s) => stored.extend(s),
                Err(e) => tracing::warn!(error = %e, key = %d.key(), "mark team report delivered"),
            }
        }
        engine.release_team_reports(&self.reports);
        for delivery in std::mem::take(&mut self.children) {
            engine.on_children_delivered(delivery);
        }
        stored
    }
}

impl Drop for TeamReportLease {
    fn drop(&mut self) {
        if !self.settled
            && let Some(engine) = self.engine.upgrade()
        {
            engine.release_team_reports(&self.reports);
        }
    }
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
        // A decision is answered inside the asking pane only, so it needs a verified asker.
        if intent == TeamPostIntent::Decision && sender_pane.is_none() {
            return error(
                "decision_requires_pane",
                "A decision request must be posted from a Team member's own pane (run it inside \
                 the agent's pane so TMATE_PANE_ID identifies the asker)"
                    .to_string(),
            );
        }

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
            match self
                .correlated_report_recipient(
                    &team,
                    sender_pane_id.as_deref(),
                    &mut reply_to_message_id,
                    &mut reply_to_dispatch_id,
                )
                .await
            {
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
        let deliveries: Vec<TeamReportDelivery> = recipients
            .iter()
            .map(|pane| self.delivery_for(&msg, pane))
            .collect();
        if intent == TeamPostIntent::Decision {
            // The question and its Needs You card commit together, so a restart can never
            // leave a question without a card (or a card without its question).
            let card = self.team_decision_card(&team, &msg, sender_pane_id);
            self.claim_live_approval(&card.id);
            let rx = self.register_approval_waiter(&card.id);
            if let Err(e) = self.commit_new_team_report(&msg, &deliveries, Some(&card)) {
                self.drop_approval_waiter(&card.id);
                self.release_live_approval(&card.id);
                return err_resp("send_team_message", e);
            }
            self.emit_approval_created(&card);
            self.spawn_team_decision_wait(card, msg.team_id.clone(), msg.id.clone(), rx);
            return ClientResponse::TeamMessage(Box::new(msg));
        }
        // Message, deliveries and their replication events commit together or not at all.
        if let Err(e) = self.commit_team_report(Some(&msg), &deliveries, false) {
            return err_resp("send_team_message", e);
        }

        ClientResponse::TeamMessage(Box::new(msg))
    }

    fn delivery_for(&self, msg: &TeamMessage, pane: &PaneRecord) -> TeamReportDelivery {
        TeamReportDelivery {
            message_id: msg.id.clone(),
            team_id: msg.team_id.clone(),
            recipient_pane_id: pane.id.clone(),
            recipient_server_id: self.resolve_owner_node_id(&pane.server_id),
            author: msg.author.clone(),
            body: msg.body.clone(),
            reply_to_message_id: msg.reply_to_message_id.clone(),
            reply_to_dispatch_id: msg.reply_to_dispatch_id.clone(),
            created_at_ms: msg.created_at_ms,
            delivered_at_ms: None,
            delivered_via: None,
            extra: Default::default(),
        }
    }

    /// The asking pane's Needs You card for a decision request, owned by this node.
    fn team_decision_card(
        &self,
        team: &Team,
        msg: &TeamMessage,
        asker_pane: Option<String>,
    ) -> tmate_domain::ApprovalItem {
        // Header line + the full question (already bounded by the report payload limit);
        // clients split at the first newline and show a one-line preview by default.
        let summary = format!(
            "Team '{}' decision request from {}:\n{}",
            one_line(&team.name),
            one_line(&author_label(&msg.author)),
            msg.body
        );
        tmate_domain::ApprovalItem {
            id: decision_approval_id(&msg.id),
            pane_id: asker_pane,
            server_id: self.node_id.clone(),
            kind: tmate_domain::APPROVAL_KIND_TEAM_DECISION.to_string(),
            summary,
            status: ApprovalStatus::Pending,
            version: 1,
            created_at: Utc::now(),
            ..Default::default()
        }
    }

    /// Wait for the user's answer on a committed decision card, then return it to the asking
    /// pane as a System report (never typed into its terminal).
    fn spawn_team_decision_wait(
        &self,
        card: tmate_domain::ApprovalItem,
        team_id: String,
        question_id: String,
        rx: tokio::sync::oneshot::Receiver<bool>,
    ) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        tokio::spawn(async move {
            let answer = engine
                .await_approval_decision(&card.id, rx, TEAM_DECISION_TIMEOUT)
                .await;
            engine
                .deliver_team_decision_answer(&team_id, &question_id, card.pane_id, answer)
                .await;
            engine.release_live_approval(&card.id);
        });
    }

    /// Record the answer to the asking pane, retrying storage failures (backoff capped at
    /// `RETRY_MAX`) until it lands or the daemon shuts down; restart recovery redelivers it.
    /// The answer keeps one stable ID derived from the question so retries never duplicate it.
    pub(crate) async fn deliver_team_decision_answer(
        &self,
        team_id: &str,
        question_id: &str,
        asker_pane: Option<String>,
        answer: Result<bool, String>,
    ) {
        self.deliver_team_decision_answer_with_backoff(
            team_id,
            question_id,
            asker_pane,
            answer,
            RETRY_BASE,
            RETRY_MAX,
        )
        .await;
    }

    /// Returns the attempt that succeeded, or `None` when the daemon shut down first.
    async fn deliver_team_decision_answer_with_backoff(
        &self,
        team_id: &str,
        question_id: &str,
        asker_pane: Option<String>,
        answer: Result<bool, String>,
        base: Duration,
        max: Duration,
    ) -> Option<u64> {
        let answer_id = decision_answer_id(question_id);
        let mut delay = base;
        let mut shutdown = self.subscribe_shutdown();
        for attempt in 1u64.. {
            match self.record_team_decision_answer(
                team_id,
                question_id,
                &answer_id,
                asker_pane.clone(),
                &answer,
            ) {
                Ok(()) => return Some(attempt),
                Err(e) => tracing::warn!(
                    error = %e,
                    question = %question_id,
                    attempt,
                    "recording team decision answer failed; retrying"
                ),
            }
            if *shutdown.borrow() {
                return None;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = shutdown.changed() => return None,
            }
            delay = (delay * 2).min(max);
        }
        None
    }

    /// After a restart no waiter survives: re-arm every decision card this node owns for its
    /// remaining time (expiring overdue ones), deliver answers lost between a decision and its
    /// report, and expire chain gates whose in-memory dispatches are gone.
    pub(crate) fn recover_owned_approvals(&self) {
        self.recover_owned_approvals_with_backoff(RETRY_BASE);
    }

    fn recover_owned_approvals_with_backoff(&self, retry_delay: Duration) {
        let cards = match self.store.list_approvals() {
            Ok(cards) => cards,
            Err(e) => {
                tracing::warn!(error = %e, "listing approvals for recovery failed; retrying");
                return self.retry_recovery(retry_delay, |engine, next| {
                    engine.recover_owned_approvals_with_backoff(next)
                });
            }
        };
        for card in cards {
            if card.is_team_gate()
                && self.is_local_server_id(&card.server_id)
                && !self.is_live_approval(&card.id)
            {
                self.recover_owned_approval(card.id, retry_delay);
            }
        }
    }

    /// Recover one owned decision card, always from its latest stored state (a retry never
    /// reuses an old snapshot). Only a question that is really gone expires it: a storage error
    /// leaves the card untouched and retries (backoff capped at `RETRY_MAX`) until it succeeds
    /// or the daemon shuts down. A still pending card registers its waiter first and then reads
    /// the card again, so a decision made before the waiter existed is delivered at once.
    fn recover_owned_approval(&self, approval_id: String, retry_delay: Duration) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        if self.is_live_approval(&approval_id) {
            return;
        }
        let retry = |e: &tmate_storage::StorageError| {
            tracing::warn!(
                error = %e,
                approval = %approval_id,
                "recovering decision card failed; keeping it and retrying"
            );
            let id = approval_id.clone();
            self.retry_recovery(retry_delay, move |engine, next| {
                engine.recover_owned_approval(id, next)
            });
        };
        let mut card = match self.store.get_approval(&approval_id) {
            Ok(Some(card)) => card,
            Ok(None) => return,
            Err(e) => return retry(&e),
        };
        let question_id = card
            .is_agent_needs_you()
            .then(|| card.id.strip_prefix("apr-"))
            .flatten();
        let question = match question_id.map(|qid| self.store.get_team_message(qid)) {
            None | Some(Ok(None)) => None,
            Some(Ok(Some(question))) => Some(question),
            Some(Err(e)) => return retry(&e),
        };
        let Some(question) = question else {
            if card.status == ApprovalStatus::Pending {
                tokio::spawn(async move {
                    let _ = engine.expire_approval_durably(&card.id, None).await;
                });
            }
            return;
        };
        let mut rx = None;
        if card.status == ApprovalStatus::Pending {
            // An active waiter means another path already answers this card.
            let Some(waiter) = self.try_register_approval_waiter(&card.id) else {
                return;
            };
            match self.store.get_approval(&card.id) {
                Ok(Some(latest)) if latest.status == ApprovalStatus::Pending => rx = Some(waiter),
                Ok(Some(decided)) => {
                    self.drop_approval_waiter(&card.id);
                    card = decided;
                }
                Ok(None) => {
                    self.drop_approval_waiter(&card.id);
                    return;
                }
                Err(e) => {
                    self.drop_approval_waiter(&card.id);
                    return retry(&e);
                }
            }
        }
        if rx.is_none() {
            match self
                .store
                .get_team_message(&decision_answer_id(&question.id))
            {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(e) => return retry(&e),
            }
        }
        let remaining = (card.created_at
            + chrono::Duration::from_std(TEAM_DECISION_TIMEOUT).unwrap_or_default()
            - Utc::now())
        .to_std()
        .unwrap_or_default();
        tokio::spawn(async move {
            let answer = match rx {
                Some(rx) => {
                    engine
                        .await_approval_decision(&card.id, rx, remaining)
                        .await
                }
                None if card.status == ApprovalStatus::Approved => Ok(true),
                None if !card.expired => Ok(false),
                None => Err("approval request timed out".to_string()),
            };
            engine
                .deliver_team_decision_answer(
                    &question.team_id,
                    &question.id,
                    card.pane_id.clone(),
                    answer,
                )
                .await;
        });
    }

    /// Run `step` after `delay` with the next (doubled, capped at `RETRY_MAX`) delay, unless
    /// the daemon shuts down first.
    fn retry_recovery(
        &self,
        delay: Duration,
        step: impl FnOnce(&TmatedEngine, Duration) + Send + 'static,
    ) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let mut shutdown = self.subscribe_shutdown();
        tokio::spawn(async move {
            if *shutdown.borrow() {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = shutdown.changed() => return,
            }
            step(&engine, (delay * 2).min(RETRY_MAX));
        });
    }

    /// Persist the user's answer to a decision request as a System report to the asking pane.
    /// Returns an error (and writes nothing) when storage fails so the caller can retry.
    pub(crate) fn record_team_decision_answer(
        &self,
        team_id: &str,
        question_id: &str,
        answer_id: &str,
        asker_pane: Option<String>,
        answer: &Result<bool, String>,
    ) -> Result<(), String> {
        let verdict = match answer {
            Ok(true) => "APPROVED by the user".to_string(),
            Ok(false) => "REJECTED by the user".to_string(),
            Err(e) => format!("NOT ANSWERED ({e}); do not assume approval"),
        };
        let body = format!("Decision request {question_id}: {verdict}.");
        let team = match self.store.get_team(team_id) {
            Ok(Some(team)) => team,
            Ok(None) => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        let recipient = match asker_pane {
            Some(pid) => self.store.get_pane(&pid).map_err(|e| e.to_string())?,
            None => None,
        }
        .filter(|p| find_member_for_pane(&team, p));
        let msg = TeamMessage {
            id: answer_id.to_string(),
            team_id: team_id.to_string(),
            author: TeamMessageAuthor::System,
            body,
            mentions: Vec::new(),
            dispatches: Vec::new(),
            reply_to_message_id: Some(question_id.to_string()),
            hop_depth: 0,
            created_at_ms: Utc::now().timestamp_millis(),
            intent: Some(TeamPostIntent::Report),
            report_recipients: recipient.iter().map(|p| p.id.clone()).collect(),
            reply_to_dispatch_id: None,
            extra: Default::default(),
        };
        let deliveries: Vec<TeamReportDelivery> = recipient
            .iter()
            .map(|pane| self.delivery_for(&msg, pane))
            .collect();
        // The existence check and the write share one transaction: an answer is written once.
        self.commit_new_team_report(&msg, &deliveries, None)
            .map_err(|e| e.to_string())
    }

    /// Resolve the single recipient of an unaddressed report from explicit reply IDs or the
    /// dispatch the sender pane is currently processing. Never guesses a lead or the most
    /// recent sender: without verifiable correlation the report stays chat-only.
    async fn correlated_report_recipient(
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
                    self.team_message_after_sync(message_id)
                        .await
                        .and_then(|m| member_author_pane(&m.author))
                }
                DispatchOrigin::Mcp { caller_pane_id } => Some(caller_pane_id.clone()),
                _ => None,
            };
            return Ok(origin_pane.and_then(|pid| self.store.get_pane(&pid).ok().flatten()));
        }

        if let Some(message_id) = reply_to_message_id.as_deref() {
            let Some(parent) = self
                .team_message_after_sync(message_id)
                .await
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

    /// A Team message from another owner may still be in flight (e.g. a cross-machine
    /// dispatch is forwarded immediately, its source message replicates on the next Mesh
    /// pull). Pull once before concluding the message is unknown.
    async fn team_message_after_sync(&self, message_id: &str) -> Option<TeamMessage> {
        if let Ok(Some(m)) = self.store.get_team_message(message_id) {
            return Some(m);
        }
        self.await_fresh_mesh_pull(SOURCE_MESSAGE_SYNC_WAIT).await;
        self.store.get_team_message(message_id).ok().flatten()
    }

    /// Atomically persist a local report change with its replication events, then notify.
    /// Nothing is announced unless the whole change is durable.
    fn commit_team_report(
        &self,
        message: Option<&TeamMessage>,
        deliveries: &[TeamReportDelivery],
        accept_delivered: bool,
    ) -> Result<Vec<TeamReportDelivery>, tmate_storage::StorageError> {
        let stored = self.store.commit_local_team_report(
            &self.node_id,
            message,
            deliveries,
            accept_delivered,
        )?;
        if let Some(msg) = message {
            self.emit_team_message_created(msg);
        }
        let mut remote = false;
        for d in &stored {
            self.announce_team_report(d);
            remote |= d.recipient_server_id != self.node_id;
        }
        if remote {
            self.kick_mesh_sync();
        }
        Ok(stored)
    }

    /// Commit a new message once (with an optional new approval card) and announce it; an
    /// already existing message ID writes and announces nothing.
    fn commit_new_team_report(
        &self,
        message: &TeamMessage,
        deliveries: &[TeamReportDelivery],
        approval: Option<&tmate_domain::ApprovalItem>,
    ) -> Result<(), tmate_storage::StorageError> {
        let Some(stored) =
            self.store
                .commit_new_team_message(&self.node_id, message, deliveries, approval)?
        else {
            return Ok(());
        };
        self.emit_team_message_created(message);
        let mut remote = false;
        for d in &stored {
            self.announce_team_report(d);
            remote |= d.recipient_server_id != self.node_id;
        }
        if remote {
            self.kick_mesh_sync();
        }
        Ok(())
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
        let _ = self.request_mesh_pull();
    }

    /// Request a Mesh pull that starts no earlier than now; returns its sequence number.
    fn request_mesh_pull(&self) -> Option<u64> {
        let engine = self.self_weak.get().and_then(|w| w.upgrade())?;
        let mut st = self.team_reports.mesh_pull.lock().expect("mesh pull lock");
        if st.running {
            st.rerun = true;
            return Some(st.started + 1);
        }
        st.running = true;
        st.started += 1;
        let target = st.started;
        drop(st);
        tokio::spawn(async move {
            loop {
                let _ = engine.sync_mesh_background().await;
                let mut st = engine
                    .team_reports
                    .mesh_pull
                    .lock()
                    .expect("mesh pull lock");
                st.completed = st.started;
                if std::mem::take(&mut st.rerun) {
                    st.started += 1;
                    drop(st);
                    engine.team_reports.mesh_pull_done.notify_waiters();
                    continue;
                }
                st.running = false;
                drop(st);
                engine.team_reports.mesh_pull_done.notify_waiters();
                break;
            }
        });
        Some(target)
    }

    /// Wait (bounded) for a Mesh pull that started after this call. A timeout only stops
    /// waiting; the shared pull keeps running for everyone else.
    async fn await_fresh_mesh_pull(&self, wait: Duration) {
        let deadline = tokio::time::Instant::now() + wait;
        let Some(target) = self.request_mesh_pull() else {
            return;
        };
        loop {
            let done = self.team_reports.mesh_pull_done.notified();
            tokio::pin!(done);
            done.as_mut().enable();
            if self
                .team_reports
                .mesh_pull
                .lock()
                .expect("mesh pull lock")
                .completed
                >= target
            {
                return;
            }
            if tokio::time::timeout_at(deadline, done).await.is_err() {
                return;
            }
        }
    }

    /// Whether this node is the authoritative owner of `pane_id`'s inbox.
    fn owns_report_pane(&self, pane_id: &str) -> bool {
        self.store
            .get_pane(pane_id)
            .ok()
            .flatten()
            .is_some_and(|p| self.resolve_owner_node_id(&p.server_id) == self.node_id)
    }

    /// `(recipient_pane_id, key, reserved)` of every pending report addressed to a locally
    /// owned pane (idle wakeup candidates). `reserved` reports are leased to a hand-off in
    /// progress: still unfinished, but not a reason to nudge.
    pub(crate) fn pending_report_keys(&self) -> Vec<(String, String, bool)> {
        let reports = match self.store.list_team_reports() {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(error = %e, "list team reports for idle wakeup");
                return Vec::new();
            }
        };
        let reserved = self
            .team_reports
            .reserved
            .lock()
            .expect("team report reservations")
            .clone();
        reports
            .into_iter()
            .filter(|d| d.is_pending())
            .filter(|d| self.owns_report_pane(&d.recipient_pane_id))
            .map(|d| {
                let key = d.key();
                let leased = reserved.contains(&key);
                (d.recipient_pane_id.clone(), key, leased)
            })
            .collect()
    }

    /// Reserve all unreserved pending reports of a locally owned pane for one hand-off.
    ///
    /// Reserving is a notification step, not a confirmation: the reports stay pending (and
    /// are skipped by other takers) until the transport confirms the lease, and return to
    /// pending when the lease is dropped (timeout, disconnect, cancellation).
    pub(crate) fn reserve_team_reports(&self, pane_id: &str, via: &str) -> Option<TeamReportLease> {
        if pane_id.is_empty() || !self.owns_report_pane(pane_id) {
            return None;
        }
        let engine = self.self_weak.get()?.clone();
        let _guard = self
            .team_reports
            .take_lock
            .lock()
            .expect("team report take lock");
        let mut reserved = self
            .team_reports
            .reserved
            .lock()
            .expect("team report reservations");
        let now = Utc::now().timestamp_millis();
        let reports: Vec<TeamReportDelivery> = match self.store.list_team_reports() {
            Ok(all) => all
                .into_iter()
                .filter(|d| d.recipient_pane_id == pane_id && d.is_pending())
                .filter(|d| !reserved.contains(&d.key()))
                .map(|mut d| {
                    d.delivered_at_ms = Some(now);
                    d.delivered_via = Some(via.to_string());
                    d
                })
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, pane = %pane_id, "list team reports for take");
                return None;
            }
        };
        if reports.is_empty() {
            return None;
        }
        reserved.extend(reports.iter().map(TeamReportDelivery::key));
        Some(TeamReportLease {
            engine,
            reports,
            children: Vec::new(),
            settled: false,
            native: None,
        })
    }

    /// Hand all pending reports to a caller that consumes them synchronously.
    #[cfg(test)]
    pub(crate) fn take_team_reports(&self, pane_id: &str, via: &str) -> Vec<TeamReportDelivery> {
        self.reserve_team_reports(pane_id, via)
            .map(TeamReportLease::confirm)
            .unwrap_or_default()
    }

    /// Format pending reports as hidden hook context (`[Teammate Report]`). The caller
    /// confirms the lease only once the hook response reached the runner in time.
    pub(crate) fn reserve_team_reports_as_context(
        &self,
        pane_id: &str,
    ) -> Option<(String, TeamReportLease)> {
        let lease = self.reserve_team_reports(pane_id, DELIVERED_VIA_HOOK_CONTEXT)?;
        Some((format_reports_for_context(lease.reports()), lease))
    }

    pub(crate) async fn handle_take_team_reports(
        &self,
        pane_id: PaneId,
        wait_ms: Option<u64>,
        forwarded_peer_node_id: Option<&str>,
    ) -> ClientResponse {
        let (resp, lease) = self
            .take_team_reports_leased(pane_id, wait_ms, forwarded_peer_node_id)
            .await;
        // No transport to confirm against: callers of the generic path consume in-process.
        if let Some(lease) = lease {
            lease.confirm();
        }
        resp
    }

    /// `TakeTeamReports` for a caller that confirms after its response was written. The
    /// returned reports carry their prospective delivered state.
    pub(crate) async fn take_team_reports_leased(
        &self,
        pane_id: PaneId,
        wait_ms: Option<u64>,
        forwarded_peer_node_id: Option<&str>,
    ) -> (ClientResponse, Option<TeamReportLease>) {
        if forwarded_peer_node_id.is_some() {
            return (
                error(
                    "not_supported_remote",
                    "Team reports can only be taken on the pane owner",
                ),
                None,
            );
        }
        if !self.owns_report_pane(&pane_id) {
            return (
                error(
                    "not_pane_owner",
                    format!("Pane '{pane_id}' is not owned by this node"),
                ),
                None,
            );
        }
        let wait = Duration::from_millis(wait_ms.unwrap_or(0)).min(MAX_TAKE_WAIT);
        let deadline = tokio::time::Instant::now() + wait;
        // This take is the pane's native non-PTY wakeup channel while it waits, and its lease
        // while the hand-off settles; a cancelled, timed-out or empty take withdraws it.
        let mut channel = Some(self.idle_wakeup.register_native_channel(&pane_id).await);
        loop {
            let notified = self.team_reports.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(mut lease) = self.reserve_team_reports(&pane_id, DELIVERED_VIA_INBOX) {
                lease.native = channel.take();
                return (
                    ClientResponse::TeamReports(lease.reports().to_vec()),
                    Some(lease),
                );
            }
            if tokio::time::Instant::now() >= deadline
                || tokio::time::timeout_at(deadline, notified).await.is_err()
            {
                return (ClientResponse::TeamReports(Vec::new()), None);
            }
        }
    }

    /// Hand pending reports to every live `TakeTeamReports` waiter (native non-PTY wakeup).
    pub(crate) fn wake_team_report_waiters(&self) {
        self.team_reports.notify.notify_waiters();
    }

    /// Drop reservations; reports that are still pending become available again.
    fn release_team_reports(&self, reports: &[TeamReportDelivery]) {
        {
            let mut reserved = self
                .team_reports
                .reserved
                .lock()
                .expect("team report reservations");
            for d in reports {
                reserved.remove(&d.key());
            }
        }
        self.team_reports.notify.notify_waiters();
        // Released reports are wakeup candidates again; a pass that skipped them while leased
        // armed no timer for them.
        self.idle_wakeup.wake();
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

    /// Materialize `"team_report"` causal events (replicated from peers, and this node's own
    /// events as a safety net for records written by an earlier build).
    ///
    /// Pending records are accepted only from the node that authored them, and the
    /// delivered transition only from the recipient pane's owner. Runs on start (full scan),
    /// after every inbound Mesh apply, after Mesh pulls, and while deferred events wait.
    pub(crate) fn reconcile_team_report_events(&self) {
        let mut state = self
            .team_reports
            .reconcile
            .lock()
            .expect("team report reconcile lock");
        if std::mem::take(&mut state.rescan) {
            state.cursor = 0;
            state.deferred.clear();
            state.parked.clear();
        }
        let fresh = match self
            .store
            .list_causal_events_of_type_after(TEAM_REPORT_ENTITY, state.cursor)
        {
            Ok(events) => events,
            Err(e) => {
                drop(state);
                tracing::warn!(error = %e, "list team report events");
                self.schedule_team_report_retry();
                return;
            }
        };
        let mut work: Vec<(i64, CausalEvent)> =
            std::mem::take(&mut state.deferred).into_iter().collect();
        let changed_teams: Vec<String> = state
            .parked
            .iter()
            .filter(|(team_id, parked)| self.parked_team_changed(team_id, parked))
            .map(|(team_id, _)| team_id.clone())
            .collect();
        for team_id in changed_teams {
            if let Some(parked) = state.parked.remove(&team_id) {
                work.extend(parked.events);
            }
        }
        for (rowid, ev) in fresh {
            state.cursor = state.cursor.max(rowid);
            work.push((rowid, ev));
        }
        // Delivered transitions first: a pending copy re-applied by a rescan must never be
        // visible (and handed out) before the delivered state it was already confirmed with.
        work.sort_by_cached_key(|(rowid, ev)| {
            let pending = serde_json::from_str::<TeamReportDelivery>(&ev.payload_json)
                .map(|d| d.is_pending())
                .unwrap_or(true);
            (pending, *rowid)
        });
        let mut pass = ReconcilePass::default();
        let mut storage_failed = false;
        for (rowid, ev) in work {
            let outcome = self.apply_team_report_event(&ev, &mut pass);
            if matches!(outcome, EventOutcome::Applied | EventOutcome::Rejected) {
                continue;
            }
            // Undelivered reports never expire by age (a peer may stay offline for longer
            // than the delivered-history retention, and clocks may skew).
            if state.waiting() >= MAX_DEFERRED_EVENTS {
                state.rescan = true;
                continue;
            }
            match outcome {
                EventOutcome::AwaitMembership {
                    team_id,
                    team_updated_at_ms,
                } => {
                    let parked = state.parked.entry(team_id).or_insert_with(|| ParkedTeam {
                        seen_updated_at_ms: team_updated_at_ms,
                        events: BTreeMap::new(),
                    });
                    parked.seen_updated_at_ms = team_updated_at_ms;
                    parked.events.insert(rowid, ev);
                }
                other => {
                    storage_failed |= other == EventOutcome::StorageError;
                    state.deferred.insert(rowid, ev);
                }
            }
        }
        drop(state);
        if storage_failed {
            self.schedule_team_report_retry();
        } else {
            self.team_reports.retry_attempt.store(0, Ordering::SeqCst);
        }
    }

    /// Whether a parked team's record changed (or vanished) since its events were parked.
    fn parked_team_changed(&self, team_id: &str, parked: &ParkedTeam) -> bool {
        match self.store.get_team(team_id) {
            Ok(Some(team)) => team.updated_at_ms != parked.seen_updated_at_ms,
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Whether replicated events are waiting for missing data, a storage retry, or a team
    /// update that already arrived.
    pub(crate) fn has_deferred_team_reports(&self) -> bool {
        let state = self
            .team_reports
            .reconcile
            .lock()
            .expect("team report reconcile lock");
        !state.deferred.is_empty()
            || state.rescan
            || state
                .parked
                .iter()
                .any(|(team_id, parked)| self.parked_team_changed(team_id, parked))
    }

    /// Pending and delivered events of one report always share the causal log (it is never
    /// compacted), so a rescan that recreates a pruned pending copy also re-applies its
    /// delivered transition: merges are one-way and replay cannot revive an unread report.
    fn apply_team_report_event(&self, ev: &CausalEvent, pass: &mut ReconcilePass) -> EventOutcome {
        let Ok(delivery) = serde_json::from_str::<TeamReportDelivery>(&ev.payload_json) else {
            return EventOutcome::Rejected;
        };
        let key = delivery.key();
        if key != ev.entity_id {
            return EventOutcome::Rejected;
        }
        let origin = ev.origin_node_id.as_str();
        let accept_delivered = delivery.delivered_at_ms.is_some();
        // Already materialized (pending or delivered): merges are one-way and replay is a
        // no-op, so membership/team checks are skipped and the event never waits again.
        let exists = match self.store.has_team_report(&key) {
            Ok(exists) => exists,
            Err(_) => return EventOutcome::StorageError,
        };
        if exists && !accept_delivered {
            return EventOutcome::Applied;
        }
        if accept_delivered {
            if self.resolve_owner_node_id(&delivery.recipient_server_id) != origin {
                return EventOutcome::Rejected;
            }
            // Pruned history: do not recreate it on every rescan only to prune it again, but
            // remember it so its pending copy in this pass is not revived as unread.
            if delivery
                .delivered_at_ms
                .is_some_and(|t| t < Utc::now().timestamp_millis() - DELIVERED_RETENTION_MS)
                && !exists
            {
                pass.expired_delivered.insert(key);
                return EventOutcome::Applied;
            }
        } else {
            if pass.expired_delivered.contains(&key) {
                return EventOutcome::Applied;
            }
            match self.pending_report_origin_check(&delivery, origin, pass) {
                EventOutcome::Applied => {}
                other => return other,
            }
        }
        match self.store.merge_team_report(&delivery, accept_delivered) {
            Ok(Some(stored)) => {
                self.announce_team_report(&stored);
                EventOutcome::Applied
            }
            Ok(None) => EventOutcome::Applied,
            Err(e) => {
                tracing::warn!(error = %e, key = %key, "materialize team report");
                EventOutcome::StorageError
            }
        }
    }

    /// Whether a replicated tombstone (`team_deleted`, `pane_deleted`, ...) exists, recorded
    /// by `owner_node_id` when given (only the owner may delete its panes and workspaces).
    fn tombstoned(
        &self,
        pass: &mut ReconcilePass,
        entity_type: &'static str,
        id: &str,
        owner_node_id: Option<&str>,
    ) -> Result<bool, ()> {
        let key = (
            entity_type,
            id.to_string(),
            owner_node_id.map(str::to_string),
        );
        if let Some(hit) = pass.tombstones.get(&key) {
            return Ok(*hit);
        }
        let hit = self
            .store
            .has_tombstone_from(entity_type, id, owner_node_id)
            .map_err(|_| ())?;
        pass.tombstones.insert(key, hit);
        Ok(hit)
    }

    /// A pending report must address a current member pane and come from its author's node.
    ///
    /// A deleted team or recipient pane (replicated tombstone) rejects the event for good; a
    /// mirror that simply has not arrived yet defers it.
    fn pending_report_origin_check(
        &self,
        d: &TeamReportDelivery,
        origin: &str,
        pass: &mut ReconcilePass,
    ) -> EventOutcome {
        if let TeamMessageAuthor::Member { server_id, .. } = &d.author
            && self.resolve_owner_node_id(server_id) != origin
        {
            tracing::warn!(
                key = %d.key(),
                origin = %origin,
                "ignored team report whose author does not match its origin node"
            );
            return EventOutcome::Rejected;
        }
        let team = match self.store.get_team(&d.team_id) {
            Ok(Some(team)) => team,
            Ok(None) => {
                return match self.tombstoned(pass, "team_deleted", &d.team_id, None) {
                    Ok(true) => EventOutcome::Rejected,
                    Ok(false) => EventOutcome::MissingData,
                    Err(()) => EventOutcome::StorageError,
                };
            }
            Err(_) => return EventOutcome::StorageError,
        };
        let pane = match self.store.get_pane(&d.recipient_pane_id) {
            Ok(Some(pane)) => pane,
            // This owner is authoritative for its own panes: absent means closed.
            Ok(None) if self.resolve_owner_node_id(&d.recipient_server_id) == self.node_id => {
                return EventOutcome::Rejected;
            }
            Ok(None) => {
                let owner = self.resolve_owner_node_id(&d.recipient_server_id);
                let workspace = team
                    .members
                    .iter()
                    .find(|m| m.pane_id.as_deref() == Some(d.recipient_pane_id.as_str()))
                    .map(|m| m.workspace_id.clone());
                let pane_gone =
                    self.tombstoned(pass, "pane_deleted", &d.recipient_pane_id, Some(&owner));
                let ws_gone = match workspace {
                    Some(ws) => self.tombstoned(pass, "workspace_deleted", &ws, Some(&owner)),
                    None => Ok(false),
                };
                return match (pane_gone, ws_gone) {
                    (Ok(true), _) | (_, Ok(true)) => EventOutcome::Rejected,
                    (Ok(false), Ok(false)) => EventOutcome::MissingData,
                    _ => EventOutcome::StorageError,
                };
            }
            Err(_) => return EventOutcome::StorageError,
        };
        if find_member_for_pane(&team, &pane) {
            EventOutcome::Applied
        } else {
            // The team update that adds this member may still be in flight; a removed member
            // stays parked until the team record changes instead of retrying every cycle.
            EventOutcome::AwaitMembership {
                team_id: team.id.clone(),
                team_updated_at_ms: team.updated_at_ms,
            }
        }
    }

    /// Retry deferred events after a transient storage error with exponential backoff.
    fn schedule_team_report_retry(&self) {
        if self
            .team_reports
            .retry_scheduled
            .swap(true, Ordering::SeqCst)
        {
            return;
        }
        let (Some(engine), Ok(handle)) = (
            self.self_weak.get().and_then(|w| w.upgrade()),
            tokio::runtime::Handle::try_current(),
        ) else {
            self.team_reports
                .retry_scheduled
                .store(false, Ordering::SeqCst);
            return;
        };
        let attempt = self
            .team_reports
            .retry_attempt
            .fetch_add(1, Ordering::SeqCst);
        let delay = RETRY_BASE
            .saturating_mul(1u32 << attempt.min(6))
            .min(RETRY_MAX);
        handle.spawn(async move {
            tokio::time::sleep(delay).await;
            engine
                .team_reports
                .retry_scheduled
                .store(false, Ordering::SeqCst);
            engine.reconcile_team_report_events();
        });
    }

    /// Startup maintenance: full causal rescan and retention pruning.
    ///
    /// Pruning never guesses: if panes cannot be listed nothing is pruned for being "gone",
    /// and only this node's own panes count as closed when absent (a missing remote mirror is
    /// not evidence of deletion).
    pub(crate) fn init_team_reports(&self) {
        {
            let mut state = self
                .team_reports
                .reconcile
                .lock()
                .expect("team report reconcile lock");
            *state = ReconcileState::default();
        }
        self.reconcile_team_report_events();
        self.prune_team_reports_now();
    }

    /// Drops finished Team reports (startup and periodic maintenance): delivered ones past
    /// [`DELIVERED_RETENTION_MS`] or [`tmate_storage::TEAM_REPORT_MAX_DELIVERED`], and ones that
    /// can never be delivered because their recipient pane is gone.
    ///
    /// Pending reports of live recipients are never pruned, even when their Team was deleted
    /// (they are still delivered). "Gone" never guesses: if panes cannot be listed nothing is
    /// pruned for it; this node's own panes count as closed when absent, a remote pane only
    /// when a stored `pane_deleted` event declares as its origin the stable `NodeId` this node
    /// resolves as the pane's owner. A missing mirror, or a tombstone stored under another
    /// origin, is not evidence. This filters by the declared origin of stored events; it is not
    /// a defence against every forgery (that rests on how Mesh admits relayed events).
    pub(crate) fn prune_team_reports_now(&self) -> tmate_storage::TeamReportPrune {
        let reports = match self.store.list_team_reports() {
            Ok(reports) => reports,
            Err(e) => {
                tracing::warn!(error = %e, "list team reports; skipping prune");
                return Default::default();
            }
        };
        let mut gone_panes = std::collections::HashSet::new();
        match self.store.list_panes() {
            Ok(panes) => {
                let known: std::collections::HashSet<String> =
                    panes.into_iter().map(|p| p.id).collect();
                for d in &reports {
                    if known.contains(&d.recipient_pane_id)
                        || gone_panes.contains(&d.recipient_pane_id)
                    {
                        continue;
                    }
                    // Only count a tombstone stored under the owner's NodeId as its origin.
                    let owner = self.resolve_owner_node_id(&d.recipient_server_id);
                    let gone = owner == self.node_id
                        || self
                            .store
                            .has_tombstone_from("pane_deleted", &d.recipient_pane_id, Some(&owner))
                            .unwrap_or(false);
                    if gone {
                        gone_panes.insert(d.recipient_pane_id.clone());
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "list panes; skipping closed-pane report prune");
            }
        }
        drop(reports);
        match self.store.prune_team_reports(
            Utc::now().timestamp_millis() - DELIVERED_RETENTION_MS,
            tmate_storage::TEAM_REPORT_MAX_DELIVERED,
            &gone_panes,
        ) {
            Ok(pruned) => {
                if pruned.total() > 0 {
                    tracing::info!(
                        expired = pruned.expired,
                        over_cap = pruned.over_cap,
                        undeliverable = pruned.undeliverable,
                        "pruned team reports"
                    );
                }
                pruned
            }
            Err(e) => {
                tracing::warn!(error = %e, "prune team reports");
                Default::default()
            }
        }
    }
}

fn member_author_pane(author: &TeamMessageAuthor) -> Option<String> {
    match author {
        TeamMessageAuthor::Member { pane_id, .. } if !pane_id.is_empty() => Some(pane_id.clone()),
        _ => None,
    }
}

/// Stable approval ID of a decision request, so a restarted owner can find its question.
pub(crate) fn decision_approval_id(question_id: &str) -> String {
    format!("apr-{question_id}")
}

fn decision_answer_id(question_id: &str) -> String {
    format!("{question_id}-answer")
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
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
    use std::sync::Arc;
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

    /// A message that passes L1 but would not fit one Mesh frame once escaped again inside
    /// its causal event is refused before anything is stored, emitted or dispatched.
    #[tokio::test]
    async fn a_team_message_too_large_to_replicate_is_refused_without_side_effects() {
        let (_dir, engine) = engine().await;
        engine
            .store
            .upsert_team(&Team {
                id: "team-big".into(),
                name: "big".into(),
                ..Default::default()
            })
            .unwrap();
        let mut events = engine.subscribe_internal_events();
        // ~12 MiB inside one L1 frame (`\"` each), ~24 MiB inside a causal event.
        let body = "\"".repeat(6 * 1024 * 1024);
        let resp = engine
            .handle_send_team_message("team-big".into(), body, Vec::new(), None, None, 0)
            .await;
        assert!(
            matches!(&resp, ClientResponse::Error { code, message }
                // The Desktop composer recognises this wording (`team_chat_send_error`).
                if code == "send_team_message" && message.contains("too large to replicate")),
            "{resp:?}"
        );
        assert!(
            engine
                .store
                .list_team_messages("team-big", 10, None)
                .unwrap()
                .is_empty()
        );
        assert!(
            engine
                .store
                .list_causal_events_of_type_after("team_message", 0)
                .unwrap()
                .is_empty()
        );
        assert!(events.try_recv().is_err(), "nothing emitted");

        let ok = engine
            .handle_send_team_message("team-big".into(), "hi".into(), Vec::new(), None, None, 0)
            .await;
        assert!(matches!(ok, ClientResponse::TeamMessage(_)), "{ok:?}");
        assert_eq!(
            engine
                .store
                .list_causal_events_of_type_after("team_message", 0)
                .unwrap()
                .len(),
            1
        );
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
            created_at_ms: Utc::now().timestamp_millis(),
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

        // A reserved report is hidden from concurrent takers; dropping the lease (response
        // never reached the agent) returns it to pending.
        let (ctx, lease) = engine.reserve_team_reports_as_context(&local.id).unwrap();
        assert!(ctx.contains("tmsg-genuine") && ctx.contains("from peer"));
        assert!(engine.reserve_team_reports_as_context(&local.id).is_none());
        drop(lease);
        assert!(engine.store.list_team_reports().unwrap()[0].is_pending());

        // Confirming marks it delivered once.
        let (_, lease) = engine.reserve_team_reports_as_context(&local.id).unwrap();
        assert_eq!(lease.confirm().len(), 1);
        assert!(!engine.store.list_team_reports().unwrap()[0].is_pending());
        assert!(engine.reserve_team_reports_as_context(&local.id).is_none());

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

    /// Second connection to the engine's SQLite file for fault injection (triggers / renames).
    fn sqlite(dir: &tempfile::TempDir) -> rusqlite::Connection {
        rusqlite::Connection::open(dir.path().join("tmated.db")).expect("open sqlite")
    }

    const FAIL_REPORT_EVENTS: &str =
        "CREATE TRIGGER fail_report_events BEFORE INSERT ON causal_events
         WHEN NEW.entity_type = 'team_report' BEGIN SELECT RAISE(ABORT, 'injected'); END;";
    const FAIL_REPORT_ROWS: &str = "CREATE TRIGGER fail_report_rows BEFORE INSERT ON meta
         WHEN NEW.key LIKE 'team_report:%' BEGIN SELECT RAISE(ABORT, 'injected'); END;";

    /// Three local member panes (`alpha` lead, `beta`, `gamma`) in team `team-f`.
    async fn fault_fixture() -> (
        tempfile::TempDir,
        std::sync::Arc<TmatedEngine>,
        [PaneRecord; 3],
    ) {
        let (dir, engine) = engine().await;
        let panes = [
            pane("pane-alpha", "local"),
            pane("pane-beta", "local"),
            pane("pane-gamma", "local"),
        ];
        let mut members = Vec::new();
        for (p, alias) in panes.iter().zip(["alpha", "beta", "gamma"]) {
            engine.store.upsert_pane(p).unwrap();
            members.push(TeamMember {
                server_id: p.server_id.clone(),
                workspace_id: p.workspace_id.clone(),
                pane_id: Some(p.id.clone()),
                alias: alias.into(),
                ..Default::default()
            });
        }
        engine
            .store
            .upsert_team(&Team {
                id: "team-f".into(),
                name: "f".into(),
                members,
                ..Default::default()
            })
            .unwrap();
        (dir, engine, panes)
    }

    fn member_author(engine: &TmatedEngine, p: &PaneRecord) -> TeamMessageAuthor {
        TeamMessageAuthor::Member {
            server_id: engine.node_id.clone(),
            pane_id: p.id.clone(),
            label: p.id.clone(),
        }
    }

    async fn post_report(
        engine: &TmatedEngine,
        author: TeamMessageAuthor,
        body: &str,
    ) -> ClientResponse {
        engine
            .handle_send_team_report(
                "team-f".into(),
                body.into(),
                Some(author),
                ReportCorrelation::default(),
                1,
                TeamPostIntent::Report,
                None,
            )
            .await
    }

    fn report_events(engine: &TmatedEngine) -> Vec<CausalEvent> {
        engine
            .store
            .list_causal_events_of_type_after(TEAM_REPORT_ENTITY, 0)
            .unwrap()
            .into_iter()
            .map(|(_, ev)| ev)
            .collect()
    }

    #[tokio::test]
    async fn failed_report_commit_reports_an_error_and_leaves_no_partial_state() {
        let (dir, engine, [alpha, beta, gamma]) = fault_fixture().await;
        let db = sqlite(&dir);
        db.execute_batch(FAIL_REPORT_EVENTS).unwrap();

        // Two recipients; the replication event of a delivery fails -> nothing is committed.
        let resp = post_report(&engine, member_author(&engine, &alpha), "@beta @gamma 完成").await;
        assert!(
            matches!(resp, ClientResponse::Error { .. }),
            "a failed write must not report success: {resp:?}"
        );
        assert!(engine.store.list_team_reports().unwrap().is_empty());
        assert!(
            engine
                .store
                .list_team_messages("team-f", 10, None)
                .unwrap()
                .is_empty(),
            "chat history must not show a report whose delivery was not recorded"
        );
        assert!(
            engine
                .store
                .list_causal_events_of_type_after("team_message", 0)
                .unwrap()
                .is_empty()
        );

        db.execute_batch("DROP TRIGGER fail_report_events;")
            .unwrap();
        let ClientResponse::TeamMessage(msg) =
            post_report(&engine, member_author(&engine, &alpha), "@beta @gamma 完成").await
        else {
            panic!("report rejected after recovery")
        };
        assert_eq!(msg.report_recipients.len(), 2);
        let pending = engine.store.list_team_reports().unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(
            report_events(&engine).len(),
            2,
            "one replication event per recipient"
        );

        // Marking delivered is atomic with its confirmation event: a failure keeps the report
        // pending and does not hand it out; other recipients are unaffected.
        db.execute_batch(FAIL_REPORT_EVENTS).unwrap();
        assert!(
            engine
                .take_team_reports(&beta.id, DELIVERED_VIA_INBOX)
                .is_empty()
        );
        assert!(
            engine
                .store
                .list_team_reports()
                .unwrap()
                .iter()
                .all(|d| d.is_pending())
        );
        db.execute_batch("DROP TRIGGER fail_report_events;")
            .unwrap();
        let taken = engine.take_team_reports(&beta.id, DELIVERED_VIA_INBOX);
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].message_id, msg.id);
        let delivered_events = report_events(&engine)
            .into_iter()
            .filter(|ev| ev.payload_json.contains("delivered_at_ms\":"))
            .filter(|ev| {
                serde_json::from_str::<TeamReportDelivery>(&ev.payload_json)
                    .unwrap()
                    .delivered_at_ms
                    .is_some()
            })
            .count();
        assert_eq!(delivered_events, 1, "delivered state must replicate");
        assert_eq!(
            engine
                .take_team_reports(&gamma.id, DELIVERED_VIA_INBOX)
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn expired_decision_card_is_replicated_and_announced() {
        let (_dir, engine, [alpha, ..]) = fault_fixture().await;
        let mut events = engine.subscribe_internal_events();
        let answer = engine
            .request_interactive_approval(
                "apr-q".into(),
                &engine.node_id,
                tmate_domain::APPROVAL_KIND_TEAM_DECISION,
                "q".into(),
                Some(alpha.id.clone()),
                Duration::from_millis(30),
            )
            .await;
        assert!(answer.is_err());
        let card = engine.store.list_approvals().unwrap().remove(0);
        assert_eq!(card.status, tmate_domain::ApprovalStatus::Rejected);
        assert_eq!(card.pane_id.as_deref(), Some(alpha.id.as_str()));
        let replicated = engine
            .store
            .list_causal_events_of_type_after("approval", 0)
            .unwrap()
            .into_iter()
            .filter(|(_, e)| e.payload_json.contains("rejected"))
            .count();
        assert_eq!(replicated, 1, "expiry must replicate to peers");
        let mut resolved = false;
        while let Ok(ev) = events.try_recv() {
            resolved |= ev.event_type == "approval.resolved" && ev.entity_id == card.id;
        }
        assert!(resolved, "clients must drop the stale pending card");
    }

    async fn wait_for_card(engine: &TmatedEngine, id: &str) -> tmate_domain::ApprovalItem {
        for _ in 0..200 {
            if let Some(card) = engine.store.get_approval(id).unwrap() {
                return card;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("approval {id} never appeared");
    }

    async fn wait_for_answer(engine: &TmatedEngine, question_id: &str) -> TeamMessage {
        for _ in 0..200 {
            if let Some(m) = engine
                .store
                .get_team_message(&decision_answer_id(question_id))
                .unwrap()
            {
                return m;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("decision {question_id} was never answered");
    }

    #[tokio::test]
    async fn decision_card_is_bound_to_asker_and_resolve_is_idempotent() {
        let (_dir, engine, [alpha, ..]) = fault_fixture().await;
        let resp = engine
            .handle_send_team_report(
                "team-f".into(),
                "Ship it?\nline two".into(),
                Some(member_author(&engine, &alpha)),
                ReportCorrelation::default(),
                1,
                TeamPostIntent::Decision,
                None,
            )
            .await;
        let ClientResponse::TeamMessage(q) = resp else {
            panic!("decision post failed: {resp:?}");
        };
        let card = wait_for_card(&engine, &decision_approval_id(&q.id)).await;
        assert_eq!(card.pane_id.as_deref(), Some(alpha.id.as_str()));
        assert!(card.is_agent_needs_you() && card.is_owner_routed());
        assert_eq!(
            card.summary.split_once('\n').map(|(_, body)| body),
            Some("Ship it?\nline two"),
            "the header ends at the first newline and the body is kept intact"
        );
        let resolved = engine
            .handle_resolve_approval_routed(card.id.clone(), true, 1, false)
            .await;
        assert!(
            matches!(resolved, ClientResponse::Approval(_)),
            "{resolved:?}"
        );
        let answer = wait_for_answer(&engine, &q.id).await;
        assert!(answer.body.contains("APPROVED"));
        assert_eq!(answer.report_recipients, vec![alpha.id.clone()]);
        // Lost-reply retry of the same decision succeeds; the opposite one learns the truth.
        let events = engine
            .store
            .list_causal_events_of_type_after("approval", 0)
            .unwrap()
            .len();
        assert!(matches!(
            engine
                .handle_resolve_approval_routed(card.id.clone(), true, 1, false)
                .await,
            ClientResponse::Approval(_)
        ));
        let ClientResponse::Error { code, message } = engine
            .handle_resolve_approval_routed(card.id.clone(), false, 1, false)
            .await
        else {
            panic!("an opposite decision must conflict");
        };
        assert_eq!(code, "already_decided");
        assert!(message.contains("approved"), "{message}");
        assert_eq!(
            engine
                .store
                .list_causal_events_of_type_after("approval", 0)
                .unwrap()
                .len(),
            events
        );
    }

    #[tokio::test]
    async fn decision_without_verified_asker_pane_is_refused_before_commit() {
        let (_dir, engine, _) = fault_fixture().await;
        let resp = engine
            .handle_send_team_report(
                "team-f".into(),
                "Ship it?".into(),
                Some(TeamMessageAuthor::User),
                ReportCorrelation::default(),
                1,
                TeamPostIntent::Decision,
                None,
            )
            .await;
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. } if code == "decision_requires_pane"),
            "{resp:?}"
        );
        assert!(
            engine
                .store
                .list_team_messages("team-f", 10, None)
                .unwrap()
                .is_empty()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(engine.store.list_approvals().unwrap().is_empty());
    }

    #[tokio::test]
    async fn expiry_that_loses_to_a_user_decision_returns_the_real_decision() {
        let (_dir, engine, [alpha, ..]) = fault_fixture().await;
        let eng = Arc::clone(&engine);
        let alpha_id = alpha.id.clone();
        let task = tokio::spawn(async move {
            eng.request_interactive_approval(
                "apr-race".into(),
                &eng.node_id,
                tmate_domain::APPROVAL_KIND_TEAM_DECISION,
                "q".into(),
                Some(alpha_id),
                Duration::from_millis(150),
            )
            .await
        });
        wait_for_card(&engine, "apr-race").await;
        // The user's CAS lands but its waiter notification is lost (removed by the expiring
        // side first): the timeout must still report the user's real decision.
        engine
            .pending_approval_waiters
            .lock()
            .unwrap()
            .remove("apr-race");
        engine
            .store
            .resolve_approval_and_record(&engine.node_id, "apr-race", true, 1, |_| true)
            .unwrap();
        assert_eq!(task.await.unwrap(), Ok(true));
        assert_eq!(
            engine
                .store
                .get_approval("apr-race")
                .unwrap()
                .unwrap()
                .status,
            ApprovalStatus::Approved
        );
    }

    #[tokio::test]
    async fn waiter_is_registered_before_the_card_is_visible() {
        let (_dir, engine, [alpha, ..]) = fault_fixture().await;
        let eng = Arc::clone(&engine);
        let task = tokio::spawn(async move {
            eng.request_interactive_approval(
                "apr-early".into(),
                &eng.node_id,
                tmate_domain::APPROVAL_KIND_TEAM_DECISION,
                "q".into(),
                Some(alpha.id.clone()),
                Duration::from_secs(30),
            )
            .await
        });
        wait_for_card(&engine, "apr-early").await;
        assert!(
            engine
                .pending_approval_waiters
                .lock()
                .unwrap()
                .contains_key("apr-early")
        );
        engine.handle_resolve_approval("apr-early".into(), false, 1);
        assert_eq!(task.await.unwrap(), Ok(false));
    }

    fn remote_owner_card(engine: &TmatedEngine, online: bool) -> tmate_domain::ApprovalItem {
        engine
            .store
            .upsert_server(&tmate_domain::ServerRecord {
                id: "peer-a".into(),
                node_id: Some("node-peer-a".into()),
                display_name: "peer-a".into(),
                source: tmate_domain::ServerSource::MeshPeer,
                status: if online {
                    tmate_domain::ServerStatus::Online
                } else {
                    tmate_domain::ServerStatus::Offline
                },
                mesh_addr: online.then(|| "127.0.0.1:9".into()),
                ..Default::default()
            })
            .unwrap();
        let card = tmate_domain::ApprovalItem {
            id: "apr-remote".into(),
            server_id: "node-peer-a".into(),
            kind: tmate_domain::APPROVAL_KIND_TEAM_DECISION.into(),
            pane_id: Some("pane-remote".into()),
            ..Default::default()
        };
        engine.store.upsert_approval(&card).unwrap();
        card
    }

    #[tokio::test]
    async fn remote_owned_card_is_never_decided_locally() {
        let (_dir, engine, _) = fault_fixture().await;
        let card = remote_owner_card(&engine, false);
        let resp = engine
            .handle_resolve_approval_routed(card.id.clone(), true, 1, false)
            .await;
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. } if code == "owner_offline"),
            "{resp:?}"
        );
        // A forwarded request reaching a non-owner is refused rather than decided here.
        let resp = engine
            .handle_resolve_approval_routed(card.id.clone(), true, 1, true)
            .await;
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. } if code == "not_owner"),
            "{resp:?}"
        );
        assert_eq!(
            engine.store.get_approval(&card.id).unwrap().unwrap().status,
            ApprovalStatus::Pending
        );
        assert!(
            engine
                .store
                .list_causal_events_of_type_after("approval", 0)
                .unwrap()
                .is_empty(),
            "no local decision may be replicated"
        );
    }

    #[tokio::test]
    async fn bot_card_is_decided_on_the_node_that_holds_its_run() {
        let (_dir, engine, _) = fault_fixture().await;
        remote_owner_card(&engine, false);
        // A card stamped by another node is never decided here, so its run is not orphaned.
        let remote = tmate_domain::ApprovalItem {
            id: "apr-bot-remote".into(),
            server_id: "local".into(),
            executor_node_id: Some("node-peer-a".into()),
            kind: "bot_push_gate".into(),
            bot_run_id: Some("run-remote".into()),
            ..Default::default()
        };
        engine.store.upsert_approval(&remote).unwrap();
        let resp = engine
            .handle_resolve_approval_routed(remote.id.clone(), true, 1, false)
            .await;
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. } if code == "owner_offline"),
            "{resp:?}"
        );
        // A real local run: the card is stamped with this node and updates the run.
        let rule = tmate_domain::BotRule {
            id: "bot-r".into(),
            name: "r".into(),
            target_server_id: "local".into(),
            require_approval_before_push: true,
            ..Default::default()
        };
        let run = crate::evaluate_bot_rule(
            &rule,
            &engine.node_id,
            "manual-1",
            &std::env::temp_dir(),
            true,
        )
        .unwrap();
        assert!(engine.record_bot_run_and_approval(&rule, &run).unwrap());
        let card = engine
            .store
            .list_approvals()
            .unwrap()
            .into_iter()
            .find(|a| a.bot_run_id.as_deref() == Some(run.id.as_str()))
            .unwrap();
        assert_eq!(card.server_id, "local", "server_id stays the rule's target");
        assert_eq!(
            card.executor_node_id.as_deref(),
            Some(engine.node_id.as_str())
        );
        assert!(card.is_owner_routed() && !card.is_team_gate());
        // A forwarded request (from the node where the user clicked) is decided here.
        let resp = engine
            .handle_resolve_approval_routed(card.id.clone(), true, 1, true)
            .await;
        assert!(matches!(resp, ClientResponse::Approval(_)), "{resp:?}");
        assert_eq!(
            engine.store.get_bot_run(&run.id).unwrap().unwrap().status,
            tmate_domain::BotRunStatus::Succeeded
        );
        // Legacy cards without an executor keep their local CAS, even when the rule's target
        // happens to be a peer's node ID.
        for (id, server_id) in [("apr-bot-legacy", "local"), ("apr-bot-node", "node-peer-a")] {
            let legacy = tmate_domain::ApprovalItem {
                id: id.into(),
                server_id: server_id.into(),
                kind: "bot_push_gate".into(),
                bot_run_id: Some("run-1".into()),
                ..Default::default()
            };
            engine
                .store
                .insert_approval_and_record(&engine.node_id, &legacy)
                .unwrap();
            let resp = engine
                .handle_resolve_approval_routed(legacy.id.clone(), true, 1, false)
                .await;
            assert!(
                matches!(resp, ClientResponse::Approval(_)),
                "{id}: {resp:?}"
            );
        }
    }

    #[tokio::test]
    async fn question_and_card_commit_together_or_not_at_all() {
        let (dir, engine, [alpha, ..]) = fault_fixture().await;
        let db = sqlite(&dir);
        db.execute_batch(
            "CREATE TRIGGER fail_approvals BEFORE INSERT ON approvals
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
        let resp = engine
            .handle_send_team_report(
                "team-f".into(),
                "Ship it?".into(),
                Some(member_author(&engine, &alpha)),
                ReportCorrelation::default(),
                1,
                TeamPostIntent::Decision,
                None,
            )
            .await;
        assert!(matches!(resp, ClientResponse::Error { .. }), "{resp:?}");
        assert!(
            engine
                .store
                .list_team_messages("team-f", 10, None)
                .unwrap()
                .is_empty(),
            "a question without its card must never be committed"
        );
        assert!(engine.pending_approval_waiters.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bot_decision_and_its_run_commit_together_or_not_at_all() {
        let (dir, engine, _) = fault_fixture().await;
        let rule = tmate_domain::BotRule {
            id: "bot-atomic".into(),
            name: "atomic".into(),
            target_server_id: "local".into(),
            require_approval_before_push: true,
            ..Default::default()
        };
        let run = crate::evaluate_bot_rule(
            &rule,
            &engine.node_id,
            "manual-atomic",
            &std::env::temp_dir(),
            true,
        )
        .unwrap();
        assert!(engine.record_bot_run_and_approval(&rule, &run).unwrap());
        let card = engine
            .store
            .list_approvals()
            .unwrap()
            .into_iter()
            .find(|a| a.bot_run_id.as_deref() == Some(run.id.as_str()))
            .unwrap();
        let events_before = engine
            .store
            .list_causal_events_of_type_after("approval", 0)
            .unwrap()
            .len();
        let db = sqlite(&dir);
        db.execute_batch(
            "CREATE TRIGGER fail_bot_runs BEFORE UPDATE ON bot_runs
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
        let resp = engine
            .handle_resolve_approval_routed(card.id.clone(), true, 1, false)
            .await;
        assert!(matches!(resp, ClientResponse::Error { .. }), "{resp:?}");
        assert_eq!(
            engine.store.get_approval(&card.id).unwrap().unwrap().status,
            ApprovalStatus::Pending,
            "a card is never decided while its run stays stuck"
        );
        assert_eq!(
            engine
                .store
                .list_causal_events_of_type_after("approval", 0)
                .unwrap()
                .len(),
            events_before
        );
        db.execute_batch("DROP TRIGGER fail_bot_runs").unwrap();
        let resp = engine
            .handle_resolve_approval_routed(card.id.clone(), true, 1, false)
            .await;
        assert!(matches!(resp, ClientResponse::Approval(_)), "{resp:?}");
        assert_eq!(
            engine.store.get_bot_run(&run.id).unwrap().unwrap().status,
            tmate_domain::BotRunStatus::Succeeded
        );
    }

    #[tokio::test]
    async fn failed_expiry_keeps_the_waiter_and_never_answers_early() {
        let (dir, engine, [alpha, ..]) = fault_fixture().await;
        let db = sqlite(&dir);
        db.execute_batch(
            "CREATE TRIGGER fail_expiry BEFORE INSERT ON approvals WHEN NEW.version > 1
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
        let eng = Arc::clone(&engine);
        let task = tokio::spawn(async move {
            eng.request_interactive_approval(
                "apr-flaky".into(),
                &eng.node_id,
                tmate_domain::APPROVAL_KIND_TEAM_DECISION,
                "q".into(),
                Some(alpha.id.clone()),
                Duration::from_millis(50),
            )
            .await
        });
        wait_for_card(&engine, "apr-flaky").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !task.is_finished(),
            "no timeout may be reported before it is durable"
        );
        assert!(
            engine
                .pending_approval_waiters
                .lock()
                .unwrap()
                .contains_key("apr-flaky")
        );
        db.execute_batch("DROP TRIGGER fail_expiry;").unwrap();
        // The user's decision made during the retry window still wins.
        engine.handle_resolve_approval("apr-flaky".into(), false, 1);
        assert_eq!(task.await.unwrap(), Ok(false));
        let card = engine.store.get_approval("apr-flaky").unwrap().unwrap();
        assert!(!card.expired);
    }

    #[tokio::test]
    async fn manual_bot_trigger_reports_a_failed_atomic_write() {
        let (dir, engine) = engine().await;
        let rule = tmate_domain::BotRule {
            id: "bot-fail".into(),
            name: "r".into(),
            target_server_id: "local".into(),
            require_approval_before_push: true,
            ..Default::default()
        };
        engine.store.upsert_bot_rule(&rule).unwrap();
        sqlite(&dir)
            .execute_batch(
                "CREATE TRIGGER fail_approvals BEFORE INSERT ON approvals
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let resp = engine.handle_trigger_bot_now(rule.id.clone());
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. } if code == "storage"),
            "{resp:?}"
        );
        assert!(engine.store.list_bot_runs(10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_bot_rule_too_large_to_replicate_is_refused_before_saving() {
        let (_dir, engine) = engine().await;
        let mut rule = tmate_domain::BotRule {
            id: "bot-huge".into(),
            name: "x".repeat(tmate_storage::MAX_CAUSAL_EVENT_WIRE_BYTES),
            target_server_id: "local".into(),
            ..Default::default()
        };
        let resp = engine.handle_upsert_bot_rule(rule.clone());
        assert!(
            matches!(&resp, ClientResponse::Error { code, .. } if code == "storage"),
            "{resp:?}"
        );
        assert!(engine.store.list_bot_rules().unwrap().is_empty());
        assert!(
            engine
                .store
                .list_causal_events_of_type_after("bot_rule", 0)
                .unwrap()
                .is_empty()
        );
        rule.name = "small".into();
        let resp = engine.handle_upsert_bot_rule(rule);
        assert!(matches!(resp, ClientResponse::Ok { .. }), "{resp:?}");
        assert_eq!(
            engine
                .store
                .list_causal_events_of_type_after("bot_rule", 0)
                .unwrap()
                .len(),
            1
        );
    }

    /// Restart recovery survives storage errors (listing all cards, reading a question): it
    /// keeps the card, retries, and delivers a decision made meanwhile from the latest state.
    #[tokio::test]
    async fn restart_recovery_keeps_cards_through_storage_errors_and_retries() {
        let (dir, engine, [alpha, ..]) = fault_fixture().await;
        let question = TeamMessage {
            id: "tmsg-flaky-q".into(),
            team_id: "team-f".into(),
            author: member_author(&engine, &alpha),
            body: "q".into(),
            mentions: Vec::new(),
            dispatches: Vec::new(),
            reply_to_message_id: None,
            hop_depth: 0,
            created_at_ms: 0,
            intent: Some(TeamPostIntent::Decision),
            report_recipients: Vec::new(),
            reply_to_dispatch_id: None,
            extra: Default::default(),
        };
        engine.store.upsert_team_message(&question).unwrap();
        let card_id = decision_approval_id(&question.id);
        engine
            .store
            .upsert_approval(&tmate_domain::ApprovalItem {
                id: card_id.clone(),
                server_id: engine.node_id.clone(),
                kind: tmate_domain::APPROVAL_KIND_TEAM_DECISION.into(),
                pane_id: Some(alpha.id.clone()),
                ..Default::default()
            })
            .unwrap();
        let db = sqlite(&dir);
        let good: String = db
            .query_row(
                "SELECT payload_json FROM team_messages WHERE id = ?1",
                [&question.id],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "UPDATE team_messages SET payload_json = '{' WHERE id = ?1",
            [&question.id],
        )
        .unwrap();
        // An unreadable card blocks listing all of them at first.
        db.execute(
            "INSERT INTO approvals (id, status, version, created_at, payload_json)
             VALUES ('apr-junk', 'pending', 1, '2027-01-01T00:00:00Z', '{')",
            [],
        )
        .unwrap();

        engine.recover_owned_approvals_with_backoff(Duration::from_millis(1));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let card = engine.store.get_approval(&card_id).unwrap().unwrap();
        assert_eq!(
            card.status,
            ApprovalStatus::Pending,
            "a read error never closes it"
        );
        assert!(!card.expired);
        // The user decides while recovery is still backing off (no waiter exists yet).
        assert!(matches!(
            engine.handle_resolve_approval(card_id.clone(), true, 1),
            ClientResponse::Approval(_)
        ));
        db.execute("DELETE FROM approvals WHERE id = 'apr-junk'", [])
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            engine
                .store
                .get_team_message(&decision_answer_id(&question.id))
                .unwrap()
                .is_none(),
            "the question is still unreadable"
        );
        db.execute(
            "UPDATE team_messages SET payload_json = ?1 WHERE id = ?2",
            [&good, &question.id],
        )
        .unwrap();
        // The retry reads the decided card, not its old pending snapshot: the answer lands at
        // once instead of after the 30-minute deadline.
        let answer = wait_for_answer(&engine, &question.id).await;
        assert!(answer.body.contains("APPROVED"), "{}", answer.body);
    }

    /// Review probe: the first recovery scan fails, and cards created by this process while it
    /// backs off (a chain gate and a decision, each with an active waiter) must be left to their
    /// own paths by the delayed rescan: never expired early, never given a replacement waiter.
    /// A card left over from before the restart is still recovered.
    #[tokio::test]
    async fn delayed_recovery_rescan_skips_cards_created_by_this_process() {
        let (dir, engine, [alpha, ..]) = fault_fixture().await;
        engine
            .store
            .upsert_approval(&tmate_domain::ApprovalItem {
                id: "apr-old-chain".into(),
                server_id: engine.node_id.clone(),
                kind: tmate_domain::APPROVAL_KIND_TEAM_CHAIN.into(),
                ..Default::default()
            })
            .unwrap();
        let db = sqlite(&dir);
        db.execute(
            "INSERT INTO approvals (id, status, version, created_at, payload_json)
             VALUES ('apr-junk', 'pending', 1, '2027-01-01T00:00:00Z', '{')",
            [],
        )
        .unwrap();
        engine.recover_owned_approvals_with_backoff(Duration::from_millis(1));

        let eng = Arc::clone(&engine);
        let chain = tokio::spawn(async move {
            eng.request_interactive_approval(
                "apr-new-chain".into(),
                &eng.node_id,
                tmate_domain::APPROVAL_KIND_TEAM_CHAIN,
                "chain".into(),
                None,
                Duration::from_secs(30),
            )
            .await
        });
        wait_for_card(&engine, "apr-new-chain").await;
        let resp = engine
            .handle_send_team_report(
                "team-f".into(),
                "Ship it?".into(),
                Some(member_author(&engine, &alpha)),
                ReportCorrelation::default(),
                1,
                TeamPostIntent::Decision,
                None,
            )
            .await;
        let ClientResponse::TeamMessage(q) = resp else {
            panic!("decision post failed: {resp:?}");
        };
        let decision_id = decision_approval_id(&q.id);

        db.execute("DELETE FROM approvals WHERE id = 'apr-junk'", [])
            .unwrap();
        let mut old = None;
        for _ in 0..200 {
            let card = engine.store.get_approval("apr-old-chain").unwrap().unwrap();
            if card.status != ApprovalStatus::Pending {
                old = Some(card);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let old = old.expect("the leftover chain gate is still recovered");
        assert!(old.expired);
        for id in ["apr-new-chain", decision_id.as_str()] {
            let card = engine.store.get_approval(id).unwrap().unwrap();
            assert_eq!(card.status, ApprovalStatus::Pending, "{id} expired early");
        }

        for id in [decision_id.as_str(), "apr-new-chain"] {
            let resolved = engine
                .handle_resolve_approval_routed(id.to_string(), true, 1, false)
                .await;
            assert!(
                matches!(resolved, ClientResponse::Approval(_)),
                "{resolved:?}"
            );
        }
        // The original waiters receive the decisions.
        let answer = wait_for_answer(&engine, &q.id).await;
        assert!(answer.body.contains("APPROVED"), "{}", answer.body);
        assert_eq!(chain.await.unwrap(), Ok(true));
        assert!(engine.live_approvals.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn restart_rearms_live_decisions_and_expires_overdue_ones() {
        let (_dir, engine, [alpha, ..]) = fault_fixture().await;
        let question = |id: &str| TeamMessage {
            id: id.into(),
            team_id: "team-f".into(),
            author: member_author(&engine, &alpha),
            body: "q".into(),
            mentions: Vec::new(),
            dispatches: Vec::new(),
            reply_to_message_id: None,
            hop_depth: 0,
            created_at_ms: 0,
            intent: Some(TeamPostIntent::Decision),
            report_recipients: Vec::new(),
            reply_to_dispatch_id: None,
            extra: Default::default(),
        };
        let card = |qid: &str, age: Duration| tmate_domain::ApprovalItem {
            id: decision_approval_id(qid),
            server_id: engine.node_id.clone(),
            kind: tmate_domain::APPROVAL_KIND_TEAM_DECISION.into(),
            pane_id: Some(alpha.id.clone()),
            created_at: Utc::now() - chrono::Duration::from_std(age).unwrap(),
            ..Default::default()
        };
        for (qid, age) in [
            ("tmsg-live", Duration::from_secs(60)),
            (
                "tmsg-overdue",
                TEAM_DECISION_TIMEOUT + Duration::from_secs(1),
            ),
        ] {
            engine.store.upsert_team_message(&question(qid)).unwrap();
            engine.store.upsert_approval(&card(qid, age)).unwrap();
        }
        let chain = tmate_domain::ApprovalItem {
            id: "apr-chain".into(),
            server_id: engine.node_id.clone(),
            kind: tmate_domain::APPROVAL_KIND_TEAM_CHAIN.into(),
            ..Default::default()
        };
        engine.store.upsert_approval(&chain).unwrap();
        // Decided before the restart but never answered: a user's rejection and a timeout.
        for (qid, expired) in [("tmsg-rejected", false), ("tmsg-expired", true)] {
            engine.store.upsert_team_message(&question(qid)).unwrap();
            let mut decided = card(qid, Duration::from_secs(60));
            decided.status = ApprovalStatus::Rejected;
            decided.version = 2;
            decided.expired = expired;
            engine.store.upsert_approval(&decided).unwrap();
        }
        // A pre-`expired` build stored timeouts as plain overdue rejections under random card
        // IDs that never map to a question, so recovery can't misreport one as the user's.
        let legacy = tmate_domain::ApprovalItem {
            id: "apr-0123456789ab".into(),
            status: ApprovalStatus::Rejected,
            version: 2,
            ..card("unused", TEAM_DECISION_TIMEOUT * 2)
        };
        engine.store.upsert_approval(&legacy).unwrap();

        engine.recover_owned_approvals();

        let overdue = wait_for_answer(&engine, "tmsg-overdue").await;
        assert!(overdue.body.contains("NOT ANSWERED"), "{}", overdue.body);
        assert_eq!(overdue.report_recipients, vec![alpha.id.clone()]);
        let rejected = wait_for_answer(&engine, "tmsg-rejected").await;
        assert!(rejected.body.contains("REJECTED"), "{}", rejected.body);
        let expired = wait_for_answer(&engine, "tmsg-expired").await;
        assert!(expired.body.contains("NOT ANSWERED"), "{}", expired.body);
        for _ in 0..200 {
            if engine
                .store
                .get_approval("apr-chain")
                .unwrap()
                .unwrap()
                .status
                != ApprovalStatus::Pending
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let chain = engine.store.get_approval("apr-chain").unwrap().unwrap();
        assert!(chain.status == ApprovalStatus::Rejected && chain.expired);
        // The live card got its waiter back: the user's later decision reaches the asker.
        let live = decision_approval_id("tmsg-live");
        assert_eq!(
            engine.store.get_approval(&live).unwrap().unwrap().status,
            ApprovalStatus::Pending
        );
        engine.handle_resolve_approval(live, true, 1);
        let answer = wait_for_answer(&engine, "tmsg-live").await;
        assert!(answer.body.contains("APPROVED"), "{}", answer.body);
        assert!(
            engine
                .store
                .list_team_messages("team-f", 100, None)
                .unwrap()
                .iter()
                .all(|m| !m.body.contains("0123456789ab")),
            "a legacy row is never answered"
        );
        assert_eq!(engine.store.get_approval(&legacy.id).unwrap(), Some(legacy));
    }

    #[tokio::test]
    async fn decision_answer_is_retryable_and_idempotent() {
        let (dir, engine, [alpha, ..]) = fault_fixture().await;
        let db = sqlite(&dir);
        db.execute_batch(FAIL_REPORT_ROWS).unwrap();
        let answer = Ok(true);
        assert!(
            engine
                .record_team_decision_answer(
                    "team-f",
                    "tmsg-q",
                    "tmsg-answer",
                    Some(alpha.id.clone()),
                    &answer
                )
                .is_err()
        );
        assert!(
            engine
                .store
                .get_team_message("tmsg-answer")
                .unwrap()
                .is_none()
        );
        db.execute_batch("DROP TRIGGER fail_report_rows;").unwrap();
        for _ in 0..2 {
            engine
                .record_team_decision_answer(
                    "team-f",
                    "tmsg-q",
                    "tmsg-answer",
                    Some(alpha.id.clone()),
                    &answer,
                )
                .unwrap();
        }
        let reports = engine.store.list_team_reports().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].recipient_pane_id, alpha.id);
        assert!(reports[0].body.contains("APPROVED"));
        assert_eq!(report_events(&engine).len(), 1);
    }

    #[tokio::test]
    async fn decision_answer_retries_past_long_outages_and_stops_on_shutdown() {
        let (dir, engine, [alpha, ..]) = fault_fixture().await;
        let db = sqlite(&dir);
        db.execute_batch(FAIL_REPORT_ROWS).unwrap();
        let tick = Duration::from_millis(1);
        let eng = Arc::clone(&engine);
        let pane = alpha.id.clone();
        let task = tokio::spawn(async move {
            eng.deliver_team_decision_answer_with_backoff(
                "team-f",
                "tmsg-q",
                Some(pane),
                Ok(true),
                tick,
                tick,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !task.is_finished(),
            "an answer is never dropped while storage fails"
        );
        db.execute_batch("DROP TRIGGER fail_report_rows;").unwrap();
        let attempt = task.await.unwrap().expect("delivered");
        assert!(attempt > 20, "kept retrying past the old cap: {attempt}");
        assert!(
            engine
                .store
                .get_team_message(&decision_answer_id("tmsg-q"))
                .unwrap()
                .is_some()
        );
        db.execute_batch(FAIL_REPORT_ROWS).unwrap();
        let eng = Arc::clone(&engine);
        let pane = alpha.id.clone();
        let task = tokio::spawn(async move {
            eng.deliver_team_decision_answer_with_backoff(
                "team-f",
                "tmsg-q2",
                Some(pane),
                Ok(false),
                RETRY_BASE,
                RETRY_MAX,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        engine.shutdown_tx.send_replace(true);
        let stopped = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("stops promptly on shutdown")
            .unwrap();
        assert_eq!(stopped, None);
    }

    fn peer_report(
        mid: &str,
        team: &str,
        recipient: &PaneRecord,
        node: &str,
    ) -> TeamReportDelivery {
        TeamReportDelivery {
            message_id: mid.into(),
            team_id: team.into(),
            recipient_pane_id: recipient.id.clone(),
            recipient_server_id: node.into(),
            author: TeamMessageAuthor::Member {
                server_id: "node-peer".into(),
                pane_id: "pane-peer".into(),
                label: "peer".into(),
            },
            body: mid.into(),
            created_at_ms: Utc::now().timestamp_millis(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn early_or_failed_replicated_reports_are_retried_without_blocking_others() {
        let (dir, engine, [alpha, beta, _]) = fault_fixture().await;
        let node = engine.node_id.clone();
        engine
            .store
            .upsert_pane(&pane("pane-peer", "node-peer"))
            .unwrap();
        // Batch 1 (out of order): a report for a team that has not replicated yet, followed by
        // one for a known team. The early one must not block the other.
        let early = peer_report("tmsg-early", "team-late", &alpha, &node);
        let ready = peer_report("tmsg-ready", "team-f", &beta, &node);
        let mut team = engine.store.get_team("team-f").unwrap().unwrap();
        team.members.push(TeamMember {
            server_id: "node-peer".into(),
            workspace_id: "ws-pane-peer".into(),
            pane_id: Some("pane-peer".into()),
            alias: "peer".into(),
            ..Default::default()
        });
        engine.store.upsert_team(&team).unwrap();
        for (seq, d) in [(1, &early), (2, &ready)] {
            engine
                .store
                .apply_remote_causal_event(&remote_event("node-peer", seq, d))
                .unwrap();
        }
        engine.reconcile_team_report_events();
        let ids: Vec<String> = engine
            .store
            .list_team_reports()
            .unwrap()
            .into_iter()
            .map(|d| d.message_id)
            .collect();
        assert_eq!(ids, vec!["tmsg-ready".to_string()]);
        assert!(engine.has_deferred_team_reports());

        // Batch 2: the team arrives later; the deferred report is materialized exactly once.
        let mut late = team.clone();
        late.id = "team-late".into();
        engine.store.upsert_team(&late).unwrap();
        engine.reconcile_team_report_events();
        engine.reconcile_team_report_events();
        assert_eq!(engine.store.list_team_reports().unwrap().len(), 2);
        assert!(!engine.has_deferred_team_reports());

        // A transient write failure defers the event; the backoff timer retries it without
        // another Mesh apply or any caller polling.
        let db = sqlite(&dir);
        db.execute_batch(FAIL_REPORT_ROWS).unwrap();
        let flaky = peer_report("tmsg-flaky", "team-f", &alpha, &node);
        engine
            .store
            .apply_remote_causal_event(&remote_event("node-peer", 3, &flaky))
            .unwrap();
        // A duplicate of an already materialized event is a no-op.
        engine
            .store
            .apply_remote_causal_event(&remote_event("node-peer", 4, &ready))
            .unwrap();
        engine.reconcile_team_report_events();
        assert_eq!(engine.store.list_team_reports().unwrap().len(), 2);
        assert!(engine.has_deferred_team_reports());
        db.execute_batch("DROP TRIGGER fail_report_rows;").unwrap();
        for _ in 0..40 {
            if !engine.has_deferred_team_reports() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let all = engine.store.list_team_reports().unwrap();
        assert_eq!(
            all.len(),
            3,
            "deferred report must be retried automatically"
        );
        assert_eq!(
            all.iter().filter(|d| d.message_id == "tmsg-ready").count(),
            1,
            "duplicates never create a second record"
        );
        assert_eq!(
            engine
                .take_team_reports(&alpha.id, DELIVERED_VIA_INBOX)
                .len(),
            2
        );
    }

    /// A SyncBatch refused because one origin fails still committed the other origins'
    /// events: a Team report among them is projected right away, not after some later event
    /// or a restart (its resend is deduplicated and would never project it).
    #[tokio::test]
    async fn a_report_committed_in_a_partly_refused_batch_is_projected_immediately() {
        let (dir, engine, [alpha, _, _]) = fault_fixture().await;
        let node = engine.node_id.clone();
        engine
            .store
            .upsert_pane(&pane("pane-peer", "node-peer"))
            .unwrap();
        let mut team = engine.store.get_team("team-f").unwrap().unwrap();
        team.members.push(TeamMember {
            server_id: "node-peer".into(),
            workspace_id: "ws-pane-peer".into(),
            pane_id: Some("pane-peer".into()),
            alias: "peer".into(),
            ..Default::default()
        });
        engine.store.upsert_team(&team).unwrap();

        // Another origin's todo lane fails to project on this receiver.
        sqlite(&dir)
            .execute_batch(
                "CREATE TRIGGER fail_todo BEFORE INSERT ON todos
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let source = tmate_storage::Store::open_in_memory().unwrap();
        source
            .insert_local_todo(
                "node-bad",
                &tmate_domain::TodoItem {
                    id: "todo-bad".into(),
                    title: "t".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let bad = source
            .events_missing_for(&Default::default())
            .unwrap()
            .remove(0);
        let report = remote_event(
            "node-peer",
            1,
            &peer_report("tmsg-mixed", "team-f", &alpha, &node),
        );

        let reply = engine
            .handle_mesh_frame(
                tmate_protocol::MeshFrame::SyncBatch {
                    events: vec![bad, report.clone()],
                },
                None,
            )
            .await;
        assert!(
            matches!(reply, tmate_protocol::MeshFrame::Reject { .. }),
            "{reply:?}"
        );
        assert_eq!(
            pending_for(&engine, &alpha),
            1,
            "projected without a resend"
        );

        // The healthy lane's resend is a deduplicated no-op.
        let reply = engine
            .handle_mesh_frame(
                tmate_protocol::MeshFrame::SyncBatch {
                    events: vec![report],
                },
                None,
            )
            .await;
        assert!(
            matches!(reply, tmate_protocol::MeshFrame::Heartbeat { .. }),
            "{reply:?}"
        );
        assert_eq!(engine.store.list_team_reports().unwrap().len(), 1);
        assert_eq!(pending_for(&engine, &alpha), 1);
    }

    #[tokio::test]
    async fn restart_restores_own_reports_and_prune_never_guesses() {
        let (dir, engine, [alpha, beta, _]) = fault_fixture().await;
        let ClientResponse::TeamMessage(msg) =
            post_report(&engine, member_author(&engine, &alpha), "@beta 完成").await
        else {
            panic!("report rejected")
        };
        // Simulate a record lost by an earlier build after its event was written: the
        // restart rescan includes this node's own events and restores it.
        let db = sqlite(&dir);
        db.execute("DELETE FROM meta WHERE key LIKE 'team_report:%'", [])
            .unwrap();
        engine.init_team_reports();
        let restored = engine.store.list_team_reports().unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].message_id, msg.id);
        assert!(restored[0].is_pending());

        // A pending report for a remote pane whose mirror is missing here is kept: a missing
        // mirror is not evidence of deletion.
        let remote_target = pane("pane-remote", "node-peer");
        let remote_pending = TeamReportDelivery {
            recipient_pane_id: remote_target.id.clone(),
            recipient_server_id: "node-peer".into(),
            ..peer_report("tmsg-remote", "team-f", &remote_target, "node-peer")
        };
        engine
            .store
            .merge_team_report(&remote_pending, false)
            .unwrap();

        // If panes cannot be listed, nothing is pruned as "gone".
        db.execute_batch("ALTER TABLE panes RENAME TO panes_hidden;")
            .unwrap();
        engine.init_team_reports();
        db.execute_batch("ALTER TABLE panes_hidden RENAME TO panes;")
            .unwrap();
        assert_eq!(engine.store.list_team_reports().unwrap().len(), 2);

        // A local pane that really closed (owner record gone) is pruned; the remote copy stays.
        engine.store.delete_pane(&beta.id).unwrap();
        engine.init_team_reports();
        let left: Vec<String> = engine
            .store
            .list_team_reports()
            .unwrap()
            .into_iter()
            .map(|d| d.message_id)
            .collect();
        assert_eq!(left, vec!["tmsg-remote".to_string()]);
    }

    #[tokio::test]
    async fn periodic_report_prune_drops_only_finished_or_undeliverable_reports() {
        let (_dir, engine, [alpha, _, _]) = fault_fixture().await;
        let remote = |mid: &str, team: &str, pane_id: &str| TeamReportDelivery {
            created_at_ms: 1,
            ..peer_report(mid, team, &pane(pane_id, "node-peer"), "node-peer")
        };
        let reports = [
            // Pending, live recipients: kept however old (no delivered event ever arrived).
            TeamReportDelivery {
                created_at_ms: 1,
                ..peer_report("tmsg-local-old", "team-f", &alpha, "local")
            },
            remote("tmsg-remote-old", "team-f", "pane-remote-live"),
            // Team missing here without a tombstone: not evidence of deletion.
            remote("tmsg-team-unsynced", "team-unsynced", "pane-remote-live"),
            // A deleted Team's unread reports still reach the live pane.
            remote("tmsg-team-deleted", "team-dead", "pane-remote-live"),
            // Replicated pane tombstone: can never be delivered.
            remote("tmsg-pane-deleted", "team-f", "pane-remote-dead"),
            // No mirror and a tombstone forged by another node: the recipient may be alive.
            remote("tmsg-pane-forged", "team-f", "pane-remote-forged"),
        ];
        for d in &reports {
            engine.store.merge_team_report(d, false).unwrap();
        }
        let mut delivered = remote("tmsg-delivered-old", "team-f", "pane-remote-live");
        delivered.delivered_at_ms = Some(1);
        engine.store.merge_team_report(&delivered, true).unwrap();
        for (kind, id) in [
            ("pane_deleted", "pane-remote-dead"),
            ("team_deleted", "team-dead"),
        ] {
            engine
                .store
                .append_local_causal_event("node-peer", kind, id, "{}")
                .unwrap();
        }
        engine
            .store
            .append_local_causal_event("node-impostor", "pane_deleted", "pane-remote-forged", "{}")
            .unwrap();

        let pruned = engine.prune_team_reports_now();
        assert_eq!(
            pruned,
            tmate_storage::TeamReportPrune {
                expired: 1,
                over_cap: 0,
                undeliverable: 1,
            }
        );
        let mut left: Vec<String> = engine
            .store
            .list_team_reports()
            .unwrap()
            .into_iter()
            .map(|d| d.message_id)
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "tmsg-local-old",
                "tmsg-pane-forged",
                "tmsg-remote-old",
                "tmsg-team-deleted",
                "tmsg-team-unsynced"
            ]
        );
        assert_eq!(engine.prune_team_reports_now().total(), 0);
        // The periodic maintenance pass runs the same prune.
        engine.run_low_frequency_maintenance();
        assert_eq!(engine.store.list_team_reports().unwrap().len(), 5);
    }

    fn pending_for(engine: &TmatedEngine, pane: &PaneRecord) -> usize {
        engine
            .store
            .list_team_reports()
            .unwrap()
            .iter()
            .filter(|d| d.recipient_pane_id == pane.id && d.is_pending())
            .count()
    }

    #[tokio::test]
    async fn hook_reports_are_consumed_only_on_confirmed_delivery() {
        use crate::agent_control::HookReply;
        use tmate_protocol::{AgentHookEvent, AgentHookEventKind};

        let (_dir, engine, [alpha, beta, _]) = fault_fixture().await;
        let ClientResponse::TeamMessage(_) =
            post_report(&engine, member_author(&engine, &alpha), "@beta 完成").await
        else {
            panic!("report rejected")
        };
        let turn = AgentHookEvent {
            pane_id: beta.id.clone(),
            agent_kind: "copilot".into(),
            kind: Some(AgentHookEventKind::TurnStarted),
            ..Default::default()
        };

        // A replayed hook (agent already got `{}`) and an older runner that cannot report
        // delivery never carry or consume reports.
        for reply in [HookReply::Replay, HookReply::Unconfirmed] {
            let (resp, lease) = engine.process_agent_hook_event_with(&turn, reply);
            assert!(lease.is_none(), "{reply:?}");
            assert!(
                resp.additional_context
                    .as_deref()
                    .is_none_or(|c| !c.contains("[Teammate Report]")),
                "{reply:?}"
            );
            assert_eq!(pending_for(&engine, &beta), 1, "{reply:?}");
        }

        // Injected while awaiting the runner's report: hidden from other takers, and back to
        // pending when the runner says it did not arrive (or the bridge drops).
        let (resp, lease) = engine.process_agent_hook_event_with(&turn, HookReply::AwaitDelivery);
        assert!(resp.additional_context.unwrap().contains("完成"));
        assert!(
            engine
                .take_team_reports(&beta.id, DELIVERED_VIA_INBOX)
                .is_empty()
        );
        drop(lease);
        assert_eq!(pending_for(&engine, &beta), 1);

        let (_, lease) = engine.process_agent_hook_event_with(&turn, HookReply::AwaitDelivery);
        lease.expect("reports reserved").confirm();
        assert_eq!(pending_for(&engine, &beta), 0);
    }

    #[tokio::test]
    async fn inbox_waiters_that_give_up_never_consume_reports() {
        let (_dir, engine, [alpha, beta, _]) = fault_fixture().await;
        let wait = |engine: std::sync::Arc<TmatedEngine>, pane: String| async move {
            engine
                .take_team_reports_leased(pane, Some(5_000), None)
                .await
        };

        // A waiter cancelled while waiting (caller timeout) is gone before the report arrives.
        let cancelled = tokio::spawn(wait(engine.clone(), beta.id.clone()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancelled.abort();
        let _ = cancelled.await;
        // A waiter that wakes but cannot hand the response over (client disconnected).
        let disconnected = tokio::spawn(wait(engine.clone(), beta.id.clone()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        post_report(&engine, member_author(&engine, &alpha), "@beta 第一").await;
        let (_, lease) = disconnected.await.unwrap();
        assert!(lease.is_some(), "the live waiter is woken");
        drop(lease);
        assert_eq!(pending_for(&engine, &beta), 1);

        // Concurrent waiters never receive the same report twice.
        let short = |engine: std::sync::Arc<TmatedEngine>, pane: String| async move {
            engine.take_team_reports_leased(pane, Some(300), None).await
        };
        let (a, b) = tokio::join!(
            short(engine.clone(), beta.id.clone()),
            short(engine.clone(), beta.id.clone())
        );
        assert!(a.1.is_some() ^ b.1.is_some(), "exactly one waiter gets it");
        drop((a, b));
        assert_eq!(pending_for(&engine, &beta), 1);

        let (_, lease) = engine
            .take_team_reports_leased(beta.id.clone(), None, None)
            .await;
        let delivered = lease.expect("pending report").confirm();
        assert_eq!(delivered.len(), 1);
        assert_eq!(pending_for(&engine, &beta), 0);
    }

    #[tokio::test]
    async fn bridge_teardown_releases_leases_even_while_a_long_handler_holds_the_table() {
        use crate::agent_control::{BridgeTeardown, DeliveryWaits, StreamCancel};
        let (_dir, engine, [alpha, beta, _]) = fault_fixture().await;
        post_report(&engine, member_author(&engine, &alpha), "@beta 桥断开").await;
        let (_, lease) = engine
            .take_team_reports_leased(beta.id.clone(), None, None)
            .await;
        let waits = std::sync::Arc::new(std::sync::Mutex::new(DeliveryWaits::default()));
        waits
            .lock()
            .unwrap()
            .http
            .insert(1, lease.expect("reserved"));
        let stream = std::sync::Arc::new(StreamCancel::default());
        let teardown = BridgeTeardown {
            waits: Some(waits.clone()),
            inflight: std::sync::Mutex::new([(9, stream.clone())].into()),
        };
        // Another long-running handler still owns a clone of the shared table.
        let long_handler = waits.clone();
        let reservable = || {
            engine
                .reserve_team_reports(&beta.id, DELIVERED_VIA_INBOX)
                .is_some()
        };
        assert!(!reservable(), "hidden while awaiting the delivery report");
        drop(teardown);
        assert!(
            stream.is_cancelled(),
            "in-flight inbox waits stop with the bridge"
        );
        assert!(reservable(), "lease returned at once");
        assert_eq!(pending_for(&engine, &beta), 1, "still unread");
        assert!(long_handler.lock().unwrap().http.is_empty());
    }

    #[tokio::test]
    async fn long_offline_or_skewed_reports_still_deliver_once() {
        let (_dir, engine, [alpha, beta, gamma]) = fault_fixture().await;
        let node = engine.node_id.clone();
        engine
            .store
            .upsert_pane(&pane("pane-peer", "node-peer"))
            .unwrap();
        let mut team = engine.store.get_team("team-f").unwrap().unwrap();
        team.members.push(TeamMember {
            server_id: "node-peer".into(),
            workspace_id: "ws-pane-peer".into(),
            pane_id: Some("pane-peer".into()),
            alias: "peer".into(),
            ..Default::default()
        });
        engine.store.upsert_team(&team).unwrap();
        let day = 24 * 60 * 60 * 1000;
        // Recipient owner was offline for 9 days; the peer's clock also runs a day ahead.
        let mut old = peer_report("tmsg-old", "team-f", &alpha, &node);
        old.created_at_ms -= 9 * day;
        let mut ahead = peer_report("tmsg-ahead", "team-f", &gamma, &node);
        ahead.created_at_ms += day;
        for (seq, d) in [(1, &old), (2, &ahead)] {
            engine
                .store
                .apply_remote_causal_event(&remote_event("node-peer", seq, d))
                .unwrap();
        }
        engine.reconcile_team_report_events();
        assert_eq!(
            pending_for(&engine, &alpha),
            1,
            "first delivery after >7 days"
        );
        assert_eq!(
            pending_for(&engine, &gamma),
            1,
            "skewed clock still accepted"
        );

        assert_eq!(
            engine
                .take_team_reports(&alpha.id, DELIVERED_VIA_INBOX)
                .len(),
            1
        );
        // Restart: retention prune may drop the old delivered row, but the rescan applies the
        // delivered event first, so the pending event never resurrects it.
        engine.init_team_reports();
        engine.init_team_reports();
        assert_eq!(pending_for(&engine, &alpha), 0);
        assert!(
            engine
                .take_team_reports(&alpha.id, DELIVERED_VIA_INBOX)
                .is_empty()
        );
        assert_eq!(pending_for(&engine, &beta), 0);
    }

    fn tombstone(origin: &str, seq: u64, entity_type: &str, id: &str) -> CausalEvent {
        CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: seq,
            hlc: HlcTimestamp {
                wall_ms: Utc::now().timestamp_millis(),
                logical: 0,
                node_id: origin.into(),
            },
            entity_type: entity_type.into(),
            entity_id: id.into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        }
    }

    fn parked_events(engine: &TmatedEngine) -> usize {
        let state = engine.team_reports.reconcile.lock().unwrap();
        state.parked.values().map(|p| p.events.len()).sum()
    }

    #[tokio::test]
    async fn history_of_deleted_teams_and_removed_members_never_requeues() {
        let (_dir, engine, [alpha, beta, gamma]) = fault_fixture().await;
        let node = engine.node_id.clone();
        engine
            .store
            .upsert_pane(&pane("pane-peer", "node-peer"))
            .unwrap();
        let mut team = engine.store.get_team("team-f").unwrap().unwrap();
        team.members.push(TeamMember {
            server_id: "node-peer".into(),
            workspace_id: "ws-pane-peer".into(),
            pane_id: Some("pane-peer".into()),
            alias: "peer".into(),
            ..Default::default()
        });
        team.updated_at_ms = 1;
        engine.store.upsert_team(&team).unwrap();
        let mut other = team.clone();
        other.id = "team-g".into();
        engine.store.upsert_team(&other).unwrap();

        // Materialized history: one delivered, one still pending, both in team-f.
        let done = peer_report("tmsg-done", "team-f", &alpha, &node);
        let unread = peer_report("tmsg-unread", "team-f", &beta, &node);
        for (seq, d) in [(1, &done), (2, &unread)] {
            engine
                .store
                .apply_remote_causal_event(&remote_event("node-peer", seq, d))
                .unwrap();
        }
        engine.reconcile_team_report_events();
        assert_eq!(
            engine
                .take_team_reports(&alpha.id, DELIVERED_VIA_INBOX)
                .len(),
            1
        );

        // team-f is deleted; team-g drops gamma. Events that were never materialized arrive
        // only now (a member that was offline the whole time).
        engine
            .store
            .apply_remote_causal_event(&tombstone("node-peer", 3, "team_deleted", "team-f"))
            .unwrap();
        engine.store.delete_team("team-f").unwrap();
        let mut shrunk = other.clone();
        shrunk.members.retain(|m| m.alias != "gamma");
        shrunk.updated_at_ms = 2;
        engine.store.upsert_team(&shrunk).unwrap();
        let orphan = peer_report("tmsg-orphan", "team-f", &gamma, &node);
        let removed = peer_report("tmsg-removed", "team-g", &gamma, &node);
        for (seq, d) in [(4, &orphan), (5, &removed)] {
            engine
                .store
                .apply_remote_causal_event(&remote_event("node-peer", seq, d))
                .unwrap();
        }

        for _ in 0..3 {
            engine.init_team_reports();
            engine.reconcile_team_report_events();
            assert!(
                !engine.has_deferred_team_reports(),
                "history must not wait or be retried every cycle"
            );
            assert_eq!(parked_events(&engine), 1, "only the removed member waits");
            assert!(!engine.team_reports.reconcile.lock().unwrap().rescan);
        }
        assert_eq!(pending_for(&engine, &alpha), 0, "delivered stays delivered");
        assert_eq!(
            pending_for(&engine, &beta),
            1,
            "materialized unread survives"
        );
        assert_eq!(pending_for(&engine, &gamma), 0);

        // Re-adding the member changes the team record: the parked event is retried once.
        let mut readded = other.clone();
        readded.updated_at_ms = 3;
        engine.store.upsert_team(&readded).unwrap();
        assert!(engine.has_deferred_team_reports());
        engine.reconcile_team_report_events();
        assert_eq!(parked_events(&engine), 0);
        assert!(!engine.has_deferred_team_reports());
        assert_eq!(
            pending_for(&engine, &gamma),
            1,
            "late membership still delivers"
        );
    }

    #[tokio::test]
    async fn only_the_recipient_owner_tombstone_rejects_a_report_without_mirror() {
        let (_dir, engine, _) = fault_fixture().await;
        let far = pane("pane-far", "node-far");
        let mut team = engine.store.get_team("team-f").unwrap().unwrap();
        team.members.push(TeamMember {
            server_id: "node-far".into(),
            workspace_id: far.workspace_id.clone(),
            pane_id: Some(far.id.clone()),
            alias: "far".into(),
            ..Default::default()
        });
        engine.store.upsert_team(&team).unwrap();
        let report = peer_report("tmsg-far", "team-f", &far, "node-far");
        engine
            .store
            .apply_remote_causal_event(&remote_event("node-peer", 1, &report))
            .unwrap();
        // Another node's tombstones for the recipient pane and its workspace prove nothing:
        // the report waits for the mirror instead of being dropped.
        for (seq, kind, id) in [
            (1, "pane_deleted", far.id.as_str()),
            (2, "workspace_deleted", far.workspace_id.as_str()),
        ] {
            engine
                .store
                .apply_remote_causal_event(&tombstone("node-impostor", seq, kind, id))
                .unwrap();
        }
        engine.init_team_reports();
        assert!(engine.has_deferred_team_reports());

        for (kind, id) in [
            ("pane_deleted", far.id.as_str()),
            ("workspace_deleted", far.workspace_id.as_str()),
        ] {
            let (_dir2, probe, _) = fault_fixture().await;
            probe.store.upsert_team(&team).unwrap();
            probe
                .store
                .apply_remote_causal_event(&remote_event("node-peer", 1, &report))
                .unwrap();
            probe
                .store
                .apply_remote_causal_event(&tombstone("node-far", 1, kind, id))
                .unwrap();
            probe.init_team_reports();
            assert!(
                !probe.has_deferred_team_reports(),
                "{kind} by the owner rejects"
            );
        }
    }

    #[tokio::test]
    async fn expired_delivered_history_is_not_recreated_or_revived_by_rescans() {
        let (_dir, engine, [alpha, _, _]) = fault_fixture().await;
        let node = engine.node_id.clone();
        let day = 24 * 60 * 60 * 1000;
        let mut pending = peer_report("tmsg-ancient", "team-f", &alpha, &node);
        pending.author = TeamMessageAuthor::User;
        pending.created_at_ms -= 30 * day;
        let mut delivered = pending.clone();
        delivered.delivered_at_ms = Some(pending.created_at_ms + day);
        delivered.delivered_via = Some(DELIVERED_VIA_INBOX.into());
        engine
            .store
            .apply_remote_causal_event(&remote_event("node-peer", 1, &pending))
            .unwrap();
        engine
            .store
            .apply_remote_causal_event(&remote_event(&node, 2, &delivered))
            .unwrap();
        engine.init_team_reports();
        engine.init_team_reports();
        assert!(engine.store.list_team_reports().unwrap().is_empty());
        // A full rescan alone (no prune afterwards) must not write the history back either.
        engine.team_reports.reconcile.lock().unwrap().rescan = true;
        engine.reconcile_team_report_events();
        assert!(engine.store.list_team_reports().unwrap().is_empty());
        assert_eq!(pending_for(&engine, &alpha), 0);
        assert!(!engine.has_deferred_team_reports());
    }

    #[tokio::test]
    async fn mesh_pulls_coalesce_and_timeouts_never_cancel_them() {
        let (_dir, engine) = engine().await;
        {
            // Pretend a pull is in flight.
            let mut st = engine.team_reports.mesh_pull.lock().unwrap();
            st.running = true;
            st.started = 1;
        }
        let targets: Vec<_> = (0..5).map(|_| engine.request_mesh_pull()).collect();
        assert!(targets.iter().all(|t| *t == Some(2)), "{targets:?}");
        // Waiting times out without touching the in-flight pull or the queued rerun.
        engine
            .await_fresh_mesh_pull(Duration::from_millis(30))
            .await;
        let st = engine.team_reports.mesh_pull.lock().unwrap();
        assert!(st.running && st.rerun);
        assert_eq!((st.started, st.completed), (1, 0));
    }
}
