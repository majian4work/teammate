use crate::*;

impl TmatedEngine {
    pub(crate) fn load_hindsight_config(&self) -> HindsightConfig {
        self.store
            .get_meta("hindsight_config")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<HindsightConfig>(&raw).ok())
            .unwrap_or_default()
    }

    pub(crate) fn load_dotenv_config(&self) -> tmate_domain::DotenvConfig {
        self.store
            .get_meta("dotenv_config")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<tmate_domain::DotenvConfig>(&raw).ok())
            .unwrap_or_default()
    }

    pub(crate) fn handle_get_dotenv_config(&self) -> ClientResponse {
        ClientResponse::DotenvConfig(self.load_dotenv_config())
    }

    pub(crate) async fn handle_save_dotenv_config(
        &self,
        mut config: tmate_domain::DotenvConfig,
    ) -> ClientResponse {
        let prev = self.load_dotenv_config();
        config.generation = prev.generation.saturating_add(1).max(1);
        let json = match serde_json::to_string(&config) {
            Ok(j) => j,
            Err(e) => return err_resp("serialize", e),
        };
        if let Err(e) = self.store.set_meta("dotenv_config", &json) {
            return err_resp("storage", e);
        }

        let parsed_vars = config.parsed_vars();
        self.apply_local_env_to_proxy(&config);

        // Bump monotonic remote env generation and push merged (.env + ephemeral dynamic vars)
        // to all online Mesh peers (never persisted to remote disk).
        self.remote_env_generation
            .fetch_max(config.generation, Ordering::SeqCst);
        self.remote_env_generation.fetch_add(1, Ordering::SeqCst);
        self.sync_peer_envs(true).await;

        self.emit_event(
            "env.dotenv_updated",
            "dotenv",
            format!(
                "Dotenv v{} saved ({} vars, {})",
                config.generation,
                parsed_vars.len(),
                if config.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            serde_json::json!({
                "generation": config.generation,
                "enabled": config.enabled,
                "var_count": parsed_vars.len(),
                "disabled_servers": config.disabled_servers,
            }),
        );
        ClientResponse::DotenvConfig(config)
    }

    pub(crate) fn handle_sync_remote_dotenv(
        &self,
        enabled: bool,
        vars: BTreeMap<String, String>,
        generation: u64,
    ) -> ClientResponse {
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

    pub(crate) fn is_dynamic_gh_enabled(&self) -> bool {
        self.store
            .list_dynamic_credentials()
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.kind == tmate_domain::DynamicCredentialKind::GithubCli)
            .map(|c| c.enabled && c.detected_locally)
            .unwrap_or(false)
    }

    /// Update the in-memory ephemeral dynamic credential map forwarded to remote peers.
    /// Returns `(changed, effective_generation)`.
    pub fn set_forwarded_dynamic_vars(&self, vars: BTreeMap<String, String>) -> (bool, u64) {
        let mut guard = self
            .forwarded_dynamic_vars
            .write()
            .expect("forwarded_dynamic_vars lock");
        if *guard == vars {
            return (false, self.remote_env_generation.load(Ordering::SeqCst));
        }
        *guard = vars;
        let next_gen = self
            .remote_env_generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        (true, next_gen)
    }

    /// Push merged `.env` + ephemeral dynamic credential vars (e.g. `GH_TOKEN`) strictly in memory
    /// to online Mesh peers. Skips peers already at `current_gen` unless `force_all` is true, and
    /// clears sync tracking for offline peers so reconnecting/restarted peers re-sync automatically.
    pub async fn sync_peer_envs(&self, force_all: bool) {
        let config = self.load_dotenv_config();
        let dyn_vars = self
            .forwarded_dynamic_vars
            .read()
            .expect("forwarded_dynamic_vars lock")
            .clone();
        let current_gen = self.remote_env_generation.load(Ordering::SeqCst);

        let Ok(servers) = self.store.list_servers() else {
            return;
        };

        let mut targets: Vec<(String, String)> = Vec::new();
        {
            let mut synced = self
                .peer_env_sync_gen
                .lock()
                .expect("peer_env_sync_gen lock");
            for srv in servers {
                if srv.id == "local" {
                    continue;
                }
                if srv.status != ServerStatus::Online {
                    synced.remove(&srv.id);
                    continue;
                }
                if !force_all && synced.get(&srv.id) == Some(&current_gen) {
                    continue;
                }
                if let Some(peer_addr) = self.peer_mesh_addr(&srv.id) {
                    targets.push((srv.id, peer_addr));
                }
            }
        }

        for (srv_id, peer_addr) in targets {
            let (enabled_for_peer, peer_vars) = merge_peer_env_vars(&config, &srv_id, &dyn_vars);
            let resp = self
                .forward_request_to_peer(
                    &peer_addr,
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

    pub(crate) fn apply_local_env_to_proxy(&self, config: &tmate_domain::DotenvConfig) {
        let dyn_vars = self
            .forwarded_dynamic_vars
            .read()
            .expect("forwarded_dynamic_vars lock")
            .clone();
        let (local_enabled, local_vars) = merge_peer_env_vars(config, "local", &dyn_vars);
        let next_gen = {
            let mut guard = self
                .cred_proxy_state
                .write()
                .expect("cred proxy state lock");
            guard.dotenv_enabled = local_enabled;
            let effective_gen = config
                .generation
                .max(guard.dotenv_generation.saturating_add(1));
            let active_vars = if local_enabled {
                local_vars
            } else {
                BTreeMap::new()
            };
            guard.set_dotenv_vars(active_vars, effective_gen);
            effective_gen
        };
        let _ = write_dotenv_gen_file(&self.config.data_dir, next_gen);
    }

    /// Re-read the local `gh auth token` strictly in memory when `GitHub CLI (gh)` is enabled
    /// (or clear it when disabled / logged out), update the local loopback env proxy for local
    /// shells, and push updates to online Mesh peers if the token changed (e.g. scope refresh,
    /// expiring token rotation, logout) or `force_push` is set.
    pub async fn refresh_dynamic_gh_token_and_sync(&self, force_push: bool) {
        let mut next_vars = BTreeMap::new();
        if self.is_dynamic_gh_enabled()
            && let Ok(Some(tok)) = tokio::task::spawn_blocking(read_ephemeral_gh_token).await
        {
            next_vars.insert("GH_TOKEN".to_string(), tok);
        }
        let (changed, _) = self.set_forwarded_dynamic_vars(next_vars);
        if changed || force_push {
            let cfg = self.load_dotenv_config();
            self.apply_local_env_to_proxy(&cfg);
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

    pub(crate) fn handle_get_memory_config(&self) -> ClientResponse {
        let hindsight = self.load_hindsight_config();
        let local_entries_count = self.memory.count().unwrap_or(0);
        ClientResponse::MemoryConfig(MemoryConfigView {
            hindsight,
            local_entries_count,
        })
    }

    pub(crate) fn handle_set_memory_config(&self, config: HindsightConfig) -> ClientResponse {
        let json = match serde_json::to_string(&config) {
            Ok(j) => j,
            Err(e) => return err_resp("serialize", e),
        };
        if let Err(e) = self.store.set_meta("hindsight_config", &json) {
            return err_resp("storage", e);
        }
        self.emit_event(
            "memory.config_updated",
            "hindsight",
            format!(
                "Hindsight integration {}",
                if config.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            serde_json::json!({ "enabled": config.enabled, "base_url": config.base_url }),
        );
        self.handle_get_memory_config()
    }

    pub(crate) async fn handle_remember_note(
        &self,
        workspace_name: String,
        kind: MemoryKind,
        content: String,
        tags: Vec<String>,
    ) -> ClientResponse {
        let entry =
            match self
                .memory
                .remember(&workspace_name, kind, &content, tags.clone(), "local")
            {
                Ok(e) => e,
                Err(e) => return err_resp("memory_store", e),
            };
        let hs_cfg = self.load_hindsight_config();
        if hs_cfg.enabled {
            let provider = HindsightProvider::new(hs_cfg, None);
            let bank = provider.workspace_bank_id(&workspace_name);
            if let Err(e) = provider
                .retain(&bank, &entry.content, "remember-note", &tags, false)
                .await
            {
                tracing::warn!("Hindsight retain failed (non-fatal): {e}");
            }
        }
        self.emit_event(
            "memory.remembered",
            &entry.id,
            format!("Saved memory note for workspace '{workspace_name}'"),
            serde_json::json!({ "workspace": workspace_name }),
        );
        ClientResponse::MemoryEntry(entry)
    }

    pub(crate) async fn handle_recall_memory(
        &self,
        workspace_name: Option<String>,
        query: String,
        limit: usize,
    ) -> ClientResponse {
        let mut results = match self.memory.recall(workspace_name.as_deref(), &query, limit) {
            Ok(entries) => entries,
            Err(e) => return err_resp("memory_recall", e),
        };

        let hs_cfg = self.load_hindsight_config();
        if hs_cfg.enabled
            && !query.trim().is_empty()
            && let Some(ws) = workspace_name.as_deref().filter(|w| !w.is_empty())
        {
            let provider = HindsightProvider::new(hs_cfg, None);
            let bank = provider.workspace_bank_id(ws);
            match provider.recall(&bank, ws, &query, limit).await {
                Ok(mut remote) => results.append(&mut remote),
                Err(e) => tracing::warn!("Hindsight recall failed (using local FTS5 only): {e}"),
            }
        }
        ClientResponse::MemoryEntries(results)
    }
}
