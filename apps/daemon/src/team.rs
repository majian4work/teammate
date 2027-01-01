//! Daemon-managed Teams, Team Chat `@mention` resolution, per-pane FIFO dispatch queue,
//! bracketed-paste PTY injection (local & Mesh-relayed), and ANSI-stripped output capture.

use std::time::Duration;

use chrono::Utc;
use tmate_domain::{
    Dispatch, DispatchMode, DispatchOrigin, DispatchStatus, MAX_DISPATCH_PAYLOAD_BYTES,
    MentionTarget, PaneId, PaneRecord, PaneStatus, Team, TeamId, TeamKind, TeamMember, TeamMessage,
    TeamMessageAuthor, WorkspaceId, new_id, truncate_dispatch_payload_preview,
};
use tmate_protocol::ClientResponse;

use crate::{TmatedEngine, err_resp};

/// Maximum agent-to-agent `@mention` hop depth before fan-out is halted to prevent loops.
pub use tmate_domain::MAX_TEAM_HOP_DEPTH;

const MAX_EXCERPT_LINES: usize = 40;
const MAX_EXCERPT_BYTES: usize = 64 * 1024;
/// Team Chat history retention runs at startup and then at this low frequency.
pub(crate) const TEAM_MESSAGE_PRUNE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Runs [`tmate_storage::Store::prune_team_messages`] once now and then every
/// [`TEAM_MESSAGE_PRUNE_INTERVAL`], off the async workers, until shutdown.
pub(crate) fn spawn_team_message_pruner(engine: std::sync::Arc<TmatedEngine>) {
    let mut shutdown = engine.subscribe_shutdown();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(TEAM_MESSAGE_PRUNE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let eng = std::sync::Arc::clone(&engine);
                    let _ = tokio::task::spawn_blocking(move || eng.run_low_frequency_maintenance()).await;
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });
}

impl TmatedEngine {
    /// Low-frequency maintenance (startup + every [`TEAM_MESSAGE_PRUNE_INTERVAL`]): bound Team
    /// Chat history and finished Team reports, then hand freed heap back to the OS.
    pub(crate) fn run_low_frequency_maintenance(&self) {
        self.prune_team_messages_now();
        self.prune_team_reports_now();
        crate::platform::release_free_heap();
    }

    /// One Team Chat retention pass (orphans, 30 active days, per-Team cap).
    pub(crate) fn prune_team_messages_now(&self) -> tmate_storage::TeamMessagePrune {
        match self.store.prune_team_messages(
            Utc::now().timestamp_millis(),
            tmate_storage::TEAM_MESSAGE_RETENTION_ACTIVE_DAYS,
            tmate_storage::TEAM_MESSAGE_MAX_PER_TEAM,
        ) {
            Ok(pruned) => {
                if pruned.total() > 0 {
                    tracing::info!(
                        orphaned = pruned.orphaned,
                        expired = pruned.expired,
                        over_cap = pruned.over_cap,
                        "pruned team chat history"
                    );
                }
                pruned
            }
            Err(e) => {
                tracing::warn!(error = %e, "prune team chat history");
                tmate_storage::TeamMessagePrune::default()
            }
        }
    }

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
        // Resolve, check uniqueness and write under one binding lock so a concurrent Mesh rekey
        // cannot move or rebind this record in between.
        let bindings = self.store.lock_server_bindings();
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
        drop(bindings);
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
        // Lazy pruning rewrites whole Team rows: do it under the binding lock so a snapshot read
        // here cannot revert member keys a concurrent rekey just moved.
        let _bindings = self.store.lock_server_bindings();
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
        // Detaching members rewrites other Teams: hold the binding lock (see handle_update_team).
        let bindings = self.store.lock_server_bindings();
        let mut normalized_members: Vec<TeamMember> = Vec::with_capacity(members.len());
        let mut used_aliases: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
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
                m.alias = m.alias.trim().to_string();
                if m.alias.is_empty() {
                    let ws_name = self.member_default_workspace_name(&m);
                    m.alias =
                        compute_default_member_alias(&used_aliases, &ws_name, &m.workspace_id);
                }
                used_aliases.insert(m.alias.to_ascii_lowercase());
                normalized_members.push(m);
            }
        }
        let team = Team {
            id: new_id("team"),
            name,
            description: description.trim().to_string(),
            kind: locked_kind,
            members: normalized_members,
            active_group_id: None,
            require_chain_approval: false,
            created_at_ms: now,
            updated_at_ms: now,
            extra: Default::default(),
        };
        if let Err(e) = self.store.upsert_team(&team) {
            return err_resp("create_team", e);
        }
        // Append the replication event inside the critical section so it is ordered strictly
        // against a concurrent DeleteTeam's `team_deleted` (a stale snapshot can never follow
        // the delete and resurrect the Team on peers); the push wakeup fires after release.
        self.append_team_causal_event(&team);
        drop(bindings);
        self.emit_team_updated(&team, "team.updated");
        ClientResponse::Team(Box::new(team))
    }

    pub(crate) fn handle_update_team(
        &self,
        team_id: TeamId,
        name: Option<String>,
        description: Option<String>,
        active_group_id: Option<String>,
        require_chain_approval: Option<bool>,
    ) -> ClientResponse {
        // Read-modify-write under the binding lock: a concurrent rekey that moved this Team's
        // member keys cannot be reverted by writing back a stale snapshot.
        let bindings = self.store.lock_server_bindings();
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
        // Append the replication event inside the critical section so it is ordered strictly
        // against a concurrent DeleteTeam's `team_deleted` (a stale snapshot can never follow
        // the delete and resurrect the Team on peers); the push wakeup fires after release.
        self.append_team_causal_event(&team);
        drop(bindings);
        self.emit_team_updated(&team, "team.updated");
        ClientResponse::Team(Box::new(team))
    }

    pub(crate) fn handle_delete_team(&self, team_id: TeamId) -> ClientResponse {
        // Under the binding lock: a mirror rebind that read this Team must not write it back
        // after the delete.
        let bindings = self.store.lock_server_bindings();
        let deleted = self.store.delete_team(&team_id);
        if deleted.is_ok() {
            let _ =
                self.store
                    .append_local_causal_event(&self.node_id, "team_deleted", &team_id, "{}");
        }
        drop(bindings);
        match deleted {
            Ok(_) => {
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
        // Read-modify-write under the binding lock (see handle_update_team).
        let bindings = self.store.lock_server_bindings();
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
        member.server_id = self.member_owner_server_id(&member);
        let _ = self.detach_member_from_other_teams(
            &member.workspace_id,
            member.pane_id.as_deref(),
            &team_id,
        );

        member.alias = member.alias.trim().to_string();
        let existing_idx = if let Some(sid) = member.pane_id.as_deref().filter(|s| !s.is_empty()) {
            team.members
                .iter()
                .position(|m| m.pane_id.as_deref() == Some(sid))
        } else {
            team.members
                .iter()
                .position(|m| m.pane_id.is_none() && m.workspace_id == member.workspace_id)
        };
        let used_aliases: std::collections::BTreeSet<String> = team
            .members
            .iter()
            .enumerate()
            .filter(|(idx, _)| existing_idx != Some(*idx))
            .map(|(_, m)| m.alias.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
            .collect();
        if let Some(idx) = existing_idx {
            // The member is matched by its stable pane/workspace id, whose owner never changes.
            // Only a local mirror may decide its key; without one, an older client's alias (which
            // may by now name a different node) never overwrites the member's migrated key.
            if self.member_has_mirror_owner(&member)
                || team.members[idx].server_id.trim().is_empty()
            {
                team.members[idx].server_id = member.server_id.clone();
            }
            if !member.alias.is_empty() {
                if used_aliases.contains(&member.alias.to_ascii_lowercase()) {
                    return ClientResponse::Error {
                        code: "alias_taken".into(),
                        message: format!(
                            "Alias '@{}' is already used by another member in this team",
                            member.alias
                        ),
                    };
                }
                team.members[idx].alias = member.alias;
            } else if team.members[idx].alias.trim().is_empty() {
                let ws_name = self.member_default_workspace_name(&member);
                team.members[idx].alias =
                    compute_default_member_alias(&used_aliases, &ws_name, &member.workspace_id);
            }
            if !member.role_label.trim().is_empty() {
                team.members[idx].role_label = member.role_label;
            }
            team.members[idx].workspace_id = member.workspace_id;
        } else {
            if member.alias.is_empty() {
                let ws_name = self.member_default_workspace_name(&member);
                member.alias =
                    compute_default_member_alias(&used_aliases, &ws_name, &member.workspace_id);
            } else if used_aliases.contains(&member.alias.to_ascii_lowercase()) {
                member.alias = compute_default_member_alias(
                    &used_aliases,
                    &member.alias,
                    &member.workspace_id,
                );
            }
            team.members.push(member);
        }
        team.updated_at_ms = Utc::now().timestamp_millis();
        if let Err(e) = self.store.upsert_team(&team) {
            return err_resp("add_team_member", e);
        }
        // Append the replication event inside the critical section so it is ordered strictly
        // against a concurrent DeleteTeam's `team_deleted` (a stale snapshot can never follow
        // the delete and resurrect the Team on peers); the push wakeup fires after release.
        self.append_team_causal_event(&team);
        drop(bindings);
        self.emit_team_updated(&team, "team.updated");
        ClientResponse::Team(Box::new(team))
    }

    pub(crate) fn handle_remove_team_member(
        &self,
        team_id: TeamId,
        workspace_id: WorkspaceId,
        pane_id: Option<PaneId>,
    ) -> ClientResponse {
        // Read-modify-write under the binding lock (see handle_update_team).
        let bindings = self.store.lock_server_bindings();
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
        // Append the replication event inside the critical section so it is ordered strictly
        // against a concurrent DeleteTeam's `team_deleted` (a stale snapshot can never follow
        // the delete and resurrect the Team on peers); the push wakeup fires after release.
        self.append_team_causal_event(&team);
        drop(bindings);
        self.emit_team_updated(&team, "team.updated");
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
        let servers = self.store.list_servers().unwrap_or_default();

        // Parse `@mentions` from body if caller did not pass structured mentions.
        // Ambiguous mentions NEVER guess: block sending and return candidate hints.
        let mentions = if explicit_mentions.is_empty() {
            match parse_mentions_from_body_strict(
                &body_trimmed,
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
                    return ClientResponse::Error {
                        code: "ambiguous_mention".into(),
                        message: format!("Ambiguous mention: {}", details.join("; ")),
                    };
                }
            }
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
            Vec::new()
        };

        let mut dispatches = Vec::with_capacity(resolved_targets.len());
        let mut to_enqueue: Vec<(Dispatch, String)> = Vec::with_capacity(resolved_targets.len());
        let clean_prompt = strip_leading_mentions(&body_trimmed);
        let prompt_to_send = if clean_prompt.is_empty() {
            body_trimmed.clone()
        } else {
            clean_prompt
        };
        if prompt_to_send.len() > MAX_DISPATCH_PAYLOAD_BYTES && !resolved_targets.is_empty() {
            return ClientResponse::Error {
                code: "payload_too_large".into(),
                message: format!(
                    "Dispatch payload exceeds maximum size of {} bytes",
                    MAX_DISPATCH_PAYLOAD_BYTES
                ),
            };
        }

        for (target, sess) in resolved_targets {
            let canonical_server_id = self.resolve_owner_node_id(&sess.server_id);
            let resolved_addr = self.resolve_pane_display_addr(&sess);
            let dispatch = Dispatch {
                id: new_id("dsp"),
                message_id: msg_id.clone(),
                origin: DispatchOrigin::TeamMessage {
                    team_id: team_id.clone(),
                    message_id: msg_id.clone(),
                },
                mode: DispatchMode::Pty,
                target,
                resolved_pane_id: sess.id.clone(),
                resolved_server_id: canonical_server_id,
                resolved_addr,
                payload: truncate_dispatch_payload_preview(&prompt_to_send),
                status: DispatchStatus::Queued,
                output_excerpt: String::new(),
                started_at_ms: now,
                sent_at_ms: None,
                acked_at_ms: None,
                last_activity_ms: None,
                finished_at_ms: None,
                deadline_s: None,
                parent_dispatch_id: None,
                error_code: None,
                error_message: None,
                exit_code: None,
                no_completion_signal: false,
                extra: Default::default(),
                blocked_reason: None,
            };
            to_enqueue.push((dispatch.clone(), prompt_to_send.clone()));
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
            intent: None,
            report_recipients: Vec::new(),
            reply_to_dispatch_id: None,
            extra: Default::default(),
        };

        // Admitted before any side effect: a message that cannot replicate as one Mesh frame is
        // refused here instead of being stored, shown and dispatched locally only.
        let json = match self.team_message_causal_json(&msg) {
            Ok(json) => json,
            Err(e) => return err_resp("send_team_message", e),
        };
        if let Err(e) = self.store.upsert_team_message(&msg) {
            return err_resp("send_team_message", e);
        }
        if let Err(e) =
            self.store
                .append_local_causal_event(&self.node_id, "team_message", &msg.id, &json)
        {
            tracing::error!(message_id = %msg.id, error = %e, "team message not replicated");
        }
        self.emit_team_message_created(&msg);
        if hop_guard_blocked && !msg.mentions.is_empty() {
            self.emit_event(
                "team.hop_guard_blocked",
                &msg.id,
                format!("Blocked agent-to-agent dispatch at hop {hop_depth}/{MAX_TEAM_HOP_DEPTH}"),
                serde_json::json!({
                    "team_id": team_id,
                    "message_id": msg.id,
                    "hop_depth": hop_depth,
                    "max_hops": MAX_TEAM_HOP_DEPTH,
                }),
            );
        }

        // Optional strict chain approval policy: gate multi-hop agent-to-agent dispatches
        // (`hop_depth > 0`) behind the Needs You interactive approval queue.
        let needs_chain_approval = team.require_chain_approval
            && matches!(msg.author, TeamMessageAuthor::Member { .. })
            && hop_depth > 0
            && !to_enqueue.is_empty();

        if needs_chain_approval && let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade())
        {
            let team_name = team.name.clone();
            let team_kind = team.kind;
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
                        new_id("apr"),
                        &engine.node_id,
                        tmate_domain::APPROVAL_KIND_TEAM_CHAIN,
                        summary,
                        None,
                        Duration::from_secs(300),
                    )
                    .await;
                match decision {
                    Ok(true) => {
                        for (dispatch, full_payload) in to_enqueue {
                            engine
                                .start_team_message_dispatch(team_kind, dispatch, full_payload)
                                .await;
                        }
                    }
                    other => {
                        let reason = match other {
                            Ok(false) => "Cross-hop chain dispatch rejected by user".to_string(),
                            Err(e) => format!("Cross-hop chain approval failed: {e}"),
                            Ok(true) => unreachable!(),
                        };
                        let finished = Utc::now().timestamp_millis();
                        for (mut dispatch, _) in to_enqueue {
                            dispatch.status = DispatchStatus::Cancelled;
                            dispatch.finished_at_ms = Some(finished);
                            dispatch.error_code = Some("approval_rejected".into());
                            dispatch.error_message = Some(reason.clone());
                            if engine.store.upsert_dispatch(&dispatch, None).is_ok() {
                                engine.emit_event(
                                    "dispatch.updated",
                                    &dispatch.id,
                                    reason.clone(),
                                    serde_json::json!({
                                        "team_id": tid,
                                        "dispatch": dispatch.wire_sanitized(),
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
            // Enqueue each resolved dispatch into its owner-authoritative per-pane FIFO queue.
            for (dispatch, full_payload) in to_enqueue {
                self.start_team_message_dispatch(team.kind, dispatch, full_payload)
                    .await;
            }
        }

        ClientResponse::TeamMessage(Box::new(msg))
    }

    /// Owner server of the pane/workspace a member names, from its local record (owned or
    /// mirrored) — the key mirror rebinds converge on. `None` without a local record.
    fn member_mirror_owner(&self, member: &TeamMember) -> Option<String> {
        if let Some(pid) = member.pane_id.as_deref().filter(|s| !s.is_empty())
            && let Ok(Some(pane)) = self.store.get_pane(pid)
        {
            return Some(pane.server_id);
        }
        if member.workspace_id.trim().is_empty() {
            return None;
        }
        self.store
            .get_workspace(&member.workspace_id)
            .ok()
            .flatten()
            .map(|ws| ws.primary_server_id)
    }

    fn member_has_mirror_owner(&self, member: &TeamMember) -> bool {
        self.member_mirror_owner(member).is_some()
    }

    /// Member server key: the local record's owner key when one exists — the requested id is
    /// kept only where a mirror rebind would keep it (that key, or its owner's node id), so a
    /// stale alias from an older client never wins — else the requested id.
    fn member_owner_server_id(&self, member: &TeamMember) -> String {
        let requested = self.resolve_member_server_id(&member.workspace_id, &member.server_id);
        let Some(owner) = self.member_mirror_owner(member) else {
            return requested;
        };
        let owner = canonicalize_server_id(&owner, &self.node_id);
        let names_owner_node = self
            .store
            .get_server(&owner)
            .ok()
            .flatten()
            .and_then(|s| s.node_id)
            .is_some_and(|nid| nid == requested);
        if requested == owner || names_owner_node {
            requested
        } else {
            owner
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
        // Rewrites whole Team rows: hold the binding lock (see handle_update_team).
        let _bindings = self.store.lock_server_bindings();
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
        self.append_team_causal_event(team);
        self.emit_team_updated(team, event_type);
    }

    fn append_team_causal_event(&self, team: &Team) {
        if let Ok(json) = serde_json::to_string(team) {
            let _ = self
                .store
                .append_local_causal_event(&self.node_id, "team", &team.id, &json);
        }
    }

    fn emit_team_updated(&self, team: &Team, event_type: &str) {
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

    /// The `team_message` causal payload of `msg`, or why it cannot replicate: every peer
    /// receives it inside one Mesh frame, escaped once more, so the size is checked on the
    /// encoded frame.
    pub(crate) fn team_message_causal_json(
        &self,
        msg: &TeamMessage,
    ) -> Result<String, tmate_storage::StorageError> {
        let json = serde_json::to_string(msg)?;
        tmate_storage::check_causal_event_size(&self.node_id, "team_message", &msg.id, &json)?;
        Ok(json)
    }

    /// Replicate an update of an already stored message (dispatch progress).
    pub(crate) fn replicate_team_message(&self, msg: &TeamMessage) {
        if let Err(e) = self.team_message_causal_json(msg).and_then(|json| {
            self.store
                .append_local_causal_event(&self.node_id, "team_message", &msg.id, &json)
        }) {
            tracing::error!(message_id = %msg.id, error = %e, "team message update not replicated");
        }
        self.emit_team_message_created(msg);
    }

    pub(crate) fn emit_team_message_created(&self, msg: &TeamMessage) {
        self.emit_event(
            "team.message_created",
            &msg.id,
            format!("Team message in {}", msg.team_id),
            serde_json::json!({ "team_id": msg.team_id, "message": msg }),
        );
    }

    /// Look up the current display name of a member's workspace for default alias generation.
    fn member_default_workspace_name(&self, member: &TeamMember) -> String {
        if let Ok(Some(ws)) = self.store.get_workspace(&member.workspace_id)
            && !ws.name.trim().is_empty()
        {
            return ws.name;
        }
        if let Some(pid) = member.pane_id.as_deref().filter(|s| !s.is_empty())
            && let Ok(Some(pane)) = self.store.get_pane(pid)
            && !pane.workspace_name.trim().is_empty()
        {
            return pane.workspace_name;
        }
        self.store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .find(|p| {
                p.workspace_key() == member.workspace_id && !p.workspace_name.trim().is_empty()
            })
            .map(|p| p.workspace_name)
            .unwrap_or_else(|| member.workspace_id.clone())
    }

    /// Startup reconciliation: backfill empty `member.alias` for locally owned members using the
    /// default alias rule (current workspace display name, `-2`/`-3` suffix on collision).
    pub(crate) fn backfill_team_member_aliases_on_owner(&self) {
        let _bindings = self.store.lock_server_bindings();
        let Ok(teams) = self.store.list_teams() else {
            return;
        };
        for mut team in teams {
            let mut used: std::collections::BTreeSet<String> = team
                .members
                .iter()
                .map(|m| m.alias.trim().to_ascii_lowercase())
                .filter(|a| !a.is_empty())
                .collect();
            let mut changed = false;
            for i in 0..team.members.len() {
                if !team.members[i].alias.trim().is_empty() {
                    continue;
                }
                let is_local_member = team.members[i].server_id == "local"
                    || team.members[i].server_id == self.node_id
                    || self
                        .store
                        .get_workspace(&team.members[i].workspace_id)
                        .ok()
                        .flatten()
                        .is_some_and(|w| {
                            w.primary_server_id == "local" || w.primary_server_id == self.node_id
                        });
                if !is_local_member {
                    continue;
                }
                let ws_name = self.member_default_workspace_name(&team.members[i]);
                let alias =
                    compute_default_member_alias(&used, &ws_name, &team.members[i].workspace_id);
                used.insert(alias.to_ascii_lowercase());
                team.members[i].alias = alias;
                changed = true;
            }
            if changed {
                team.updated_at_ms = Utc::now().timestamp_millis();
                if self.store.upsert_team(&team).is_ok() {
                    self.replicate_team(&team, "team.updated");
                }
            }
        }
    }
}

/// Sanitize a workspace name into a clean `@alias` base and append `-2`, `-3`, ... on collision
/// within the same Team.
pub fn compute_default_member_alias(
    used_aliases_lower: &std::collections::BTreeSet<String>,
    ws_name: &str,
    fallback_ws_id: &str,
) -> String {
    let raw = if ws_name.trim() == "~" {
        "home"
    } else {
        ws_name.trim()
    };
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    let base = if trimmed.is_empty() {
        fallback_ws_id.to_string()
    } else {
        trimmed.to_string()
    };
    if !used_aliases_lower.contains(&base.to_ascii_lowercase()) {
        return base;
    }
    for n in 2u32.. {
        let candidate = format!("{base}-{n}");
        if !used_aliases_lower.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    base
}

/// Ambiguous `@mention` token discovered during Team Chat parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousMention {
    pub token: String,
    /// Disambiguation candidates formatted as `name · server/wN`.
    pub candidates: Vec<String>,
}

/// Parse `@mention` tokens from a raw Team Chat message body scoped to `team`.
/// Legacy convenience wrapper that ignores ambiguity errors; production send paths
/// MUST use [`parse_mentions_from_body_strict`].
pub fn parse_mentions_from_body(
    body: &str,
    team: &Team,
    sessions: &[PaneRecord],
    workspaces: &[tmate_domain::WorkspaceRecord],
) -> Vec<MentionTarget> {
    parse_mentions_from_body_strict(body, team, sessions, workspaces, &[], "local")
        .unwrap_or_default()
}

/// Strict `@mention` parser following `docs/design/WORKSPACE.md §5.1` priority:
/// 1. Member alias (`@reviewer`, or `<alias>/tY[/pZ]`)
/// 2. Qualified address (`@<server>/wN[/tY[/pZ]]`)
/// 3. Short address (`@wN`, `@tY`, `@pZ`) — only when unique among Team members
/// 4. Workspace display name (`@foo`) — only when unique among Team members
///
/// Any ambiguous token blocks sending and returns `Err(Vec<AmbiguousMention>)` with candidates
/// formatted as `name · server/wN`.
pub fn parse_mentions_from_body_strict(
    body: &str,
    team: &Team,
    sessions: &[PaneRecord],
    workspaces: &[tmate_domain::WorkspaceRecord],
    servers: &[tmate_domain::ServerRecord],
    local_node_id: &str,
) -> Result<Vec<MentionTarget>, Vec<AmbiguousMention>> {
    let mut out = Vec::new();
    let mut ambiguous = Vec::new();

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

        // Priority 1a: Exact member alias match (supports aliases with or without `/`).
        let alias_matches: Vec<&TeamMember> = team
            .members
            .iter()
            .filter(|m| !m.alias.is_empty() && m.alias.eq_ignore_ascii_case(tok))
            .collect();
        if alias_matches.len() == 1 {
            out.push(member_to_mention_target(alias_matches[0], tok));
            continue;
        } else if alias_matches.len() > 1 {
            ambiguous.push(AmbiguousMention {
                token: tok.to_string(),
                candidates: alias_matches
                    .iter()
                    .map(|m| {
                        format_member_candidate(m, workspaces, sessions, servers, local_node_id)
                    })
                    .collect(),
            });
            continue;
        }

        // Hierarchical tokens containing `/`:
        // - Priority 1b: `<alias>/tY/pZ`, `<alias>/tY`, `<alias>/pZ`
        // - Priority 2:  `<server>/wN`, `<server>/wN/tY`, `<server>/wN/tY/pZ`
        // - Priority 3b: `wN/tY`, `wN/tY/pZ`, `wN/pZ` (only when `wN` is unique in Team)
        let parts: Vec<&str> = tok.split('/').collect();
        if parts.len() >= 2 {
            // Check Priority 2: `<server>/wN[/tY[/pZ]]`
            if let Some(w_num) = parse_numbered(parts[1], 'w') {
                let server_slug = parts[0];
                let mut srv_matches: Vec<&TeamMember> = team
                    .members
                    .iter()
                    .filter(|m| {
                        server_matches_slug(&m.server_id, server_slug, servers, local_node_id)
                            && member_workspace_num(m, workspaces, sessions) == Some(w_num)
                    })
                    .collect();
                if !srv_matches.is_empty() {
                    if parts.len() == 2 {
                        if srv_matches.len() == 1 {
                            out.push(member_to_mention_target(srv_matches[0], tok));
                        } else {
                            ambiguous.push(AmbiguousMention {
                                token: tok.to_string(),
                                candidates: srv_matches
                                    .iter()
                                    .map(|m| {
                                        format_member_candidate(
                                            m,
                                            workspaces,
                                            sessions,
                                            servers,
                                            local_node_id,
                                        )
                                    })
                                    .collect(),
                            });
                        }
                        continue;
                    }
                    if parts.len() == 3 {
                        if let Some(tab_num) = parse_numbered(parts[2], 't') {
                            let tab_matches: Vec<&TeamMember> = srv_matches
                                .iter()
                                .copied()
                                .filter(|m| {
                                    find_live_pane_for_member(m, team.kind, sessions)
                                        .iter()
                                        .any(|s| s.tab_num == tab_num)
                                })
                                .collect();
                            let picked = if !tab_matches.is_empty() {
                                tab_matches
                            } else {
                                std::mem::take(&mut srv_matches)
                            };
                            if picked.len() == 1 {
                                out.push(MentionTarget::Tab {
                                    server_id: picked[0].server_id.clone(),
                                    workspace_id: picked[0].workspace_id.clone(),
                                    tab_id: format!("t{tab_num}"),
                                    label: format!("@{tok}"),
                                });
                            } else {
                                ambiguous.push(AmbiguousMention {
                                    token: tok.to_string(),
                                    candidates: picked
                                        .iter()
                                        .map(|m| {
                                            format_member_candidate(
                                                m,
                                                workspaces,
                                                sessions,
                                                servers,
                                                local_node_id,
                                            )
                                        })
                                        .collect(),
                                });
                            }
                            continue;
                        }
                        if let Some(pane_num) = parse_numbered(parts[2], 'p') {
                            let pane_matches: Vec<&PaneRecord> = srv_matches
                                .iter()
                                .flat_map(|m| find_live_pane_for_member(m, team.kind, sessions))
                                .filter(|s| s.pane_num == pane_num)
                                .collect();
                            if pane_matches.len() == 1 {
                                let sess = pane_matches[0];
                                out.push(MentionTarget::Pane {
                                    server_id: sess.server_id.clone(),
                                    pane_id: sess.id.clone(),
                                    label: format!("@{tok}"),
                                });
                            } else if pane_matches.len() > 1 {
                                ambiguous.push(AmbiguousMention {
                                    token: tok.to_string(),
                                    candidates: pane_matches
                                        .iter()
                                        .map(|s| {
                                            format_pane_candidate(
                                                s,
                                                workspaces,
                                                servers,
                                                local_node_id,
                                            )
                                        })
                                        .collect(),
                                });
                            }
                            continue;
                        }
                    }
                    if parts.len() == 4
                        && let (Some(tab_num), Some(pane_num)) =
                            (parse_numbered(parts[2], 't'), parse_numbered(parts[3], 'p'))
                    {
                        let pane_matches: Vec<&PaneRecord> = srv_matches
                            .iter()
                            .flat_map(|m| find_live_pane_for_member(m, team.kind, sessions))
                            .filter(|s| s.tab_num == tab_num && s.pane_num == pane_num)
                            .collect();
                        if pane_matches.len() == 1 {
                            let sess = pane_matches[0];
                            out.push(MentionTarget::Pane {
                                server_id: sess.server_id.clone(),
                                pane_id: sess.id.clone(),
                                label: format!("@{tok}"),
                            });
                        } else if pane_matches.len() > 1 {
                            ambiguous.push(AmbiguousMention {
                                token: tok.to_string(),
                                candidates: pane_matches
                                    .iter()
                                    .map(|s| {
                                        format_pane_candidate(s, workspaces, servers, local_node_id)
                                    })
                                    .collect(),
                            });
                        }
                        continue;
                    }
                }
            }

            // Try `<head>/tY/pZ` (where `<head>` is an alias, unique `wN`, or unique ws name)
            if parts.len() >= 3
                && let (Some(tab_num), Some(pane_num)) = (
                    parse_numbered(parts[parts.len() - 2], 't'),
                    parse_numbered(parts[parts.len() - 1], 'p'),
                )
            {
                let head = parts[..parts.len() - 2].join("/");
                match find_members_by_head(&head, team, sessions, workspaces) {
                    MemberMatch::One(member) => {
                        if let Some(sess) = find_live_pane_for_member(member, team.kind, sessions)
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
                    MemberMatch::Ambiguous(ms) => {
                        ambiguous.push(AmbiguousMention {
                            token: tok.to_string(),
                            candidates: ms
                                .iter()
                                .map(|m| {
                                    format_member_candidate(
                                        m,
                                        workspaces,
                                        sessions,
                                        servers,
                                        local_node_id,
                                    )
                                })
                                .collect(),
                        });
                        continue;
                    }
                    MemberMatch::None => {}
                }
            }

            // Try `<head>/tY` or `<head>/pZ`
            let head = parts[..parts.len() - 1].join("/");
            let tail = parts[parts.len() - 1];
            if parse_numbered(tail, 't').is_some() || parse_numbered(tail, 'p').is_some() {
                match find_members_by_head(&head, team, sessions, workspaces) {
                    MemberMatch::One(member) => {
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
                            && let Some(sess) =
                                find_live_pane_for_member(member, team.kind, sessions)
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
                    MemberMatch::Ambiguous(ms) => {
                        ambiguous.push(AmbiguousMention {
                            token: tok.to_string(),
                            candidates: ms
                                .iter()
                                .map(|m| {
                                    format_member_candidate(
                                        m,
                                        workspaces,
                                        sessions,
                                        servers,
                                        local_node_id,
                                    )
                                })
                                .collect(),
                        });
                        continue;
                    }
                    MemberMatch::None => {}
                }
            }
        }

        // Priority 3: Short address `@pZ`, `@tY`, `@wN` (ONLY when unique among Team members).
        if let Some(pane_num) = parse_numbered(tok, 'p') {
            let matches: Vec<&PaneRecord> = team_live_panes(team, sessions)
                .into_iter()
                .filter(|s| s.pane_num == pane_num)
                .collect();
            if matches.len() == 1 {
                let sess = matches[0];
                out.push(MentionTarget::Pane {
                    server_id: sess.server_id.clone(),
                    pane_id: sess.id.clone(),
                    label: format!("@p{pane_num}"),
                });
                continue;
            } else if matches.len() > 1 {
                ambiguous.push(AmbiguousMention {
                    token: tok.to_string(),
                    candidates: matches
                        .iter()
                        .map(|s| format_pane_candidate(s, workspaces, servers, local_node_id))
                        .collect(),
                });
                continue;
            }
        }

        if let Some(tab_num) = parse_numbered(tok, 't') {
            let mut seen_ws_tab: std::collections::BTreeSet<(String, u32)> =
                std::collections::BTreeSet::new();
            let matches: Vec<&PaneRecord> = team_live_panes(team, sessions)
                .into_iter()
                .filter(|s| s.tab_num == tab_num)
                .filter(|s| seen_ws_tab.insert((s.workspace_key().to_string(), s.tab_num)))
                .collect();
            if matches.len() == 1 {
                let sess = matches[0];
                out.push(MentionTarget::Tab {
                    server_id: sess.server_id.clone(),
                    workspace_id: sess.workspace_key().to_string(),
                    tab_id: format!("t{tab_num}"),
                    label: format!("@t{tab_num}"),
                });
                continue;
            } else if matches.len() > 1 {
                ambiguous.push(AmbiguousMention {
                    token: tok.to_string(),
                    candidates: matches
                        .iter()
                        .map(|s| format_pane_candidate(s, workspaces, servers, local_node_id))
                        .collect(),
                });
                continue;
            }
        }

        // Priority 3 (`@wN`) & Priority 4 (workspace display name `@foo`)
        match find_members_by_head(tok, team, sessions, workspaces) {
            MemberMatch::One(member) => {
                out.push(member_to_mention_target(member, tok));
            }
            MemberMatch::Ambiguous(ms) => {
                ambiguous.push(AmbiguousMention {
                    token: tok.to_string(),
                    candidates: ms
                        .iter()
                        .map(|m| {
                            format_member_candidate(m, workspaces, sessions, servers, local_node_id)
                        })
                        .collect(),
                });
            }
            MemberMatch::None => {}
        }
    }

    if !ambiguous.is_empty() {
        return Err(ambiguous);
    }
    Ok(out)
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

pub(crate) fn member_matches_pane(member: &TeamMember, s: &PaneRecord) -> bool {
    if let Some(sid) = member.pane_id.as_deref().filter(|s| !s.is_empty()) {
        s.id == sid
    } else {
        s.workspace_key() == member.workspace_id
    }
}

fn is_live_pane(s: &PaneRecord) -> bool {
    s.status.is_live()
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

enum MemberMatch<'a> {
    None,
    One(&'a TeamMember),
    Ambiguous(Vec<&'a TeamMember>),
}

fn member_to_mention_target(member: &TeamMember, tok: &str) -> MentionTarget {
    let label = if !member.alias.is_empty() {
        format!("@{}", member.alias)
    } else {
        format!("@{tok}")
    };
    if let Some(sid) = member.pane_id.as_deref().filter(|s| !s.is_empty()) {
        MentionTarget::Pane {
            server_id: member.server_id.clone(),
            pane_id: sid.to_string(),
            label,
        }
    } else {
        MentionTarget::Workspace {
            server_id: member.server_id.clone(),
            workspace_id: member.workspace_id.clone(),
            label,
        }
    }
}

fn member_workspace_num(
    m: &TeamMember,
    workspaces: &[tmate_domain::WorkspaceRecord],
    sessions: &[PaneRecord],
) -> Option<u32> {
    workspaces
        .iter()
        .find(|w| w.id == m.workspace_id && w.workspace_num > 0)
        .map(|w| w.workspace_num)
        .or_else(|| {
            sessions
                .iter()
                .find(|s| s.workspace_key() == m.workspace_id && s.workspace_num > 0)
                .map(|s| s.workspace_num)
        })
}

fn server_slug_for_id(
    server_id: &str,
    servers: &[tmate_domain::ServerRecord],
    local_node_id: &str,
) -> String {
    let is_local = server_id == "local" || server_id == local_node_id;
    if let Some(srv) = servers.iter().find(|s| {
        s.id == server_id
            || s.node_id.as_deref() == Some(server_id)
            || (is_local && (s.id == "local" || s.is_local_alias))
    }) {
        if let Some(slug) = srv.server_slug.as_deref().filter(|s| !s.trim().is_empty()) {
            return slug.to_string();
        }
        if !srv.display_name.trim().is_empty() && srv.display_name != "local" {
            return srv.display_name.clone();
        }
        return srv.id.clone();
    }
    if is_local {
        "local".to_string()
    } else {
        server_id.to_string()
    }
}

fn server_matches_slug(
    server_id: &str,
    slug: &str,
    servers: &[tmate_domain::ServerRecord],
    local_node_id: &str,
) -> bool {
    if server_id.eq_ignore_ascii_case(slug) {
        return true;
    }
    let is_local = server_id == "local" || server_id == local_node_id;
    if is_local && slug.eq_ignore_ascii_case("local") {
        return true;
    }
    servers.iter().any(|s| {
        let same_srv = s.id == server_id
            || s.node_id.as_deref() == Some(server_id)
            || (is_local && (s.id == "local" || s.is_local_alias));
        same_srv
            && (s
                .server_slug
                .as_deref()
                .is_some_and(|sl| sl.eq_ignore_ascii_case(slug))
                || s.display_name.eq_ignore_ascii_case(slug)
                || s.id.eq_ignore_ascii_case(slug))
    })
}

fn format_member_candidate(
    m: &TeamMember,
    workspaces: &[tmate_domain::WorkspaceRecord],
    sessions: &[PaneRecord],
    servers: &[tmate_domain::ServerRecord],
    local_node_id: &str,
) -> String {
    let name = workspaces
        .iter()
        .find(|w| w.id == m.workspace_id && !w.name.trim().is_empty())
        .map(|w| w.name.as_str())
        .or_else(|| {
            sessions
                .iter()
                .find(|s| {
                    s.workspace_key() == m.workspace_id && !s.workspace_name.trim().is_empty()
                })
                .map(|s| s.workspace_name.as_str())
        })
        .unwrap_or(if !m.alias.is_empty() {
            m.alias.as_str()
        } else {
            m.workspace_id.as_str()
        });
    let srv = server_slug_for_id(&m.server_id, servers, local_node_id);
    match member_workspace_num(m, workspaces, sessions) {
        Some(w_num) => format!("{name} · {srv}/w{w_num}"),
        None => format!("{name} · {srv}"),
    }
}

fn format_pane_candidate(
    s: &PaneRecord,
    workspaces: &[tmate_domain::WorkspaceRecord],
    servers: &[tmate_domain::ServerRecord],
    local_node_id: &str,
) -> String {
    let ws_key = s.workspace_key();
    let name = workspaces
        .iter()
        .find(|w| w.id == ws_key && !w.name.trim().is_empty())
        .map(|w| w.name.as_str())
        .unwrap_or(if !s.workspace_name.trim().is_empty() {
            s.workspace_name.as_str()
        } else {
            ws_key
        });
    let srv = server_slug_for_id(&s.server_id, servers, local_node_id);
    let w_num = workspaces
        .iter()
        .find(|w| w.id == ws_key && w.workspace_num > 0)
        .map(|w| w.workspace_num)
        .unwrap_or(s.workspace_num);
    if w_num > 0 {
        format!("{name} · {srv}/w{w_num}")
    } else {
        format!("{name} · {srv}")
    }
}

/// Resolve a member head token (alias, unique `wN`, or unique workspace display name).
fn find_members_by_head<'a>(
    tok: &str,
    team: &'a Team,
    sessions: &[PaneRecord],
    workspaces: &[tmate_domain::WorkspaceRecord],
) -> MemberMatch<'a> {
    // 1. Exact alias match (case-insensitive)
    let alias_hits: Vec<&TeamMember> = team
        .members
        .iter()
        .filter(|m| !m.alias.is_empty() && m.alias.eq_ignore_ascii_case(tok))
        .collect();
    if alias_hits.len() == 1 {
        return MemberMatch::One(alias_hits[0]);
    } else if alias_hits.len() > 1 {
        return MemberMatch::Ambiguous(alias_hits);
    }

    // 2. `wX` workspace number match (only when unique among Team members)
    if let Some(w_num) = parse_numbered(tok, 'w') {
        let w_hits: Vec<&TeamMember> = team
            .members
            .iter()
            .filter(|m| member_workspace_num(m, workspaces, sessions) == Some(w_num))
            .collect();
        if w_hits.len() == 1 {
            return MemberMatch::One(w_hits[0]);
        } else if w_hits.len() > 1 {
            return MemberMatch::Ambiguous(w_hits);
        }
    }

    // 3. Workspace display name match (only when unique among Team members).
    // Authoritative `WorkspaceRecord.name` is used whenever the workspace record exists;
    // fall back to `PaneRecord.workspace_name` only if no `WorkspaceRecord` is present.
    let name_hits: Vec<&TeamMember> = team
        .members
        .iter()
        .filter(|m| {
            if let Some(ws) = workspaces.iter().find(|w| w.id == m.workspace_id) {
                ws.name.eq_ignore_ascii_case(tok)
            } else {
                sessions.iter().any(|s| {
                    s.workspace_key() == m.workspace_id
                        && s.workspace_name.eq_ignore_ascii_case(tok)
                })
            }
        })
        .collect();
    if name_hits.len() == 1 {
        MemberMatch::One(name_hits[0])
    } else if name_hits.len() > 1 {
        MemberMatch::Ambiguous(name_hits)
    } else {
        MemberMatch::None
    }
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
    fn daemon_startup_arms_team_chat_history_pruner() {
        let lib: String = include_str!("lib.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(lib.contains("team::spawn_team_message_pruner(Arc::clone(&engine));"));
        let team: String = include_str!("team.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let team = &team[..team.find("#[cfg(test)]").unwrap_or(team.len())];
        // The store calls run off the async workers; the interval's first tick is the startup pass.
        assert!(team.contains("spawn_blocking(move||eng.run_low_frequency_maintenance())"));
        let maintenance = &team[team.find("fnrun_low_frequency_maintenance").unwrap()..];
        let maintenance = &maintenance[..maintenance.find("}").unwrap()];
        for call in [
            "self.prune_team_messages_now();",
            "self.prune_team_reports_now();",
            "crate::platform::release_free_heap();",
        ] {
            assert!(maintenance.contains(call), "maintenance must run {call}");
        }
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

        // Idle, NeedsApproval, and WaitingCredential agent panes are still live and MUST
        // resolve for both direct @alias and @all Team Chat dispatches.
        let interactive_team = Team {
            id: "team-interactive".into(),
            name: "Interactive".into(),
            kind: Some(TeamKind::Agent),
            members: vec![
                TeamMember {
                    id: "tm-idle".into(),
                    workspace_id: "ws-idle".into(),
                    pane_id: None,
                    alias: "lead".into(),
                    ..Default::default()
                },
                TeamMember {
                    id: "tm-approval".into(),
                    workspace_id: "ws-approval".into(),
                    pane_id: None,
                    alias: "review".into(),
                    ..Default::default()
                },
                TeamMember {
                    id: "tm-cred".into(),
                    workspace_id: "ws-cred".into(),
                    pane_id: None,
                    alias: "deploy".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let interactive_sessions = vec![
            PaneRecord {
                id: "pane-idle".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-idle".into(),
                workspace_name: "lead".into(),
                runtime: tmate_domain::RuntimeKind::CopilotCli,
                status: PaneStatus::Idle,
                detected_agent: Some("Copilot".into()),
                ..Default::default()
            },
            PaneRecord {
                id: "pane-approval".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-approval".into(),
                workspace_name: "review".into(),
                runtime: tmate_domain::RuntimeKind::CopilotCli,
                status: PaneStatus::NeedsApproval,
                detected_agent: Some("Copilot".into()),
                ..Default::default()
            },
            PaneRecord {
                id: "pane-cred".into(),
                server_id: "node-a".into(),
                workspace_id: "ws-cred".into(),
                workspace_name: "deploy".into(),
                runtime: tmate_domain::RuntimeKind::CopilotCli,
                status: PaneStatus::WaitingCredential,
                detected_agent: Some("Copilot".into()),
                ..Default::default()
            },
        ];
        let mentions_lead = parse_mentions_from_body(
            "@lead next task",
            &interactive_team,
            &interactive_sessions,
            &[],
        );
        let resolved_lead =
            resolve_mention_targets(&mentions_lead, &interactive_team, &interactive_sessions);
        assert_eq!(resolved_lead.len(), 1);
        assert_eq!(resolved_lead[0].1.id, "pane-idle");

        let resolved_all_interactive = resolve_mention_targets(
            &[MentionTarget::All],
            &interactive_team,
            &interactive_sessions,
        );
        assert_eq!(resolved_all_interactive.len(), 3);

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

    #[test]
    fn workspace_name_mention_uses_authoritative_workspace_record_not_stale_pane_cache() {
        let workspaces = vec![
            tmate_domain::WorkspaceRecord {
                id: "ws-1".into(),
                workspace_num: 1,
                name: "bar".into(), // renamed from "foo" -> "bar"
                ..Default::default()
            },
            tmate_domain::WorkspaceRecord {
                id: "ws-2".into(),
                workspace_num: 2,
                name: "foo".into(),
                ..Default::default()
            },
        ];
        // Pane in ws-1 still carries stale `workspace_name == "foo"`.
        let sessions = vec![
            PaneRecord {
                id: "pane-1".into(),
                server_id: "local".into(),
                workspace_id: "ws-1".into(),
                workspace_name: "foo".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                status: PaneStatus::Running,
                ..Default::default()
            },
            PaneRecord {
                id: "pane-2".into(),
                server_id: "local".into(),
                workspace_id: "ws-2".into(),
                workspace_name: "foo".into(),
                workspace_num: 2,
                tab_num: 1,
                pane_num: 1,
                status: PaneStatus::Running,
                ..Default::default()
            },
        ];

        // With both w1 (renamed to bar) and w2 (named foo) in the team, @foo must uniquely
        // resolve to ws-2 rather than becoming ambiguous with ws-1's stale PaneRecord cache.
        let team_both = Team {
            id: "team-rename".into(),
            name: "Rename".into(),
            members: vec![
                TeamMember {
                    id: "m1".into(),
                    server_id: "local".into(),
                    workspace_id: "ws-1".into(),
                    alias: "alpha".into(),
                    ..Default::default()
                },
                TeamMember {
                    id: "m2".into(),
                    server_id: "local".into(),
                    workspace_id: "ws-2".into(),
                    alias: "beta".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let m_both = parse_mentions_from_body("@foo ping", &team_both, &sessions, &workspaces);
        assert!(
            matches!(
                m_both.as_slice(),
                [MentionTarget::Workspace { workspace_id, .. }] if workspace_id == "ws-2"
            ),
            "expected @foo to uniquely resolve to ws-2, got {m_both:?}"
        );

        // When only ws-1 (renamed to bar) is in the team, @foo must NOT match stale ws-1.
        let team_only_w1 = Team {
            members: vec![team_both.members[0].clone()],
            ..team_both
        };
        let m_only_w1 =
            parse_mentions_from_body("@foo ping", &team_only_w1, &sessions, &workspaces);
        assert!(
            m_only_w1.is_empty(),
            "expected @foo not to match renamed ws-1 via stale PaneRecord.workspace_name, got {m_only_w1:?}"
        );
    }
}
