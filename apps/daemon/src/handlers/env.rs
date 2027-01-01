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
    /// Which `source_node_id` pushed the currently active `cred_proxy_state.dynamic_vars` per kind.
    pub active_dynamic_sources:
        std::collections::HashMap<tmate_domain::DynamicCredentialKind, String>,
    /// True once this node has pushed `GithubCli` dynamic vars to peers as the designated source;
    /// used to push an explicit empty unset when this node stops being source.
    pub was_dynamic_gh_source: bool,
    /// Peer node ids this node currently serves `GH_TOKEN` to (first provider in their order).
    pub gh_push_targets: std::collections::BTreeSet<String>,
    /// Peer `server_id`s that received non-empty `GH_TOKEN` from this node and must get an
    /// explicit empty clear once this node stops serving them.
    pub gh_pushed_peers: std::collections::HashSet<String>,
    /// Last synced `doc.revision` per online peer `server_id` (cleared when peer goes offline).
    pub peer_doc_sync_rev: std::collections::HashMap<String, u64>,
}

impl SharedUserSettingsState {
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
            if let Some(max_hlc) = doc.max_hlc() {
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
}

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
        mut incoming: tmate_domain::SharedUserSettingsDoc,
    ) -> tmate_domain::SharedUserSettingsDoc {
        incoming.retain_sender_node_creds(sender_node_id);
        let mut changed = false;
        let merged = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            // Always advance local HLC against the maximum observed incoming stamp (M4) so
            // subsequent edits on a slow/clock-skewed node strictly supersede observed edits.
            if let Some(max_hlc) = incoming.max_hlc() {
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
            if changed {
                self.persist_user_settings_if_holder(&guard);
            }
            guard.doc.clone()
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
        merged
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
        let next_gen = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            if vars.is_empty() {
                // An explicit clear only ever removes what that same peer pushed earlier.
                if guard.active_dynamic_sources.get(&kind).map(String::as_str) != Some(auth_id) {
                    return Ok(self
                        .cred_proxy_state
                        .read()
                        .expect("cred proxy state lock")
                        .dotenv_generation);
                }
            } else {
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
            let key = (kind, auth_id.to_string());
            let clean_inst = source_instance_id.map(str::trim).filter(|s| !s.is_empty());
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
                match guard.last_dynamic_gen.get(&key).cloned() {
                    Some((Some(prev_inst), prev_gen)) if prev_inst == inst => {
                        if generation <= prev_gen {
                            return Err(format!(
                                "stale dynamic vars generation {generation} <= {prev_gen} for {kind:?}"
                            ));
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
                    return Err(format!(
                        "stale dynamic vars generation {generation} <= {prev_gen} for {kind:?}"
                    ));
                }
                guard.last_dynamic_gen.insert(key, (None, generation));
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
        let dyn_vars = self
            .forwarded_dynamic_vars
            .read()
            .expect("forwarded_dynamic_vars lock")
            .clone();
        let dyn_is_source = self.is_dynamic_gh_source_and_enabled();
        let stopped_being_source = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            if !dyn_is_source && guard.was_dynamic_gh_source {
                guard.was_dynamic_gh_source = false;
                true
            } else {
                false
            }
        };
        if stopped_being_source {
            self.forwarded_dynamic_vars
                .write()
                .expect("forwarded_dynamic_vars lock")
                .clear();
            self.remote_env_generation.fetch_add(1, Ordering::SeqCst);
        }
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

        let mut targets: Vec<(String, String, String)> = Vec::new();
        {
            let mut synced_rev = self.user_settings.write().expect("user_settings lock");
            let mut synced_legacy = self
                .peer_env_sync_gen
                .lock()
                .expect("peer_env_sync_gen lock");
            for srv in &servers {
                if srv.id == "local" {
                    continue;
                }
                if srv.status != ServerStatus::Online {
                    synced_rev.peer_doc_sync_rev.remove(&srv.id);
                    synced_legacy.remove(&srv.id);
                    continue;
                }
                let already_synced = !force_all
                    && !stopped_being_source
                    && hydrated
                    && synced_rev.peer_doc_sync_rev.get(&srv.id) == Some(&doc_rev)
                    && synced_legacy.get(&srv.id) == Some(&current_gen);
                if already_synced {
                    continue;
                }
                // Settings and credentials go only to a peer known by identity: every send below
                // is pinned to this NodeId, whatever node the address maps to by then.
                if let Some(peer_node_id) = srv.node_id.clone().filter(|id| !id.is_empty())
                    && let Some(peer_addr) = self.peer_mesh_addr(&srv.id)
                {
                    targets.push((srv.id.clone(), peer_node_id, peer_addr));
                }
            }
        }

        for (srv_id, peer_node_id, peer_addr) in targets {
            let frame = MeshFrame::SyncUserSettings {
                doc: Box::new(doc.clone()),
            };
            match self
                .mesh
                .send_frame_to_node(&peer_addr, Some(&peer_node_id), &frame)
                .await
            {
                Ok(MeshFrame::SyncUserSettings { doc: remote_doc }) => {
                    // The pinned mTLS handshake proved the reply comes from `peer_node_id`, the
                    // node every decision below (presence, serving, pushes) is made for.
                    let merged =
                        self.handle_incoming_sync_user_settings(Some(&peer_node_id), *remote_doc);
                    self.user_settings
                        .write()
                        .expect("user_settings lock")
                        .peer_doc_sync_rev
                        .insert(srv_id.clone(), merged.revision);
                    // Push ephemeral dynamic vars ONLY to peers this node serves (the peer has no
                    // local login and this node is first in its provider order) after merging
                    // the peer's response; send an explicit empty clear to peers it stopped
                    // serving.
                    let serve = self.is_dynamic_gh_source_and_enabled()
                        && self.gh_should_serve_peer(&merged, &peer_node_id, &servers);
                    let was_pushed = self
                        .user_settings
                        .read()
                        .expect("user_settings lock")
                        .gh_pushed_peers
                        .contains(&srv_id);
                    let mut dyn_ok = true;
                    if serve || was_pushed {
                        let (vars, generation) = if serve {
                            (dyn_vars.clone(), current_gen.max(1))
                        } else {
                            // Two steps: the clear takes a fresh generation and later pushes use
                            // a strictly higher one, so neither is rejected as stale.
                            let g = self
                                .remote_env_generation
                                .fetch_add(2, Ordering::SeqCst)
                                .saturating_add(1);
                            (BTreeMap::new(), g)
                        };
                        let dyn_frame = MeshFrame::SyncDynamicVars {
                            kind: tmate_domain::DynamicCredentialKind::GithubCli,
                            source_node_id: self.node_id.clone(),
                            source_instance_id: Some(self.instance_id.clone()),
                            vars,
                            generation,
                        };
                        match self
                            .mesh
                            .send_frame_to_node(&peer_addr, Some(&peer_node_id), &dyn_frame)
                            .await
                        {
                            Ok(MeshFrame::Reject { reason }) => {
                                tracing::warn!(
                                    peer = %srv_id,
                                    reason = %reason,
                                    "peer rejected SyncDynamicVars"
                                );
                                dyn_ok = !serve;
                                if !serve {
                                    self.user_settings
                                        .write()
                                        .expect("user_settings lock")
                                        .gh_pushed_peers
                                        .remove(&srv_id);
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    peer = %srv_id,
                                    error = %e,
                                    "failed to send SyncDynamicVars to peer"
                                );
                                dyn_ok = false;
                            }
                            Ok(_) => {
                                let mut us =
                                    self.user_settings.write().expect("user_settings lock");
                                if serve && !dyn_vars.is_empty() {
                                    us.was_dynamic_gh_source = true;
                                    us.gh_pushed_peers.insert(srv_id.clone());
                                } else {
                                    us.gh_pushed_peers.remove(&srv_id);
                                }
                            }
                        }
                    }
                    if dyn_ok {
                        self.peer_env_sync_gen
                            .lock()
                            .expect("peer_env_sync_gen lock")
                            .insert(srv_id, current_gen);
                    }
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
                }
                _ => {}
            }
        }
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
                guard
                    .active_dynamic_sources
                    .remove(&tmate_domain::DynamicCredentialKind::GithubCli);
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
                            us.active_dynamic_sources.remove(&kind);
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
}
