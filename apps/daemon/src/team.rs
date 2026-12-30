//! Daemon-managed Teams, Team Chat `@mention` resolution, per-pane FIFO dispatch queue,
//! bracketed-paste PTY injection (local & Mesh-relayed), and ANSI-stripped output capture.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use tmate_domain::{
    DispatchStatus, MentionTarget, PaneId, PaneRecord, PaneStatus, Team, TeamDispatch, TeamId,
    TeamKind, TeamMember, TeamMessage, TeamMessageAuthor, WorkspaceId, new_id,
};
use tmate_protocol::ClientResponse;
use tokio::sync::watch;

use crate::{TmatedEngine, err_resp};

/// Maximum agent-to-agent `@mention` hop depth before fan-out is halted to prevent loops.
pub const MAX_TEAM_HOP_DEPTH: u32 = 3;

const MAX_EXCERPT_LINES: usize = 40;
const MAX_EXCERPT_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub(crate) struct PendingDispatch {
    pub dispatch: TeamDispatch,
    pub prompt_body: String,
}

#[derive(Default)]
pub(crate) struct TeamDispatchRuntime {
    /// Currently running dispatch per `pane_id` -> `(dispatch_id, cancel_tx)`.
    active: BTreeMap<String, (String, watch::Sender<bool>)>,
    /// FIFO queue of waiting dispatches per `pane_id`.
    queues: BTreeMap<String, VecDeque<PendingDispatch>>,
}

impl TmatedEngine {
    /// Resolve any server reference (`"local"`, canonical `server_slug`, local SSH alias,
    /// or `node_id`), validate uniqueness and `[a-z0-9._-]` rules, update its single
    /// canonical `server_slug`, and replicate across the entire Mesh.
    pub(crate) fn handle_rename_server(
        &self,
        server_id: String,
        display_name: String,
    ) -> ClientResponse {
        let valid = match tmate_domain::validate_server_name(&display_name) {
            Ok(name) => name,
            Err(e) => {
                return ClientResponse::Error {
                    code: "invalid_server_name".into(),
                    message: e.to_string(),
                };
            }
        };
        let Some(mut srv) = self.resolve_server(&server_id) else {
            let shown = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "server_not_found".into(),
                message: format!("Server '{shown}' not found"),
            };
        };

        // Check uniqueness against every other known server across the Mesh.
        let all_servers = self.store.list_servers().unwrap_or_default();
        let conflict = all_servers.iter().any(|other| {
            if other.id == srv.id {
                return false;
            }
            if let (Some(a), Some(b)) = (other.node_id.as_deref(), srv.node_id.as_deref())
                && a == b
            {
                return false;
            }
            other.server_slug.as_deref() == Some(valid.as_str())
                || (other.id != "local" && !other.id.starts_with("node-") && other.id == valid)
        });
        if conflict {
            return ClientResponse::Error {
                code: "server_name_taken".into(),
                message: format!("Server name '{valid}' is already in use by another server"),
            };
        }

        let old_name = self.display_server_slug(&srv.id);
        let now_ms = Utc::now()
            .timestamp_millis()
            .max(srv.name_updated_at_ms + 1);
        srv.server_slug = Some(valid.clone());
        srv.display_name = valid.clone();
        srv.server_slug_claimed = true;
        srv.name_updated_at_ms = now_ms;
        if let Err(e) = self.store.upsert_server(&srv) {
            return err_resp("rename_server", e);
        }
        if srv.id == "local" {
            self.mesh.set_local_server_slug(valid.clone(), true);
        }
        let is_self = srv.id == "local" || srv.node_id.as_deref() == Some(self.node_id.as_str());
        let wire_srv = tmate_mesh_sync::sanitize_server_for_wire(srv.clone(), is_self);
        if let Ok(json) = serde_json::to_string(&wire_srv) {
            let _ =
                self.store
                    .append_local_causal_event(&self.node_id, "server", &wire_srv.id, &json);
        }
        let mesh = self.mesh.clone();
        tokio::spawn(async move {
            let _ = mesh.sync_all_peers_force().await;
        });
        self.record_audit(
            "client",
            "server.rename",
            &srv.id,
            &format!("renamed '{old_name}' -> '{valid}'"),
        );
        self.emit_event(
            "server.updated",
            &srv.id,
            format!("Renamed server {old_name} to {valid}"),
            serde_json::json!({ "server_id": srv.id, "server_slug": valid, "display_name": valid }),
        );
        ClientResponse::Server(Box::new(srv))
    }

    pub(crate) fn handle_list_teams(&self) -> ClientResponse {
        match self.store.list_teams() {
            Ok(mut teams) => {
                // Lazily prune members whose bound pane is already confirmed closed/exited
                // (e.g. synced from a remote peer). Never prune missing or UnknownOffline panes.
                for team in &mut teams {
                    let before = team.members.len();
                    team.members.retain(|m| {
                        let Some(sid) = m.pane_id.as_deref().filter(|s| !s.is_empty()) else {
                            return true;
                        };
                        match self.store.get_pane(sid).ok().flatten() {
                            Some(sess) => {
                                !matches!(sess.status, PaneStatus::Completed | PaneStatus::Failed)
                            }
                            None => true,
                        }
                    });
                    if team.members.len() != before {
                        if team.members.is_empty() {
                            team.kind = None;
                        }
                        team.updated_at_ms = Utc::now().timestamp_millis();
                        let _ = self.store.upsert_team(team);
                        self.replicate_team(team, "team.updated");
                    }
                }
                ClientResponse::Teams(teams)
            }
            Err(e) => err_resp("list_teams", e),
        }
    }

    pub(crate) fn handle_create_team(
        &self,
        name: String,
        description: String,
        members: Vec<TeamMember>,
    ) -> ClientResponse {
        let name = name.trim().to_string();
        if name.is_empty() {
            return ClientResponse::Error {
                code: "invalid_team_name".into(),
                message: "Team name cannot be empty".into(),
            };
        }
        let now = Utc::now().timestamp_millis();
        let mut normalized_members: Vec<TeamMember> = Vec::with_capacity(members.len());
        let mut locked_kind: Option<TeamKind> = None;
        for mut m in members {
            if m.id.trim().is_empty() {
                m.id = new_id("tm");
            }
            if let Some(pane_kind) = self.resolve_member_pane_kind(&mut m) {
                match locked_kind {
                    None => locked_kind = Some(pane_kind),
                    Some(k) if k != pane_kind => {
                        return ClientResponse::Error {
                            code: "team_kind_mismatch".into(),
                            message: format!(
                                "Cannot mix Agent panes and Shell panes in the same team (team is locked to {:?})",
                                k
                            ),
                        };
                    }
                    _ => {}
                }
            }
            m.server_id = self.resolve_member_server_id(&m.workspace_id, &m.server_id);
            let _ = self.detach_member_from_other_teams(&m.workspace_id, m.pane_id.as_deref(), "");
            let dup = normalized_members.iter().any(|x| {
                if let (Some(a), Some(b)) = (x.pane_id.as_deref(), m.pane_id.as_deref()) {
                    a == b
                } else {
                    x.pane_id.is_none() && m.pane_id.is_none() && x.workspace_id == m.workspace_id
                }
            });
            if !dup {
                normalized_members.push(m);
            }
        }
        let team = Team {
            id: new_id("team"),
            name,
            description: description.trim().to_string(),
            kind: locked_kind,
            members: normalized_members,
            handoff_generation: 0,
            active_group_id: None,
            require_chain_approval: false,
            created_at_ms: now,
            updated_at_ms: now,
        };
        if let Err(e) = self.store.upsert_team(&team) {
            return err_resp("create_team", e);
        }
        self.replicate_team(&team, "team.updated");
        ClientResponse::Team(Box::new(team))
    }

    pub(crate) fn handle_update_team(
        &self,
        team_id: TeamId,
        name: Option<String>,
        description: Option<String>,
        handoff_generation: Option<u64>,
        active_group_id: Option<String>,
        require_chain_approval: Option<bool>,
    ) -> ClientResponse {
        let Some(mut team) = self.store.get_team(&team_id).ok().flatten() else {
            return ClientResponse::Error {
                code: "team_not_found".into(),
                message: format!("Team '{team_id}' not found"),
            };
        };
        if let Some(n) = name {
            let trimmed = n.trim();
            if !trimmed.is_empty() {
                team.name = trimmed.to_string();
            }
        }
        if let Some(d) = description {
            team.description = d.trim().to_string();
        }
        if let Some(generation) = handoff_generation {
            team.handoff_generation = generation;
        }
        if let Some(active) = active_group_id {
            team.active_group_id = if active.trim().is_empty() {
                None
            } else {
                Some(active)
            };
        }
        if let Some(req_approval) = require_chain_approval {
            team.require_chain_approval = req_approval;
        }
        team.updated_at_ms = Utc::now().timestamp_millis();
        if let Err(e) = self.store.upsert_team(&team) {
            return err_resp("update_team", e);
        }
        self.replicate_team(&team, "team.updated");
        ClientResponse::Team(Box::new(team))
    }

    pub(crate) fn handle_delete_team(&self, team_id: TeamId) -> ClientResponse {
        match self.store.delete_team(&team_id) {
            Ok(_) => {
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "team_deleted",
                    &team_id,
                    "{}",
                );
                self.emit_event(
                    "team.deleted",
                    &team_id,
                    format!("Deleted team {team_id}"),
                    serde_json::json!({ "team_id": team_id }),
                );
                ClientResponse::Ok {
                    message: format!("Deleted team {team_id}"),
                }
            }
            Err(e) => err_resp("delete_team", e),
        }
    }

    pub(crate) fn handle_add_team_member(
        &self,
        team_id: TeamId,
        mut member: TeamMember,
    ) -> ClientResponse {
        let Some(mut team) = self.store.get_team(&team_id).ok().flatten() else {
            return ClientResponse::Error {
                code: "team_not_found".into(),
                message: format!("Team '{team_id}' not found"),
            };
        };
        if member.id.trim().is_empty() {
            member.id = new_id("tm");
        }
        if let Some(pane_kind) = self.resolve_member_pane_kind(&mut member) {
            match team.kind {
                None => team.kind = Some(pane_kind),
                Some(k) if k != pane_kind => {
                    return ClientResponse::Error {
                        code: "team_kind_mismatch".into(),
                        message: format!("Cannot add a {:?} pane to a {:?} team", pane_kind, k),
                    };
                }
                _ => {}
            }
        }
        member.server_id = self.resolve_member_server_id(&member.workspace_id, &member.server_id);
        let _ = self.detach_member_from_other_teams(
            &member.workspace_id,
            member.pane_id.as_deref(),
            &team_id,
        );

        let existing = if let Some(sid) = member.pane_id.as_deref().filter(|s| !s.is_empty()) {
            team.members
                .iter_mut()
                .find(|m| m.pane_id.as_deref() == Some(sid))
        } else {
            team.members
                .iter_mut()
                .find(|m| m.pane_id.is_none() && m.workspace_id == member.workspace_id)
        };
        if let Some(existing) = existing {
            if !member.alias.trim().is_empty() {
                existing.alias = member.alias;
            }
            if !member.role_label.trim().is_empty() {
                existing.role_label = member.role_label;
            }
            existing.server_id = member.server_id;
            existing.workspace_id = member.workspace_id;
        } else {
            team.members.push(member);
        }
        team.updated_at_ms = Utc::now().timestamp_millis();
        if let Err(e) = self.store.upsert_team(&team) {
            return err_resp("add_team_member", e);
        }
        self.replicate_team(&team, "team.updated");
        ClientResponse::Team(Box::new(team))
    }

    pub(crate) fn handle_remove_team_member(
        &self,
        team_id: TeamId,
        workspace_id: WorkspaceId,
        pane_id: Option<PaneId>,
    ) -> ClientResponse {
        let Some(mut team) = self.store.get_team(&team_id).ok().flatten() else {
            return ClientResponse::Error {
                code: "team_not_found".into(),
                message: format!("Team '{team_id}' not found"),
            };
        };
        if let Some(sid) = pane_id.as_deref().filter(|s| !s.is_empty()) {
            team.members.retain(|m| m.pane_id.as_deref() != Some(sid));
        } else {
            team.members.retain(|m| m.workspace_id != workspace_id);
        }
        if team.members.is_empty() {
            team.kind = None;
        }
        if team.active_group_id.as_deref() == Some(workspace_id.as_str())
            && !team.members.iter().any(|m| m.workspace_id == workspace_id)
        {
            team.active_group_id = team.members.first().map(|m| m.workspace_id.clone());
        }
        team.updated_at_ms = Utc::now().timestamp_millis();
        if let Err(e) = self.store.upsert_team(&team) {
            return err_resp("remove_team_member", e);
        }
        self.replicate_team(&team, "team.updated");
        ClientResponse::Team(Box::new(team))
    }

    pub(crate) fn handle_list_team_messages(
        &self,
        team_id: TeamId,
        limit: Option<usize>,
        before_ms: Option<i64>,
    ) -> ClientResponse {
        match self
            .store
            .list_team_messages(&team_id, limit.unwrap_or(100), before_ms)
        {
            Ok(msgs) => ClientResponse::TeamMessages(msgs),
            Err(e) => err_resp("list_team_messages", e),
        }
    }

    pub(crate) async fn handle_send_team_message(
        &self,
        team_id: TeamId,
        body: String,
        explicit_mentions: Vec<MentionTarget>,
        author: Option<TeamMessageAuthor>,
        reply_to_message_id: Option<String>,
        hop_depth: u32,
    ) -> ClientResponse {
        let Some(team) = self.store.get_team(&team_id).ok().flatten() else {
            return ClientResponse::Error {
                code: "team_not_found".into(),
                message: format!("Team '{team_id}' not found"),
            };
        };
        let body_trimmed = body.trim().to_string();
        if body_trimmed.is_empty() {
            return ClientResponse::Error {
                code: "empty_message".into(),
                message: "Team message body cannot be empty".into(),
            };
        }

        let now = Utc::now().timestamp_millis();
        let msg_id = new_id("tmsg");
        let mut msg_author = author.unwrap_or(TeamMessageAuthor::User);
        if let TeamMessageAuthor::Member {
            ref mut server_id, ..
        } = msg_author
            && (server_id.is_empty() || server_id == "local")
        {
            *server_id = self.node_id.clone();
        }
        let sender_pane_id: Option<&str> = match &msg_author {
            TeamMessageAuthor::Member { pane_id, .. } if !pane_id.is_empty() => {
                Some(pane_id.as_str())
            }
            _ => None,
        };
        let sessions = self.store.list_panes().unwrap_or_default();
        let workspaces = self.store.list_workspaces().unwrap_or_default();

        // Parse `@mentions` from body if caller did not pass structured mentions.
        let mentions = if explicit_mentions.is_empty() {
            parse_mentions_from_body(&body_trimmed, &team, &sessions, &workspaces)
        } else {
            explicit_mentions
        };

        // Guard against infinite agent-to-agent mention loops.
        let hop_guard_blocked = matches!(msg_author, TeamMessageAuthor::Member { .. })
            && hop_depth >= MAX_TEAM_HOP_DEPTH;

        let resolved_targets = if !hop_guard_blocked {
            let isolated = self.load_isolated_server_ids();
            resolve_mention_targets(&mentions, &team, &sessions)
                .into_iter()
                // Never self-dispatch a Member post back into the sender's own pane,
                // and never dispatch to incompatible peers or runners.
                .filter(|(_, sess)| {
                    sender_pane_id != Some(sess.id.as_str())
                        && !self.is_pane_isolated_in(&isolated, sess)
                })
                .collect()
        } else {
            if !mentions.is_empty() {
                self.emit_event(
                    "team.hop_guard_blocked",
                    &msg_id,
                    format!(
                        "Blocked agent-to-agent dispatch at hop {hop_depth}/{MAX_TEAM_HOP_DEPTH}"
                    ),
                    serde_json::json!({
                        "team_id": team_id,
                        "message_id": msg_id,
                        "hop_depth": hop_depth,
                        "max_hops": MAX_TEAM_HOP_DEPTH,
                    }),
                );
            }
            Vec::new()
        };

        let mut dispatches = Vec::with_capacity(resolved_targets.len());
        let mut to_enqueue = Vec::with_capacity(resolved_targets.len());
        let clean_prompt = strip_leading_mentions(&body_trimmed);
        let prompt_to_send = if clean_prompt.is_empty() {
            body_trimmed.clone()
        } else {
            clean_prompt
        };

        for (target, sess) in resolved_targets {
            let canonical_server_id = canonicalize_server_id(&sess.server_id, &self.node_id);
            let dispatch = TeamDispatch {
                id: new_id("tdsp"),
                message_id: msg_id.clone(),
                target,
                resolved_pane_id: sess.id.clone(),
                resolved_server_id: canonical_server_id,
                status: DispatchStatus::Queued,
                output_excerpt: String::new(),
                started_at_ms: now,
                finished_at_ms: None,
            };
            to_enqueue.push(PendingDispatch {
                dispatch: dispatch.clone(),
                prompt_body: prompt_to_send.clone(),
            });
            dispatches.push(dispatch);
        }

        let msg = TeamMessage {
            id: msg_id,
            team_id: team_id.clone(),
            author: msg_author,
            body: body_trimmed,
            mentions,
            dispatches,
            reply_to_message_id,
            hop_depth,
            created_at_ms: now,
        };

        if let Err(e) = self.store.upsert_team_message(&msg) {
            return err_resp("send_team_message", e);
        }
        self.replicate_team_message(&msg);

        // Optional strict chain approval policy: gate multi-hop agent-to-agent dispatches
        // (`hop_depth > 0`) behind the Needs You interactive approval queue.
        let needs_chain_approval = team.require_chain_approval
            && matches!(msg.author, TeamMessageAuthor::Member { .. })
            && hop_depth > 0
            && !to_enqueue.is_empty();

        if needs_chain_approval && let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade())
        {
            let team_name = team.name.clone();
            let tid = team_id.clone();
            let mid = msg.id.clone();
            let target_count = to_enqueue.len();
            let summary = format!(
                "Team '{}' cross-hop agent dispatch (hop {}/{}, {} target{}): {}",
                team_name,
                hop_depth,
                MAX_TEAM_HOP_DEPTH,
                target_count,
                if target_count == 1 { "" } else { "s" },
                prompt_to_send.chars().take(120).collect::<String>(),
            );
            self.emit_event(
                "team.chain_approval_requested",
                &mid,
                summary.clone(),
                serde_json::json!({
                    "team_id": tid,
                    "message_id": mid,
                    "hop_depth": hop_depth,
                    "targets": target_count,
                }),
            );
            tokio::spawn(async move {
                let decision = engine
                    .request_interactive_approval(
                        &engine.node_id,
                        "team_chain",
                        summary,
                        Duration::from_secs(300),
                    )
                    .await;
                match decision {
                    Ok(true) => {
                        for pending in to_enqueue {
                            engine.enqueue_team_dispatch(pending);
                        }
                    }
                    other => {
                        let reason = match other {
                            Ok(false) => "Cross-hop chain dispatch rejected by user".to_string(),
                            Err(e) => format!("Cross-hop chain approval failed: {e}"),
                            Ok(true) => unreachable!(),
                        };
                        let finished = Utc::now().timestamp_millis();
                        for pending in to_enqueue {
                            if let Ok(Some((team_id, dispatch))) =
                                engine.store.update_team_dispatch(
                                    &pending.dispatch.id,
                                    DispatchStatus::Cancelled,
                                    Some(reason.clone()),
                                    Some(finished),
                                )
                            {
                                engine.emit_event(
                                    "team.dispatch_updated",
                                    &dispatch.id,
                                    reason.clone(),
                                    serde_json::json!({
                                        "team_id": team_id,
                                        "dispatch": dispatch,
                                    }),
                                );
                            }
                        }
                        if let Ok(Some(updated_msg)) = engine.store.get_team_message(&mid) {
                            engine.replicate_team_message(&updated_msg);
                        }
                    }
                }
            });
        } else {
            // Enqueue each resolved dispatch into its per-pane FIFO queue.
            for pending in to_enqueue {
                self.enqueue_team_dispatch(pending);
            }
        }

        ClientResponse::TeamMessage(Box::new(msg))
    }

    pub(crate) async fn handle_cancel_team_dispatch(
        &self,
        dispatch_id: String,
        interrupt_and_send: bool,
    ) -> ClientResponse {
        let mut cancelled_session: Option<String> = None;
        let mut removed_from_queue = false;
        let mut promoted_queued: Option<TeamDispatch> = None;
        let mut interrupted_active_id: Option<String> = None;

        {
            let mut rt = self
                .team_dispatch_runtime
                .lock()
                .expect("team dispatch mutex poisoned");
            // 1. Check queued dispatches first.
            let mut matched_sess_id: Option<String> = None;
            for (sess_id, q) in &mut rt.queues {
                if let Some(pos) = q.iter().position(|p| p.dispatch.id == dispatch_id) {
                    if !interrupt_and_send {
                        q.remove(pos);
                        removed_from_queue = true;
                    } else {
                        if let Some(item) = q.remove(pos) {
                            promoted_queued = Some(item.dispatch.clone());
                            q.push_front(item);
                        }
                        matched_sess_id = Some(sess_id.clone());
                    }
                    break;
                }
            }
            if let Some(sess_id) = matched_sess_id
                && let Some((active_id, cancel_tx)) = rt.active.get(&sess_id)
            {
                interrupted_active_id = Some(active_id.clone());
                let _ = cancel_tx.send(true);
                cancelled_session = Some(sess_id);
            }
            // 2. Check active running dispatches.
            if !removed_from_queue && promoted_queued.is_none() && cancelled_session.is_none() {
                for (sess_id, (active_id, cancel_tx)) in &rt.active {
                    if active_id == &dispatch_id {
                        let _ = cancel_tx.send(true);
                        cancelled_session = Some(sess_id.clone());
                        break;
                    }
                }
            }
        }

        if interrupt_and_send && let Some(sid) = cancelled_session {
            // Send Ctrl+C to interrupt current command on the pane.
            let _ = self.handle_write_terminal(sid, vec![0x03], false).await;
        }

        let now = Utc::now().timestamp_millis();
        // If `interrupt_and_send` promoted a queued dispatch, cancel the interrupted active
        // dispatch (if any) and leave the promoted queued dispatch untouched so it runs next.
        if let Some(promoted) = promoted_queued {
            if let Some(active_id) = interrupted_active_id
                && let Ok(Some((team_id, cancelled))) = self.store.update_team_dispatch(
                    &active_id,
                    DispatchStatus::Cancelled,
                    None,
                    Some(now),
                )
            {
                self.emit_event(
                    "team.dispatch_updated",
                    &cancelled.id,
                    format!("Interrupted dispatch {}", cancelled.id),
                    serde_json::json!({ "team_id": team_id, "dispatch": cancelled }),
                );
                if let Ok(Some(msg)) = self.store.get_team_message(&cancelled.message_id) {
                    self.replicate_team_message(&msg);
                }
            }
            return ClientResponse::TeamDispatch(Box::new(promoted));
        }

        match self.store.update_team_dispatch(
            &dispatch_id,
            DispatchStatus::Cancelled,
            None,
            Some(now),
        ) {
            Ok(Some((team_id, dispatch))) => {
                self.emit_event(
                    "team.dispatch_updated",
                    &dispatch.id,
                    format!("Cancelled dispatch {}", dispatch.id),
                    serde_json::json!({ "team_id": team_id, "dispatch": dispatch }),
                );
                if let Ok(Some(msg)) = self.store.get_team_message(&dispatch.message_id) {
                    self.replicate_team_message(&msg);
                }
                ClientResponse::TeamDispatch(Box::new(dispatch))
            }
            Ok(None) => ClientResponse::Error {
                code: "dispatch_not_found".into(),
                message: format!("Dispatch '{dispatch_id}' not found"),
            },
            Err(e) => err_resp("cancel_team_dispatch", e),
        }
    }

    fn resolve_member_server_id(&self, workspace_id: &str, requested_server_id: &str) -> String {
        let raw = if requested_server_id.trim().is_empty() || requested_server_id == "local" {
            self.store
                .list_workspaces()
                .ok()
                .and_then(|ws| {
                    ws.into_iter()
                        .find(|w| w.id == workspace_id)
                        .map(|w| w.primary_server_id)
                })
                .unwrap_or_else(|| requested_server_id.to_string())
        } else {
            requested_server_id.to_string()
        };
        canonicalize_server_id(&raw, &self.node_id)
    }

    /// Resolve the pane's `TeamKind` (and fill in `workspace_id`/`server_id` when a
    /// `pane_id` is supplied). Falls back to inspecting a live session in `workspace_id`
    /// for legacy workspace-level adds.
    fn resolve_member_pane_kind(&self, member: &mut TeamMember) -> Option<TeamKind> {
        if let Some(sid) = member.pane_id.as_deref().filter(|s| !s.is_empty())
            && let Ok(Some(sess)) = self.store.get_pane(sid)
        {
            if member.workspace_id.trim().is_empty() {
                member.workspace_id = sess.workspace_key().to_string();
            }
            if member.server_id.trim().is_empty() {
                member.server_id = sess.server_id.clone();
            }
            return Some(sess.team_kind());
        }
        if !member.workspace_id.trim().is_empty()
            && let Ok(sessions) = self.store.list_panes()
            && let Some(sess) = sessions
                .iter()
                .filter(|s| is_live_pane(s) && s.workspace_key() == member.workspace_id)
                .max_by_key(|s| s.updated_at)
        {
            return Some(sess.team_kind());
        }
        None
    }

    fn detach_member_from_other_teams(
        &self,
        workspace_id: &str,
        pane_id: Option<&str>,
        keep_team_id: &str,
    ) -> Result<(), tmate_storage::StorageError> {
        let pane_id = pane_id.filter(|s| !s.is_empty());
        for mut other in self.store.list_teams()? {
            if other.id == keep_team_id {
                continue;
            }
            let before = other.members.len();
            if let Some(sid) = pane_id {
                other.members.retain(|m| m.pane_id.as_deref() != Some(sid));
            } else {
                other
                    .members
                    .retain(|m| m.pane_id.is_some() || m.workspace_id != workspace_id);
            }
            if other.members.len() != before {
                if other.members.is_empty() {
                    other.kind = None;
                }
                other.updated_at_ms = Utc::now().timestamp_millis();
                self.store.upsert_team(&other)?;
                self.replicate_team(&other, "team.updated");
            }
        }
        Ok(())
    }

    /// Remove any Team members bound to a pane (`pane_id`) that has been closed/exited
    /// on its server, and reconcile the Tab's split layout on the Workspace owner (B1).
    pub(crate) fn prune_closed_pane_from_teams(&self, pane_id: &str) {
        if pane_id.is_empty() {
            return;
        }
        if let Ok(Some(pane)) = self.store.get_pane(pane_id) {
            self.reconcile_tab_layout_on_owner(&pane.workspace_id, pane.tab_num, "pane_closed");
        }
        let Ok(teams) = self.store.list_teams() else {
            return;
        };
        for mut team in teams {
            let before = team.members.len();
            team.members
                .retain(|m| m.pane_id.as_deref() != Some(pane_id));
            if team.members.len() != before {
                if team.members.is_empty() {
                    team.kind = None;
                }
                team.updated_at_ms = Utc::now().timestamp_millis();
                if self.store.upsert_team(&team).is_ok() {
                    self.replicate_team(&team, "team.updated");
                }
            }
        }
    }

    fn replicate_team(&self, team: &Team, event_type: &str) {
        if let Ok(json) = serde_json::to_string(team) {
            let _ = self
                .store
                .append_local_causal_event(&self.node_id, "team", &team.id, &json);
        }
        self.emit_event(
            event_type,
            &team.id,
            format!(
                "Team '{}' updated ({} members)",
                team.name,
                team.members.len()
            ),
            serde_json::json!({ "team": team }),
        );
    }

    fn replicate_team_message(&self, msg: &TeamMessage) {
        if let Ok(json) = serde_json::to_string(msg) {
            let _ =
                self.store
                    .append_local_causal_event(&self.node_id, "team_message", &msg.id, &json);
        }
        self.emit_event(
            "team.message_created",
            &msg.id,
            format!("Team message in {}", msg.team_id),
            serde_json::json!({ "team_id": msg.team_id, "message": msg }),
        );
    }

    fn enqueue_team_dispatch(&self, pending: PendingDispatch) {
        let pane_id = pending.dispatch.resolved_pane_id.clone();
        let should_start = {
            let mut rt = self
                .team_dispatch_runtime
                .lock()
                .expect("team dispatch mutex poisoned");
            rt.queues
                .entry(pane_id.clone())
                .or_default()
                .push_back(pending);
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
                .team_dispatch_runtime
                .lock()
                .expect("team dispatch mutex poisoned");
            if rt.active.contains_key(&pane_id) {
                return;
            }
            let Some(item) = rt.queues.get_mut(&pane_id).and_then(|q| q.pop_front()) else {
                rt.queues.remove(&pane_id);
                return;
            };
            let (cancel_tx, cancel_rx) = watch::channel(false);
            rt.active
                .insert(pane_id.clone(), (item.dispatch.id.clone(), cancel_tx));
            (item, cancel_rx)
        };

        tokio::spawn(async move {
            let (pending, cancel_rx) = next;
            engine.run_single_dispatch(pending, cancel_rx).await;

            // Mark slot free and drain next queued item for this pane.
            {
                let mut rt = engine
                    .team_dispatch_runtime
                    .lock()
                    .expect("team dispatch mutex poisoned");
                rt.active.remove(&pane_id);
            }
            engine.start_next_dispatch_for_pane(pane_id);
        });
    }

    async fn run_single_dispatch(
        self: &Arc<Self>,
        pending: PendingDispatch,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        let pane_id = pending.dispatch.resolved_pane_id.clone();
        let dispatch_id = pending.dispatch.id.clone();

        // Transition Queued -> Running.
        if let Ok(Some((team_id, d))) =
            self.store
                .update_team_dispatch(&dispatch_id, DispatchStatus::Running, None, None)
        {
            self.emit_event(
                "team.dispatch_updated",
                &d.id,
                format!("Dispatch {} running on {}", d.id, pane_id),
                serde_json::json!({ "team_id": team_id, "dispatch": d }),
            );
        }

        // Capture current PTY cursor before writing so we only collect output from this turn.
        let mut cursor = match self
            .handle_read_terminal(pane_id.clone(), u64::MAX, Some(0), false)
            .await
        {
            ClientResponse::Terminal(chunk) => chunk.next_offset,
            _ => 0,
        };

        // Format payload: bracketed paste for multiline prompts so CLI agents treat it as one turn.
        let payload = format_prompt_for_pty(&pending.prompt_body);
        let mut raw_buf: Vec<u8> = Vec::new();
        let write_res = self
            .handle_write_terminal(pane_id.clone(), payload, false)
            .await;
        if let ClientResponse::Error { message, .. } = write_res {
            if message.contains("has no live runner")
                && let Ok(Some(mut dead_sess)) = self.store.get_pane(&pane_id)
            {
                dead_sess.status = PaneStatus::Completed;
                dead_sess.updated_at = Utc::now();
                let _ = self.store.upsert_pane(&dead_sess);
                self.prune_closed_pane_from_teams(&pane_id);
            }
            let now = Utc::now().timestamp_millis();
            if let Ok(Some((team_id, d))) = self.store.update_team_dispatch(
                &dispatch_id,
                DispatchStatus::Failed,
                Some(format!("Dispatch write failed: {message}")),
                Some(now),
            ) {
                self.emit_event(
                    "team.dispatch_updated",
                    &d.id,
                    format!("Dispatch {} failed", d.id),
                    serde_json::json!({ "team_id": team_id, "dispatch": d }),
                );
                if let Ok(Some(msg)) = self.store.get_team_message(&d.message_id) {
                    self.replicate_team_message(&msg);
                }
            }
            return;
        }

        // Collect output delta until deterministic hook TurnCompleted, quiet timeout fallback,
        // exit, cancellation, or max cap.
        let mut turn_done_rx = self.agent_control.subscribe_turn_completed();
        let started = Instant::now();
        let mut last_output = Instant::now();
        let mut received_any = false;
        let max_wait = Duration::from_secs(60);
        let quiet_after_output = Duration::from_millis(2000);
        let quiet_no_output = Duration::from_secs(5);

        let mut final_status = DispatchStatus::Done;
        let mut consecutive_errors = 0u32;

        loop {
            if *cancel_rx.borrow() {
                final_status = DispatchStatus::Cancelled;
                break;
            }
            if started.elapsed() >= max_wait {
                break;
            }
            let quiet_limit = if received_any {
                quiet_after_output
            } else {
                quiet_no_output
            };
            if last_output.elapsed() >= quiet_limit {
                break;
            }

            let read_fut = self.handle_read_terminal(pane_id.clone(), cursor, Some(350), false);
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        final_status = DispatchStatus::Cancelled;
                        break;
                    }
                }
                Ok(done_sid) = turn_done_rx.recv() => {
                    if done_sid == pane_id {
                        // Drain any trailing PTY bytes buffered right before the Stop hook fired.
                        if let ClientResponse::Terminal(chunk) = self
                            .handle_read_terminal(pane_id.clone(), cursor, Some(50), false)
                            .await
                            && !chunk.data.is_empty()
                            && raw_buf.len() < 64 * 1024
                        {
                            raw_buf.extend_from_slice(&chunk.data);
                        }
                        break;
                    }
                }
                resp = read_fut => {
                    match resp {
                        ClientResponse::Terminal(chunk) => {
                            consecutive_errors = 0;
                            if !chunk.data.is_empty() {
                                received_any = true;
                                last_output = Instant::now();
                                if raw_buf.len() < 64 * 1024 {
                                    raw_buf.extend_from_slice(&chunk.data);
                                }
                            }
                            cursor = chunk.next_offset;
                            if chunk.exited {
                                break;
                            }
                        }
                        ClientResponse::Error { .. } => {
                            consecutive_errors += 1;
                            if consecutive_errors >= 3 {
                                final_status = DispatchStatus::Failed;
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        _ => {}
                    }
                }
            }
        }

        let excerpt = clean_output_excerpt(&raw_buf, &pending.prompt_body);
        let now = Utc::now().timestamp_millis();
        if let Ok(Some((team_id, d))) =
            self.store
                .update_team_dispatch(&dispatch_id, final_status, Some(excerpt), Some(now))
        {
            self.emit_event(
                "team.dispatch_updated",
                &d.id,
                format!("Dispatch {} {:?}", d.id, d.status),
                serde_json::json!({ "team_id": team_id, "dispatch": d }),
            );
            if let Ok(Some(msg)) = self.store.get_team_message(&d.message_id) {
                self.replicate_team_message(&msg);
            }
        }
    }
}

/// Format a prompt for PTY injection: uses bracketed paste (`\x1b[200~...\x1b[201~` + `\r`)
/// for multiline prompts so coding agents treat the entire prompt as a single turn.
pub fn format_prompt_for_pty(prompt: &str) -> Vec<u8> {
    let normalized = prompt.replace("\r\n", "\n");
    if normalized.contains('\n') {
        let mut out = Vec::with_capacity(normalized.len() + 16);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(normalized.as_bytes());
        out.extend_from_slice(b"\x1b[201~\r");
        out
    } else {
        let mut out = Vec::with_capacity(normalized.len() + 1);
        out.extend_from_slice(normalized.as_bytes());
        out.push(b'\r');
        out
    }
}

/// Parse `@mention` tokens from a raw Team Chat message body scoped to `team`.
pub fn parse_mentions_from_body(
    body: &str,
    team: &Team,
    sessions: &[PaneRecord],
    workspaces: &[tmate_domain::WorkspaceRecord],
) -> Vec<MentionTarget> {
    let mut out = Vec::new();
    for raw_tok in body.split_whitespace() {
        let Some(rest) = raw_tok.strip_prefix('@') else {
            continue;
        };
        let tok = rest.trim_end_matches([',', ':', ';', '.', '!', '?']);
        if tok.is_empty() {
            continue;
        }
        if tok.eq_ignore_ascii_case("all") {
            if !out.iter().any(|m| matches!(m, MentionTarget::All)) {
                out.push(MentionTarget::All);
            }
            continue;
        }

        // Handle hierarchical `<prefix>/tY/pZ`, `<prefix>/tY`, or `<prefix>/pZ`
        // where `<prefix>` can itself contain `/` (e.g. `local/majian/t2/p1` or `dvt02/w1/t1`).
        let parts: Vec<&str> = tok.split('/').collect();
        if parts.len() >= 2 {
            // Try `<head>/tY/pZ`
            if parts.len() >= 3
                && let (Some(tab_num), Some(pane_num)) = (
                    parse_numbered(parts[parts.len() - 2], 't'),
                    parse_numbered(parts[parts.len() - 1], 'p'),
                )
            {
                let head = parts[..parts.len() - 2].join("/");
                if let Some(member) = find_member_by_token(&head, team, sessions, workspaces)
                    && let Some(sess) = find_live_pane_for_member(member, team.kind, sessions)
                        .into_iter()
                        .find(|s| s.tab_num == tab_num && s.pane_num == pane_num)
                {
                    out.push(MentionTarget::Pane {
                        server_id: sess.server_id.clone(),
                        pane_id: sess.id.clone(),
                        label: format!("@{tok}"),
                    });
                    continue;
                }
            }
            // Try `<head>/tY` or `<head>/pZ`
            let head = parts[..parts.len() - 1].join("/");
            let tail = parts[parts.len() - 1];
            if let Some(member) = find_member_by_token(&head, team, sessions, workspaces) {
                if let Some(tab_num) = parse_numbered(tail, 't') {
                    out.push(MentionTarget::Tab {
                        server_id: member.server_id.clone(),
                        workspace_id: member.workspace_id.clone(),
                        tab_id: format!("t{tab_num}"),
                        label: format!("@{tok}"),
                    });
                    continue;
                }
                if let Some(pane_num) = parse_numbered(tail, 'p')
                    && let Some(sess) = find_live_pane_for_member(member, team.kind, sessions)
                        .into_iter()
                        .find(|s| s.pane_num == pane_num)
                {
                    out.push(MentionTarget::Pane {
                        server_id: sess.server_id.clone(),
                        pane_id: sess.id.clone(),
                        label: format!("@{tok}"),
                    });
                    continue;
                }
            }
        }

        // Direct `@pZ` (match across team member panes)
        if let Some(pane_num) = parse_numbered(tok, 'p')
            && let Some(sess) = team_live_panes(team, sessions)
                .into_iter()
                .find(|s| s.pane_num == pane_num)
        {
            out.push(MentionTarget::Pane {
                server_id: sess.server_id.clone(),
                pane_id: sess.id.clone(),
                label: format!("@p{pane_num}"),
            });
            continue;
        }

        // Direct `@tY` (match across team member tabs)
        if let Some(tab_num) = parse_numbered(tok, 't')
            && let Some(sess) = team_live_panes(team, sessions)
                .into_iter()
                .find(|s| s.tab_num == tab_num)
        {
            out.push(MentionTarget::Tab {
                server_id: sess.server_id.clone(),
                workspace_id: sess.workspace_key().to_string(),
                tab_id: format!("t{tab_num}"),
                label: format!("@t{tab_num}"),
            });
            continue;
        }

        // Member alias / workspace name / `wX`
        if let Some(member) = find_member_by_token(tok, team, sessions, workspaces) {
            let label = if !member.alias.is_empty() {
                format!("@{}", member.alias)
            } else {
                format!("@{tok}")
            };
            if let Some(sid) = member.pane_id.as_deref().filter(|s| !s.is_empty()) {
                out.push(MentionTarget::Pane {
                    server_id: member.server_id.clone(),
                    pane_id: sid.to_string(),
                    label,
                });
            } else {
                out.push(MentionTarget::Workspace {
                    server_id: member.server_id.clone(),
                    workspace_id: member.workspace_id.clone(),
                    label,
                });
            }
        }
    }
    out
}

/// Resolve structured `MentionTarget`s to concrete live `PaneRecord`s (deduplicated by `pane_id`).
/// Enforces `team.kind`: panes whose current runtime no longer matches `team.kind` (e.g. an Agent
/// pane whose agent exited back to a plain shell) are treated as offline and excluded from dispatch.
pub fn resolve_mention_targets(
    mentions: &[MentionTarget],
    team: &Team,
    sessions: &[PaneRecord],
) -> Vec<(MentionTarget, PaneRecord)> {
    let mut resolved: Vec<(MentionTarget, PaneRecord)> = Vec::new();
    let mut seen_sessions = std::collections::BTreeSet::new();

    for mention in mentions {
        match mention {
            MentionTarget::All => {
                for member in &team.members {
                    if let Some(sess) = find_live_pane_for_member(member, team.kind, sessions)
                        .into_iter()
                        .next()
                        && seen_sessions.insert(sess.id.clone())
                    {
                        let label = if !member.alias.is_empty() {
                            format!("@{}", member.alias)
                        } else {
                            format!("@{}", sess.workspace_name)
                        };
                        let target = if member.pane_id.as_deref().is_some_and(|s| !s.is_empty()) {
                            MentionTarget::Pane {
                                server_id: sess.server_id.clone(),
                                pane_id: sess.id.clone(),
                                label,
                            }
                        } else {
                            MentionTarget::Workspace {
                                server_id: sess.server_id.clone(),
                                workspace_id: member.workspace_id.clone(),
                                label,
                            }
                        };
                        resolved.push((target, sess.clone()));
                    }
                }
            }
            MentionTarget::Workspace { workspace_id, .. } => {
                if let Some(sess) = sessions
                    .iter()
                    .filter(|s| {
                        is_live_pane(s)
                            && s.workspace_key() == workspace_id
                            && pane_matches_team_kind(s, team.kind)
                    })
                    .max_by_key(|s| s.updated_at)
                    && seen_sessions.insert(sess.id.clone())
                {
                    resolved.push((mention.clone(), sess.clone()));
                }
            }
            MentionTarget::Tab {
                workspace_id,
                tab_id,
                ..
            } => {
                let tab_num = parse_numbered(tab_id, 't').unwrap_or(1);
                if let Some(sess) = sessions
                    .iter()
                    .filter(|s| {
                        is_live_pane(s)
                            && s.workspace_key() == workspace_id
                            && s.tab_num == tab_num
                            && pane_matches_team_kind(s, team.kind)
                    })
                    .max_by_key(|s| s.updated_at)
                    && seen_sessions.insert(sess.id.clone())
                {
                    resolved.push((mention.clone(), sess.clone()));
                }
            }
            MentionTarget::Pane { pane_id, .. } => {
                if let Some(sess) = sessions.iter().find(|s| {
                    is_live_pane(s) && s.id == *pane_id && pane_matches_team_kind(s, team.kind)
                }) && seen_sessions.insert(sess.id.clone())
                {
                    resolved.push((mention.clone(), sess.clone()));
                }
            }
        }
    }
    resolved
}

/// Normalize `"local"` (or empty) to the daemon's canonical `node_id` so Mesh-replicated
/// Team records always carry a globally unique server identity.
pub fn canonicalize_server_id(server_id: &str, local_node_id: &str) -> String {
    if server_id.is_empty() || server_id == "local" {
        local_node_id.to_string()
    } else {
        server_id.to_string()
    }
}

pub fn pane_matches_team_kind(s: &PaneRecord, kind: Option<TeamKind>) -> bool {
    match kind {
        None => true,
        Some(TeamKind::Agent) => s.is_agent_pane(),
        Some(TeamKind::Shell) => !s.is_agent_pane(),
    }
}

fn member_matches_pane(member: &TeamMember, s: &PaneRecord) -> bool {
    if let Some(sid) = member.pane_id.as_deref().filter(|s| !s.is_empty()) {
        s.id == sid
    } else {
        s.workspace_key() == member.workspace_id
    }
}

fn is_live_pane(s: &PaneRecord) -> bool {
    matches!(s.status, PaneStatus::Running | PaneStatus::Starting)
}

fn team_live_panes<'a>(team: &Team, sessions: &'a [PaneRecord]) -> Vec<&'a PaneRecord> {
    sessions
        .iter()
        .filter(|s| {
            is_live_pane(s)
                && pane_matches_team_kind(s, team.kind)
                && team.members.iter().any(|m| member_matches_pane(m, s))
        })
        .collect()
}

fn find_live_pane_for_member<'a>(
    member: &TeamMember,
    team_kind: Option<TeamKind>,
    sessions: &'a [PaneRecord],
) -> Vec<&'a PaneRecord> {
    let mut rows: Vec<&PaneRecord> = sessions
        .iter()
        .filter(|s| {
            is_live_pane(s)
                && member_matches_pane(member, s)
                && pane_matches_team_kind(s, team_kind)
        })
        .collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    rows
}

fn find_member_by_token<'a>(
    tok: &str,
    team: &'a Team,
    sessions: &[PaneRecord],
    workspaces: &[tmate_domain::WorkspaceRecord],
) -> Option<&'a TeamMember> {
    // 1. Exact alias match (case-insensitive)
    if let Some(m) = team
        .members
        .iter()
        .find(|m| !m.alias.is_empty() && m.alias.eq_ignore_ascii_case(tok))
    {
        return Some(m);
    }
    // 2. `wX` workspace number match
    if let Some(w_num) = parse_numbered(tok, 'w')
        && let Some(m) = team.members.iter().find(|m| {
            workspaces
                .iter()
                .any(|w| w.id == m.workspace_id && w.workspace_num == w_num)
                || sessions
                    .iter()
                    .any(|s| s.workspace_key() == m.workspace_id && s.workspace_num == w_num)
        })
    {
        return Some(m);
    }
    // 3. Workspace name match
    team.members.iter().find(|m| {
        workspaces
            .iter()
            .any(|w| w.id == m.workspace_id && w.name.eq_ignore_ascii_case(tok))
            || sessions.iter().any(|s| {
                s.workspace_key() == m.workspace_id && s.workspace_name.eq_ignore_ascii_case(tok)
            })
    })
}

fn parse_numbered(tok: &str, prefix: char) -> Option<u32> {
    let mut chars = tok.chars();
    let first = chars.next()?;
    if !first.eq_ignore_ascii_case(&prefix) {
        return None;
    }
    chars.as_str().parse::<u32>().ok().filter(|&n| n > 0)
}

fn strip_leading_mentions(body: &str) -> String {
    let mut rest = body.trim();
    while rest.starts_with('@') {
        match rest.find(char::is_whitespace) {
            Some(idx) => rest = rest[idx..].trim_start(),
            None => return String::new(),
        }
    }
    rest.to_string()
}

/// Strip ANSI CSI/OSC escape sequences, backspace line-editor artifacts, carriage-return
/// spinner overwrites, echoed command lines, and trailing shell prompts, returning a clean
/// tail excerpt bounded by `MAX_EXCERPT_LINES` and `MAX_EXCERPT_BYTES`.
pub fn clean_output_excerpt(raw: &[u8], echoed_prompt: &str) -> String {
    let text = String::from_utf8_lossy(raw);
    let stripped = strip_ansi_escapes(&text);

    // Resolve `\r` carriage-return overwrites and `\x08` backspace edits per line.
    let mut lines: Vec<String> = Vec::new();
    for raw_line in stripped.split('\n') {
        let final_segment = raw_line
            .rsplit('\r')
            .find(|seg| !seg.trim().is_empty())
            .unwrap_or("");
        let resolved = apply_backspaces_and_filter_controls(final_segment);
        let trimmed_end = resolved.trim_end();
        if !trimmed_end.is_empty() {
            lines.push(trimmed_end.to_string());
        }
    }

    // Drop the leading line if it is the echoed prompt (plain, doubled ZLE echo, or prompt+cmd).
    let first_prompt_line = echoed_prompt.lines().next().unwrap_or("").trim();
    if !first_prompt_line.is_empty()
        && lines
            .first()
            .is_some_and(|l| is_echoed_prompt_line(l, first_prompt_line))
    {
        lines.remove(0);
    }

    // Strip trailing shell prompt lines (Powerlevel10k, Starship, Oh-My-Posh, PowerShell, bash/zsh).
    while lines.last().is_some_and(|l| is_likely_shell_prompt_line(l)) {
        lines.pop();
    }

    if lines.len() > MAX_EXCERPT_LINES {
        lines = lines.split_off(lines.len() - MAX_EXCERPT_LINES);
    }
    let mut joined = lines.join("\n");
    if joined.len() > MAX_EXCERPT_BYTES {
        let mut cut = joined.len() - MAX_EXCERPT_BYTES;
        while cut < joined.len() && !joined.is_char_boundary(cut) {
            cut += 1;
        }
        joined = joined[cut..].to_string();
    }
    joined
}

fn apply_backspaces_and_filter_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\x08' | '\x7f' => {
                out.pop();
            }
            '\t' => out.push('\t'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn is_echoed_prompt_line(line: &str, prompt: &str) -> bool {
    let t = line.trim();
    if t == prompt {
        return true;
    }
    if t.len() == prompt.len() * 2 && t.starts_with(prompt) && t.ends_with(prompt) {
        return true;
    }
    for sep in ["> ", "$ ", "% ", "# ", "❯ ", "➜ "] {
        if let Some(rest) = t.strip_suffix(prompt)
            && rest.ends_with(sep)
        {
            return true;
        }
    }
    false
}

fn is_likely_shell_prompt_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    // Powerline / Nerd Font Private Use Area glyphs or shade blocks (Powerlevel10k / Oh-My-Posh).
    if t.chars().any(|c| {
        matches!(c as u32, 0xE000..=0xF8FF | 0xF0000..=0xFFFFD) || matches!(c, '░' | '▒' | '▓')
    }) {
        return true;
    }
    // PowerShell prompt: e.g. `PS C:\Users\majian>`
    if t.starts_with("PS ") && t.ends_with('>') {
        return true;
    }
    // Bare shell prompt ending with a prompt sigil and no trailing command.
    matches!(t, "$" | "%" | "#" | "➜" | "❯" | "✗")
}

fn strip_ansi_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI sequence: ESC [ ... final byte 0x40..=0x7E
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC sequence: ESC ] ... BEL (0x07) or ST (ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    i += 1;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_and_spinners_produces_clean_excerpt() {
        let raw = b"cargo test\r\n\x1b[32mCompiling\x1b[0m foo\rRunning 1/2\rRunning 2/2\n\x1b]0;title\x07test result: ok. 2 passed\n";
        let clean = clean_output_excerpt(raw, "cargo test");
        assert!(clean.contains("Running 2/2"));
        assert!(clean.contains("test result: ok. 2 passed"));
        assert!(!clean.contains("\x1b["));
        assert!(!clean.contains("Running 1/2"));
    }

    #[test]
    fn clean_output_excerpt_folds_backspaces_and_strips_shell_prompts() {
        let raw = "l\x08ls\x08\x08ls\r\nCodes  Desktop  teammate\r\n░▒▓ \u{f31b} majian-desk \u{eb01} \u{e0b4} ~ \u{e0b4}\r\n➜ \u{e0b2} \u{f252} 0s \u{e0b4}\r\n";
        let clean = clean_output_excerpt(raw.as_bytes(), "ls");
        assert_eq!(clean, "Codes  Desktop  teammate");

        let doubled =
            "数一下有几个文件数一下有几个文件\r\ncommand not found\r\nPS C:\\Users\\majian>\r\n";
        let clean_doubled = clean_output_excerpt(doubled.as_bytes(), "数一下有几个文件");
        assert_eq!(clean_doubled, "command not found");
    }

    #[test]
    fn format_prompt_uses_bracketed_paste_for_multiline() {
        let single = format_prompt_for_pty("git status");
        assert_eq!(single, b"git status\r");
        let multi = format_prompt_for_pty("line 1\nline 2");
        assert_eq!(multi, b"\x1b[200~line 1\nline 2\x1b[201~\r");
    }

    #[test]
    fn parses_all_alias_and_numbered_mentions() {
        let team = Team {
            id: "team-1".into(),
            name: "core".into(),
            members: vec![TeamMember {
                id: "tm-1".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-1".into(),
                alias: "backend".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let sess = PaneRecord {
            id: "pane-1".into(),
            server_id: "node-a".into(),
            workspace_id: "ws-1".into(),
            workspace_name: "api".into(),
            workspace_num: 1,
            tab_num: 2,
            pane_num: 3,
            status: PaneStatus::Running,
            ..Default::default()
        };
        let mentions = parse_mentions_from_body(
            "@backend @backend/t2 @p3 fix bug",
            &team,
            std::slice::from_ref(&sess),
            &[],
        );
        assert_eq!(mentions.len(), 3);
        let resolved = resolve_mention_targets(&mentions, &team, &[sess]);
        // Deduplicated to the single matching live session.
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].1.id, "pane-1");
    }

    #[test]
    fn parses_hierarchical_server_ws_tab_pane_mentions() {
        let team = Team {
            id: "team-2".into(),
            name: "mesh".into(),
            members: vec![
                TeamMember {
                    id: "tm-local".into(),
                    server_id: "local".into(),
                    workspace_id: "ws-local".into(),
                    alias: "local/majian".into(),
                    ..Default::default()
                },
                TeamMember {
                    id: "tm-remote".into(),
                    server_id: "dvt02".into(),
                    workspace_id: "ws-dvt02".into(),
                    alias: "dvt02/majian".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let sessions = vec![
            PaneRecord {
                id: "pane-local-t1-p1".into(),
                server_id: "local".into(),
                workspace_id: "ws-local".into(),
                workspace_name: "majian".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                status: PaneStatus::Running,
                ..Default::default()
            },
            PaneRecord {
                id: "pane-local-t2-p2".into(),
                server_id: "local".into(),
                workspace_id: "ws-local".into(),
                workspace_name: "majian".into(),
                workspace_num: 1,
                tab_num: 2,
                pane_num: 2,
                status: PaneStatus::Running,
                ..Default::default()
            },
            PaneRecord {
                id: "pane-dvt02-t1-p1".into(),
                server_id: "dvt02".into(),
                workspace_id: "ws-dvt02".into(),
                workspace_name: "majian".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                status: PaneStatus::Running,
                ..Default::default()
            },
        ];

        // Exact `server/ws`
        let m1 = parse_mentions_from_body("@local/majian echo hi", &team, &sessions, &[]);
        assert!(matches!(
            m1.as_slice(),
            [MentionTarget::Workspace { workspace_id, .. }] if workspace_id == "ws-local"
        ));

        // `server/ws/tY`
        let m2 = parse_mentions_from_body("@local/majian/t2 echo hi", &team, &sessions, &[]);
        assert!(matches!(
            m2.as_slice(),
            [MentionTarget::Tab { workspace_id, tab_id, .. }]
                if workspace_id == "ws-local" && tab_id == "t2"
        ));

        // `server/ws/tY/pZ`
        let m3 = parse_mentions_from_body("@local/majian/t2/p2 echo hi", &team, &sessions, &[]);
        assert!(matches!(
            m3.as_slice(),
            [MentionTarget::Pane { pane_id, .. }] if pane_id == "pane-local-t2-p2"
        ));

        // Distinct server with identical workspace name
        let m4 = parse_mentions_from_body("@dvt02/majian echo hi", &team, &sessions, &[]);
        assert!(matches!(
            m4.as_slice(),
            [MentionTarget::Workspace { workspace_id, .. }] if workspace_id == "ws-dvt02"
        ));
    }

    #[test]
    fn canonicalizes_local_server_id_to_node_id() {
        assert_eq!(
            canonicalize_server_id("local", "node-abc123"),
            "node-abc123"
        );
        assert_eq!(canonicalize_server_id("", "node-abc123"), "node-abc123");
        assert_eq!(
            canonicalize_server_id("node-remote", "node-abc123"),
            "node-remote"
        );
    }

    #[test]
    fn agent_team_treats_exited_agent_pane_as_offline_and_unmentionable() {
        let team = Team {
            id: "team-agent".into(),
            name: "agents".into(),
            kind: Some(TeamKind::Agent),
            members: vec![
                TeamMember {
                    id: "tm-1".into(),
                    server_id: "node-a".into(),
                    workspace_id: "ws-1".into(),
                    pane_id: Some("pane-agent-live".into()),
                    alias: "coder".into(),
                    ..Default::default()
                },
                TeamMember {
                    id: "tm-2".into(),
                    server_id: "node-a".into(),
                    workspace_id: "ws-1".into(),
                    pane_id: Some("pane-agent-exited".into()),
                    alias: "reviewer".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let sessions = vec![
            PaneRecord {
                id: "pane-agent-live".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-1".into(),
                workspace_name: "app".into(),
                status: PaneStatus::Running,
                detected_agent: Some("copilot".into()),
                ..Default::default()
            },
            PaneRecord {
                id: "pane-agent-exited".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-1".into(),
                workspace_name: "app".into(),
                status: PaneStatus::Running,
                detected_agent: None, // agent exited back to plain login shell
                ..Default::default()
            },
        ];

        // @all only dispatches to the pane still running an agent.
        let resolved_all = resolve_mention_targets(&[MentionTarget::All], &team, &sessions);
        assert_eq!(resolved_all.len(), 1);
        assert_eq!(resolved_all[0].1.id, "pane-agent-live");

        // Direct @reviewer mention resolves to nothing because its agent exited.
        let mentions_rev = parse_mentions_from_body("@reviewer check diff", &team, &sessions, &[]);
        assert!(matches!(
            mentions_rev.as_slice(),
            [MentionTarget::Pane { pane_id, .. }] if pane_id == "pane-agent-exited"
        ));
        let resolved_rev = resolve_mention_targets(&mentions_rev, &team, &sessions);
        assert!(resolved_rev.is_empty());

        // When a pane-pinned member's pane closes and a brand-new pane reuses its w/t/p
        // number, @mention must NOT silently deliver to the new process.
        let sessions_reused = vec![
            PaneRecord {
                id: "pane-agent-closed".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-a".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                runtime: tmate_domain::RuntimeKind::CopilotCli,
                status: PaneStatus::Completed,
                ..Default::default()
            },
            PaneRecord {
                id: "pane-agent-new-occupant".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-a".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                runtime: tmate_domain::RuntimeKind::CopilotCli,
                status: PaneStatus::Running,
                ..Default::default()
            },
        ];
        let pinned_team = Team {
            id: "team-pinned".into(),
            name: "Pinned".into(),
            kind: Some(TeamKind::Agent),
            members: vec![TeamMember {
                id: "tm-pinned".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-a".into(),
                pane_id: Some("pane-agent-closed".into()),
                alias: "coder".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let m_alias =
            parse_mentions_from_body("@coder run tests", &pinned_team, &sessions_reused, &[]);
        assert!(resolve_mention_targets(&m_alias, &pinned_team, &sessions_reused).is_empty());
        let m_all = parse_mentions_from_body("@all run tests", &pinned_team, &sessions_reused, &[]);
        assert!(resolve_mention_targets(&m_all, &pinned_team, &sessions_reused).is_empty());

        // Symmetrically, in a Shell team, only the plain shell pane resolves.
        let shell_team = Team {
            kind: Some(TeamKind::Shell),
            ..team
        };
        let resolved_shell = resolve_mention_targets(&[MentionTarget::All], &shell_team, &sessions);
        assert_eq!(resolved_shell.len(), 1);
        assert_eq!(resolved_shell[0].1.id, "pane-agent-exited");
    }
}
