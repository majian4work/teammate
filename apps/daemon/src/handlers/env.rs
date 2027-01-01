use crate::*;

/// In-memory runtime state for the Mesh-wide shared user settings document (Track A).
///
/// Secret storage invariant (A5):
/// - Nodes where the user has locally edited settings (`is_holder == true`, persisted in
///   `meta["user_settings_is_holder"]`) persist the **entire merged `doc`** to
///   `meta["user_settings_doc"]` and update it on every sync.
/// - Non-editing nodes (`is_holder == false`) NEVER write `.env` values to SQLite (`meta` or
///   `causal_events`). They hold `doc` strictly in memory and start in `WaitingForClient` after a
///   restart until any online holder syncs over paired mTLS.
#[derive(Debug, Default)]
pub struct SharedUserSettingsState {
    pub doc: tmate_domain::SharedUserSettingsDoc,
    pub hydrated: bool,
    pub is_holder: bool,
    pub last_hlc: tmate_domain::HlcTimestamp,
    /// Last accepted `(source_instance_id, generation)` per `(kind, source_node_id)` for A2
    /// monotonic `SyncDynamicVars` with restart-safe session resets.
    pub last_dynamic_gen: std::collections::HashMap<
        (tmate_domain::DynamicCredentialKind, String),
        (Option<String>, u64),
    >,
    /// Retired `source_instance_id`s per `(kind, source_node_id)` so replayed frames from a
    /// previous boot session cannot reset the watermark.
    pub retired_dynamic_instances: std::collections::HashMap<
        (tmate_domain::DynamicCredentialKind, String),
        std::collections::HashSet<String>,
    >,
    /// Generations sealed by clears from instances other than the one in `last_dynamic_gen`
    /// (with no active source): each refuses only that instance's older tokens and never
    /// promotes or retires another instance, whatever order restarted instances' clears land in.
    pub sealed_dynamic_instances: std::collections::HashMap<
        (tmate_domain::DynamicCredentialKind, String),
        std::collections::HashMap<String, u64>,
    >,
    /// Which `source_node_id` pushed the currently active `cred_proxy_state.dynamic_vars` per kind.
    pub active_dynamic_sources:
        std::collections::HashMap<tmate_domain::DynamicCredentialKind, String>,
    /// True once this node has pushed `GithubCli` dynamic vars to peers as the designated source;
    /// used to push an explicit empty unset when this node stops being source.
    pub was_dynamic_gh_source: bool,
    /// Peer node ids this node currently serves `GH_TOKEN` to (first provider in their order).
    pub gh_push_targets: std::collections::BTreeSet<String>,
    /// Peer `NodeId`s that received non-empty `GH_TOKEN` from this node and must get an
    /// explicit empty clear once this node stops serving them (kept while a peer is offline,
    /// dropped once it is forgotten).
    pub gh_pushed_peers: std::collections::HashSet<String>,
    /// Last synced `doc.revision` per online peer `server_id` (cleared when peer goes offline).
    pub peer_doc_sync_rev: std::collections::HashMap<String, u64>,
    /// `GH_TOKEN` push state per peer `NodeId`, kept apart from the doc sync bookkeeping above
    /// (`peer_doc_sync_rev` / `peer_env_sync_gen`): a failed or rejected push is never recorded
    /// as synced there, and a backed-off push never resends `SyncUserSettings`. Entries of peers
    /// that are offline or no longer known are dropped every round.
    pub gh_push_state: std::collections::HashMap<String, GhPushState>,
    /// Generation of the explicit clear owed to a peer `NodeId` until it is acknowledged: a
    /// retried clear resends the same generation instead of bumping the global one, so its
    /// backoff and every peer's doc sync are not re-triggered by the retry itself.
    pub gh_pending_clears: std::collections::HashMap<String, u64>,
    /// Latest `SyncDynamicVars` operation sent per peer `NodeId` (from `gh_push_op_seq`): only
    /// the reply to that operation is committed (and removes the entry), so a late reply to an
    /// older push never overwrites the outcome of a newer one.
    pub gh_push_ops: std::collections::HashMap<String, u64>,
    pub gh_push_op_seq: u64,
}

/// Outcome of the last `GH_TOKEN` (`SyncDynamicVars`) decision for one peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GhPushState {
    /// The peer holds what this node decided at `generation` on the peer's doc at `doc_rev`
    /// (`serve`: a token was pushed; otherwise nothing was owed, or a clear was delivered). A
    /// newer doc (e.g. the peer revoked and re-authorized this source) re-decides and resends.
    Synced {
        generation: u64,
        serve: bool,
        doc_rev: u64,
    },
    /// The last push failed in transport or was refused for another reason than the provider
    /// order: retried next round, never counted as synced.
    Retry,
    /// The peer's provider order (the authority) ranks another node first.
    Backoff(GhPushRejection),
}

/// Reason fragment of the receiver's deterministic "another provider ranks first" refusal
/// (`handle_incoming_sync_dynamic_vars`). Only this refusal is backed off.
pub(crate) const GH_NOT_FIRST_PROVIDER_REJECT: &str = "is not the first available provider";

fn stale_dynamic_gen_reject(
    generation: u64,
    prev_gen: u64,
    kind: tmate_domain::DynamicCredentialKind,
) -> String {
    format!("stale dynamic vars generation {generation} <= {prev_gen} for {kind:?}")
}

/// `(sent, held)` of a [`stale_dynamic_gen_reject`] reason: the receiver already holds a push
/// from this same source instance at generation `held >= sent`.
pub(crate) fn parse_stale_dynamic_gen_reject(reason: &str) -> Option<(u64, u64)> {
    let rest = reason.strip_prefix("stale dynamic vars generation ")?;
    let (sent, rest) = rest.split_once(" <= ")?;
    let held = rest.split(' ').next()?;
    Some((sent.parse().ok()?, held.parse().ok()?))
}

/// Backoff record for a deterministic `SyncDynamicVars` rejection from one peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhPushRejection {
    pub reason: String,
    /// What the refused decision was made on: a newer generation or doc revision re-decides.
    pub generation: u64,
    pub doc_rev: u64,
    pub online_nodes: std::collections::BTreeSet<String>,
    pub attempts: u32,
    pub retry_at: std::time::Instant,
}

impl GhPushRejection {
    pub(crate) const BASE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);
    pub(crate) const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(120);

    pub(crate) fn backoff(attempts: u32) -> std::time::Duration {
        Self::BASE_BACKOFF
            .saturating_mul(1u32 << attempts.saturating_sub(1).min(8))
            .min(Self::MAX_BACKOFF)
    }

    fn same_basis(&self, basis: &GhPushBasis<'_>) -> bool {
        self.generation == basis.generation
            && self.doc_rev == basis.doc_rev
            && &self.online_nodes == basis.online_nodes
    }

    /// Whether the rejected push should be retried now: the backoff expired, or the generation,
    /// the doc or this node's view of online nodes changed since.
    pub(crate) fn retry_due(&self, now: std::time::Instant, basis: &GhPushBasis<'_>) -> bool {
        now >= self.retry_at || !self.same_basis(basis)
    }

    /// The record after another rejection: attempts keep growing only while the reason and
    /// the basis stay the same.
    pub(crate) fn next(
        prev: Option<&Self>,
        reason: String,
        basis: &GhPushBasis<'_>,
        now: std::time::Instant,
    ) -> Self {
        let attempts = match prev {
            Some(r) if r.reason == reason && r.same_basis(basis) => r.attempts.saturating_add(1),
            _ => 1,
        };
        Self {
            reason,
            generation: basis.generation,
            doc_rev: basis.doc_rev,
            online_nodes: basis.online_nodes.clone(),
            attempts,
            retry_at: now + Self::backoff(attempts),
        }
    }
}

/// What a `GH_TOKEN` push decision depends on besides the peer itself.
pub struct GhPushBasis<'a> {
    pub generation: u64,
    pub doc_rev: u64,
    pub online_nodes: &'a std::collections::BTreeSet<String>,
}

/// One peer of a [`TmatedEngine::sync_peer_envs`] round whose `GH_TOKEN` push is decided.
struct GhPushTarget<'a> {
    peer_node_id: &'a str,
    /// Revision of this node's doc the peer is confirmed to hold: a refusal made while the
    /// peer lacked a newer `peer_doc` is re-decided as soon as that doc is confirmed.
    confirmed_doc_rev: u64,
    peer_addr: &'a str,
    peer_doc: &'a tmate_domain::SharedUserSettingsDoc,
    servers: &'a [tmate_domain::ServerRecord],
    current_gen: u64,
    online_nodes: &'a std::collections::BTreeSet<String>,
    force: bool,
}

impl SharedUserSettingsState {
    /// Drops the active `kind` source after this node revoked it (not on that source's own
    /// clear), lowering the source's accepted generation by one: once authorized again, a
    /// resend of the revoked generation is applied instead of refused as stale (which its
    /// sender would take as delivered), while older frames stay refused.
    pub(crate) fn revoke_dynamic_source(&mut self, kind: tmate_domain::DynamicCredentialKind) {
        if let Some(src) = self.active_dynamic_sources.remove(&kind)
            && let Some((_, generation)) = self.last_dynamic_gen.get_mut(&(kind, src))
        {
            *generation = generation.saturating_sub(1);
        }
    }

    pub fn load_initial(store: &Store, local_node_id: &str, local_label: &str) -> Self {
        let mut state = Self {
            last_hlc: tmate_domain::HlcTimestamp::now(local_node_id),
            ..Default::default()
        };
        let is_holder = store
            .get_meta("user_settings_is_holder")
            .ok()
            .flatten()
            .as_deref()
            == Some("1");
        if let Some(raw) = store.get_meta("user_settings_doc").ok().flatten()
            && let Ok(doc) = serde_json::from_str::<tmate_domain::SharedUserSettingsDoc>(&raw)
        {
            if let Some(max_hlc) = doc.max_settings_hlc() {
                state.last_hlc = state.last_hlc.merge(&max_hlc, local_node_id);
            }
            state.doc = doc;
            state.hydrated = true;
            state.is_holder = true;
            return state;
        }
        // Upgrade from N-1 where this node already had a local `dotenv_config`:
        // only treat it as an editing holder if it actually contains user edits.
        if let Some(raw) = store.get_meta("dotenv_config").ok().flatten()
            && let Ok(legacy) = serde_json::from_str::<tmate_domain::DotenvConfig>(&raw)
        {
            let has_content = !legacy.raw_dotenv.trim().is_empty()
                || !legacy.server_overrides.is_empty()
                || !legacy.server_disabled_keys.is_empty()
                || !legacy.disabled_servers.is_empty()
                || !legacy.enabled
                || legacy.generation > 0;
            if has_content || is_holder {
                let stamp = tmate_domain::LwwStamp::new(
                    state.last_hlc.tick(local_node_id),
                    local_node_id,
                    local_label,
                );
                state.doc.apply_legacy_dotenv_diff(
                    &legacy,
                    |sid| {
                        if sid == "local" {
                            local_node_id.to_string()
                        } else {
                            store
                                .get_server(sid)
                                .ok()
                                .flatten()
                                .and_then(|s| s.node_id)
                                .unwrap_or_else(|| sid.to_string())
                        }
                    },
                    stamp,
                );
                state.hydrated = true;
                state.is_holder = true;
                let _ = store.set_meta("user_settings_is_holder", "1");
                if let Ok(json) = serde_json::to_string(&state.doc) {
                    let _ = store.set_meta("user_settings_doc", &json);
                }
            }
        }
        state
    }

    pub fn next_stamp(&mut self, node_id: &str, editor_label: &str) -> tmate_domain::LwwStamp {
        self.last_hlc = self.last_hlc.tick(node_id);
        tmate_domain::LwwStamp::new(self.last_hlc.clone(), node_id, editor_label)
    }

    /// Stamp for this node's own presence entry that supersedes `floor` (its current entry, or
    /// a copy of it seen in a peer's doc). The regular clock is used when it is already past the
    /// floor; otherwise the stamp is the floor's successor, local to this entry so a peer's
    /// echo never drags the clock of every other setting forward. `None` when the floor cannot
    /// be superseded at all (saturated).
    pub fn own_presence_stamp(
        &mut self,
        node_id: &str,
        editor_label: &str,
        floor: Option<&tmate_domain::LwwStamp>,
    ) -> Option<tmate_domain::LwwStamp> {
        let regular = self.next_stamp(node_id, editor_label);
        let Some(floor) = floor.filter(|f| !regular.supersedes(f)) else {
            return Some(regular);
        };
        let (wall_ms, logical) = match floor.hlc.logical.checked_add(1) {
            Some(logical) => (floor.hlc.wall_ms, logical),
            None => (floor.hlc.wall_ms.checked_add(1)?, 0),
        };
        Some(tmate_domain::LwwStamp::new(
            tmate_domain::HlcTimestamp {
                wall_ms,
                logical,
                node_id: node_id.to_string(),
            },
            node_id,
            editor_label,
        ))
    }
}

/// How far ahead of this node's clock a peer's copy of its own presence may be stamped and still
/// be superseded by re-stamping: covers a clock set back or a fast peer, never a forged stamp.
const MAX_PRESENCE_ECHO_LEAD_MS: i64 = 7 * 24 * 60 * 60 * 1000;

impl TmatedEngine {
    pub(crate) fn local_editor_label(&self) -> String {
        let slug = self.mesh.local_server_slug();
        if !slug.trim().is_empty() {
            return slug;
        }
        self.store
            .get_server("local")
            .ok()
            .flatten()
            .map(|s| s.display_name)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.node_id.clone())
    }

    pub(crate) fn resolve_server_node_id(&self, server_id: &str) -> String {
        if server_id == "local" || server_id == self.node_id {
            return self.node_id.clone();
        }
        self.store
            .get_server(server_id)
            .ok()
            .flatten()
            .and_then(|s| s.node_id)
            .unwrap_or_else(|| server_id.to_string())
    }

    pub(crate) fn resolve_node_id_to_server_id(&self, node_id: &str) -> String {
        if node_id == self.node_id || node_id == "local" {
            return "local".to_string();
        }
        self.store
            .list_servers()
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(node_id))
            .map(|s| s.id)
            .unwrap_or_else(|| node_id.to_string())
    }

    /// Persist the entire merged `SharedUserSettingsDoc` ONLY if this node is an editing holder (A5).
    /// Non-editing nodes remain strictly memory-only.
    pub(crate) fn persist_user_settings_if_holder(&self, state: &SharedUserSettingsState) {
        if !state.is_holder {
            return;
        }
        let _ = self.store.set_meta("user_settings_is_holder", "1");
        if let Ok(json) = serde_json::to_string(&state.doc) {
            let _ = self.store.set_meta("user_settings_doc", &json);
        }
        // Keep legacy `dotenv_config` aligned on holder nodes for rollback safety.
        let legacy = state
            .doc
            .to_legacy_dotenv_config(|nid| self.resolve_node_id_to_server_id(nid));
        if let Ok(json) = serde_json::to_string(&legacy) {
            let _ = self.store.set_meta("dotenv_config", &json);
        }
    }

    pub(crate) fn build_shared_user_settings_view(&self) -> tmate_domain::SharedUserSettingsView {
        let (doc, hydrated) = {
            let guard = self.user_settings.read().expect("user_settings lock");
            (guard.doc.clone(), guard.hydrated)
        };
        let availability = if hydrated {
            tmate_domain::UserSettingsAvailability::Available
        } else {
            tmate_domain::UserSettingsAvailability::WaitingForClient
        };
        let has_local_backup = self
            .store
            .get_meta("dotenv_config_local_backup")
            .ok()
            .flatten()
            .is_some_and(|v| !v.trim().is_empty());

        let servers = self.store.list_servers().unwrap_or_default();
        let mut source_online = BTreeMap::new();
        for (kind, entry) in &doc.dynamic_creds {
            if entry.deleted {
                continue;
            }
            if let Some(src_node) = entry.value.effective_preferred() {
                let online = if src_node == self.node_id {
                    true
                } else {
                    servers.iter().any(|s| {
                        s.node_id.as_deref() == Some(src_node) && s.status == ServerStatus::Online
                    })
                };
                source_online.insert(*kind, online);
            }
        }

        tmate_domain::SharedUserSettingsView {
            doc,
            availability,
            has_local_backup,
            source_online,
        }
    }

    pub(crate) fn load_dotenv_config(&self) -> tmate_domain::DotenvConfig {
        let guard = self.user_settings.read().expect("user_settings lock");
        guard
            .doc
            .to_legacy_dotenv_config(|nid| self.resolve_node_id_to_server_id(nid))
    }

    pub(crate) fn handle_get_dotenv_config(&self) -> ClientResponse {
        ClientResponse::DotenvConfig(self.load_dotenv_config())
    }

    pub(crate) fn handle_get_shared_user_settings(&self) -> ClientResponse {
        ClientResponse::SharedUserSettings(Box::new(self.build_shared_user_settings_view()))
    }

    /// Apply a targeted per-key LWW patch from Desktop/CLI, mark this node as an editing holder
    /// (A5), materialize local `.env`, and sync to online Mesh peers.
    pub(crate) async fn handle_update_shared_user_settings(
        &self,
        mut patch: tmate_domain::SharedUserSettingsPatch,
    ) -> ClientResponse {
        for setting in patch.dynamic_creds.values_mut() {
            // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 peers read source_node_id only)
            if let Some(pref) = setting.preferred_node_id.clone() {
                setting.source_node_id = Some(pref);
            }
        }
        let editor_label = self.local_editor_label();
        let dyn_changed = !patch.dynamic_creds.is_empty();
        {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            let stamp = guard.next_stamp(&self.node_id, &editor_label);
            guard.doc.apply_patch(patch, stamp);
            guard.hydrated = true;
            guard.is_holder = true;
            let _ = self.store.set_meta("user_settings_mesh_synced", "1");
            self.persist_user_settings_if_holder(&guard);
        }

        // Keep local SQLite `dynamic_credentials` toggle aligned with the shared doc for UI/status.
        if dyn_changed {
            self.sync_local_dynamic_cred_store_from_doc();
            self.on_dynamic_cred_state_changed();
        }

        self.apply_local_shared_env_to_proxy();
        self.remote_env_generation.fetch_add(1, Ordering::SeqCst);
        self.sync_peer_envs(true).await;
        if dyn_changed {
            self.refresh_dynamic_gh_token_and_sync(true).await;
        }

        let view = self.build_shared_user_settings_view();
        self.emit_event(
            "env.dotenv_updated",
            "user_settings",
            format!("Shared user settings v{} updated", view.doc.revision),
            serde_json::json!({ "revision": view.doc.revision }),
        );
        ClientResponse::SharedUserSettings(Box::new(view))
    }

    /// Merge the archived local `.env` backup into the Mesh-wide document with fresh LWW stamps.
    pub(crate) async fn handle_import_local_settings_backup(&self) -> ClientResponse {
        let Some(raw) = self
            .store
            .get_meta("dotenv_config_local_backup")
            .ok()
            .flatten()
        else {
            return ClientResponse::SharedUserSettings(Box::new(
                self.build_shared_user_settings_view(),
            ));
        };
        let Ok(backup) = serde_json::from_str::<tmate_domain::DotenvConfig>(&raw) else {
            let _ = self.store.set_meta("dotenv_config_local_backup", "");
            return ClientResponse::SharedUserSettings(Box::new(
                self.build_shared_user_settings_view(),
            ));
        };

        let editor_label = self.local_editor_label();
        {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            let stamp = guard.next_stamp(&self.node_id, &editor_label);
            guard.doc.apply_legacy_dotenv_diff(
                &backup,
                |sid| self.resolve_server_node_id(sid),
                stamp,
            );
            guard.hydrated = true;
            guard.is_holder = true;
            let _ = self.store.set_meta("user_settings_mesh_synced", "1");
            self.persist_user_settings_if_holder(&guard);
        }
        let _ = self.store.set_meta("dotenv_config_local_backup", "");
        self.apply_local_shared_env_to_proxy();
        self.remote_env_generation.fetch_add(1, Ordering::SeqCst);
        self.sync_peer_envs(true).await;
        let view = self.build_shared_user_settings_view();
        self.emit_event(
            "env.dotenv_updated",
            "user_settings",
            "Imported local .env backup into shared user settings",
            serde_json::json!({ "revision": view.doc.revision }),
        );
        ClientResponse::SharedUserSettings(Box::new(view))
    }

    /// Legacy `SaveDotenvConfig` adapter (A4): diffs incoming `DotenvConfig` against the current
    /// `SharedUserSettingsDoc` and assigns new stamps ONLY to keys that actually changed.
    pub(crate) async fn handle_save_dotenv_config(
        &self,
        config: tmate_domain::DotenvConfig,
    ) -> ClientResponse {
        let editor_label = self.local_editor_label();
        let resulting_legacy = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            let stamp = guard.next_stamp(&self.node_id, &editor_label);
            guard.doc.apply_legacy_dotenv_diff(
                &config,
                |sid| self.resolve_server_node_id(sid),
                stamp,
            );
            guard.hydrated = true;
            guard.is_holder = true;
            let _ = self.store.set_meta("user_settings_mesh_synced", "1");
            self.persist_user_settings_if_holder(&guard);
            guard
                .doc
                .to_legacy_dotenv_config(|nid| self.resolve_node_id_to_server_id(nid))
        };

        let parsed_vars = resulting_legacy.parsed_vars();
        self.apply_local_shared_env_to_proxy();

        self.remote_env_generation
            .fetch_max(resulting_legacy.generation, Ordering::SeqCst);
        self.remote_env_generation.fetch_add(1, Ordering::SeqCst);
        self.sync_peer_envs(true).await;

        self.emit_event(
            "env.dotenv_updated",
            "dotenv",
            format!(
                "Dotenv v{} saved ({} vars, {})",
                resulting_legacy.generation,
                parsed_vars.len(),
                if resulting_legacy.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            serde_json::json!({
                "generation": resulting_legacy.generation,
                "enabled": resulting_legacy.enabled,
                "var_count": parsed_vars.len(),
                "disabled_servers": resulting_legacy.disabled_servers,
            }),
        );
        ClientResponse::DotenvConfig(resulting_legacy)
    }

    /// Handle incoming `MeshFrame::SyncUserSettings` over paired mTLS.
    /// Merges per-key LWW in memory; persists ONLY on holder nodes (A5).
    /// When a joining node has pre-existing unsynced local `dotenv_config`, Mesh doc wins and the
    /// local copy is archived to `meta["dotenv_config_local_backup"]` for the UI "Import" action.
    ///
    /// `sender_node_id` is the mTLS-authenticated peer: only its own `node_creds` entry is
    /// accepted, before anything (including the local HLC) is derived from the document.
    pub(crate) fn handle_incoming_sync_user_settings(
        &self,
        sender_node_id: Option<&str>,
        incoming: tmate_domain::SharedUserSettingsDoc,
    ) -> tmate_domain::SharedUserSettingsDoc {
        self.merge_incoming_user_settings(sender_node_id, incoming)
            .0
    }

    /// [`Self::handle_incoming_sync_user_settings`] that also returns the local revision the
    /// document was merged into, and whether this node's own presence was re-stamped (see
    /// [`Self::restamp_own_presence_over`]) — a revision the sender does not hold yet.
    fn merge_incoming_user_settings(
        &self,
        sender_node_id: Option<&str>,
        mut incoming: tmate_domain::SharedUserSettingsDoc,
    ) -> (tmate_domain::SharedUserSettingsDoc, u64, bool) {
        // The sender's copy of this node's own presence is never merged, but tells whether
        // the Mesh still holds an older-valued entry that out-stamps the current one.
        let own_copy = incoming
            .node_creds
            .get(&self.node_id)
            .filter(|e| e.stamp.node_id == self.node_id)
            .cloned();
        incoming.retain_sender_node_creds(sender_node_id);
        let mut changed = false;
        let (merged, base_rev, restamped) = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            let base_rev = guard.doc.revision;
            // Always advance local HLC against the maximum observed incoming stamp (M4) so
            // subsequent edits on a slow/clock-skewed node strictly supersede observed edits.
            if let Some(max_hlc) = incoming.max_settings_hlc() {
                guard.last_hlc = guard.last_hlc.merge(&max_hlc, &self.node_id);
            }
            let already_mesh_synced = self
                .store
                .get_meta("user_settings_mesh_synced")
                .ok()
                .flatten()
                .as_deref()
                == Some("1");
            let incoming_has_user_edits = incoming.has_user_authored_entries();
            if incoming_has_user_edits
                && !already_mesh_synced
                && guard.is_holder
                && !guard.doc.is_empty()
            {
                // Joining node with pre-existing local settings: Mesh doc wins, keep local backup.
                let local_legacy = guard
                    .doc
                    .to_legacy_dotenv_config(|nid| self.resolve_node_id_to_server_id(nid));
                if let Ok(json) = serde_json::to_string(&local_legacy) {
                    let _ = self.store.set_meta("dotenv_config_local_backup", &json);
                }
                // Presence is per-node state, not a user setting: keep what is known locally
                // and merge only the sender's own entry.
                let mut presence = tmate_domain::SharedUserSettingsDoc {
                    node_creds: std::mem::take(&mut guard.doc.node_creds),
                    ..Default::default()
                };
                presence.merge_from(&incoming);
                guard.doc = incoming.clone();
                guard.doc.node_creds = presence.node_creds;
                guard.hydrated = true;
                changed = true;
            } else if !incoming.is_empty() || !incoming.node_creds.is_empty() {
                let became_hydrated = incoming_has_user_edits && !guard.hydrated;
                changed = guard.doc.merge_from(&incoming) || became_hydrated;
                if incoming_has_user_edits {
                    guard.hydrated = true;
                }
            }
            if incoming_has_user_edits {
                let _ = self.store.set_meta("user_settings_mesh_synced", "1");
            }
            let restamped =
                own_copy.is_some_and(|copy| self.restamp_own_presence_over(&mut guard, &copy));
            changed |= restamped;
            if changed {
                self.persist_user_settings_if_holder(&guard);
            }
            (guard.doc.clone(), base_rev, restamped)
        };

        if changed {
            self.sync_local_dynamic_cred_store_from_doc();
            self.apply_local_shared_env_to_proxy();
            self.on_dynamic_cred_state_changed();
            self.emit_event(
                "env.dotenv_updated",
                "user_settings",
                format!("Synced shared user settings v{}", merged.revision),
                serde_json::json!({ "revision": merged.revision }),
            );
        }
        (merged, base_rev, restamped)
    }

    /// A peer's copy of this node's own presence whose stamp is not older than the local entry
    /// yet carries another value (a restarted node lost its HLC, the clock went back, or a fast
    /// peer pushed its HLC ahead before): the current presence would never win the Mesh-wide
    /// LWW, so e.g. a logout would never revoke the old token. Re-stamp only that entry past
    /// the copy (an unsigned echo never moves the clock of other settings). A copy stamped
    /// further ahead of this node's clock than any real skew ([`MAX_PRESENCE_ECHO_LEAD_MS`]) is
    /// ignored, so an absurd or near-saturated echo can never use up the stamps left for
    /// this node's later presence changes.
    fn restamp_own_presence_over(
        &self,
        state: &mut SharedUserSettingsState,
        copy: &tmate_domain::LwwEntry<tmate_domain::NodeCredPresence>,
    ) -> bool {
        let horizon = chrono::Utc::now()
            .timestamp_millis()
            .saturating_add(MAX_PRESENCE_ECHO_LEAD_MS);
        if copy.stamp.hlc.wall_ms > horizon {
            return false;
        }
        let Some(own) = state.doc.node_creds.get(&self.node_id) else {
            return false;
        };
        if (own.value == copy.value && own.deleted == copy.deleted)
            || own.stamp.supersedes(&copy.stamp)
        {
            return false;
        }
        let mut entry = own.clone();
        let Some(stamp) =
            state.own_presence_stamp(&self.node_id, &entry.stamp.editor_label, Some(&copy.stamp))
        else {
            return false;
        };
        entry.stamp = stamp;
        state.doc.node_creds.insert(self.node_id.clone(), entry);
        state.doc.revision += 1;
        true
    }

    /// Handle incoming `MeshFrame::SyncDynamicVars` over paired mTLS (A2):
    /// - Strictly verifies mTLS `authenticated_peer_node_id == source_node_id`
    /// - Strictly verifies `doc.dynamic_cred(kind)` is enabled AND its `source_node_id` matches
    ///   `authenticated_peer_node_id`
    /// - Enforces strictly monotonic `generation` per `(kind, source_node_id)`
    /// - Writes to the dedicated `dynamic_vars` slot (never clobbering `.env`!)
    pub(crate) fn handle_incoming_sync_dynamic_vars(
        &self,
        authenticated_peer_node_id: Option<&str>,
        kind: tmate_domain::DynamicCredentialKind,
        source_node_id: &str,
        source_instance_id: Option<&str>,
        vars: BTreeMap<String, String>,
        generation: u64,
    ) -> Result<u64, String> {
        let Some(auth_id) = authenticated_peer_node_id else {
            return Err("unauthenticated peer cannot push dynamic vars".into());
        };
        if auth_id != source_node_id {
            return Err(format!(
                "mTLS peer '{auth_id}' cannot spoof dynamic credential source_node_id '{source_node_id}'"
            ));
        }

        if kind != tmate_domain::DynamicCredentialKind::GithubCli {
            return Err(format!("dynamic vars are not relayed for {kind:?}"));
        }
        let locally_available = self.local_cred_available(kind);
        let servers = self.store.list_servers().unwrap_or_default();
        let current_proxy_gen = || {
            self.cred_proxy_state
                .read()
                .expect("cred proxy state lock")
                .dotenv_generation
        };
        let next_gen = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            let key = (kind, auth_id.to_string());
            let clean_inst = source_instance_id.map(str::trim).filter(|s| !s.is_empty());
            // An explicit clear only ever removes what that same peer instance pushed earlier
            // (a legacy token without an instance belongs to any instance of its node). Any
            // other clear — e.g. one that overtook its token on another stream, or a late one
            // from an instance the receiver never saw — removes nothing and only seals its own
            // instance's generation, so that instance's older token arriving later is refused.
            let clears_active = guard.active_dynamic_sources.get(&kind).map(String::as_str)
                == Some(auth_id)
                && match guard.last_dynamic_gen.get(&key) {
                    Some((Some(active_inst), _)) => clean_inst == Some(active_inst.as_str()),
                    Some((None, _)) | None => true,
                };
            let seal_only = vars.is_empty() && !clears_active;
            if !vars.is_empty() {
                if !guard.doc.dynamic_cred(kind).is_some_and(|s| s.enabled) {
                    return Err(format!("{kind:?} is not enabled across the Mesh"));
                }
                if locally_available {
                    return Err(format!(
                        "{kind:?} is available locally; a relayed login never overrides it"
                    ));
                }
                let first = guard
                    .doc
                    .ordered_remote_providers(kind, &self.node_id, |n| {
                        n == auth_id || self.node_online_in(n, &servers)
                    })
                    .into_iter()
                    .next();
                if first.as_deref() != Some(auth_id) {
                    return Err(format!(
                        "peer '{auth_id}' is not the first available provider for {kind:?}"
                    ));
                }
            }
            if seal_only {
                let sealed = match (clean_inst, guard.last_dynamic_gen.get(&key)) {
                    (Some(inst), _)
                        if generation == 0
                            || guard
                                .retired_dynamic_instances
                                .get(&key)
                                .is_some_and(|set| set.contains(inst)) =>
                    {
                        true
                    }
                    (Some(inst), Some((Some(prev_inst), prev_gen))) if prev_inst == inst => {
                        generation <= *prev_gen
                    }
                    (Some(inst), _) => {
                        // Not the known instance: seal this instance alone.
                        let seals = guard
                            .sealed_dynamic_instances
                            .entry(key.clone())
                            .or_default();
                        if seals.get(inst).is_none_or(|&g| generation > g) {
                            if seals.len() >= 32
                                && !seals.contains_key(inst)
                                && let Some(lowest) = seals
                                    .iter()
                                    .min_by_key(|(_, g)| **g)
                                    .map(|(i, _)| i.clone())
                            {
                                seals.remove(&lowest);
                            }
                            seals.insert(inst.to_string(), generation);
                        }
                        true
                    }
                    // An instance-less clear can never vouch for a known instance.
                    (None, Some((Some(_), _))) => true,
                    (None, Some((None, prev_gen))) => generation <= *prev_gen,
                    (None, None) => false,
                };
                // Already sealed at least as high (or a dead instance): nothing to record.
                if sealed {
                    return Ok(current_proxy_gen());
                }
            }
            if let Some(inst) = clean_inst {
                if guard
                    .retired_dynamic_instances
                    .get(&key)
                    .is_some_and(|set| set.contains(inst))
                {
                    return Err(format!(
                        "retired dynamic vars source_instance_id '{inst}' rejected for {kind:?}"
                    ));
                }
                if generation == 0 {
                    return Err(format!(
                        "invalid dynamic vars generation 0 for {kind:?} (instance '{inst}')"
                    ));
                }
                if let Some(&sealed_gen) = guard
                    .sealed_dynamic_instances
                    .get(&key)
                    .and_then(|seals| seals.get(inst))
                    && generation <= sealed_gen
                {
                    return Err(stale_dynamic_gen_reject(generation, sealed_gen, kind));
                }
                match guard.last_dynamic_gen.get(&key).cloned() {
                    Some((Some(prev_inst), prev_gen)) if prev_inst == inst => {
                        if generation <= prev_gen {
                            return Err(stale_dynamic_gen_reject(generation, prev_gen, kind));
                        }
                    }
                    Some((Some(old_inst), _)) => {
                        let retired = guard
                            .retired_dynamic_instances
                            .entry(key.clone())
                            .or_default();
                        if retired.len() >= 32 {
                            retired.clear();
                        }
                        retired.insert(old_inst);
                    }
                    Some((None, _)) | None => {}
                }
                guard
                    .last_dynamic_gen
                    .insert(key, (Some(inst.to_string()), generation));
            } else {
                let prev_gen = guard
                    .last_dynamic_gen
                    .get(&key)
                    .map(|(_, g)| *g)
                    .unwrap_or(0);
                if generation <= prev_gen {
                    return Err(stale_dynamic_gen_reject(generation, prev_gen, kind));
                }
                guard.last_dynamic_gen.insert(key, (None, generation));
            }
            if seal_only {
                return Ok(current_proxy_gen());
            }
            if vars.is_empty() {
                guard.active_dynamic_sources.remove(&kind);
            } else {
                guard
                    .active_dynamic_sources
                    .insert(kind, auth_id.to_string());
            }
            // Same critical section as the source check above: a concurrent re-authorization
            // can never leave `active_dynamic_sources` and the effective token out of step.
            // Lock order: `user_settings` → `cred_proxy_state`.
            #[cfg(test)]
            tests::run_before_dynamic_proxy_write(&self.node_id);
            let mut proxy = self
                .cred_proxy_state
                .write()
                .expect("cred proxy state lock");
            let effective_gen = generation.max(proxy.dotenv_generation.saturating_add(1));
            proxy.set_dynamic_vars(vars, effective_gen);
            effective_gen
        };
        let _ = write_dotenv_gen_file(&self.config.data_dir, next_gen);
        Ok(next_gen)
    }

    // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 rolling upgrade receiver when sender lacks SyncUserSettings)
    pub(crate) fn handle_sync_remote_dotenv(
        &self,
        enabled: bool,
        vars: BTreeMap<String, String>,
        generation: u64,
    ) -> ClientResponse {
        // Once this node has a hydrated `SharedUserSettingsDoc`, ignore legacy full-slot pushes
        // from N-1 peers so they cannot overwrite the Mesh-wide LWW document.
        if self
            .user_settings
            .read()
            .expect("user_settings lock")
            .hydrated
        {
            return ClientResponse::Ok {
                message: "ignored legacy SyncRemoteDotenv (shared user settings active)".into(),
            };
        }
        let next_gen = {
            let mut guard = self
                .cred_proxy_state
                .write()
                .expect("cred proxy state lock");
            guard.dotenv_enabled = enabled;
            let effective_gen = generation.max(guard.dotenv_generation.saturating_add(1));
            let active_vars = if enabled { vars } else { BTreeMap::new() };
            guard.set_dotenv_vars(active_vars, effective_gen);
            effective_gen
        };
        let _ = write_dotenv_gen_file(&self.config.data_dir, next_gen);
        ClientResponse::Ok {
            message: format!("synced dotenv v{next_gen}"),
        }
    }

    pub(crate) fn sync_local_dynamic_cred_store_from_doc(&self) {
        let doc = self
            .user_settings
            .read()
            .expect("user_settings lock")
            .doc
            .clone();
        let Ok(mut list) = self.store.list_dynamic_credentials() else {
            return;
        };
        for cred in &mut list {
            if let Some(setting) = doc.dynamic_cred(cred.kind)
                && cred.enabled != setting.enabled
            {
                cred.enabled = setting.enabled;
                let _ = self.store.upsert_dynamic_credential(cred);
            }
        }
    }

    pub(crate) fn is_dynamic_gh_source_and_enabled(&self) -> bool {
        let doc = self
            .user_settings
            .read()
            .expect("user_settings lock")
            .doc
            .dynamic_cred(tmate_domain::DynamicCredentialKind::GithubCli)
            .cloned();
        self.gh_source_enabled_for(doc.as_ref())
    }

    /// [`Self::is_dynamic_gh_source_and_enabled`] for a `GithubCli` setting read under a
    /// `user_settings` guard the caller already holds.
    fn gh_source_enabled_for(
        &self,
        doc_setting: Option<&tmate_domain::DynamicCredSetting>,
    ) -> bool {
        let local_detected = self
            .store
            .list_dynamic_credentials()
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.kind == tmate_domain::DynamicCredentialKind::GithubCli)
            .map(|c| (c.enabled, c.detected_locally))
            .unwrap_or((false, false));

        let enabled = match doc_setting {
            Some(setting) => setting.enabled,
            None => local_detected.0,
        };
        enabled && self.local_cred_available(tmate_domain::DynamicCredentialKind::GithubCli)
    }

    /// Update the in-memory ephemeral dynamic credential map forwarded to remote peers.
    /// Returns `(changed, effective_generation)`.
    pub fn set_forwarded_dynamic_vars(&self, vars: BTreeMap<String, String>) -> (bool, u64) {
        let mut us = self.user_settings.write().expect("user_settings lock");
        self.set_forwarded_dynamic_vars_locked(&mut us, vars)
    }

    /// [`Self::set_forwarded_dynamic_vars`] under a held `user_settings` write guard (lock order:
    /// `user_settings` → `forwarded_dynamic_vars` → `cred_proxy_state`).
    fn set_forwarded_dynamic_vars_locked(
        &self,
        us: &mut SharedUserSettingsState,
        vars: BTreeMap<String, String>,
    ) -> (bool, u64) {
        let mut guard = self
            .forwarded_dynamic_vars
            .write()
            .expect("forwarded_dynamic_vars lock");
        if *guard == vars {
            return (false, self.remote_env_generation.load(Ordering::SeqCst));
        }
        let has_gh_token = vars.contains_key("GH_TOKEN");
        *guard = vars;
        drop(guard);

        // If this node is actively providing an ephemeral `GH_TOKEN` and no explicit
        // `GithubCli` source is recorded yet in the in-memory `SharedUserSettingsDoc`,
        // bind this node as the source with a minimal stamp (`HlcTimestamp::default()`)
        // and WITHOUT setting `hydrated` or `is_holder`. Any real user setting Mesh-wide
        // (wall_ms > 0) always supersedes it, and an unhydrated node will never ignore
        // N-1 `SyncRemoteDotenv` or push an empty env to N-1 peers.
        if has_gh_token {
            let editor_label = self.local_editor_label();
            if us
                .doc
                .dynamic_cred(tmate_domain::DynamicCredentialKind::GithubCli)
                .is_none()
            {
                let minimal_stamp = tmate_domain::LwwStamp::new(
                    tmate_domain::HlcTimestamp::default(),
                    &self.node_id,
                    &editor_label,
                );
                let mut patch = tmate_domain::SharedUserSettingsPatch::default();
                patch.dynamic_creds.insert(
                    tmate_domain::DynamicCredentialKind::GithubCli,
                    tmate_domain::DynamicCredSetting {
                        enabled: true,
                        source_node_id: Some(self.node_id.clone()),
                        source_label: Some(editor_label),
                        preferred_node_id: Some(self.node_id.clone()),
                        ..Default::default()
                    },
                );
                us.doc.apply_patch(patch, minimal_stamp);
            }
        }

        let next_gen = self
            .remote_env_generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        (true, next_gen)
    }

    /// Sync the Mesh-wide `SharedUserSettingsDoc` (memory-only on non-editing peers) and, if this
    /// node is the designated dynamic credential source, push ephemeral `GH_TOKEN` via
    /// `MeshFrame::SyncDynamicVars`.
    ///
    /// A1 rolling upgrade: when an N-1 peer replies `Unsupported` to `SyncUserSettings`, fall back
    /// to pushing **that peer's materialized env** (`global + peer's own override`) via
    /// `ClientRequest::SyncRemoteDotenv`.
    pub async fn sync_peer_envs(&self, force_all: bool) {
        self.publish_local_cred_presence().await;
        let (doc, doc_rev, hydrated) = {
            let guard = self.user_settings.read().expect("user_settings lock");
            (guard.doc.clone(), guard.doc.revision, guard.hydrated)
        };
        #[cfg(test)]
        tests::run_before_stop_source_check(&self.node_id);
        let (dyn_is_source, stopped_being_source) = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            // Decided under the lock that every vars change holds: a concurrent restore that
            // already wrote a new token is seen here, never cleared by this round.
            let dyn_is_source = self.gh_source_enabled_for(
                guard
                    .doc
                    .dynamic_cred(tmate_domain::DynamicCredentialKind::GithubCli),
            );
            let stopped = if !dyn_is_source && guard.was_dynamic_gh_source {
                guard.was_dynamic_gh_source = false;
                // Emptied and re-generationed under `user_settings` (lock order:
                // `user_settings` → `forwarded_dynamic_vars`), like every other vars change: a
                // concurrent push never pairs the empty vars with the old generation.
                self.forwarded_dynamic_vars
                    .write()
                    .expect("forwarded_dynamic_vars lock")
                    .clear();
                self.remote_env_generation.fetch_add(1, Ordering::SeqCst);
                true
            } else {
                false
            };
            (dyn_is_source, stopped)
        };
        let dyn_vars = self
            .forwarded_dynamic_vars
            .read()
            .expect("forwarded_dynamic_vars lock")
            .clone();
        let Ok(servers) = self.store.list_servers() else {
            return;
        };
        let gh_targets: std::collections::BTreeSet<String> = if dyn_is_source {
            servers
                .iter()
                .filter(|s| s.id != "local" && s.status == ServerStatus::Online)
                .filter_map(|s| s.node_id.clone())
                .filter(|n| self.gh_should_serve_peer(&doc, n, &servers))
                .collect()
        } else {
            Default::default()
        };
        let gh_targets_changed = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            if guard.gh_push_targets != gh_targets {
                guard.gh_push_targets = gh_targets;
                true
            } else {
                false
            }
        };
        if gh_targets_changed {
            self.remote_env_generation.fetch_add(1, Ordering::SeqCst);
        }
        let current_gen = self.remote_env_generation.load(Ordering::SeqCst);
        let online_nodes: std::collections::BTreeSet<String> = servers
            .iter()
            .filter(|s| s.id != "local" && s.status == ServerStatus::Online)
            .filter_map(|s| s.node_id.clone())
            .collect();
        let now = std::time::Instant::now();

        // (server_id, node_id, addr, doc_due)
        let mut targets: Vec<(String, String, String, bool)> = Vec::new();
        {
            let mut synced_rev = self.user_settings.write().expect("user_settings lock");
            let mut synced_legacy = self
                .peer_env_sync_gen
                .lock()
                .expect("peer_env_sync_gen lock");
            // Forgotten, unknown and offline peers leave no push state behind; a clear is still
            // owed to an offline peer, but not to a forgotten one.
            synced_rev
                .gh_push_state
                .retain(|node_id, _| online_nodes.contains(node_id));
            synced_rev
                .gh_pushed_peers
                .retain(|node_id| servers.iter().any(|s| s.node_id.as_ref() == Some(node_id)));
            let owed = synced_rev.gh_pushed_peers.clone();
            synced_rev
                .gh_pending_clears
                .retain(|node_id, _| owed.contains(node_id));
            let basis = GhPushBasis {
                generation: current_gen,
                doc_rev,
                online_nodes: &online_nodes,
            };
            for srv in &servers {
                if srv.id == "local" {
                    continue;
                }
                if srv.status != ServerStatus::Online {
                    synced_rev.peer_doc_sync_rev.remove(&srv.id);
                    synced_legacy.remove(&srv.id);
                    continue;
                }
                let doc_due = force_all
                    || stopped_being_source
                    || !hydrated
                    || synced_rev.peer_doc_sync_rev.get(&srv.id) != Some(&doc_rev)
                    || synced_legacy.get(&srv.id) != Some(&current_gen);
                // A peer without push state is decided on its next doc sync; afterwards the push
                // is retried on its own, without resending the doc.
                let gh_due = srv
                    .node_id
                    .as_ref()
                    .and_then(|n| synced_rev.gh_push_state.get(n))
                    .is_some_and(|st| match st {
                        // A newer doc is already due as a doc sync, which then re-decides the
                        // push (`Synced` carries the doc revision it was decided on).
                        GhPushState::Synced { generation, .. } => *generation != current_gen,
                        GhPushState::Retry => true,
                        GhPushState::Backoff(r) => r.retry_due(now, &basis),
                    });
                if !doc_due && !gh_due {
                    continue;
                }
                // Settings and credentials go only to a peer known by identity: every send below
                // is pinned to this NodeId, whatever node the address maps to by then.
                if let Some(peer_node_id) = srv.node_id.clone().filter(|id| !id.is_empty())
                    && let Some(peer_addr) = self.peer_mesh_addr(&srv.id)
                {
                    targets.push((srv.id.clone(), peer_node_id, peer_addr, doc_due));
                }
            }
        }

        for (srv_id, peer_node_id, peer_addr, doc_due) in targets {
            let (peer_doc, confirmed_doc_rev) = if doc_due {
                let frame = MeshFrame::SyncUserSettings {
                    doc: Box::new(doc.clone()),
                };
                match self
                    .mesh
                    .send_frame_to_node(&peer_addr, Some(&peer_node_id), &frame)
                    .await
                {
                    Ok(MeshFrame::SyncUserSettings { doc: remote_doc }) => {
                        // The pinned mTLS handshake proved the reply comes from `peer_node_id`,
                        // the node every decision below (presence, serving, pushes) is made for.
                        let (merged, base_rev, restamped) =
                            self.merge_incoming_user_settings(Some(&peer_node_id), *remote_doc);
                        // The peer holds what was sent merged with its own reply. The local doc
                        // after the merge is that too, unless something else was merged in
                        // while the request was in flight, or this node's own presence had to be
                        // re-stamped over the peer's copy: then only the sent revision is known
                        // to the peer, and the next round resends.
                        let peer_rev = if base_rev == doc_rev && !restamped {
                            merged.revision
                        } else {
                            doc_rev
                        };
                        self.user_settings
                            .write()
                            .expect("user_settings lock")
                            .peer_doc_sync_rev
                            .insert(srv_id.clone(), peer_rev);
                        self.peer_env_sync_gen
                            .lock()
                            .expect("peer_env_sync_gen lock")
                            .insert(srv_id.clone(), current_gen);
                        (merged, peer_rev)
                    }
                    Ok(MeshFrame::Unsupported { .. }) => {
                        // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 rolling upgrade fallback for peers without SyncUserSettings)
                        if hydrated {
                            let (enabled_for_peer, mut peer_vars) =
                                doc.materialize_env_for_node(&peer_node_id);
                            if dyn_is_source {
                                for (k, v) in &dyn_vars {
                                    peer_vars.entry(k.clone()).or_insert_with(|| v.clone());
                                }
                            }
                            let resp = self
                                .forward_request_to_node(
                                    &peer_addr,
                                    &peer_node_id,
                                    ClientRequest::SyncRemoteDotenv {
                                        enabled: enabled_for_peer,
                                        vars: peer_vars,
                                        generation: current_gen,
                                    },
                                )
                                .await;
                            if matches!(resp, ClientResponse::Ok { .. }) {
                                self.peer_env_sync_gen
                                    .lock()
                                    .expect("peer_env_sync_gen lock")
                                    .insert(srv_id, current_gen);
                            }
                        }
                        continue;
                    }
                    _ => continue,
                }
            } else {
                (doc.clone(), doc_rev)
            };
            self.push_gh_dynamic_vars(GhPushTarget {
                peer_node_id: &peer_node_id,
                confirmed_doc_rev,
                peer_addr: &peer_addr,
                peer_doc: &peer_doc,
                servers: &servers,
                current_gen,
                online_nodes: &online_nodes,
                force: force_all,
            })
            .await;
        }
    }

    /// Push (or clear) `GH_TOKEN` to one peer as `peer_doc` decides, recording the outcome in
    /// [`SharedUserSettingsState::gh_push_state`].
    async fn push_gh_dynamic_vars(&self, t: GhPushTarget<'_>) {
        // Push ephemeral dynamic vars ONLY to peers this node serves (the peer has no local
        // login and this node is first in its provider order); send an explicit empty clear to
        // peers it stopped serving.
        let serve = self.is_dynamic_gh_source_and_enabled()
            && self.gh_should_serve_peer(t.peer_doc, t.peer_node_id, t.servers);
        let basis = GhPushBasis {
            generation: t.current_gen,
            doc_rev: t.confirmed_doc_rev,
            online_nodes: t.online_nodes,
        };
        let (vars, generation, decided_gen, op, was_pushed) = {
            let mut us = self.user_settings.write().expect("user_settings lock");
            let was_pushed = us.gh_pushed_peers.contains(t.peer_node_id);
            let synced = GhPushState::Synced {
                generation: t.current_gen,
                serve,
                doc_rev: t.peer_doc.revision,
            };
            if !serve && !was_pushed {
                us.gh_pending_clears.remove(t.peer_node_id);
                us.gh_push_state.insert(t.peer_node_id.to_string(), synced);
                return;
            }
            match us.gh_push_state.get(t.peer_node_id) {
                _ if t.force => {}
                Some(st) if *st == synced => return,
                Some(GhPushState::Backoff(r))
                    if !r.retry_due(std::time::Instant::now(), &basis) =>
                {
                    return;
                }
                _ => {}
            }
            // Read the vars and their generation together under `user_settings`, which every
            // vars change holds while it bumps the generation: one generation of this instance
            // never carries two different tokens, so a "stale" refusal proves delivery.
            let (vars, generation, decided_gen) = if serve {
                us.gh_pending_clears.remove(t.peer_node_id);
                let vars = self
                    .forwarded_dynamic_vars
                    .read()
                    .expect("forwarded_dynamic_vars lock")
                    .clone();
                let g = self.remote_env_generation.load(Ordering::SeqCst).max(1);
                (vars, g, t.current_gen)
            } else if let Some(&g) = us.gh_pending_clears.get(t.peer_node_id) {
                // A retry of the clear still owed: same frame, same generation.
                (BTreeMap::new(), g, t.current_gen)
            } else {
                // Two steps: the clear takes a fresh generation and later pushes use a strictly
                // higher one, so neither is rejected as stale. The decision is then based on
                // the generation after the bump, so it is not re-decided for the bump alone.
                let g = self
                    .remote_env_generation
                    .fetch_add(2, Ordering::SeqCst)
                    .saturating_add(1);
                us.gh_pending_clears.insert(t.peer_node_id.to_string(), g);
                (BTreeMap::new(), g, t.current_gen.max(g.saturating_add(1)))
            };
            us.gh_push_op_seq += 1;
            let op = us.gh_push_op_seq;
            us.gh_push_ops.insert(t.peer_node_id.to_string(), op);
            if !vars.is_empty() {
                // Owed from the moment the token may reach the peer: a clear decided while this
                // push is in flight, or after its ack got lost or superseded, is still sent.
                us.was_dynamic_gh_source = true;
                us.gh_pushed_peers.insert(t.peer_node_id.to_string());
            }
            (vars, generation, decided_gen, op, was_pushed)
        };
        let basis = GhPushBasis {
            generation: decided_gen,
            ..basis
        };
        let pushed_token = !vars.is_empty();
        let dyn_frame = MeshFrame::SyncDynamicVars {
            kind: tmate_domain::DynamicCredentialKind::GithubCli,
            source_node_id: self.node_id.clone(),
            source_instance_id: Some(self.instance_id.clone()),
            vars,
            generation,
        };
        let reply = self
            .mesh
            .send_frame_to_node(t.peer_addr, Some(t.peer_node_id), &dyn_frame)
            .await;
        #[cfg(test)]
        tests::before_gh_push_commit(t.peer_node_id, pushed_token).await;
        let mut us = self.user_settings.write().expect("user_settings lock");
        if us.gh_push_ops.get(t.peer_node_id) != Some(&op) {
            // A newer push to this peer was sent meanwhile (or the peer was forgotten): its
            // reply decides; this one must not undo its owed clear or overwrite its state.
            tracing::debug!(peer = %t.peer_node_id, "superseded SyncDynamicVars reply dropped");
            return;
        }
        us.gh_push_ops.remove(t.peer_node_id);
        let outcome = match reply {
            Ok(MeshFrame::Heartbeat { .. }) => Ok(()),
            // The peer already holds this push (its ack was lost) or a newer one from this
            // instance: delivered. A newer generation here re-decides next round.
            Ok(MeshFrame::Reject { reason })
                if parse_stale_dynamic_gen_reject(&reason)
                    .is_some_and(|(sent, held)| sent == generation && held >= generation) =>
            {
                tracing::debug!(peer = %t.peer_node_id, %reason, "SyncDynamicVars already held");
                Ok(())
            }
            // The peer's provider order is the authority, and a peer without the frame stays
            // so: back off instead of resending and warning every round.
            Ok(MeshFrame::Reject { reason }) if reason.contains(GH_NOT_FIRST_PROVIDER_REJECT) => {
                Err(Some(reason))
            }
            Ok(MeshFrame::Unsupported { .. }) => {
                Err(Some("peer does not support SyncDynamicVars".to_string()))
            }
            Ok(MeshFrame::Reject { reason }) => {
                tracing::warn!(peer = %t.peer_node_id, %reason, "peer rejected SyncDynamicVars");
                Err(None)
            }
            Ok(other) => {
                tracing::warn!(
                    peer = %t.peer_node_id,
                    reply = ?other,
                    "unexpected reply to SyncDynamicVars"
                );
                Err(None)
            }
            Err(e) => {
                tracing::warn!(
                    peer = %t.peer_node_id,
                    error = %e,
                    "failed to send SyncDynamicVars to peer"
                );
                Err(None)
            }
        };
        // The peer refused this token outright: nothing of it is owed back unless an earlier
        // push already was. A transport error may have lost only the ack: still owed.
        if pushed_token && !was_pushed && matches!(outcome, Err(Some(_))) {
            us.gh_pushed_peers.remove(t.peer_node_id);
        }
        let state = match outcome {
            Ok(()) => {
                if !pushed_token {
                    us.gh_pushed_peers.remove(t.peer_node_id);
                    us.gh_pending_clears.remove(t.peer_node_id);
                }
                GhPushState::Synced {
                    generation: decided_gen,
                    serve,
                    doc_rev: t.peer_doc.revision,
                }
            }
            Err(Some(reason)) => {
                let prev = match us.gh_push_state.get(t.peer_node_id) {
                    Some(GhPushState::Backoff(r)) => Some(r),
                    _ => None,
                };
                let next = GhPushRejection::next(prev, reason, &basis, std::time::Instant::now());
                if next.attempts > 1 {
                    tracing::debug!(
                        peer = %t.peer_node_id,
                        reason = %next.reason,
                        attempts = next.attempts,
                        "peer still refuses SyncDynamicVars"
                    );
                } else {
                    tracing::warn!(
                        peer = %t.peer_node_id,
                        reason = %next.reason,
                        "peer refused SyncDynamicVars"
                    );
                }
                GhPushState::Backoff(next)
            }
            Err(None) => GhPushState::Retry,
        };
        us.gh_push_state.insert(t.peer_node_id.to_string(), state);
    }

    /// Whether this node should push its `GH_TOKEN` to `peer_node_id`: the peer has no local gh
    /// login (per its published presence; none published = no login) and this node is first in
    /// the peer's provider order as seen from here.
    pub(crate) fn gh_should_serve_peer(
        &self,
        doc: &tmate_domain::SharedUserSettingsDoc,
        peer_node_id: &str,
        servers: &[tmate_domain::ServerRecord],
    ) -> bool {
        let kind = tmate_domain::DynamicCredentialKind::GithubCli;
        if doc
            .node_presence(peer_node_id)
            .is_some_and(|p| p.is_available(kind))
        {
            return false;
        }
        doc.ordered_remote_providers(kind, peer_node_id, |n| self.node_online_in(n, servers))
            .first()
            .map(String::as_str)
            == Some(self.node_id.as_str())
    }

    pub(crate) fn apply_local_shared_env_to_proxy(&self) {
        let servers = self.store.list_servers().unwrap_or_default();
        // Held until the proxy is written so the gh source decision and the effective token
        // change atomically (lock order: `user_settings` → `cred_proxy_state`).
        let mut guard = self.user_settings.write().expect("user_settings lock");
        let (local_enabled, local_vars, doc_rev, clear_dynamic_gh) = {
            let (enabled, vars) = guard.doc.materialize_env_for_node(&self.node_id);
            let gh_setting = guard
                .doc
                .dynamic_cred(tmate_domain::DynamicCredentialKind::GithubCli);
            let active_src = guard
                .active_dynamic_sources
                .get(&tmate_domain::DynamicCredentialKind::GithubCli)
                .cloned();
            let kind = tmate_domain::DynamicCredentialKind::GithubCli;
            let still_authorized = match (gh_setting, active_src.as_deref()) {
                (Some(s), Some(src)) if src == self.node_id => {
                    s.enabled && self.local_cred_available(kind)
                }
                (Some(s), Some(src)) => {
                    s.enabled
                        && !self.local_cred_available(kind)
                        && guard
                            .doc
                            .ordered_remote_providers(kind, &self.node_id, |n| {
                                n == src || self.node_online_in(n, &servers)
                            })
                            .first()
                            .map(String::as_str)
                            == Some(src)
                }
                (Some(s), None) => s.enabled,
                (None, _) => false,
            };
            let clear_dyn = if !still_authorized {
                guard.revoke_dynamic_source(kind);
                true
            } else {
                false
            };
            (enabled, vars, guard.doc.revision, clear_dyn)
        };
        let next_gen = {
            let mut proxy = self
                .cred_proxy_state
                .write()
                .expect("cred proxy state lock");
            proxy.dotenv_enabled = local_enabled;
            let effective_gen = doc_rev.max(proxy.dotenv_generation.saturating_add(1));
            let active_vars = if local_enabled {
                local_vars
            } else {
                BTreeMap::new()
            };
            proxy.set_dotenv_vars(active_vars, effective_gen);
            if clear_dynamic_gh && !proxy.dynamic_vars.is_empty() {
                proxy.set_dynamic_vars(BTreeMap::new(), effective_gen);
            }
            effective_gen
        };
        drop(guard);
        let _ = write_dotenv_gen_file(&self.config.data_dir, next_gen);
    }

    /// Re-read the local `gh auth token` strictly in memory when this node is the enabled
    /// `GitHub CLI (gh)` source (or clear it when disabled / logged out), update the dedicated
    /// local `dynamic_vars` proxy slot, and push updates via `SyncDynamicVars` to online peers.
    pub async fn refresh_dynamic_gh_token_and_sync(&self, force_push: bool) {
        let is_source = self.is_dynamic_gh_source_and_enabled();
        let mut next_vars = BTreeMap::new();
        #[cfg(test)]
        let read_token = tests::gh_token_reader();
        #[cfg(not(test))]
        let read_token = tmate_credentials::read_ephemeral_gh_token;
        if is_source && let Ok(Some(tok)) = tokio::task::spawn_blocking(read_token).await {
            next_vars.insert("GH_TOKEN".to_string(), tok);
        }
        let kind = tmate_domain::DynamicCredentialKind::GithubCli;
        // Decide and write under one critical section (lock order: `user_settings` →
        // `forwarded_dynamic_vars` → `cred_proxy_state`) so a concurrent relayed push or toggle
        // cannot interleave.
        #[cfg(test)]
        tests::run_before_gh_refresh_write(&self.node_id);
        let outcome = {
            let mut us = self.user_settings.write().expect("user_settings lock");
            // The token was read across an `await`: if the user disabled gh (or this node stopped
            // being the source) meanwhile, that change already cleared the slots; drop this result.
            if is_source && !self.gh_source_enabled_for(us.doc.dynamic_cred(kind)) {
                None
            } else {
                let (changed, next_gen) =
                    self.set_forwarded_dynamic_vars_locked(&mut us, next_vars.clone());
                let eff_gen = ((is_source && (changed || force_push)) || (!is_source && changed))
                    .then(|| {
                        let clear_stale_local = !is_source
                            && (us.doc.dynamic_cred(kind).is_none_or(|s| !s.enabled)
                        // This node's own login went away: drop its token from local shells.
                        || us.active_dynamic_sources.get(&kind) == Some(&self.node_id));
                        let mut proxy = self
                            .cred_proxy_state
                            .write()
                            .expect("cred proxy state lock");
                        let g = next_gen.max(proxy.dotenv_generation.saturating_add(1));
                        if is_source {
                            if next_vars.is_empty() {
                                us.active_dynamic_sources.remove(&kind);
                            } else {
                                us.active_dynamic_sources.insert(kind, self.node_id.clone());
                            }
                            proxy.set_dynamic_vars(next_vars, g);
                        } else if clear_stale_local {
                            us.revoke_dynamic_source(kind);
                            proxy.set_dynamic_vars(BTreeMap::new(), g);
                        }
                        g
                    });
                Some((changed, eff_gen))
            }
        };
        let Some((changed, eff_gen)) = outcome else {
            return;
        };
        if let Some(eff_gen) = eff_gen {
            let _ = write_dotenv_gen_file(&self.config.data_dir, eff_gen);
        }
        if changed {
            self.emit_event(
                "credentials.updated",
                "gh",
                "GitHub CLI credential status changed",
                serde_json::json!({ "source": "gh" }),
            );
        }
        self.sync_peer_envs(changed || force_push).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type ProxyWriteHook = (String, Box<dyn FnOnce() + Send>);
    static BEFORE_DYNAMIC_PROXY_WRITE: std::sync::Mutex<Option<ProxyWriteHook>> =
        std::sync::Mutex::new(None);

    pub(super) fn run_before_dynamic_proxy_write(node_id: &str) {
        let hook = {
            let mut slot = BEFORE_DYNAMIC_PROXY_WRITE.lock().unwrap();
            if slot.as_ref().is_some_and(|(n, _)| n == node_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, f)) = hook {
            f();
        }
    }

    type GhRefreshHook = (String, Box<dyn FnOnce() + Send>);
    static BEFORE_GH_REFRESH_WRITE: std::sync::Mutex<Option<GhRefreshHook>> =
        std::sync::Mutex::new(None);
    static FAKE_GH_TOKEN: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

    /// Never shell out to the host's `gh` from unit tests.
    pub(super) fn gh_token_reader() -> fn() -> Option<String> {
        || FAKE_GH_TOKEN.lock().unwrap().clone()
    }

    pub(super) fn run_before_gh_refresh_write(node_id: &str) {
        let hook = {
            let mut slot = BEFORE_GH_REFRESH_WRITE.lock().unwrap();
            if slot.as_ref().is_some_and(|(n, _)| n == node_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, f)) = hook {
            f();
        }
    }

    static BEFORE_STOP_SOURCE_CHECK: std::sync::Mutex<Option<GhRefreshHook>> =
        std::sync::Mutex::new(None);

    pub(super) fn run_before_stop_source_check(node_id: &str) {
        let hook = {
            let mut slot = BEFORE_STOP_SOURCE_CHECK.lock().unwrap();
            if slot.as_ref().is_some_and(|(n, _)| n == node_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, f)) = hook {
            f();
        }
    }

    /// `(peer NodeId, reached, release)`: the next clear reply from that peer is held here,
    /// after it arrived and before it is committed.
    type GhCommitGate = (String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static GH_CLEAR_COMMIT_GATE: std::sync::Mutex<Option<GhCommitGate>> =
        std::sync::Mutex::new(None);

    pub(super) async fn before_gh_push_commit(peer_node_id: &str, pushed_token: bool) {
        if pushed_token {
            return;
        }
        let gate = {
            let mut slot = GH_CLEAR_COMMIT_GATE.lock().unwrap();
            if slot.as_ref().is_some_and(|(n, _, _)| n == peer_node_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, reached, release)) = gate {
            reached.notify_one();
            release.notified().await;
        }
    }

    use tmate_domain::{
        DynamicCredSetting, DynamicCredentialKind, EnvOverrideValue, HlcTimestamp, LwwStamp,
        SharedUserSettingsDoc, SharedUserSettingsPatch, UserSettingsAvailability,
    };

    fn test_stamp(wall_ms: i64, node_id: &str) -> LwwStamp {
        LwwStamp::new(
            HlcTimestamp {
                wall_ms,
                logical: 0,
                node_id: node_id.to_string(),
            },
            node_id,
            node_id,
        )
    }

    async fn make_test_engine(name: &str) -> (Arc<TmatedEngine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("cfg"),
            ipc_endpoint: dir
                .path()
                .join(format!("{name}.sock"))
                .to_string_lossy()
                .into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some(name.to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        // Tests must not depend on whether the host running them is logged into gh.
        engine.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        (engine, dir)
    }

    #[tokio::test]
    async fn non_editing_node_holds_synced_env_strictly_in_memory_and_never_writes_disk() {
        let (engine, _dir) = make_test_engine("mem_only").await;
        assert_eq!(
            engine.build_shared_user_settings_view().availability,
            UserSettingsAvailability::WaitingForClient
        );

        let mut incoming = SharedUserSettingsDoc::default();
        incoming.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("TOP_SECRET_API_KEY".into(), Some("sk-123".into()))]),
                server_overrides: BTreeMap::from([(
                    engine.node_id.clone(),
                    BTreeMap::from([(
                        "GPU_SLOT".into(),
                        EnvOverrideValue::Set {
                            value: "cuda:0".into(),
                        },
                    )]),
                )]),
                ..Default::default()
            },
            test_stamp(1000, "node-editor"),
        );

        engine.handle_incoming_sync_user_settings(None, incoming);

        let view = engine.build_shared_user_settings_view();
        assert_eq!(view.availability, UserSettingsAvailability::Available);
        let effective = engine.cred_proxy_state.read().unwrap().effective_vars();
        assert_eq!(
            effective.get("TOP_SECRET_API_KEY").map(String::as_str),
            Some("sk-123")
        );
        assert_eq!(
            effective.get("GPU_SLOT").map(String::as_str),
            Some("cuda:0")
        );

        // A5 secret invariant: non-editing node MUST NOT persist `.env` values to SQLite!
        assert!(
            engine
                .store
                .get_meta("user_settings_doc")
                .unwrap()
                .is_none()
        );
        assert!(engine.store.get_meta("dotenv_config").unwrap().is_none());
        assert!(
            engine
                .store
                .get_meta("user_settings_is_holder")
                .unwrap()
                .is_none()
        );
        let causal = engine
            .store
            .events_missing_for(&tmate_domain::VersionVector::default())
            .unwrap();
        for ev in causal {
            assert!(!ev.payload_json.contains("sk-123"));
            assert!(!ev.payload_json.contains("TOP_SECRET_API_KEY"));
        }
    }

    #[tokio::test]
    async fn editing_holder_node_persists_full_merged_doc_including_remote_keys() {
        let (engine, _dir) = make_test_engine("holder").await;
        let _ = engine
            .handle_update_shared_user_settings(SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("LOCAL_KEY".into(), Some("local-val".into()))]),
                ..Default::default()
            })
            .await;

        let mut remote = SharedUserSettingsDoc::default();
        remote.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("REMOTE_KEY".into(), Some("remote-val".into()))]),
                ..Default::default()
            },
            test_stamp(9_999_999_999_000, "node-other"),
        );
        engine.handle_incoming_sync_user_settings(None, remote);

        let persisted = engine
            .store
            .get_meta("user_settings_doc")
            .unwrap()
            .expect("holder persists merged doc");
        assert!(persisted.contains("LOCAL_KEY"));
        assert!(persisted.contains("REMOTE_KEY"));
    }

    #[tokio::test]
    async fn sync_dynamic_vars_enforces_mtls_source_auth_and_monotonic_generation() {
        let (engine, _dir) = make_test_engine("dyn_auth").await;

        // First set `.env` and configure `node-src` as the authorized GithubCli source.
        let mut doc = SharedUserSettingsDoc::default();
        doc.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("MY_ENV".into(), Some("keep-me".into()))]),
                dynamic_creds: BTreeMap::from([(
                    DynamicCredentialKind::GithubCli,
                    DynamicCredSetting {
                        enabled: true,
                        source_node_id: Some("node-src".into()),
                        source_label: Some("laptop".into()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            test_stamp(1000, "node-src"),
        );
        engine.handle_incoming_sync_user_settings(None, doc);

        let tok1 = BTreeMap::from([("GH_TOKEN".into(), "gho_first".into())]);
        let tok2 = BTreeMap::from([("GH_TOKEN".into(), "gho_second".into())]);

        // Unauthenticated -> rejected
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    None,
                    DynamicCredentialKind::GithubCli,
                    "node-src",
                    Some("inst-1"),
                    tok1.clone(),
                    1,
                )
                .is_err()
        );
        // Spoofed source_node_id -> rejected
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    Some("node-evil"),
                    DynamicCredentialKind::GithubCli,
                    "node-src",
                    Some("inst-1"),
                    tok1.clone(),
                    1,
                )
                .is_err()
        );
        // Non-source authenticated peer -> rejected
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    Some("node-other"),
                    DynamicCredentialKind::GithubCli,
                    "node-other",
                    Some("inst-1"),
                    tok1.clone(),
                    1,
                )
                .is_err()
        );
        // Authorized source with generation 5 -> accepted, and does NOT clobber MY_ENV!
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    Some("node-src"),
                    DynamicCredentialKind::GithubCli,
                    "node-src",
                    Some("inst-1"),
                    tok1.clone(),
                    5,
                )
                .is_ok()
        );
        let eff = engine.cred_proxy_state.read().unwrap().effective_vars();
        assert_eq!(eff.get("MY_ENV").map(String::as_str), Some("keep-me"));
        assert_eq!(eff.get("GH_TOKEN").map(String::as_str), Some("gho_first"));

        // Duplicate/older generation -> rejected
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    Some("node-src"),
                    DynamicCredentialKind::GithubCli,
                    "node-src",
                    Some("inst-1"),
                    tok2.clone(),
                    5,
                )
                .is_err()
        );
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    Some("node-src"),
                    DynamicCredentialKind::GithubCli,
                    "node-src",
                    Some("inst-1"),
                    tok2.clone(),
                    4,
                )
                .is_err()
        );
        // Higher generation -> accepted
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    Some("node-src"),
                    DynamicCredentialKind::GithubCli,
                    "node-src",
                    Some("inst-1"),
                    tok2,
                    6,
                )
                .is_ok()
        );
        assert_eq!(
            engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .get("GH_TOKEN")
                .map(String::as_str),
            Some("gho_second")
        );
    }

    #[tokio::test]
    async fn first_mesh_sync_accepts_only_the_senders_own_presence() {
        let (engine, _dir) = make_test_engine("presence_owner").await;
        let presence = |key: &str| tmate_domain::NodeCredPresence {
            available: BTreeMap::from([(DynamicCredentialKind::SshAgent, true)]),
            ssh_host_keys: vec![tmate_domain::SshHostKeyMapping {
                host_pattern: "github.com".into(),
                public_key: key.into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        {
            let mut guard = engine.user_settings.write().unwrap();
            let st = guard.next_stamp(&engine.node_id, "local");
            guard.doc.apply_patch(
                SharedUserSettingsPatch {
                    global_vars: BTreeMap::from([("LOCAL_ONLY".into(), Some("x".into()))]),
                    ..Default::default()
                },
                st,
            );
            guard
                .doc
                .set_node_presence(presence("key-known"), test_stamp(1000, "node-known"));
            guard.hydrated = true;
            guard.is_holder = true;
        }
        // Far-future stamps on forged entries must not drag the local HLC forward either.
        const FORGED_WALL: i64 = 9_000_000_000_000;
        let mut mesh_doc = SharedUserSettingsDoc::default();
        mesh_doc.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("MESH_KEY".into(), Some("m".into()))]),
                ..Default::default()
            },
            test_stamp(1000, "node-mesh"),
        );
        mesh_doc.set_node_presence(presence("key-mesh"), test_stamp(1000, "node-mesh"));
        mesh_doc.set_node_presence(
            presence("key-forged"),
            test_stamp(FORGED_WALL, "node-known"),
        );
        mesh_doc.set_node_presence(
            presence("key-forged"),
            test_stamp(FORGED_WALL, "node-victim"),
        );
        engine.handle_incoming_sync_user_settings(Some("node-mesh"), mesh_doc);

        let guard = engine.user_settings.read().unwrap();
        let key_of = |n: &str| {
            guard
                .doc
                .node_presence(n)
                .map(|p| p.ssh_host_keys[0].public_key.clone())
        };
        assert_eq!(key_of("node-mesh").as_deref(), Some("key-mesh"));
        assert_eq!(key_of("node-known").as_deref(), Some("key-known"));
        assert_eq!(key_of("node-victim"), None);
        assert!(guard.last_hlc.wall_ms < FORGED_WALL);
        let (_, vars) = guard.doc.materialize_env_for_node(&engine.node_id);
        assert_eq!(vars.get("MESH_KEY").map(String::as_str), Some("m"));
    }

    #[tokio::test]
    async fn joining_node_with_local_dotenv_keeps_backup_and_imports_on_request() {
        let (engine, _dir) = make_test_engine("join_backup").await;
        // Simulate pre-existing unsynced local edit (before joining a Mesh)
        {
            let mut guard = engine.user_settings.write().unwrap();
            let st = guard.next_stamp(&engine.node_id, "local");
            guard.doc.apply_patch(
                SharedUserSettingsPatch {
                    global_vars: BTreeMap::from([("LOCAL_ONLY".into(), Some("from-local".into()))]),
                    ..Default::default()
                },
                st,
            );
            guard.hydrated = true;
            guard.is_holder = true;
        }
        // First Mesh sync arrives: Mesh doc wins, local copy archived as backup.
        let mut mesh_doc = SharedUserSettingsDoc::default();
        mesh_doc.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("MESH_KEY".into(), Some("from-mesh".into()))]),
                ..Default::default()
            },
            test_stamp(1000, "node-mesh"),
        );
        engine.handle_incoming_sync_user_settings(None, mesh_doc);

        let view = engine.build_shared_user_settings_view();
        assert!(view.has_local_backup);
        let (_, vars) = view.doc.materialize_env_for_node(&engine.node_id);
        assert_eq!(vars.get("MESH_KEY").map(String::as_str), Some("from-mesh"));
        assert!(!vars.contains_key("LOCAL_ONLY"));

        // Explicit Import merges backup into Mesh doc and clears backup.
        let _ = engine.handle_import_local_settings_backup().await;
        let view_after = engine.build_shared_user_settings_view();
        assert!(!view_after.has_local_backup);
        let (_, vars_after) = view_after.doc.materialize_env_for_node(&engine.node_id);
        assert_eq!(
            vars_after.get("LOCAL_ONLY").map(String::as_str),
            Some("from-local")
        );
    }

    #[tokio::test]
    async fn disabling_or_switching_github_cli_source_clears_dynamic_vars() {
        let (engine, _dir) = make_test_engine("m1_clear_dyn").await;

        // 1) Configure node-a as enabled GithubCli source and receive GH_TOKEN.
        let mut doc_enable = SharedUserSettingsDoc::default();
        doc_enable.apply_patch(
            SharedUserSettingsPatch {
                dynamic_creds: BTreeMap::from([(
                    DynamicCredentialKind::GithubCli,
                    DynamicCredSetting {
                        enabled: true,
                        source_node_id: Some("node-a".into()),
                        source_label: Some("alpha".into()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            test_stamp(100, "node-a"),
        );
        engine.handle_incoming_sync_user_settings(None, doc_enable);
        engine
            .handle_incoming_sync_dynamic_vars(
                Some("node-a"),
                DynamicCredentialKind::GithubCli,
                "node-a",
                Some("inst-a1"),
                BTreeMap::from([("GH_TOKEN".into(), "gho_from_a".into())]),
                1,
            )
            .expect("node-a dynamic vars accepted");
        assert_eq!(
            engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .get("GH_TOKEN")
                .map(String::as_str),
            Some("gho_from_a")
        );

        // 2) Disabling GithubCli via synced doc immediately clears proxy.dynamic_vars and emits unset.
        let mut doc_disable = SharedUserSettingsDoc::default();
        doc_disable.apply_patch(
            SharedUserSettingsPatch {
                dynamic_creds: BTreeMap::from([(
                    DynamicCredentialKind::GithubCli,
                    DynamicCredSetting {
                        enabled: false,
                        source_node_id: Some("node-a".into()),
                        source_label: Some("alpha".into()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            test_stamp(200, "node-a"),
        );
        engine.handle_incoming_sync_user_settings(None, doc_disable);
        assert!(
            !engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .contains_key("GH_TOKEN"),
            "disabling GithubCli must clear GH_TOKEN immediately"
        );
        assert!(
            engine
                .cred_proxy_state
                .read()
                .unwrap()
                .render_dotenv_shell_script()
                .contains("unset GH_TOKEN"),
            "shell refresh script must emit unset GH_TOKEN after disable"
        );

        // 3) Re-enable with node-a, receive token, then switch source to node-b -> node-a's token cleared.
        let mut doc_reenable = SharedUserSettingsDoc::default();
        doc_reenable.apply_patch(
            SharedUserSettingsPatch {
                dynamic_creds: BTreeMap::from([(
                    DynamicCredentialKind::GithubCli,
                    DynamicCredSetting {
                        enabled: true,
                        source_node_id: Some("node-a".into()),
                        source_label: Some("alpha".into()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            test_stamp(300, "node-a"),
        );
        engine.handle_incoming_sync_user_settings(None, doc_reenable);
        engine
            .handle_incoming_sync_dynamic_vars(
                Some("node-a"),
                DynamicCredentialKind::GithubCli,
                "node-a",
                Some("inst-a1"),
                BTreeMap::from([("GH_TOKEN".into(), "gho_from_a_v2".into())]),
                2,
            )
            .expect("node-a v2 dynamic vars accepted");

        let mut doc_switch = SharedUserSettingsDoc::default();
        doc_switch.apply_patch(
            SharedUserSettingsPatch {
                dynamic_creds: BTreeMap::from([(
                    DynamicCredentialKind::GithubCli,
                    DynamicCredSetting {
                        enabled: true,
                        source_node_id: Some("node-b".into()),
                        source_label: Some("beta".into()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            test_stamp(400, "node-b"),
        );
        engine.handle_incoming_sync_user_settings(None, doc_switch);
        assert!(
            !engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .contains_key("GH_TOKEN"),
            "switching GithubCli source must clear previous source's GH_TOKEN immediately"
        );
    }

    #[tokio::test]
    async fn sync_dynamic_vars_resets_generation_on_source_restart_and_blocks_retired_replay() {
        let (engine, _dir) = make_test_engine("m2_restart_gen").await;
        let mut doc = SharedUserSettingsDoc::default();
        doc.apply_patch(
            SharedUserSettingsPatch {
                dynamic_creds: BTreeMap::from([(
                    DynamicCredentialKind::GithubCli,
                    DynamicCredSetting {
                        enabled: true,
                        source_node_id: Some("node-src".into()),
                        source_label: Some("src".into()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            test_stamp(100, "node-src"),
        );
        engine.handle_incoming_sync_user_settings(None, doc);

        // Boot 1 reaches generation 10.
        engine
            .handle_incoming_sync_dynamic_vars(
                Some("node-src"),
                DynamicCredentialKind::GithubCli,
                "node-src",
                Some("boot-1"),
                BTreeMap::from([("GH_TOKEN".into(), "gho_boot1".into())]),
                10,
            )
            .expect("boot-1 gen 10 accepted");

        // Source restarts (new boot-2 instance_id) and pushes generation 1 (token rotation) -> accepted!
        engine
            .handle_incoming_sync_dynamic_vars(
                Some("node-src"),
                DynamicCredentialKind::GithubCli,
                "node-src",
                Some("boot-2"),
                BTreeMap::from([("GH_TOKEN".into(), "gho_boot2".into())]),
                1,
            )
            .expect("boot-2 gen 1 after restart must be accepted");
        assert_eq!(
            engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .get("GH_TOKEN")
                .map(String::as_str),
            Some("gho_boot2")
        );

        // Source restarts again (boot-3) after `gh auth logout` and sends empty vars with generation 1 -> accepted!
        engine
            .handle_incoming_sync_dynamic_vars(
                Some("node-src"),
                DynamicCredentialKind::GithubCli,
                "node-src",
                Some("boot-3"),
                BTreeMap::new(),
                1,
            )
            .expect("boot-3 logout unset gen 1 after restart must be accepted");
        // The receiver cannot tell boot-3 from a late, never-seen older instance, so that
        // clear only seals boot-3 and leaves the active boot-2 token alone...
        assert_eq!(
            engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .get("GH_TOKEN")
                .map(String::as_str),
            Some("gho_boot2")
        );
        // ...while the logout itself reaches the receiver as the source's own presence.
        let mut logout = SharedUserSettingsDoc::default();
        logout.set_node_presence(
            tmate_domain::NodeCredPresence {
                available: BTreeMap::from([(DynamicCredentialKind::GithubCli, false)]),
                ..Default::default()
            },
            test_stamp(200, "node-src"),
        );
        engine.handle_incoming_sync_user_settings(Some("node-src"), logout);
        assert!(
            !engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .contains_key("GH_TOKEN"),
            "GH_TOKEN must be cleared after restarted source logout"
        );

        // Replaying retired boot-1 with higher generation must be rejected.
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    Some("node-src"),
                    DynamicCredentialKind::GithubCli,
                    "node-src",
                    Some("boot-1"),
                    BTreeMap::from([("GH_TOKEN".into(), "gho_replay".into())]),
                    99,
                )
                .is_err(),
            "retired boot-1 instance_id replay must be rejected"
        );
    }

    #[tokio::test]
    async fn auto_bind_dynamic_gh_uses_minimal_stamp_and_stays_unhydrated() {
        let (engine, _dir) = make_test_engine("m3_autobind_minimal").await;

        // Non-editing restarted node discovers local GH_TOKEN before Mesh sync.
        let (changed, _) = engine
            .set_forwarded_dynamic_vars(BTreeMap::from([("GH_TOKEN".into(), "gho_local".into())]));
        assert!(changed);

        {
            let guard = engine.user_settings.read().unwrap();
            assert!(
                !guard.hydrated,
                "auto-bind must NOT mark a non-editing node as hydrated"
            );
            assert!(!guard.is_holder);
            let entry = guard
                .doc
                .dynamic_creds
                .get(&DynamicCredentialKind::GithubCli)
                .expect("auto-bound GithubCli entry");
            assert_eq!(entry.stamp.hlc.wall_ms, 0);
            assert!(!guard.doc.has_user_authored_entries());
        }

        // Because node is still unhydrated, an N-1 peer's SyncRemoteDotenv is accepted (not ignored).
        let _ = engine.handle_sync_remote_dotenv(
            true,
            BTreeMap::from([("N1_VAR".into(), "keep".into())]),
            1,
        );
        assert_eq!(
            engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .get("N1_VAR")
                .map(String::as_str),
            Some("keep")
        );

        // Any real user-authored choice (even with an older timestamp, e.g. wall_ms=1000) beats auto-bind.
        let mut mesh_doc = SharedUserSettingsDoc::default();
        mesh_doc.apply_patch(
            SharedUserSettingsPatch {
                dynamic_creds: BTreeMap::from([(
                    DynamicCredentialKind::GithubCli,
                    DynamicCredSetting {
                        enabled: true,
                        source_node_id: Some("node-user-choice".into()),
                        source_label: Some("workstation".into()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            test_stamp(1000, "node-user-choice"),
        );
        let merged = engine.handle_incoming_sync_user_settings(None, mesh_doc);
        assert_eq!(
            merged
                .dynamic_cred(DynamicCredentialKind::GithubCli)
                .and_then(|s| s.source_node_id.as_deref()),
            Some("node-user-choice"),
            "user's earlier explicit source choice must beat minimal-stamp auto-bind"
        );
        assert!(engine.user_settings.read().unwrap().hydrated);
    }

    #[tokio::test]
    async fn clock_skewed_node_merges_incoming_hlc_so_later_edit_wins() {
        let (engine, _dir) = make_test_engine("m4_hlc_skew").await;

        // Peer with wall clock 10 minutes in the future sets FOO = "future_v1".
        let future_wall_ms = Utc::now().timestamp_millis() + 600_000;
        let future_stamp = test_stamp(future_wall_ms, "node-fast-clock");
        let mut fast_peer_doc = SharedUserSettingsDoc::default();
        fast_peer_doc.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("FOO".into(), Some("future_v1".into()))]),
                ..Default::default()
            },
            future_stamp.clone(),
        );

        // Slow-clock local node receives fast_peer_doc -> must merge HLC.
        engine.handle_incoming_sync_user_settings(None, fast_peer_doc.clone());

        // Later, slow-clock local node edits FOO = "local_v2".
        let resp = engine
            .handle_update_shared_user_settings(SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("FOO".into(), Some("local_v2".into()))]),
                ..Default::default()
            })
            .await;
        let view = match resp {
            ClientResponse::SharedUserSettings(v) => v,
            other => panic!("expected SharedUserSettings, got {other:?}"),
        };
        let local_entry = view.doc.global_vars.get("FOO").expect("FOO entry");
        assert_eq!(local_entry.value, "local_v2");
        assert!(
            local_entry.stamp.supersedes(&future_stamp),
            "slow-clock node's later edit must supersede observed future-clock stamp"
        );

        // Merging back into fast_peer_doc must also converge to "local_v2".
        assert!(fast_peer_doc.merge_from(&view.doc));
        let (_, fast_vars) = fast_peer_doc.materialize_env_for_node("node-fast-clock");
        assert_eq!(fast_vars.get("FOO").map(String::as_str), Some("local_v2"));
    }

    fn gh_doc_with_provider_presence(preferred: &str, others: &[&str]) -> SharedUserSettingsDoc {
        let mut doc = SharedUserSettingsDoc::default();
        doc.apply_patch(
            SharedUserSettingsPatch {
                dynamic_creds: BTreeMap::from([(
                    DynamicCredentialKind::GithubCli,
                    DynamicCredSetting {
                        enabled: true,
                        source_node_id: Some(preferred.into()),
                        preferred_node_id: Some(preferred.into()),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            test_stamp(1000, preferred),
        );
        for (i, node) in std::iter::once(&preferred).chain(others).enumerate() {
            doc.set_node_presence(
                tmate_domain::NodeCredPresence {
                    available: BTreeMap::from([(DynamicCredentialKind::GithubCli, true)]),
                    ..Default::default()
                },
                test_stamp(1001 + i as i64, node),
            );
        }
        doc
    }

    fn mark_online(engine: &TmatedEngine, node: &str) {
        engine
            .store
            .upsert_server(&tmate_domain::ServerRecord {
                id: format!("srv-{node}"),
                node_id: Some(node.into()),
                display_name: node.into(),
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
    }

    #[tokio::test]
    async fn relayed_gh_token_never_overrides_local_login_or_bypasses_provider_order() {
        let (engine, _dir) = make_test_engine("gh_order").await;
        let doc = gh_doc_with_provider_presence("node-pref", &["node-other"]);
        // Each provider publishes its own presence over its own authenticated link.
        for sender in ["node-pref", "node-other"] {
            engine.handle_incoming_sync_user_settings(Some(sender), doc.clone());
        }
        mark_online(&engine, "node-pref");
        mark_online(&engine, "node-other");
        let tok = BTreeMap::from([("GH_TOKEN".into(), "gho_relay".into())]);
        let push = |auth: &str, vars: BTreeMap<String, String>, generation: u64| {
            engine.handle_incoming_sync_dynamic_vars(
                Some(auth),
                DynamicCredentialKind::GithubCli,
                auth,
                Some("inst-1"),
                vars,
                generation,
            )
        };

        // A provider that is not first in this node's order is refused.
        let err = push("node-other", tok.clone(), 1).unwrap_err();
        assert!(err.contains("first available provider"), "{err}");
        // An empty clear from a provider that never pushed here is a harmless no-op.
        assert!(push("node-other", BTreeMap::new(), 2).is_ok());

        // The preferred provider is accepted.
        assert!(push("node-pref", tok.clone(), 3).is_ok());
        assert!(
            engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .contains_key("GH_TOKEN")
        );
        // A stray clear from another provider must not wipe the active token.
        assert!(push("node-other", BTreeMap::new(), 4).is_ok());
        assert!(
            engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .contains_key("GH_TOKEN")
        );

        // Once this node has its own gh login, relayed tokens are refused.
        engine.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(true));
        let err = push("node-pref", tok, 5).unwrap_err();
        assert!(err.contains("available locally"), "{err}");
    }

    #[tokio::test]
    async fn local_gh_refresh_discards_token_when_disabled_during_read() {
        let (engine, _dir) = make_test_engine("gh_refresh_race").await;
        engine.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(true));
        let gh_setting = |enabled: bool| SharedUserSettingsPatch {
            dynamic_creds: BTreeMap::from([(
                DynamicCredentialKind::GithubCli,
                DynamicCredSetting {
                    enabled,
                    source_node_id: Some(engine.node_id.clone()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        engine
            .user_settings
            .write()
            .unwrap()
            .doc
            .apply_patch(gh_setting(true), test_stamp(100, &engine.node_id));
        assert!(engine.is_dynamic_gh_source_and_enabled());
        *FAKE_GH_TOKEN.lock().unwrap() = Some("gho_local_race".into());

        // While `gh auth token` is in flight the user disables gh; that path clears the slots.
        let (eng, disable) = (Arc::clone(&engine), gh_setting(false));
        *BEFORE_GH_REFRESH_WRITE.lock().unwrap() = Some((
            engine.node_id.clone(),
            Box::new(move || {
                eng.user_settings
                    .write()
                    .unwrap()
                    .doc
                    .apply_patch(disable, test_stamp(200, &eng.node_id));
                eng.apply_local_shared_env_to_proxy();
            }),
        ));
        engine.refresh_dynamic_gh_token_and_sync(false).await;
        *FAKE_GH_TOKEN.lock().unwrap() = None;

        assert!(
            BEFORE_GH_REFRESH_WRITE.lock().unwrap().is_none(),
            "hook ran"
        );
        assert!(
            !engine
                .cred_proxy_state
                .read()
                .unwrap()
                .effective_vars()
                .contains_key("GH_TOKEN"),
            "a token read before the disable must not be written back"
        );
        assert!(
            engine.forwarded_dynamic_vars.read().unwrap().is_empty(),
            "nor forwarded to peers"
        );
        assert_eq!(
            engine
                .user_settings
                .read()
                .unwrap()
                .active_dynamic_sources
                .get(&DynamicCredentialKind::GithubCli),
            None
        );
    }

    #[tokio::test]
    async fn relayed_gh_source_and_effective_token_change_together() {
        let (engine, _dir) = make_test_engine("gh_atomic").await;
        let doc = gh_doc_with_provider_presence("node-pref", &[]);
        engine.handle_incoming_sync_user_settings(Some("node-pref"), doc);
        mark_online(&engine, "node-pref");

        // Between the accepted source check and the proxy write, gh is switched off and the
        // proxy re-evaluated on another thread.
        let other: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::default();
        let (eng, slot) = (Arc::clone(&engine), Arc::clone(&other));
        *BEFORE_DYNAMIC_PROXY_WRITE.lock().unwrap() = Some((
            engine.node_id.clone(),
            Box::new(move || {
                let handle = std::thread::spawn(move || {
                    {
                        let mut guard = eng.user_settings.write().unwrap();
                        guard.doc.apply_patch(
                            SharedUserSettingsPatch {
                                dynamic_creds: BTreeMap::from([(
                                    DynamicCredentialKind::GithubCli,
                                    DynamicCredSetting {
                                        enabled: false,
                                        ..Default::default()
                                    },
                                )]),
                                ..Default::default()
                            },
                            test_stamp(5000, "node-pref"),
                        );
                    }
                    eng.apply_local_shared_env_to_proxy();
                });
                // Give the concurrent re-evaluation every chance to interleave.
                std::thread::sleep(std::time::Duration::from_millis(300));
                *slot.lock().unwrap() = Some(handle);
            }),
        ));

        let tok = BTreeMap::from([("GH_TOKEN".into(), "gho_relay".into())]);
        assert!(
            engine
                .handle_incoming_sync_dynamic_vars(
                    Some("node-pref"),
                    DynamicCredentialKind::GithubCli,
                    "node-pref",
                    Some("inst-1"),
                    tok,
                    1,
                )
                .is_ok()
        );
        let handle = other.lock().unwrap().take().expect("hook ran");
        handle.join().unwrap();

        let source = engine
            .user_settings
            .read()
            .unwrap()
            .active_dynamic_sources
            .get(&DynamicCredentialKind::GithubCli)
            .cloned();
        let has_token = engine
            .cred_proxy_state
            .read()
            .unwrap()
            .effective_vars()
            .contains_key("GH_TOKEN");
        assert_eq!(source, None, "gh was switched off last");
        assert!(!has_token, "token must not outlive its revoked source");
    }

    #[tokio::test]
    async fn gh_provider_only_serves_peers_without_login_that_rank_it_first() {
        let (engine, _dir) = make_test_engine("gh_serve").await;
        let me = engine.node_id.clone();
        mark_online(&engine, "node-other");
        mark_online(&engine, "peer-no-gh");
        mark_online(&engine, "peer-with-gh");
        let servers = engine.store.list_servers().unwrap();

        let mut doc = gh_doc_with_provider_presence(&me, &["node-other", "peer-with-gh"]);
        assert!(engine.gh_should_serve_peer(&doc, "peer-no-gh", &servers));
        assert!(
            !engine.gh_should_serve_peer(&doc, "peer-with-gh", &servers),
            "a peer with its own gh login keeps it"
        );

        // When another provider is preferred, this node stays quiet.
        doc = gh_doc_with_provider_presence("node-other", &[&me]);
        assert!(!engine.gh_should_serve_peer(&doc, "peer-no-gh", &servers));
    }

    #[test]
    fn gh_push_rejection_backoff_is_bounded_and_rebased_on_any_basis_change() {
        assert_eq!(GhPushRejection::backoff(1).as_secs(), 30);
        assert_eq!(GhPushRejection::backoff(2).as_secs(), 60);
        assert_eq!(GhPushRejection::backoff(3).as_secs(), 120);
        assert_eq!(GhPushRejection::backoff(40).as_secs(), 120);
        let now = std::time::Instant::now();
        let online = std::collections::BTreeSet::from(["node-a".to_string()]);
        let mut grown = online.clone();
        grown.insert("node-b".into());
        let basis = |generation, doc_rev, online_nodes| GhPushBasis {
            generation,
            doc_rev,
            online_nodes,
        };
        let first = GhPushRejection::next(None, "x".into(), &basis(5, 7, &online), now);
        assert_eq!(first.attempts, 1);
        assert!(!first.retry_due(now, &basis(5, 7, &online)));
        assert!(first.retry_due(now + GhPushRejection::backoff(1), &basis(5, 7, &online)));
        for changed in [
            basis(5, 7, &grown),
            basis(6, 7, &online),
            basis(5, 8, &online),
        ] {
            assert!(first.retry_due(now, &changed));
            let again = GhPushRejection::next(Some(&first), "x".into(), &changed, now);
            assert_eq!(again.attempts, 1, "a new basis starts over");
        }
        let again = GhPushRejection::next(Some(&first), "x".into(), &basis(5, 7, &online), now);
        assert_eq!(again.attempts, 2);
        assert_eq!(
            GhPushRejection::next(Some(&again), "y".into(), &basis(5, 7, &online), now).attempts,
            1
        );
    }

    #[test]
    fn the_receivers_stale_refusal_is_recognised_by_the_sender() {
        let reason = stale_dynamic_gen_reject(4, 9, DynamicCredentialKind::GithubCli);
        assert_eq!(parse_stale_dynamic_gen_reject(&reason), Some((4, 9)));
        assert_eq!(
            parse_stale_dynamic_gen_reject("GithubCli is available locally"),
            None
        );
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FakeDynReply {
        Accept,
        RejectNotFirst,
        RejectOther,
        Unsupported,
        Drop,
        /// Handed to the attached real receiver, answered as it decides.
        Real,
        /// Applied by the attached real receiver, then the connection drops: the ack is lost.
        RealThenDrop,
    }

    type SettingsHook = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;
    type SettingsReply = Arc<
        std::sync::Mutex<
            Option<Box<dyn Fn(SharedUserSettingsDoc) -> SharedUserSettingsDoc + Send>>,
        >,
    >;

    /// Mesh peer answering `SyncUserSettings` with an empty doc and `SyncDynamicVars` as
    /// scripted, counting both.
    struct FakeGhPeer {
        node_id: String,
        addr: String,
        reply: Arc<std::sync::Mutex<FakeDynReply>>,
        receiver: Arc<std::sync::Mutex<Option<Arc<TmatedEngine>>>>,
        /// Run once while a `SyncUserSettings` is in flight, before it is answered.
        on_settings: SettingsHook,
        /// Answers `SyncUserSettings` with this doc instead of an empty one when set.
        settings_reply: SettingsReply,
        settings: Arc<std::sync::atomic::AtomicUsize>,
        dynamic: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl FakeGhPeer {
        async fn spawn() -> Self {
            use std::sync::atomic::AtomicUsize;
            let id = NodeIdentity::generate_ephemeral().unwrap();
            let (listener, addr) = bind_tls_mesh_listener("127.0.0.1:0", &id).await.unwrap();
            let reply = Arc::new(std::sync::Mutex::new(FakeDynReply::Accept));
            let receiver: Arc<std::sync::Mutex<Option<Arc<TmatedEngine>>>> = Arc::default();
            let on_settings: SettingsHook = Arc::default();
            let hook = Arc::clone(&on_settings);
            let settings_reply: SettingsReply = Arc::default();
            let answer = Arc::clone(&settings_reply);
            let settings = Arc::new(AtomicUsize::new(0));
            let dynamic = Arc::new(AtomicUsize::new(0));
            let (rx, r, st, dy, nid) = (
                Arc::clone(&receiver),
                Arc::clone(&reply),
                Arc::clone(&settings),
                Arc::clone(&dynamic),
                id.node_id.clone(),
            );
            let task = tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let hook = Arc::clone(&hook);
                    let answer = Arc::clone(&answer);
                    let (rx, r, st, dy, nid) = (
                        Arc::clone(&rx),
                        Arc::clone(&r),
                        Arc::clone(&st),
                        Arc::clone(&dy),
                        nid.clone(),
                    );
                    tokio::spawn(async move {
                        while let Ok(frame) =
                            tmate_protocol::read_frame::<_, MeshFrame>(&mut sock).await
                        {
                            let out = match frame {
                                MeshFrame::SyncUserSettings { doc } => {
                                    st.fetch_add(1, Ordering::SeqCst);
                                    let run = hook.lock().unwrap().take();
                                    if let Some(run) = run {
                                        run();
                                    }
                                    let doc = match answer.lock().unwrap().as_ref() {
                                        Some(answer) => answer(*doc),
                                        None => SharedUserSettingsDoc::default(),
                                    };
                                    MeshFrame::SyncUserSettings { doc: Box::new(doc) }
                                }
                                MeshFrame::SyncDynamicVars {
                                    kind,
                                    source_node_id,
                                    source_instance_id,
                                    vars,
                                    generation,
                                } => {
                                    dy.fetch_add(1, Ordering::SeqCst);
                                    let mode = *r.lock().unwrap();
                                    let real = matches!(
                                        mode,
                                        FakeDynReply::Real | FakeDynReply::RealThenDrop
                                    )
                                    .then(|| {
                                        let engine = rx.lock().unwrap().clone().expect("receiver");
                                        engine.handle_incoming_sync_dynamic_vars(
                                            Some(source_node_id.as_str()),
                                            kind,
                                            &source_node_id,
                                            source_instance_id.as_deref(),
                                            vars,
                                            generation,
                                        )
                                    });
                                    match mode {
                                        FakeDynReply::Accept => MeshFrame::Heartbeat {
                                            node_id: nid.clone(),
                                            timestamp: chrono::Utc::now(),
                                        },
                                        FakeDynReply::RejectNotFirst => MeshFrame::Reject {
                                            reason: format!(
                                                "peer 'x' {GH_NOT_FIRST_PROVIDER_REJECT} for GithubCli"
                                            ),
                                        },
                                        FakeDynReply::RejectOther => MeshFrame::Reject {
                                            reason: "GithubCli is available locally".into(),
                                        },
                                        FakeDynReply::Unsupported => MeshFrame::Unsupported {
                                            message: "fake peer: no SyncDynamicVars".into(),
                                        },
                                        FakeDynReply::Drop | FakeDynReply::RealThenDrop => return,
                                        FakeDynReply::Real => match real.expect("real reply") {
                                            Ok(_) => MeshFrame::Heartbeat {
                                                node_id: nid.clone(),
                                                timestamp: chrono::Utc::now(),
                                            },
                                            Err(reason) => MeshFrame::Reject { reason },
                                        },
                                    }
                                }
                                other => MeshFrame::Reject {
                                    reason: format!("fake peer: unexpected {other:?}"),
                                },
                            };
                            if tmate_protocol::write_frame(&mut sock, &out).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            Self {
                node_id: id.node_id.clone(),
                addr: addr.to_string(),
                reply,
                receiver,
                on_settings,
                settings_reply,
                settings,
                dynamic,
                task,
            }
        }

        /// A real consumer (no local login) ranking `provider` first answers the pushes.
        async fn attach_receiver(&self, provider: &TmatedEngine) -> tempfile::TempDir {
            let (receiver, dir) = make_test_engine("gh_fake_receiver").await;
            receiver.set_local_cred_availability_override(
                DynamicCredentialKind::GithubCli,
                Some(false),
            );
            receiver.handle_incoming_sync_user_settings(
                Some(provider.node_id.as_str()),
                gh_doc_with_provider_presence(&provider.node_id, &[]),
            );
            *self.receiver.lock().unwrap() = Some(receiver);
            dir
        }

        fn receiver_holds(&self, token: &str) -> bool {
            holds_token(self.receiver.lock().unwrap().as_ref().unwrap(), token)
        }

        fn set(&self, reply: FakeDynReply) {
            *self.reply.lock().unwrap() = reply;
        }

        fn counts(&self) -> (usize, usize) {
            (
                self.settings.load(Ordering::SeqCst),
                self.dynamic.load(Ordering::SeqCst),
            )
        }

        fn server(&self, status: ServerStatus) -> tmate_domain::ServerRecord {
            tmate_domain::ServerRecord {
                id: "srv-fake".into(),
                node_id: Some(self.node_id.clone()),
                display_name: "fake".into(),
                status,
                mesh_addr: Some(self.addr.clone()),
                ..Default::default()
            }
        }
    }

    fn gh_state(engine: &TmatedEngine, node: &str) -> Option<GhPushState> {
        engine
            .user_settings
            .read()
            .unwrap()
            .gh_push_state
            .get(node)
            .cloned()
    }

    fn expire_gh_backoff(engine: &TmatedEngine, node: &str) {
        if let Some(GhPushState::Backoff(r)) = engine
            .user_settings
            .write()
            .unwrap()
            .gh_push_state
            .get_mut(node)
        {
            r.retry_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
        }
    }

    /// A provider serving `peer`, hydrated by a real user setting or only auto-bound with the
    /// minimal stamp.
    async fn gh_provider_for(
        name: &str,
        peer: &FakeGhPeer,
        hydrated: bool,
    ) -> (Arc<TmatedEngine>, tempfile::TempDir) {
        let (provider, dir) = make_test_engine(name).await;
        provider.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(true));
        // The fake peer speaks only the two sync frames, so skip the Hello handshake.
        provider.mesh.mark_peer_compatible(&peer.node_id);
        if hydrated {
            provider.handle_incoming_sync_user_settings(
                Some(peer.node_id.as_str()),
                gh_doc_with_provider_presence(&provider.node_id, &[]),
            );
        }
        provider.set_forwarded_dynamic_vars(BTreeMap::from([(
            "GH_TOKEN".to_string(),
            "gho_fake".to_string(),
        )]));
        assert_eq!(provider.user_settings.read().unwrap().hydrated, hydrated);
        provider
            .store
            .upsert_server(&peer.server(ServerStatus::Online))
            .unwrap();
        (provider, dir)
    }

    /// Only the provider-order refusal is backed off; other refusals and transport errors are
    /// retried on their own next round (never recorded as synced), a backed-off or retried push
    /// never resends the already synced doc, and a delivered push is not resent.
    #[tokio::test]
    async fn gh_push_outcomes_are_tracked_apart_from_doc_sync() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_outcomes", &peer, true).await;
        let node = peer.node_id.clone();

        peer.set(FakeDynReply::RejectNotFirst);
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts(), (1, 1));
        assert!(
            matches!(gh_state(&provider, &node), Some(GhPushState::Backoff(r)) if r.attempts == 1)
        );
        for _ in 0..3 {
            provider.sync_peer_envs(false).await;
        }
        assert_eq!(peer.counts(), (1, 1), "nothing resent inside the backoff");
        expire_gh_backoff(&provider, &node);
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts(), (1, 2), "expiry resends only SyncDynamicVars");
        assert!(
            matches!(gh_state(&provider, &node), Some(GhPushState::Backoff(r)) if r.attempts == 2)
        );

        // Another refusal is not backed off, and not swallowed either.
        peer.set(FakeDynReply::RejectOther);
        expire_gh_backoff(&provider, &node);
        provider.sync_peer_envs(false).await;
        assert_eq!(gh_state(&provider, &node), Some(GhPushState::Retry));
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts(), (1, 4));

        // A transport error is retried next round the same way.
        peer.set(FakeDynReply::Drop);
        provider.sync_peer_envs(false).await;
        assert_eq!(gh_state(&provider, &node), Some(GhPushState::Retry));
        let (_, before) = peer.counts();
        peer.set(FakeDynReply::Accept);
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().0, 1);
        assert!(peer.counts().1 > before);
        assert!(matches!(
            gh_state(&provider, &node),
            Some(GhPushState::Synced { serve: true, .. })
        ));
        let delivered = peer.counts();
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts(), delivered, "a delivered push is not resent");
        peer.task.abort();
    }

    /// Regression: a doc change let one round through, the doc synced, the push then failed in
    /// transport, and the next round skipped the peer because its doc was already synced.
    #[tokio::test]
    async fn a_failed_push_after_a_doc_sync_is_retried_next_round() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_doc_then_err", &peer, true).await;
        let node = peer.node_id.clone();
        provider.sync_peer_envs(false).await;
        assert!(matches!(
            gh_state(&provider, &node),
            Some(GhPushState::Synced { .. })
        ));
        let (settings, dynamic) = peer.counts();

        // A doc-only change (new revision, same generation) while the peer drops pushes.
        provider.handle_incoming_sync_user_settings(
            Some(node.as_str()),
            gh_doc_with_provider_presence(&provider.node_id, &["node-extra"]),
        );
        peer.set(FakeDynReply::Drop);
        provider.set_forwarded_dynamic_vars(BTreeMap::from([(
            "GH_TOKEN".to_string(),
            "gho_rotated".to_string(),
        )]));
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().0, settings + 1, "doc synced");
        assert_eq!(gh_state(&provider, &node), Some(GhPushState::Retry));

        peer.set(FakeDynReply::Accept);
        let before = peer.counts().1;
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().0, settings + 1, "the doc is not resent");
        assert!(peer.counts().1 > before.max(dynamic));
        assert!(matches!(
            gh_state(&provider, &node),
            Some(GhPushState::Synced { serve: true, .. })
        ));
        peer.task.abort();
    }

    /// An auto-bound (unhydrated) provider resends its doc every round, but its rejected push
    /// stays backed off.
    #[tokio::test]
    async fn an_unhydrated_provider_still_backs_off_rejected_pushes() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_unhydrated", &peer, false).await;
        peer.set(FakeDynReply::RejectNotFirst);
        for _ in 0..4 {
            provider.sync_peer_envs(false).await;
        }
        assert_eq!(peer.counts().1, 1);
        assert!(matches!(
            gh_state(&provider, &peer.node_id),
            Some(GhPushState::Backoff(_))
        ));
        peer.task.abort();
    }

    /// Push state is keyed by the peer's NodeId and dropped once the peer goes offline or is
    /// forgotten, so nothing lingers and a returning peer starts clean.
    #[tokio::test]
    async fn gh_push_state_is_dropped_for_offline_and_forgotten_peers() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_cleanup", &peer, true).await;
        peer.set(FakeDynReply::RejectNotFirst);
        provider.sync_peer_envs(false).await;
        assert!(gh_state(&provider, &peer.node_id).is_some());
        assert!(
            !provider
                .user_settings
                .read()
                .unwrap()
                .gh_push_state
                .contains_key("srv-fake")
        );

        provider
            .store
            .upsert_server(&peer.server(ServerStatus::Offline))
            .unwrap();
        provider.sync_peer_envs(false).await;
        assert!(gh_state(&provider, &peer.node_id).is_none());

        provider
            .store
            .upsert_server(&peer.server(ServerStatus::Online))
            .unwrap();
        provider.sync_peer_envs(false).await;
        assert!(gh_state(&provider, &peer.node_id).is_some());
        provider.store.remove_server("srv-fake").unwrap();
        provider.sync_peer_envs(false).await;
        assert!(
            provider
                .user_settings
                .read()
                .unwrap()
                .gh_push_state
                .is_empty()
        );
        peer.task.abort();
    }

    /// Regression: the receiver applied a push but its ack was lost. The resend carries the same
    /// generation and is refused as stale, which proves delivery instead of looping forever.
    #[tokio::test]
    async fn a_push_applied_but_unacknowledged_converges_instead_of_looping() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_lost_ack", &peer, true).await;
        let _recv_dir = peer.attach_receiver(&provider).await;
        peer.set(FakeDynReply::RealThenDrop);
        provider.sync_peer_envs(false).await;
        assert!(peer.receiver_holds("gho_fake"));
        assert_eq!(gh_state(&provider, &peer.node_id), Some(GhPushState::Retry));

        peer.set(FakeDynReply::Real);
        let lost = peer.counts().1;
        for _ in 0..4 {
            provider.sync_peer_envs(false).await;
        }
        assert_eq!(
            peer.counts().1,
            lost + 1,
            "one resend, refused as stale, then quiet"
        );
        assert!(matches!(
            gh_state(&provider, &peer.node_id),
            Some(GhPushState::Synced { serve: true, .. })
        ));

        // A new token still goes through at its own generation.
        provider.set_forwarded_dynamic_vars(BTreeMap::from([(
            "GH_TOKEN".to_string(),
            "gho_next".to_string(),
        )]));
        provider.sync_peer_envs(false).await;
        assert!(peer.receiver_holds("gho_next"));
        assert_eq!(peer.counts().1, lost + 2);
        peer.task.abort();
    }

    /// A backoff holds only for the generation and doc it was refused on, and a forced round
    /// resends whatever state it finds.
    #[tokio::test]
    async fn a_backoff_is_redecided_on_a_new_generation_or_doc_and_force_resends() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_rebase", &peer, true).await;
        let node = peer.node_id.clone();
        let dynamic = || peer.counts().1;
        peer.set(FakeDynReply::RejectNotFirst);
        provider.sync_peer_envs(false).await;
        provider.sync_peer_envs(false).await;
        assert_eq!(dynamic(), 1);

        provider.set_forwarded_dynamic_vars(BTreeMap::from([(
            "GH_TOKEN".to_string(),
            "gho_rotated".to_string(),
        )]));
        provider.sync_peer_envs(false).await;
        assert_eq!(dynamic(), 2, "a new generation is pushed at once");
        assert!(
            matches!(gh_state(&provider, &node), Some(GhPushState::Backoff(r)) if r.attempts == 1)
        );

        let generation = provider.remote_env_generation.load(Ordering::SeqCst);
        let mut newer = gh_doc_with_provider_presence(&provider.node_id, &[]);
        newer.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("FOO".into(), Some("bar".into()))]),
                ..Default::default()
            },
            test_stamp(4_000_000_000_000, "node-editor"),
        );
        provider.handle_incoming_sync_user_settings(Some(node.as_str()), newer);
        assert_eq!(
            provider.remote_env_generation.load(Ordering::SeqCst),
            generation
        );
        provider.sync_peer_envs(false).await;
        assert_eq!(dynamic(), 3, "a new doc is decided at once");

        provider.sync_peer_envs(true).await;
        assert_eq!(dynamic(), 4, "force ignores the backoff");
        peer.set(FakeDynReply::Accept);
        provider.sync_peer_envs(true).await;
        assert!(matches!(
            gh_state(&provider, &node),
            Some(GhPushState::Synced { serve: true, .. })
        ));
        provider.sync_peer_envs(true).await;
        assert_eq!(dynamic(), 6, "force resends a synced push too");
        provider.sync_peer_envs(false).await;
        assert_eq!(dynamic(), 6);
        peer.task.abort();
    }

    /// Only an ack counts as delivered (an `Unsupported` peer is backed off), and the list of
    /// peers owed a clear is keyed by NodeId and dropped once the peer is forgotten.
    #[tokio::test]
    async fn only_an_ack_is_delivered_and_owed_clears_follow_the_node_id() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_ack_only", &peer, true).await;
        let pushed = || {
            provider
                .user_settings
                .read()
                .unwrap()
                .gh_pushed_peers
                .clone()
        };
        provider.sync_peer_envs(false).await;
        assert_eq!(
            pushed(),
            std::collections::HashSet::from([peer.node_id.clone()])
        );

        provider
            .store
            .upsert_server(&peer.server(ServerStatus::Offline))
            .unwrap();
        provider.sync_peer_envs(false).await;
        assert_eq!(
            pushed().len(),
            1,
            "a clear is still owed to an offline peer"
        );
        provider.store.remove_server("srv-fake").unwrap();
        provider.sync_peer_envs(false).await;
        assert!(pushed().is_empty(), "nothing is owed to a forgotten peer");

        provider
            .store
            .upsert_server(&peer.server(ServerStatus::Online))
            .unwrap();
        peer.set(FakeDynReply::Unsupported);
        for _ in 0..3 {
            provider.sync_peer_envs(false).await;
        }
        assert!(matches!(
            gh_state(&provider, &peer.node_id),
            Some(GhPushState::Backoff(_))
        ));
        assert!(pushed().is_empty());
        peer.task.abort();
    }

    /// Two real engines: the consumer ranks `node-ghost` (which only it sees online) first and
    /// rejects the provider's push.
    async fn rejecting_consumer_setup(
        tag: &str,
    ) -> (
        Arc<TmatedEngine>,
        Arc<TmatedEngine>,
        tmate_domain::ServerRecord,
        [tempfile::TempDir; 2],
        tokio::task::JoinHandle<Result<(), ServerError>>,
    ) {
        let (provider, dir_a) = make_test_engine(&format!("{tag}_provider")).await;
        let (consumer, dir_b) = make_test_engine(&format!("{tag}_consumer")).await;
        provider.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(true));
        // Only the consumer runs its daemon loop (the Mesh listener receiving the pushes); the
        // provider's pushes are driven solely by the test, free of background gh refreshes.
        let task_b = tokio::spawn(run_daemon(Arc::clone(&consumer)));
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        // The provider's own record says `node-ghost` is offline (liveness of a known server is
        // never overwritten by a third-party relay).
        let ghost_offline = tmate_domain::ServerRecord {
            id: "srv-node-ghost".into(),
            node_id: Some("node-ghost".into()),
            display_name: "node-ghost".into(),
            status: ServerStatus::Offline,
            ..Default::default()
        };
        provider.store.upsert_server(&ghost_offline).unwrap();
        consumer.handle_incoming_sync_user_settings(
            Some("node-ghost"),
            gh_doc_with_provider_presence("node-ghost", &[]),
        );
        let token = consumer.mesh.create_join_token();
        let resp = provider
            .handle_join_peer(consumer.advertise_mesh_addr(), token)
            .await;
        assert!(matches!(resp, ClientResponse::Ok { .. }), "{resp:?}");
        let _ = provider.sync_mesh_and_refresh_caches().await;
        mark_online(&consumer, "node-ghost");
        provider.set_forwarded_dynamic_vars(BTreeMap::from([(
            "GH_TOKEN".to_string(),
            "gho_backoff".to_string(),
        )]));
        provider.sync_peer_envs(false).await;
        match gh_state(&provider, &consumer.node_id) {
            Some(GhPushState::Backoff(r)) => {
                assert_eq!(r.attempts, 1);
                assert!(
                    r.reason.contains(GH_NOT_FIRST_PROVIDER_REJECT),
                    "{}",
                    r.reason
                );
            }
            other => panic!("expected a backoff, got {other:?}"),
        }
        (provider, consumer, ghost_offline, [dir_a, dir_b], task_b)
    }

    fn holds_token(engine: &TmatedEngine, token: &str) -> bool {
        engine
            .cred_proxy_state
            .read()
            .unwrap()
            .render_dotenv_shell_script()
            .contains(token)
    }

    async fn stop_daemon(
        engine: &TmatedEngine,
        task: tokio::task::JoinHandle<Result<(), ServerError>>,
    ) {
        let _ = engine.shutdown_tx.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task).await;
    }

    /// The consumer's preferred node goes away only in the consumer's view: the provider cannot
    /// notice, so it takes over at the next (bounded) backoff expiry.
    #[tokio::test]
    async fn rejected_gh_push_takes_over_after_a_bounded_backoff() {
        let (provider, consumer, ghost_offline, _dirs, task) =
            rejecting_consumer_setup("gh_bounded").await;
        let backoff = |p: &TmatedEngine| match gh_state(p, &consumer.node_id) {
            Some(GhPushState::Backoff(r)) => r,
            other => panic!("expected a backoff, got {other:?}"),
        };
        for _ in 0..3 {
            provider.sync_peer_envs(false).await;
        }
        assert_eq!(backoff(&provider).attempts, 1);
        expire_gh_backoff(&provider, &consumer.node_id);
        provider.sync_peer_envs(false).await;
        let second = backoff(&provider);
        assert_eq!(second.attempts, 2);
        assert!(!holds_token(&consumer, "gho_backoff"));

        consumer.store.upsert_server(&ghost_offline).unwrap();
        provider.sync_peer_envs(false).await;
        assert!(!holds_token(&consumer, "gho_backoff"), "still backing off");
        assert!(
            second.retry_at <= std::time::Instant::now() + GhPushRejection::MAX_BACKOFF,
            "the takeover waits at most MAX_BACKOFF"
        );
        expire_gh_backoff(&provider, &consumer.node_id);
        provider.sync_peer_envs(false).await;
        assert!(matches!(
            gh_state(&provider, &consumer.node_id),
            Some(GhPushState::Synced { serve: true, .. })
        ));
        assert!(holds_token(&consumer, "gho_backoff"));
        stop_daemon(&consumer, task).await;
    }

    /// A change in the provider's own view of online nodes retries at once, without waiting
    /// for the backoff.
    #[tokio::test]
    async fn rejected_gh_push_retries_at_once_when_the_topology_changes() {
        let (provider, consumer, ghost_offline, _dirs, task) =
            rejecting_consumer_setup("gh_topology").await;
        consumer.store.upsert_server(&ghost_offline).unwrap();
        mark_online(&provider, "node-bystander");
        provider.sync_peer_envs(false).await;
        assert!(matches!(
            gh_state(&provider, &consumer.node_id),
            Some(GhPushState::Synced { serve: true, .. })
        ));
        assert!(holds_token(&consumer, "gho_backoff"));
        stop_daemon(&consumer, task).await;
    }

    fn gh_toggle_patch(enabled: bool, provider: &str) -> SharedUserSettingsPatch {
        SharedUserSettingsPatch {
            dynamic_creds: BTreeMap::from([(
                DynamicCredentialKind::GithubCli,
                DynamicCredSetting {
                    enabled,
                    source_node_id: Some(provider.into()),
                    preferred_node_id: Some(provider.into()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        }
    }

    /// Regression: the consumer revoked the relayed token (gh switched off) and authorized the
    /// same provider again. The provider, unaware, resends the same generation: it must be
    /// applied, not refused as stale and taken for delivered while the consumer has no token.
    #[tokio::test]
    async fn a_revoked_then_reauthorized_source_resending_the_same_generation_is_applied() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_reauth", &peer, true).await;
        let _recv_dir = peer.attach_receiver(&provider).await;
        peer.set(FakeDynReply::Real);
        provider.sync_peer_envs(false).await;
        assert!(peer.receiver_holds("gho_fake"));
        let receiver = peer.receiver.lock().unwrap().clone().unwrap();
        let key = (DynamicCredentialKind::GithubCli, provider.node_id.clone());
        let held = receiver.user_settings.read().unwrap().last_dynamic_gen[&key].1;

        for (enabled, at) in [(false, 5_000), (true, 6_000)] {
            receiver.user_settings.write().unwrap().doc.apply_patch(
                gh_toggle_patch(enabled, &provider.node_id),
                test_stamp(at, "x"),
            );
            receiver.apply_local_shared_env_to_proxy();
            assert!(
                !peer.receiver_holds("gho_fake"),
                "revoked (enabled={enabled})"
            );
        }

        provider.sync_peer_envs(true).await;
        assert!(
            peer.receiver_holds("gho_fake"),
            "the same-generation resend is applied"
        );
        assert!(matches!(
            gh_state(&provider, &peer.node_id),
            Some(GhPushState::Synced { serve: true, .. })
        ));
        assert_eq!(
            receiver.user_settings.read().unwrap().last_dynamic_gen[&key].1,
            held
        );
        // Older frames from that instance are still refused.
        let older = receiver.handle_incoming_sync_dynamic_vars(
            Some(provider.node_id.as_str()),
            DynamicCredentialKind::GithubCli,
            &provider.node_id,
            Some(provider.instance_id.as_str()),
            BTreeMap::from([("GH_TOKEN".into(), "gho_old".into())]),
            held - 1,
        );
        assert!(older.is_err_and(|r| parse_stale_dynamic_gen_reject(&r).is_some()));
        assert!(!peer.receiver_holds("gho_old"));
        peer.task.abort();
    }

    /// Regression: a clear the peer deterministically refuses is retried with the same
    /// generation. The retry neither bumps the global generation (which would
    /// void its own 30 s backoff) nor resends the doc to every peer.
    #[tokio::test]
    async fn a_retried_clear_reuses_its_generation_and_keeps_its_backoff() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_clear_retry", &peer, true).await;
        let node = peer.node_id.clone();
        provider.sync_peer_envs(false).await;
        assert!(
            provider
                .user_settings
                .read()
                .unwrap()
                .gh_pushed_peers
                .contains(&node)
        );

        // The provider loses its login: a clear is owed, and the peer refuses the frame.
        provider
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        peer.set(FakeDynReply::RejectNotFirst);
        provider.sync_peer_envs(false).await;
        let pending = || {
            provider
                .user_settings
                .read()
                .unwrap()
                .gh_pending_clears
                .get(&node)
                .copied()
        };
        let clear_gen = pending().expect("clear owed");
        let dynamic_sent = peer.counts().1;
        // The clear's generation bump resends the doc once (N-1 peers get their env through
        // it), but the backoff was recorded against that bumped generation: no resend.
        provider.sync_peer_envs(false).await;
        assert_eq!(
            peer.counts().1,
            dynamic_sent,
            "the bump does not void the backoff"
        );
        assert!(matches!(
            gh_state(&provider, &node),
            Some(GhPushState::Backoff(_))
        ));
        let generation = provider.remote_env_generation.load(Ordering::SeqCst);
        let counts = peer.counts();
        for _ in 0..3 {
            provider.sync_peer_envs(false).await;
        }
        assert_eq!(peer.counts(), counts, "quiet inside the backoff");
        assert_eq!(
            provider.remote_env_generation.load(Ordering::SeqCst),
            generation
        );

        expire_gh_backoff(&provider, &node);
        provider.sync_peer_envs(false).await;
        assert_eq!(
            peer.counts(),
            (counts.0, counts.1 + 1),
            "only the clear is resent"
        );
        assert_eq!(pending(), Some(clear_gen), "at the same generation");
        assert_eq!(
            provider.remote_env_generation.load(Ordering::SeqCst),
            generation
        );
        assert!(
            matches!(gh_state(&provider, &node), Some(GhPushState::Backoff(r)) if r.attempts == 2)
        );

        peer.set(FakeDynReply::Accept);
        expire_gh_backoff(&provider, &node);
        provider.sync_peer_envs(false).await;
        assert_eq!(pending(), None);
        assert!(
            provider
                .user_settings
                .read()
                .unwrap()
                .gh_pushed_peers
                .is_empty()
        );
        peer.task.abort();
    }

    /// A token push whose ack was lost may have been applied, and a refusal of a rotated token
    /// does not take back the one delivered before: both still owe the clear.
    #[tokio::test]
    async fn lost_acks_and_later_refusals_keep_the_clear_owed() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_owed_lost_ack", &peer, true).await;
        let node = peer.node_id.clone();
        let owed = |p: &TmatedEngine| {
            p.user_settings
                .read()
                .unwrap()
                .gh_pushed_peers
                .contains(&node)
        };
        let _recv_dir = peer.attach_receiver(&provider).await;
        peer.set(FakeDynReply::RealThenDrop);
        provider.sync_peer_envs(false).await;
        assert_eq!(gh_state(&provider, &node), Some(GhPushState::Retry));
        assert!(
            peer.receiver_holds("gho_fake"),
            "applied, only the ack was lost"
        );
        assert!(owed(&provider));

        peer.set(FakeDynReply::Real);
        provider.sync_peer_envs(false).await;
        peer.set(FakeDynReply::RejectNotFirst);
        provider.set_forwarded_dynamic_vars(BTreeMap::from([(
            "GH_TOKEN".to_string(),
            "gho_rotated".to_string(),
        )]));
        provider.sync_peer_envs(false).await;
        assert!(matches!(
            gh_state(&provider, &node),
            Some(GhPushState::Backoff(_))
        ));
        assert!(owed(&provider), "the earlier token is still held");

        peer.set(FakeDynReply::Real);
        provider
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        provider.sync_peer_envs(false).await;
        assert!(!peer.receiver_holds("gho_fake"), "cleared");
        assert!(!owed(&provider));
        peer.task.abort();
    }

    /// Regression: the consumer revoked and re-authorized this source; the provider only sees
    /// the resulting doc (same generation, same decision). Its periodic round, not only a
    /// forced one, resends the token.
    #[tokio::test]
    async fn a_periodic_round_resends_after_the_peer_revoked_and_reauthorized() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_reauth_periodic", &peer, true).await;
        let _recv_dir = peer.attach_receiver(&provider).await;
        peer.set(FakeDynReply::Real);
        provider.sync_peer_envs(false).await;
        assert!(peer.receiver_holds("gho_fake"));
        let receiver = peer.receiver.lock().unwrap().clone().unwrap();
        for (enabled, at) in [(false, 5_000), (true, 6_000)] {
            receiver.user_settings.write().unwrap().doc.apply_patch(
                gh_toggle_patch(enabled, &provider.node_id),
                test_stamp(at, "x"),
            );
            receiver.apply_local_shared_env_to_proxy();
        }
        assert!(!peer.receiver_holds("gho_fake"));

        let generation = provider.remote_env_generation.load(Ordering::SeqCst);
        let doc = receiver.user_settings.read().unwrap().doc.clone();
        provider.handle_incoming_sync_user_settings(Some(peer.node_id.as_str()), doc);
        assert_eq!(
            provider.remote_env_generation.load(Ordering::SeqCst),
            generation,
            "only the doc changed"
        );
        provider.sync_peer_envs(false).await;
        assert!(peer.receiver_holds("gho_fake"), "healed without force_all");
        let dynamic = peer.counts().1;
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().1, dynamic, "and not resent again");
        peer.task.abort();
    }

    /// Regression: while a `SyncUserSettings` is in flight, this node merges a newer doc from
    /// another peer. The reply only proves the peer holds the doc that was sent, so the next
    /// periodic round resends the newer one instead of taking it as synced.
    #[tokio::test]
    async fn a_doc_merged_while_a_sync_is_in_flight_is_resent() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_doc_in_flight", &peer, true).await;
        provider.sync_peer_envs(false).await;
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().0, 1, "settled");
        let generation = provider.remote_env_generation.load(Ordering::SeqCst);
        let var_doc = |key: &str, node: &str| {
            let mut doc = SharedUserSettingsDoc::default();
            doc.apply_patch(
                SharedUserSettingsPatch {
                    global_vars: BTreeMap::from([(key.into(), Some("v".into()))]),
                    ..Default::default()
                },
                test_stamp(9_000, node),
            );
            doc
        };
        let third = var_doc("FOO", "node-third");
        {
            let provider = Arc::clone(&provider);
            *peer.on_settings.lock().unwrap() = Some(Box::new(move || {
                provider.handle_incoming_sync_user_settings(Some("node-third"), third);
            }));
        }
        // A doc change of our own starts the round; the third peer's lands in flight.
        provider
            .handle_incoming_sync_user_settings(Some("node-fourth"), var_doc("BAR", "node-fourth"));
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().0, 2);
        assert_eq!(
            provider.remote_env_generation.load(Ordering::SeqCst),
            generation,
            "only the doc changed"
        );

        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().0, 3, "the doc merged in flight is resent");
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().0, 3, "and then taken as synced");
        peer.task.abort();
    }

    /// Regression: after the source restarted, the new instance's refusal while the peer still
    /// lacked a doc merged in flight was backed off on that unsent doc. Once the doc is resent
    /// and confirmed, the push is re-decided at once instead of waiting out the backoff.
    #[tokio::test]
    async fn a_refusal_on_a_doc_merged_in_flight_is_retried_once_the_doc_lands() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_refused_in_flight", &peer, true).await;
        provider.sync_peer_envs(false).await;
        provider.sync_peer_envs(false).await;
        let (settled_docs, settled_pushes) = peer.counts();
        let mut third = SharedUserSettingsDoc::default();
        third.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("FOO".into(), Some("v".into()))]),
                ..Default::default()
            },
            test_stamp(9_000, "node-third"),
        );
        {
            let provider = Arc::clone(&provider);
            *peer.on_settings.lock().unwrap() = Some(Box::new(move || {
                provider.handle_incoming_sync_user_settings(Some("node-third"), third);
            }));
        }
        // The doc sync confirms only what was sent; the push decided on the merged doc is
        // refused by a peer that does not hold it yet.
        peer.set(FakeDynReply::RejectNotFirst);
        provider.sync_peer_envs(true).await;
        assert_eq!(peer.counts(), (settled_docs + 1, settled_pushes + 1));
        let backed_off = |p: &TmatedEngine| {
            matches!(
                p.user_settings
                    .read()
                    .unwrap()
                    .gh_push_state
                    .get(&peer.node_id),
                Some(GhPushState::Backoff(_))
            )
        };
        assert!(backed_off(&provider));

        // The next round resends the doc; the push is re-decided on it right away.
        peer.set(FakeDynReply::Accept);
        provider.sync_peer_envs(false).await;
        assert_eq!(
            peer.counts(),
            (settled_docs + 2, settled_pushes + 2),
            "pushed again without waiting out the backoff"
        );
        assert!(matches!(
            provider
                .user_settings
                .read()
                .unwrap()
                .gh_push_state
                .get(&peer.node_id),
            Some(GhPushState::Synced { serve: true, .. })
        ));
        provider.sync_peer_envs(false).await;
        assert_eq!(
            peer.counts(),
            (settled_docs + 2, settled_pushes + 2),
            "settled"
        );
        peer.task.abort();
    }

    /// Regression: with no active source, a clear from an instance the receiver has not seen
    /// retired the instance it knew. After a source restart, the new instance's clear landed
    /// first, the old instance's late clear then retired it, and its newer token was refused.
    #[tokio::test]
    async fn a_late_clear_of_an_old_instance_never_retires_the_new_one() {
        let (receiver, _dir) = make_test_engine("gh_clear_cross_restart").await;
        receiver
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        let source = "node-src";
        receiver.handle_incoming_sync_user_settings(
            Some(source),
            gh_doc_with_provider_presence(source, &[]),
        );
        let push = |inst: &str, vars: BTreeMap<String, String>, generation: u64| {
            receiver.handle_incoming_sync_dynamic_vars(
                Some(source),
                DynamicCredentialKind::GithubCli,
                source,
                Some(inst),
                vars,
                generation,
            )
        };
        let token = |t: &str| BTreeMap::from([("GH_TOKEN".to_string(), t.to_string())]);
        let stale = |r: Result<u64, String>| {
            r.as_ref()
                .is_err_and(|r| parse_stale_dynamic_gen_reject(r).is_some())
        };

        assert!(
            push("inst-b", BTreeMap::new(), 5).is_ok(),
            "new instance seals"
        );
        assert!(
            push("inst-a", BTreeMap::new(), 9).is_ok(),
            "old instance's late clear"
        );
        {
            let us = receiver.user_settings.read().unwrap();
            assert!(us.retired_dynamic_instances.is_empty(), "nobody retired");
            assert!(us.last_dynamic_gen.is_empty(), "nobody promoted");
        }
        // An older clear never lowers a seal; each seal refuses only its own instance's
        // older tokens.
        assert!(push("inst-b", BTreeMap::new(), 2).is_ok());
        assert!(stale(push("inst-b", token("gho_b_old"), 4)));
        assert!(stale(push("inst-a", token("gho_a_old"), 9)));
        assert!(push("inst-b", token("gho_b"), 6).is_ok());
        assert!(holds_token(&receiver, "gho_b"));
    }

    /// Regression: after a receiver restart the source's new instance B is already active
    /// when a late clear from old instance A (never seen by this receiver) arrives. The clear
    /// only seals A; B stays active and keeps accepting its newer generations.
    #[tokio::test]
    async fn a_late_clear_of_an_unseen_instance_never_clears_the_active_one() {
        let (receiver, _dir) = make_test_engine("gh_clear_unseen_vs_active").await;
        receiver
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        let source = "node-src";
        receiver.handle_incoming_sync_user_settings(
            Some(source),
            gh_doc_with_provider_presence(source, &[]),
        );
        let push = |inst: Option<&str>, vars: BTreeMap<String, String>, generation: u64| {
            receiver.handle_incoming_sync_dynamic_vars(
                Some(source),
                DynamicCredentialKind::GithubCli,
                source,
                inst,
                vars,
                generation,
            )
        };
        let token = |t: &str| BTreeMap::from([("GH_TOKEN".to_string(), t.to_string())]);
        let b_active = || {
            let us = receiver.user_settings.read().unwrap();
            us.active_dynamic_sources
                .get(&DynamicCredentialKind::GithubCli)
                .map(String::as_str)
                == Some(source)
                && us.retired_dynamic_instances.is_empty()
        };

        assert!(push(Some("inst-b"), token("gho_b"), 2).is_ok());
        assert!(
            push(Some("inst-a"), BTreeMap::new(), 9).is_ok(),
            "unseen old instance's late clear"
        );
        assert!(b_active() && holds_token(&receiver, "gho_b"));
        assert!(
            push(None, BTreeMap::new(), 9).is_ok(),
            "instance-less clear"
        );
        assert!(b_active() && holds_token(&receiver, "gho_b"));
        assert!(
            push(Some("inst-b"), token("gho_b_replay"), 2)
                .is_err_and(|r| parse_stale_dynamic_gen_reject(&r).is_some()),
            "B's own generation watermark survives foreign clears"
        );
        assert!(
            push(Some("inst-a"), token("gho_a_old"), 9)
                .is_err_and(|r| parse_stale_dynamic_gen_reject(&r).is_some()),
            "A stays sealed"
        );
        assert!(push(Some("inst-b"), token("gho_b2"), 3).is_ok());
        assert!(b_active() && holds_token(&receiver, "gho_b2"));
        // Only B's own clear revokes B.
        assert!(push(Some("inst-b"), BTreeMap::new(), 4).is_ok());
        assert!(!holds_token(&receiver, "gho_b2"));
    }

    /// Regression: a source restarts with its clock behind the stamp of its own earlier
    /// `available = true` presence (clock stepped back). Its logout presence is stamped lower,
    /// so the receiver keeps the old entry and the token; the reply shows the source that
    /// stale copy, and the source re-stamps its current presence past it, so the next sync
    /// revokes the token.
    #[tokio::test]
    async fn a_logout_out_stamped_by_its_own_older_presence_still_revokes_the_token() {
        let (source, _src_dir) = make_test_engine("gh_restamp_src").await;
        let (receiver, _rcv_dir) = make_test_engine("gh_restamp_rcv").await;
        let src = source.node_id.clone();
        let rcv = receiver.node_id.clone();
        receiver
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        source.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));

        // Before the restart: gh available, stamped by a clock an hour ahead of today's.
        let before_restart = tmate_domain::HlcTimestamp::now(&src);
        let mut doc = gh_doc_with_provider_presence(&src, &[]);
        doc.node_creds.get_mut(&src).expect("presence").stamp.hlc = HlcTimestamp {
            wall_ms: before_restart.wall_ms + 3_600_000,
            ..before_restart
        };
        receiver.handle_incoming_sync_user_settings(Some(&src), doc);
        receiver
            .handle_incoming_sync_dynamic_vars(
                Some(&src),
                DynamicCredentialKind::GithubCli,
                &src,
                Some("inst-old"),
                BTreeMap::from([("GH_TOKEN".to_string(), "gho_old".to_string())]),
                3,
            )
            .expect("token accepted");

        // Restarted and logged out: the current presence is stamped by today's clock.
        assert!(source.publish_local_cred_presence().await);
        let own_stamp = |e: &TmatedEngine| {
            e.user_settings.read().unwrap().doc.node_creds[&src]
                .stamp
                .clone()
        };
        let logout_stamp = own_stamp(&source);
        let reply = receiver.handle_incoming_sync_user_settings(Some(&src), source_doc(&source));
        assert!(
            holds_token(&receiver, "gho_old"),
            "the older, higher-stamped presence still wins"
        );

        let rev = source.user_settings.read().unwrap().doc.revision;
        let (_, _, restamped) = source.merge_incoming_user_settings(Some(&rcv), reply);
        assert!(restamped);
        {
            let us = source.user_settings.read().unwrap();
            let own = &us.doc.node_creds[&src];
            assert!(!own.value.is_available(DynamicCredentialKind::GithubCli));
            assert!(own.stamp.hlc.wall_ms >= before_restart.wall_ms + 3_600_000);
            assert!(own.stamp.supersedes(&logout_stamp));
            assert!(
                us.doc.revision > rev,
                "a revision the receiver does not hold"
            );
        }
        // Re-stamping happens once: an identical reply changes nothing further.
        let again = receiver.handle_incoming_sync_user_settings(Some(&src), source_doc(&source));
        assert!(
            !holds_token(&receiver, "gho_old"),
            "the logout revokes the token"
        );
        assert!(
            !receiver
                .user_settings
                .read()
                .unwrap()
                .doc
                .node_cred_available(&src, DynamicCredentialKind::GithubCli)
        );
        let restamp = own_stamp(&source);
        assert!(!source.merge_incoming_user_settings(Some(&rcv), again).2);
        assert_eq!(own_stamp(&source), restamp);
    }

    fn source_doc(engine: &TmatedEngine) -> SharedUserSettingsDoc {
        engine.user_settings.read().unwrap().doc.clone()
    }

    /// `available=true` presence of `node`, stamped by that node an hour ahead of now.
    fn stale_future_presence(node: &str) -> SharedUserSettingsDoc {
        let now = tmate_domain::HlcTimestamp::now(node);
        let mut doc = gh_doc_with_provider_presence(node, &[]);
        doc.node_creds.get_mut(node).expect("presence").stamp.hlc = HlcTimestamp {
            wall_ms: now.wall_ms + 3_600_000,
            ..now
        };
        doc
    }

    /// Re-stamping is one revision past the merge, persisted, and only over a copy stamped by
    /// this node that is not already superseded.
    #[tokio::test]
    async fn own_presence_is_restamped_only_over_a_newer_copy_stamped_by_itself() {
        let (source, _dir) = make_test_engine("gh_restamp_rules").await;
        let src = source.node_id.clone();
        source.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        source.user_settings.write().unwrap().is_holder = true;
        assert!(source.publish_local_cred_presence().await);
        let own = |e: &TmatedEngine| e.user_settings.read().unwrap().doc.node_creds[&src].clone();
        let rev = |e: &TmatedEngine| e.user_settings.read().unwrap().doc.revision;

        // A copy stamped by another node is not this node's presence: ignored.
        let mut forged = stale_future_presence(&src);
        forged.node_creds.get_mut(&src).unwrap().stamp.node_id = "node-other".into();
        let before = own(&source);
        let (_, _, restamped) = source.merge_incoming_user_settings(Some("node-other"), forged);
        assert!(!restamped);
        assert_eq!(own(&source), before);

        // A differing copy the local entry already supersedes changes nothing.
        let mut older = stale_future_presence(&src);
        older.node_creds.get_mut(&src).unwrap().stamp.hlc = HlcTimestamp {
            wall_ms: before.stamp.hlc.wall_ms - 1,
            ..before.stamp.hlc.clone()
        };
        let r0 = rev(&source);
        let (_, _, restamped) = source.merge_incoming_user_settings(Some("node-other"), older);
        assert!(!restamped);
        assert_eq!((own(&source), rev(&source)), (before.clone(), r0));

        // A newer differing copy: re-stamped one revision past the (no-op) merge, and persisted.
        let (_, base, restamped) =
            source.merge_incoming_user_settings(Some("node-other"), stale_future_presence(&src));
        assert!(restamped);
        assert_eq!(rev(&source), base + 1);
        let persisted: SharedUserSettingsDoc = serde_json::from_str(
            &source
                .store
                .get_meta("user_settings_doc")
                .unwrap()
                .expect("persisted"),
        )
        .unwrap();
        assert_eq!(persisted.node_creds[&src], own(&source));
        assert_eq!(persisted.revision, rev(&source));
    }

    /// A peer's echo of this node's presence, however far ahead, never moves the clock of other
    /// settings: not with the same value, not without a local entry, not when the entry is
    /// re-stamped, and not after a restart reloads the re-stamped entry. A later real presence
    /// change still supersedes the re-stamped entry.
    #[tokio::test]
    async fn an_echoed_presence_stamp_never_drags_the_settings_clock() {
        let (source, _dir) = make_test_engine("gh_echo_clock").await;
        let src = source.node_id.clone();
        let hour_ahead = tmate_domain::HlcTimestamp::now(&src).wall_ms + 3_600_000;
        let clock = |e: &TmatedEngine| e.user_settings.read().unwrap().last_hlc.wall_ms;
        let user_edit = |e: &TmatedEngine| {
            e.user_settings
                .write()
                .unwrap()
                .next_stamp(&src, "me")
                .hlc
                .wall_ms
        };

        // No local entry yet: nothing to re-stamp, and the clock stays.
        let (_, _, restamped) =
            source.merge_incoming_user_settings(Some("node-peer"), stale_future_presence(&src));
        assert!(!restamped);
        assert!(clock(&source) < hour_ahead);

        // Same value as the local entry.
        source.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(true));
        source.user_settings.write().unwrap().is_holder = true;
        assert!(source.publish_local_cred_presence().await);
        let mut same = stale_future_presence(&src);
        same.node_creds.get_mut(&src).unwrap().value =
            source.user_settings.read().unwrap().doc.node_creds[&src]
                .value
                .clone();
        let (_, _, restamped) = source.merge_incoming_user_settings(Some("node-peer"), same);
        assert!(!restamped);
        assert!(clock(&source) < hour_ahead);

        // Another value: only the presence entry is re-stamped past the echo.
        source.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        assert!(source.publish_local_cred_presence().await);
        let (_, _, restamped) =
            source.merge_incoming_user_settings(Some("node-peer"), stale_future_presence(&src));
        assert!(restamped);
        let restamp = source.user_settings.read().unwrap().doc.node_creds[&src]
            .stamp
            .clone();
        assert!(restamp.hlc.wall_ms >= hour_ahead);
        assert!(clock(&source) < hour_ahead);
        assert!(
            user_edit(&source) < hour_ahead,
            "user settings keep the real clock"
        );

        // A restart reloads the re-stamped entry without adopting its clock.
        let reloaded = SharedUserSettingsState::load_initial(&source.store, &src, "me");
        assert_eq!(reloaded.doc.node_creds[&src].stamp, restamp);
        assert!(reloaded.last_hlc.wall_ms < hour_ahead);

        // Logging in again still wins over the re-stamped logout.
        source.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(true));
        assert!(source.publish_local_cred_presence().await);
        let login = source.user_settings.read().unwrap().doc.node_creds[&src].clone();
        assert!(login.value.is_available(DynamicCredentialKind::GithubCli));
        assert!(login.stamp.supersedes(&restamp));
        assert!(clock(&source) < hour_ahead);
    }

    #[test]
    fn own_presence_stamp_uses_the_clock_unless_the_floor_is_ahead() {
        let mut st = SharedUserSettingsState::default();
        let at = |wall_ms: i64, logical: u32| {
            tmate_domain::LwwStamp::new(
                HlcTimestamp {
                    wall_ms,
                    logical,
                    node_id: "n".into(),
                },
                "n",
                "me",
            )
        };
        let now = tmate_domain::HlcTimestamp::now("n").wall_ms;
        for floor in [None, Some(at(now - 60_000, 5))] {
            let s = st.own_presence_stamp("n", "me", floor.as_ref()).unwrap();
            assert_eq!(s.hlc, st.last_hlc, "the regular clock");
        }
        let hlc = |s: tmate_domain::LwwStamp| (s.hlc.wall_ms, s.hlc.logical);
        let ahead = now + 3_600_000;
        let own = |st: &mut SharedUserSettingsState, f| st.own_presence_stamp("n", "me", Some(&f));
        assert_eq!(own(&mut st, at(ahead, 7)).map(hlc), Some((ahead, 8)));
        assert_eq!(
            own(&mut st, at(ahead, u32::MAX)).map(hlc),
            Some((ahead + 1, 0))
        );
        assert_eq!(own(&mut st, at(i64::MAX, u32::MAX)), None);
        assert!(
            st.last_hlc.wall_ms < ahead,
            "the clock never follows the floor"
        );
    }

    /// An echo that cannot be superseded is left alone instead of bumping the revision every
    /// round; a maximal logical counter carries into the wall clock.
    #[tokio::test]
    async fn a_saturated_echo_never_spins_the_revision() {
        let (source, _dir) = make_test_engine("gh_echo_saturated").await;
        let src = source.node_id.clone();
        source.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        assert!(source.publish_local_cred_presence().await);
        let echo = |wall_ms: i64, logical: u32| {
            let mut doc = SharedUserSettingsDoc {
                node_creds: gh_doc_with_provider_presence(&src, &[]).node_creds,
                ..Default::default()
            };
            let hlc = &mut doc.node_creds.get_mut(&src).unwrap().stamp.hlc;
            hlc.wall_ms = wall_ms;
            hlc.logical = logical;
            doc
        };
        let state = |e: &TmatedEngine| {
            let us = e.user_settings.read().unwrap();
            (us.doc.node_creds[&src].clone(), us.doc.revision)
        };

        let before = state(&source);
        for _ in 0..3 {
            let (_, base, restamped) =
                source.merge_incoming_user_settings(Some("node-peer"), echo(i64::MAX, u32::MAX));
            assert!(!restamped);
            assert_eq!(source.user_settings.read().unwrap().doc.revision, base);
        }
        assert_eq!(state(&source), before);

        let far = tmate_domain::HlcTimestamp::now(&src).wall_ms + 3_600_000;
        let (_, base, restamped) =
            source.merge_incoming_user_settings(Some("node-peer"), echo(far, u32::MAX));
        assert!(restamped);
        let (own, rev) = state(&source);
        assert_eq!((own.stamp.hlc.wall_ms, own.stamp.hlc.logical), (far + 1, 0));
        assert_eq!(rev, base + 1);
    }

    /// A presence entry its owner re-stamped ahead of its clock reaches another node without
    /// dragging that node's settings clock, neither live nor after a restart reloads it.
    #[tokio::test]
    async fn a_restamped_presence_never_drags_another_nodes_clock() {
        let (a, _a_dir) = make_test_engine("gh_restamp_spread_a").await;
        let (b, _b_dir) = make_test_engine("gh_restamp_spread_b").await;
        let (src, rcv) = (a.node_id.clone(), b.node_id.clone());
        a.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        b.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        b.user_settings.write().unwrap().is_holder = true;
        let hour_ahead = tmate_domain::HlcTimestamp::now(&src).wall_ms + 3_600_000;
        assert!(a.publish_local_cred_presence().await);
        assert!(
            a.merge_incoming_user_settings(Some(&rcv), stale_future_presence(&src))
                .2
        );
        let restamp = a.user_settings.read().unwrap().doc.node_creds[&src].clone();
        assert!(restamp.stamp.hlc.wall_ms >= hour_ahead);

        b.handle_incoming_sync_user_settings(Some(&src), source_doc(&a));
        {
            let mut us = b.user_settings.write().unwrap();
            assert_eq!(
                us.doc.node_creds[&src], restamp,
                "the presence itself is taken"
            );
            assert!(us.last_hlc.wall_ms < hour_ahead);
            assert!(us.next_stamp(&rcv, "me").hlc.wall_ms < hour_ahead);
        }
        let reloaded = SharedUserSettingsState::load_initial(&b.store, &rcv, "me");
        assert_eq!(reloaded.doc.node_creds[&src], restamp);
        assert!(reloaded.last_hlc.wall_ms < hour_ahead);
    }

    /// Only an echo within a real clock skew is re-stamped over: an absurd or near-saturated
    /// one is ignored, and later real presence changes still publish.
    #[tokio::test]
    async fn an_absurdly_stamped_echo_never_freezes_the_own_presence() {
        let (source, _dir) = make_test_engine("gh_echo_bound").await;
        let src = source.node_id.clone();
        source.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        assert!(source.publish_local_cred_presence().await);
        let echo = |wall_ms: i64, logical: u32| {
            let mut doc = SharedUserSettingsDoc {
                node_creds: gh_doc_with_provider_presence(&src, &[]).node_creds,
                ..Default::default()
            };
            let hlc = &mut doc.node_creds.get_mut(&src).unwrap().stamp.hlc;
            hlc.wall_ms = wall_ms;
            hlc.logical = logical;
            doc
        };
        let day = 24 * 3_600_000;
        let now = tmate_domain::HlcTimestamp::now(&src).wall_ms;
        for (wall, logical) in [
            (i64::MAX, u32::MAX - 1),
            (i64::MAX - 1, 0),
            (now + 8 * day, 0),
        ] {
            let (_, base, restamped) =
                source.merge_incoming_user_settings(Some("node-peer"), echo(wall, logical));
            assert!(!restamped, "echo at {wall}/{logical}");
            assert_eq!(source.user_settings.read().unwrap().doc.revision, base);
        }
        // Logging in and out again still publishes, each superseding the last.
        let own = |e: &TmatedEngine| e.user_settings.read().unwrap().doc.node_creds[&src].clone();
        for available in [true, false] {
            let before = own(&source);
            source.set_local_cred_availability_override(
                DynamicCredentialKind::GithubCli,
                Some(available),
            );
            assert!(source.publish_local_cred_presence().await);
            let after = own(&source);
            assert_eq!(
                after.value.is_available(DynamicCredentialKind::GithubCli),
                available
            );
            assert!(after.stamp.supersedes(&before.stamp));
        }
        // A skew within the bound is still superseded.
        let (_, _, restamped) =
            source.merge_incoming_user_settings(Some("node-peer"), echo(now + 6 * day, 0));
        assert!(restamped);
    }

    /// A round whose reply made this node re-stamp its presence records only the sent revision
    /// as held by the peer, so the next round resends the re-stamped doc (once).
    #[tokio::test]
    async fn a_restamp_from_a_reply_is_resent_on_the_next_round() {
        use std::sync::atomic::Ordering;
        let peer = FakeGhPeer::spawn().await;
        let (source, _dir) = gh_provider_for("gh_restamp_round", &peer, true).await;
        let src = source.node_id.clone();
        source.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        let stale = stale_future_presence(&src);
        *peer.settings_reply.lock().unwrap() = Some(Box::new(move |_| stale.clone()));

        source.sync_peer_envs(false).await;
        assert_eq!(peer.settings.load(Ordering::SeqCst), 1);
        source.sync_peer_envs(false).await;
        assert_eq!(
            peer.settings.load(Ordering::SeqCst),
            2,
            "the re-stamped revision is not yet held by the peer"
        );
        source.sync_peer_envs(false).await;
        assert_eq!(peer.settings.load(Ordering::SeqCst), 2);
    }

    /// A legacy token carries no instance, so any clear from its node still revokes it.
    #[tokio::test]
    async fn a_clear_from_the_source_node_revokes_its_legacy_token() {
        let (receiver, _dir) = make_test_engine("gh_clear_legacy_active").await;
        receiver
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        let source = "node-src";
        receiver.handle_incoming_sync_user_settings(
            Some(source),
            gh_doc_with_provider_presence(source, &[]),
        );
        let push = |inst: Option<&str>, vars: BTreeMap<String, String>, generation: u64| {
            receiver.handle_incoming_sync_dynamic_vars(
                Some(source),
                DynamicCredentialKind::GithubCli,
                source,
                inst,
                vars,
                generation,
            )
        };
        let token = |t: &str| BTreeMap::from([("GH_TOKEN".to_string(), t.to_string())]);
        for clear_inst in [None, Some("inst-upgraded")] {
            assert!(push(None, token("gho_legacy"), 10).is_ok());
            assert!(holds_token(&receiver, "gho_legacy"));
            assert!(push(clear_inst, BTreeMap::new(), 11).is_ok());
            assert!(!holds_token(&receiver, "gho_legacy"), "{clear_inst:?}");
            receiver
                .user_settings
                .write()
                .unwrap()
                .last_dynamic_gen
                .clear();
        }
    }

    /// Regression: a clear overtakes the token it revokes on another stream and finds no
    /// active source. It removes nothing, but seals the source's generation so the older token
    /// arriving afterwards is refused instead of applied with its clear already acknowledged.
    #[tokio::test]
    async fn a_clear_that_overtakes_its_token_still_refuses_the_late_token() {
        let (receiver, _dir) = make_test_engine("gh_clear_overtakes").await;
        receiver
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        let source = "node-src";
        receiver.handle_incoming_sync_user_settings(
            Some(source),
            gh_doc_with_provider_presence(source, &[]),
        );
        let push = |vars: BTreeMap<String, String>, generation: u64| {
            receiver.handle_incoming_sync_dynamic_vars(
                Some(source),
                DynamicCredentialKind::GithubCli,
                source,
                Some("inst-1"),
                vars,
                generation,
            )
        };
        let token = |t: &str| BTreeMap::from([("GH_TOKEN".to_string(), t.to_string())]);

        assert!(
            push(BTreeMap::new(), 3).is_ok(),
            "clear with no active source"
        );
        assert!(
            !receiver
                .user_settings
                .read()
                .unwrap()
                .active_dynamic_sources
                .contains_key(&DynamicCredentialKind::GithubCli)
        );
        let late = push(token("gho_late"), 1);
        assert!(
            late.as_ref()
                .is_err_and(|r| parse_stale_dynamic_gen_reject(r).is_some()),
            "{late:?}"
        );
        assert!(!holds_token(&receiver, "gho_late"));

        // A repeated or older clear stays an acknowledged no-op; a newer token is applied.
        assert!(push(BTreeMap::new(), 3).is_ok());
        assert!(push(BTreeMap::new(), 2).is_ok());
        assert!(push(token("gho_new"), 5).is_ok());
        assert!(holds_token(&receiver, "gho_new"));
    }

    /// Regression: the ack of an older clear arrives after the ack of a newer token push. It
    /// must neither drop the clear owed for that token nor overwrite the newer outcome.
    #[tokio::test]
    async fn a_late_clear_ack_does_not_undo_a_newer_token_push() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_late_clear_ack", &peer, true).await;
        let node = peer.node_id.clone();
        provider.sync_peer_envs(false).await;
        let owed = |p: &TmatedEngine| {
            p.user_settings
                .read()
                .unwrap()
                .gh_pushed_peers
                .contains(&node)
        };
        assert!(owed(&provider));

        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *GH_CLEAR_COMMIT_GATE.lock().unwrap() =
            Some((node.clone(), Arc::clone(&reached), Arc::clone(&release)));
        provider
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        let clearing = {
            let provider = Arc::clone(&provider);
            tokio::spawn(async move { provider.sync_peer_envs(false).await })
        };
        reached.notified().await;

        // Login back with a new token while the clear's ack is still on its way.
        provider.set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(true));
        provider.set_forwarded_dynamic_vars(BTreeMap::from([(
            "GH_TOKEN".to_string(),
            "gho_new".to_string(),
        )]));
        provider.sync_peer_envs(false).await;
        assert!(matches!(
            gh_state(&provider, &node),
            Some(GhPushState::Synced { serve: true, .. })
        ));
        release.notify_one();
        clearing.await.unwrap();
        assert!(
            owed(&provider),
            "the late clear ack keeps the new token's clear owed"
        );
        assert!(matches!(
            gh_state(&provider, &node),
            Some(GhPushState::Synced { serve: true, .. })
        ));

        // So stopping to serve again still sends the clear.
        provider
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        let dynamic = peer.counts().1;
        provider.sync_peer_envs(false).await;
        assert_eq!(peer.counts().1, dynamic + 1, "the clear is sent");
        assert!(!owed(&provider));
        peer.task.abort();
    }

    /// Regression: whether this node stopped being the gh source is decided under
    /// `user_settings`, so a restore that wrote a new token in between is not cleared.
    #[tokio::test]
    async fn a_concurrent_restore_is_not_cleared_as_a_stopped_source() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_stop_recheck", &peer, true).await;
        provider.sync_peer_envs(false).await;
        assert!(provider.user_settings.read().unwrap().was_dynamic_gh_source);

        provider
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        let restore = Arc::clone(&provider);
        *BEFORE_STOP_SOURCE_CHECK.lock().unwrap() = Some((
            provider.node_id.clone(),
            Box::new(move || {
                restore.set_local_cred_availability_override(
                    DynamicCredentialKind::GithubCli,
                    Some(true),
                );
                restore.set_forwarded_dynamic_vars(BTreeMap::from([(
                    "GH_TOKEN".to_string(),
                    "gho_restored".to_string(),
                )]));
            }),
        ));
        provider.sync_peer_envs(false).await;
        assert_eq!(
            provider
                .forwarded_dynamic_vars
                .read()
                .unwrap()
                .get("GH_TOKEN")
                .map(String::as_str),
            Some("gho_restored")
        );
        peer.task.abort();
    }

    /// A clear still owed to a peer is dropped, with the peer, once the peer is forgotten.
    #[tokio::test]
    async fn an_owed_clear_is_dropped_with_the_forgotten_peer() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_clear_forget", &peer, true).await;
        provider.sync_peer_envs(false).await;
        provider
            .set_local_cred_availability_override(DynamicCredentialKind::GithubCli, Some(false));
        peer.set(FakeDynReply::RejectNotFirst);
        provider.sync_peer_envs(false).await;
        assert!(
            provider
                .user_settings
                .read()
                .unwrap()
                .gh_pending_clears
                .contains_key(&peer.node_id)
        );

        provider.store.remove_server("srv-fake").unwrap();
        provider.sync_peer_envs(false).await;
        let us = provider.user_settings.read().unwrap();
        assert!(us.gh_pending_clears.is_empty() && us.gh_pushed_peers.is_empty());
        drop(us);
        peer.task.abort();
    }

    /// A consumer that notices on refresh that gh was switched off revokes the relayed token
    /// like a toggle does: the source's next resend of that generation is applied again.
    #[tokio::test]
    async fn a_refresh_that_drops_a_disabled_relay_lowers_its_watermark() {
        let peer = FakeGhPeer::spawn().await;
        let (provider, _dir) = gh_provider_for("gh_refresh_revoke", &peer, true).await;
        let _recv_dir = peer.attach_receiver(&provider).await;
        peer.set(FakeDynReply::Real);
        provider.sync_peer_envs(false).await;
        assert!(peer.receiver_holds("gho_fake"));
        let receiver = peer.receiver.lock().unwrap().clone().unwrap();
        let key = (DynamicCredentialKind::GithubCli, provider.node_id.clone());
        let held = receiver.user_settings.read().unwrap().last_dynamic_gen[&key].1;

        receiver
            .set_forwarded_dynamic_vars(BTreeMap::from([("GH_TOKEN".into(), "gho_own".into())]));
        receiver.user_settings.write().unwrap().doc.apply_patch(
            gh_toggle_patch(false, &provider.node_id),
            test_stamp(5_000, "x"),
        );
        receiver.refresh_dynamic_gh_token_and_sync(false).await;
        let us = receiver.user_settings.read().unwrap();
        assert!(
            !us.active_dynamic_sources
                .contains_key(&DynamicCredentialKind::GithubCli)
        );
        assert_eq!(us.last_dynamic_gen[&key].1, held - 1);
        drop(us);
        peer.task.abort();
    }
}
