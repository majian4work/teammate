use crate::*;

impl TmateApp {
    pub(crate) fn apply_locale_placeholders(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let loc = self.locale;
        let inputs: &[(&Entity<InputState>, TextKey)] = &[
            (&self.diff_comment_input, TextKey::ReviewCommentPlaceholder),
            (&self.ns_title_input, TextKey::WorkspaceTitlePlaceholder),
            (&self.add_srv_ssh_cmd_input, TextKey::SshInputPlaceholder),
            (
                &self.add_srv_search_input,
                TextKey::FilterSshConfigPlaceholder,
            ),
            (&self.evolve_idea_input, TextKey::SelfImproveGoalPlaceholder),
            (&self.env_key_input, TextKey::EnvKeyPlaceholder),
            (&self.env_val_input, TextKey::EnvValuePlaceholder),
            (&self.server_env_key_input, TextKey::EnvKeyPlaceholder),
            (&self.server_env_val_input, TextKey::EnvValuePlaceholder),
            (&self.pr_title_input, TextKey::PrTitlePlaceholder),
            (&self.bot_name_input, TextKey::BotNamePlaceholder),
            (&self.bot_cron_input, TextKey::BotCronPlaceholder),
            (&self.bot_precheck_input, TextKey::BotPrecheckPlaceholder),
            (&self.hindsight_url_input, TextKey::HindsightUrlPlaceholder),
            (
                &self.hindsight_prefix_input,
                TextKey::HindsightPrefixPlaceholder,
            ),
            (&self.mesh_peer_addr_input, TextKey::MeshPeerAddrPlaceholder),
            (&self.term_search_input, TextKey::SearchTerminalPlaceholder),
            (&self.rename_session_input, TextKey::RenamePanePlaceholder),
            (&self.rename_server_input, TextKey::RenameServerPlaceholder),
            (&self.team_new_name_input, TextKey::TeamNamePlaceholder),
            (
                &self.team_new_member_filter_input,
                TextKey::TeamFilterMembersPlaceholder,
            ),
            (&self.files_filter_input, TextKey::FilesFilterPlaceholder),
            (
                &self.shortcuts_search_input,
                TextKey::ShortcutsSearchPlaceholder,
            ),
            (
                &self.quick_switcher_input,
                TextKey::QuickSwitcherPlaceholder,
            ),
        ];
        for &(input, key) in inputs {
            input.update(cx, |st, cx| {
                st.set_placeholder(t(loc, key), window, cx);
            });
        }
        self.team_chat_input.update(cx, |st, cx| {
            st.set_placeholder(t(loc, TextKey::TeamChatPlaceholder), window, cx);
        });
    }

    pub(crate) fn set_locale(
        &mut self,
        locale: Locale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.locale == locale {
            return;
        }
        self.locale = locale;
        self.apply_locale_placeholders(window, cx);
        self.persist_ui_prefs();
        cx.notify();
    }

    pub(crate) fn persist_ui_prefs(&self) {
        save_ui_prefs(&UiPrefs {
            locale: self.locale,
            terminal_font_size: self.terminal_font_size,
            session_group_aliases: self.session_group_aliases.clone(),
            workspace_root_paths: self.workspace_root_paths.clone(),
            workspace_lead_sessions: self.workspace_lead_sessions.clone(),
            labs_prs_enabled: self.labs_prs_enabled,
            labs_memory_enabled: self.labs_memory_enabled,
            labs_bots_enabled: self.labs_bots_enabled,
            labs_agent_diagnostics_enabled: self.labs_agent_diagnostics_enabled,
        });
    }

    /// On-demand async fetch of local, metadata-only Hook & MCP diagnostics.
    /// No-op when `Settings -> Labs -> Agent Hook & MCP Diagnostics` is disabled (default).
    pub(crate) fn refresh_agent_diagnostics(&mut self, cx: &mut Context<Self>) {
        if !self.labs_agent_diagnostics_enabled {
            self.agent_diagnostics = None;
            return;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(client.get_agent_diagnostics()) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.labs_agent_diagnostics_enabled
                    && let Ok(snap) = res
                {
                    this.agent_diagnostics = Some(snap);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn toggle_dynamic_cred(
        &mut self,
        kind: DynamicCredentialKind,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let maybe_snap = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let _ = client.toggle_dynamic_credential(kind, enabled).await;
                        fetch_snapshot(client).await.ok()
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(snap) = maybe_snap {
                    this.sync_tabs_with_snapshot(&snap);
                    this.snapshot = snap;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Asynchronously re-probe local dynamic credentials (`Local SSH Agent`, `GitHub CLI (gh)`)
    /// without blocking the UI thread.
    pub(crate) fn reprobe_dynamic_credentials(&mut self, cx: &mut Context<Self>) {
        if self.dynamic_creds_probing {
            return;
        }
        self.dynamic_creds_probing = true;
        cx.notify();

        let client = Arc::clone(&self.client);
        let runtime = Arc::clone(&self.runtime);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(
                    async move { runtime.block_on(async move { client.list_credentials().await }) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                this.dynamic_creds_probing = false;
                if let Ok(catalog) = res {
                    this.snapshot.credentials = Some(catalog);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn sync_global_env_row_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.env_rows_synced_raw.as_deref()
            == Some(self.snapshot.dotenv_config.raw_dotenv.as_str())
        {
            return;
        }
        let vars = tmate_domain::parse_dotenv(&self.snapshot.dotenv_config.raw_dotenv);
        let mut rows = Vec::with_capacity(vars.len());
        for (key, val) in vars {
            let key_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t(self.locale, TextKey::EnvKeyShortPlaceholder))
                    .default_value(key.clone())
            });
            let val_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t(self.locale, TextKey::EnvValuePlaceholder))
                    .default_value(val.clone())
            });
            let key_sub = cx.subscribe_in(
                &key_input,
                window,
                |this, entity, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                        this.commit_global_env_row(entity.entity_id(), window, cx);
                    }
                },
            );
            let val_sub = cx.subscribe_in(
                &val_input,
                window,
                |this, entity, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                        this.commit_global_env_row(entity.entity_id(), window, cx);
                    }
                },
            );
            rows.push(EnvRowInputs {
                original_key: key,
                key_input,
                val_input,
                _subs: vec![key_sub, val_sub],
            });
        }
        self.env_row_inputs = rows;
        self.env_rows_synced_raw = Some(self.snapshot.dotenv_config.raw_dotenv.clone());
    }

    pub(crate) fn commit_global_env_row(
        &mut self,
        entity_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.env_row_inputs.iter().position(|r| {
            r.key_input.entity_id() == entity_id || r.val_input.entity_id() == entity_id
        }) else {
            return;
        };
        let old_key = self.env_row_inputs[idx].original_key.clone();
        let new_key = self.env_row_inputs[idx]
            .key_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let new_val = self.env_row_inputs[idx]
            .val_input
            .read(cx)
            .value()
            .to_string();

        if !tmate_domain::is_valid_env_key(&new_key) {
            self.snapshot.last_error = Some(format!("Invalid env key: '{new_key}'"));
            let key_input = self.env_row_inputs[idx].key_input.clone();
            key_input.update(cx, |s, cx| s.set_value(old_key, window, cx));
            cx.notify();
            return;
        }

        let mut config = self.snapshot.dotenv_config.clone();
        let mut vars = tmate_domain::parse_dotenv(&config.raw_dotenv);
        if new_key == old_key && vars.get(&old_key).map(String::as_str) == Some(new_val.as_str()) {
            return;
        }

        let key_changed = new_key != old_key;
        if key_changed {
            vars.remove(&old_key);
        }
        vars.insert(new_key.clone(), new_val);
        config.raw_dotenv = tmate_domain::format_dotenv(&vars);
        self.env_row_inputs[idx].original_key = new_key;
        self.apply_dotenv_config(config, cx);
        if !key_changed {
            self.env_rows_synced_raw = Some(self.snapshot.dotenv_config.raw_dotenv.clone());
        }
    }

    pub(crate) fn upsert_global_env_var(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.env_key_input.read(cx).value().trim().to_string();
        let val = self.env_val_input.read(cx).value().to_string();
        if !tmate_domain::is_valid_env_key(&key) {
            self.snapshot.last_error = Some(format!("Invalid env key: '{key}'"));
            cx.notify();
            return;
        }
        let mut config = self.snapshot.dotenv_config.clone();
        let mut vars = tmate_domain::parse_dotenv(&config.raw_dotenv);
        vars.insert(key, val);
        config.raw_dotenv = tmate_domain::format_dotenv(&vars);
        self.env_key_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.env_val_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.apply_dotenv_config(config, cx);
    }

    pub(crate) fn import_local_settings_backup(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(client.import_local_settings_backup()) })
                .await;
            let _ = weak.update(cx, |this, cx| match res {
                Ok(view) => {
                    this.snapshot.shared_user_settings = Some(view);
                    this.refresh_async(cx);
                }
                Err(e) => {
                    this.snapshot.last_error = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn switch_dynamic_cred_source_to_local(
        &mut self,
        kind: tmate_domain::DynamicCredentialKind,
        cx: &mut Context<Self>,
    ) {
        let Some(local_node_id) = self.snapshot.status.as_ref().map(|s| s.node_id.clone()) else {
            return;
        };
        let local_label = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == "local")
            .map(|s| crate::views::canonical_server_name(s, &local_node_id).to_string())
            .unwrap_or_else(|| local_node_id.clone());
        let patch = tmate_domain::SharedUserSettingsPatch {
            dynamic_creds: std::collections::BTreeMap::from([(
                kind,
                tmate_domain::DynamicCredSetting {
                    enabled: true,
                    source_node_id: Some(local_node_id),
                    source_label: Some(local_label),
                },
            )]),
            ..Default::default()
        };
        let client = self.client.clone();
        let rt = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(client.update_shared_user_settings(patch)) })
                .await;
            let _ = weak.update(cx, |this, cx| match res {
                Ok(view) => {
                    this.snapshot.shared_user_settings = Some(view);
                    this.refresh_async(cx);
                }
                Err(e) => {
                    this.snapshot.last_error = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn remove_global_env_var(&mut self, key: String, cx: &mut Context<Self>) {
        let mut config = self.snapshot.dotenv_config.clone();
        let mut vars = tmate_domain::parse_dotenv(&config.raw_dotenv);
        vars.remove(&key);
        config.raw_dotenv = tmate_domain::format_dotenv(&vars);
        self.apply_dotenv_config(config, cx);
    }

    pub(crate) fn toggle_dotenv_global(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let mut config = self.snapshot.dotenv_config.clone();
        config.enabled = enabled;
        self.apply_dotenv_config(config, cx);
    }

    pub(crate) fn toggle_dotenv_server(&mut self, server_id: String, cx: &mut Context<Self>) {
        let mut config = self.snapshot.dotenv_config.clone();
        if let Some(pos) = config
            .disabled_servers
            .iter()
            .position(|id| id == &server_id)
        {
            config.disabled_servers.remove(pos);
        } else {
            config.disabled_servers.push(server_id);
        }
        self.apply_dotenv_config(config, cx);
    }

    pub(crate) fn open_server_env_modal(
        &mut self,
        server_id: String,
        display_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.server_env_key_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.server_env_val_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.active_modal = Some(ActiveModal::ServerEnv {
            server_id,
            display_name,
        });
        cx.notify();
    }

    pub(crate) fn prefill_server_env_edit(
        &mut self,
        key: String,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.server_env_key_input.update(cx, |state, cx| {
            state.set_value(key, window, cx);
        });
        self.server_env_val_input.update(cx, |state, cx| {
            state.set_value(value, window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn upsert_server_env_var(
        &mut self,
        server_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self
            .server_env_key_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let val = self.server_env_val_input.read(cx).value().to_string();
        if !tmate_domain::is_valid_env_key(&key) {
            self.snapshot.last_error = Some(format!("Invalid env key: '{key}'"));
            cx.notify();
            return;
        }
        let mut config = self.snapshot.dotenv_config.clone();
        let global_vars = tmate_domain::parse_dotenv(&config.raw_dotenv);
        let mut overrides = config
            .server_overrides
            .get(&server_id)
            .map(|r| tmate_domain::parse_dotenv(r))
            .unwrap_or_default();
        if global_vars.get(&key) == Some(&val) {
            overrides.remove(&key);
        } else {
            overrides.insert(key.clone(), val);
        }
        if overrides.is_empty() {
            config.server_overrides.remove(&server_id);
        } else {
            config
                .server_overrides
                .insert(server_id.clone(), tmate_domain::format_dotenv(&overrides));
        }
        // Re-enable the key if the user explicitly saved/overrode it.
        if let Some(disabled) = config.server_disabled_keys.get_mut(&server_id) {
            disabled.retain(|k| k != &key);
            if disabled.is_empty() {
                config.server_disabled_keys.remove(&server_id);
            }
        }
        self.server_env_key_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.server_env_val_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.apply_dotenv_config(config, cx);
    }

    pub(crate) fn remove_server_env_override(
        &mut self,
        server_id: String,
        key: String,
        cx: &mut Context<Self>,
    ) {
        let mut config = self.snapshot.dotenv_config.clone();
        let is_global = tmate_domain::parse_dotenv(&config.raw_dotenv).contains_key(&key);
        let mut overrides = config
            .server_overrides
            .get(&server_id)
            .map(|r| tmate_domain::parse_dotenv(r))
            .unwrap_or_default();
        overrides.remove(&key);
        if overrides.is_empty() {
            config.server_overrides.remove(&server_id);
        } else {
            config
                .server_overrides
                .insert(server_id.clone(), tmate_domain::format_dotenv(&overrides));
        }
        if !is_global && let Some(disabled) = config.server_disabled_keys.get_mut(&server_id) {
            disabled.retain(|k| k != &key);
            if disabled.is_empty() {
                config.server_disabled_keys.remove(&server_id);
            }
        }
        self.apply_dotenv_config(config, cx);
    }

    pub(crate) fn toggle_server_env_key_enabled(
        &mut self,
        server_id: String,
        key: String,
        cx: &mut Context<Self>,
    ) {
        let mut config = self.snapshot.dotenv_config.clone();
        let entry = config
            .server_disabled_keys
            .entry(server_id.clone())
            .or_default();
        if let Some(pos) = entry.iter().position(|k| k == &key) {
            entry.remove(pos);
        } else {
            entry.push(key);
            entry.sort();
            entry.dedup();
        }
        if entry.is_empty() {
            config.server_disabled_keys.remove(&server_id);
        }
        self.apply_dotenv_config(config, cx);
    }

    pub(crate) fn apply_dotenv_config(
        &mut self,
        config: tmate_domain::DotenvConfig,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move { client.save_dotenv_config(config).await })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(saved) => {
                        this.snapshot.dotenv_config = saved;
                        this.snapshot.last_error = None;
                    }
                    Err(err) => {
                        this.snapshot.last_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_hindsight_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let mut cfg = self
            .snapshot
            .memory_config
            .as_ref()
            .map(|v| v.hindsight.clone())
            .unwrap_or_default();
        cfg.enabled = enabled;
        let url = self.hindsight_url_input.read(cx).value().trim().to_string();
        if !url.is_empty() {
            cfg.base_url = url;
        }
        let prefix = self
            .hindsight_prefix_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if !prefix.is_empty() {
            cfg.bank_prefix = prefix;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .set_memory_config(cfg)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok::<_, String>(fetch_snapshot(client).await.ok())
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(maybe_snap) => {
                        this.banner_message = Some(format!(
                            "Hindsight MCP integration {}",
                            if enabled { "enabled" } else { "disabled" }
                        ));
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Hindsight config failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn save_hindsight_settings(&mut self, cx: &mut Context<Self>) {
        let enabled = self
            .snapshot
            .memory_config
            .as_ref()
            .map(|v| v.hindsight.enabled)
            .unwrap_or(false);
        self.toggle_hindsight_enabled(enabled, cx);
    }
}
