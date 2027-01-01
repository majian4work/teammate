use crate::*;

/// The newest submitted `(generation, value)` awaiting the writer thread, and its wakeup.
type PendingSlot<T> = std::sync::Arc<(std::sync::Mutex<Option<(u64, T)>>, std::sync::Condvar)>;

/// Writes values on one background thread in submission order, always only the newest: the
/// submitter just swaps its value into a slot and never waits on the write itself (the slot
/// lock is never held during a write), and a value superseded before its turn is skipped.
/// Only [`LatestWriter::flush`] (at exit) waits, and only for a bounded time.
pub(crate) struct LatestWriter<T> {
    slot: PendingSlot<T>,
    /// Generation of the newest completed write, signalled after each write.
    written: std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>,
    generation: std::sync::atomic::AtomicU64,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl<T: Send + 'static> LatestWriter<T> {
    pub(crate) fn spawn(name: &str, mut write: impl FnMut(u64, T) + Send + 'static) -> Self {
        let slot = std::sync::Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
        let written = std::sync::Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new()));
        let (worker, done) = (slot.clone(), written.clone());
        let spawned = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                loop {
                    let (generation, value) = {
                        let (lock, ready) = &*worker;
                        let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(next) = pending.take() {
                                break next;
                            }
                            pending = ready.wait(pending).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    write(generation, value);
                    let (lock, signal) = &*done;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = generation;
                    signal.notify_all();
                }
            });
        let thread = spawned
            .map_err(|e| eprintln!("failed to start {name} writer: {e}"))
            .ok();
        Self {
            slot,
            written,
            generation: std::sync::atomic::AtomicU64::new(0),
            thread,
        }
    }

    /// Queue `value` as the newest snapshot; returns its generation without blocking on I/O.
    pub(crate) fn submit(&self, value: T) -> u64 {
        let (lock, ready) = &*self.slot;
        let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
        let generation = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        *pending = Some((generation, value));
        ready.notify_one();
        generation
    }

    /// Wait at most `timeout` until the newest submitted snapshot is written (older ones may be
    /// skipped). Returns whether it was; `false` on timeout or when the writer thread is gone.
    pub(crate) fn flush(&self, timeout: std::time::Duration) -> bool {
        let target = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        let (lock, signal) = &*self.written;
        let written = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *written >= target {
            return true;
        }
        if self.thread.as_ref().is_none_or(|t| t.is_finished()) {
            return false;
        }
        let (written, _) = signal
            .wait_timeout_while(written, timeout, |written| *written < target)
            .unwrap_or_else(|e| e.into_inner());
        *written >= target
    }
}

fn ui_prefs_writer() -> &'static LatestWriter<UiPrefs> {
    static WRITER: std::sync::OnceLock<LatestWriter<UiPrefs>> = std::sync::OnceLock::new();
    WRITER.get_or_init(|| LatestWriter::spawn("tmate-ui-prefs", |_, prefs| save_ui_prefs(&prefs)))
}

/// On normal exit: give the UI prefs writer up to `timeout` to land the newest snapshot.
pub fn flush_ui_prefs(timeout: std::time::Duration) -> bool {
    ui_prefs_writer().flush(timeout)
}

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
            (&self.bot_name_input, TextKey::BotNamePlaceholder),
            (&self.bot_cron_input, TextKey::BotCronPlaceholder),
            (&self.bot_precheck_input, TextKey::BotPrecheckPlaceholder),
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

    fn ui_prefs_snapshot(&self) -> UiPrefs {
        UiPrefs {
            locale: self.locale,
            terminal_font_size: self.terminal_font_size,
            session_group_aliases: self.session_group_aliases.clone(),
            labs_bots_enabled: self.labs_bots_enabled,
        }
    }

    /// Save UI prefs without blocking the UI thread: the snapshot is handed to the single
    /// background prefs writer, which writes only the newest one.
    pub(crate) fn persist_ui_prefs(&self) {
        ui_prefs_writer().submit(self.ui_prefs_snapshot());
    }

    /// On-demand async fetch of local, metadata-only Hook & MCP diagnostics when Debug view is visible.
    pub(crate) fn refresh_agent_diagnostics(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(client.get_agent_diagnostics()) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Ok(snap) = res {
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
                if let Some(mut snap) = maybe_snap {
                    this.sync_tabs_with_snapshot(&mut snap);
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
                    source_node_id: Some(local_node_id.clone()),
                    source_label: Some(local_label),
                    preferred_node_id: Some(local_node_id),
                    ..Default::default()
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
}

#[cfg(test)]
mod tests {
    use super::LatestWriter;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// While a write is stuck (slow disk), further submissions return at once, and once it
    /// finishes only the newest snapshot is written; nothing older ever lands after it.
    #[test]
    fn prefs_submissions_never_wait_for_a_blocked_write_and_the_newest_wins() {
        let (written_tx, written_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let writer = LatestWriter::spawn("test-prefs", move |generation, value: &'static str| {
            written_tx.send(("start", generation, value)).unwrap();
            if generation == 1 {
                release_rx.recv().unwrap();
            }
            written_tx.send(("done", generation, value)).unwrap();
        });
        assert_eq!(writer.submit("locale=zh-CN"), 1);
        let wait = Duration::from_secs(5);
        assert_eq!(
            written_rx.recv_timeout(wait).unwrap(),
            ("start", 1, "locale=zh-CN")
        );

        // Generation 1 is blocked mid-write; the UI keeps changing prefs. Submit from
        // another thread so a blocking submit fails the test instead of hanging it.
        let writer = std::sync::Arc::new(writer);
        let (ui_tx, ui_rx) = mpsc::channel();
        let ui = writer.clone();
        std::thread::spawn(move || {
            for value in ["font=14", "font=15", "alias cleanup"] {
                let t = Instant::now();
                let generation = ui.submit(value);
                ui_tx.send((generation, t.elapsed())).unwrap();
            }
        });
        for expected in 2..=4 {
            let (generation, took) = ui_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("submit blocked on the stuck write");
            assert_eq!(generation, expected);
            assert!(took < Duration::from_millis(200), "submit waited {took:?}");
        }
        assert!(
            written_rx.try_recv().is_err(),
            "the blocked write is still in progress"
        );

        release_tx.send(()).unwrap();
        assert_eq!(
            written_rx.recv_timeout(wait).unwrap(),
            ("done", 1, "locale=zh-CN")
        );
        assert_eq!(
            written_rx.recv_timeout(wait).unwrap(),
            ("start", 4, "alias cleanup")
        );
        assert_eq!(
            written_rx.recv_timeout(wait).unwrap(),
            ("done", 4, "alias cleanup")
        );
        assert!(
            written_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "superseded snapshots are never written"
        );
    }

    /// Exit drain: while generation 1 is still being written, generation 2 is submitted; a
    /// flush gives up within its bound while the disk is stuck, and once the write completes
    /// a flush returns only after generation 2 itself is on disk.
    #[test]
    fn flush_lands_the_newest_snapshot_within_its_bound() {
        let disk = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let on_disk = disk.clone();
        let writer = LatestWriter::spawn("test-flush", move |generation, value: &'static str| {
            started_tx.send(generation).unwrap();
            if generation == 1 {
                release_rx.recv().unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
            on_disk.lock().unwrap().push(value);
        });
        assert!(writer.flush(Duration::ZERO), "nothing submitted yet");
        writer.submit("gen-1");
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        writer.submit("gen-2");

        let t = Instant::now();
        assert!(!writer.flush(Duration::from_millis(100)));
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(100) && took < Duration::from_secs(1),
            "flush is bounded: {took:?}"
        );

        release_tx.send(()).unwrap();
        assert!(writer.flush(Duration::from_secs(5)));
        assert_eq!(*disk.lock().unwrap(), ["gen-1", "gen-2"]);
    }
}
