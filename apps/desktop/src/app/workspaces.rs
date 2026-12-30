use crate::*;

impl TmateApp {
    /// Returns true if `pane_id` is currently the Lead tab/pane for `group_id`.
    pub(crate) fn is_workspace_lead_pane(&self, group_id: &str, pane_id: &str) -> bool {
        if let Some(lead) = self.workspace_lead_sessions.get(group_id) {
            return lead == pane_id;
        }
        elect_workspace_lead_pane(&self.snapshot.sessions, group_id, None).as_deref()
            == Some(pane_id)
    }

    /// Re-elects Lead tab/pane for every live workspace and syncs `workspace_root_paths` whenever
    /// leadership transfers (e.g. previous Lead pane/tab closed). Returns `true` if the active
    /// workspace's root path changed so callers can refresh the Files/Git inspector.
    pub(crate) fn sync_workspace_leads(&mut self, sessions: &[PaneRecord]) -> bool {
        let active_gid = self.active_pane_group_id();
        let mut live_gids = std::collections::BTreeSet::new();
        for s in sessions {
            if !Self::is_self_evolve_pane(s)
                && !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
            {
                live_gids.insert(s.workspace_key().to_string());
            }
        }

        let mut prefs_changed = false;
        let mut active_root_changed = false;

        let stale_gids: Vec<String> = self
            .workspace_lead_sessions
            .keys()
            .filter(|gid| !live_gids.contains(*gid))
            .cloned()
            .collect();
        for gid in stale_gids {
            self.workspace_lead_sessions.remove(&gid);
            prefs_changed = true;
        }

        for gid in live_gids {
            let prev = self.workspace_lead_sessions.get(&gid).cloned();
            let elected = elect_workspace_lead_pane(sessions, &gid, prev.as_deref());
            if let Some(new_sid) = elected {
                if prev.as_deref() != Some(new_sid.as_str()) {
                    self.workspace_lead_sessions
                        .insert(gid.clone(), new_sid.clone());
                    prefs_changed = true;
                }

                // Always keep the workspace root aligned with the Lead's live CWD
                // (covers both leadership handoff and runner `/proc/<pid>/cwd` updates).
                if let Some(lead_sess) = sessions.iter().find(|s| s.id == new_sid) {
                    let new_cwd = self.pane_display_cwd(lead_sess);
                    if !new_cwd.trim().is_empty()
                        && self.workspace_root_paths.get(&gid).map(String::as_str)
                            != Some(new_cwd.as_str())
                    {
                        self.workspace_root_paths.insert(gid.clone(), new_cwd);
                        prefs_changed = true;
                        if active_gid.as_deref() == Some(gid.as_str()) {
                            active_root_changed = true;
                        }
                    }
                }
            }
        }

        if prefs_changed {
            self.persist_ui_prefs();
        }
        active_root_changed
    }

    /// Resolve a Workspace's canonical root directory: follows its Lead tab/pane's live CWD.
    pub(crate) fn workspace_root_dir(&self, group_id: &str, fallback_sess: &PaneRecord) -> String {
        if let Some(root) = self.workspace_root_paths.get(group_id)
            && !root.trim().is_empty()
        {
            return root.clone();
        }
        if let Some(lead_id) = self.workspace_lead_sessions.get(group_id)
            && let Some(lead_sess) = self.snapshot.sessions.iter().find(|s| &s.id == lead_id)
        {
            return self.pane_display_cwd(lead_sess);
        }
        self.pane_display_cwd(fallback_sess)
    }

    pub(crate) fn active_working_dir(&self) -> String {
        if let Some(sess) = self.active_pane() {
            return self.workspace_root_dir(sess.workspace_key(), sess);
        }
        std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string())
    }

    pub(crate) fn workspace_record_for_key(&self, group_id: &str) -> Option<&WorkspaceRecord> {
        self.snapshot.workspaces.iter().find(|w| w.id == group_id)
    }

    pub(crate) fn server_record_for_id(&self, server_id: &str) -> Option<&ServerRecord> {
        self.snapshot.servers.iter().find(|s| {
            s.id == server_id
                || s.node_id.as_deref() == Some(server_id)
                || s.server_slug.as_deref() == Some(server_id)
        })
    }

    pub(crate) fn is_workspace_name_locked(&self, group_id: &str) -> bool {
        self.workspace_record_for_key(group_id)
            .is_some_and(|w| w.name_pinned)
            || self
                .session_group_aliases
                .get(group_id)
                .is_some_and(|v| !v.trim().is_empty())
    }

    fn owner_version_signature(&self, owner_server_id: &str) -> String {
        owner_capability_signature(self.server_record_for_id(owner_server_id))
    }

    fn apply_local_workspace_alias_fallback(&mut self, workspace_id: &str, name: Option<&str>) {
        let trimmed = name.map(str::trim).filter(|s| !s.is_empty());
        match trimmed {
            Some(alias) => {
                self.session_group_aliases
                    .insert(workspace_id.to_string(), alias.to_string());
            }
            None => {
                self.session_group_aliases.remove(workspace_id);
            }
        }
        self.persist_ui_prefs();
    }

    pub(crate) fn submit_rename_workspace(
        &mut self,
        workspace_id: String,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let owner_server_id = self
            .workspace_record_for_key(&workspace_id)
            .map(|w| w.primary_server_id.clone());
        let owner_ver = owner_server_id
            .as_deref()
            .map(|id| self.owner_version_signature(id))
            .unwrap_or_default();

        if let Some(ref owner_id) = owner_server_id
            && is_owner_marked_unsupported(
                &self.rename_workspace_unsupported_owners,
                owner_id,
                &owner_ver,
            )
        {
            self.apply_local_workspace_alias_fallback(&workspace_id, name.as_deref());
            cx.notify();
            return;
        }

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let ws_id_req = workspace_id.clone();
        let name_req = name.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move { client.rename_workspace(ws_id_req, name_req).await })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(updated) => {
                        let updated_id = updated.id.clone();
                        if let Some(ref owner_id) = owner_server_id {
                            this.rename_workspace_unsupported_owners.remove(owner_id);
                        }
                        if let Some(existing) = this
                            .snapshot
                            .workspaces
                            .iter_mut()
                            .find(|w| w.id == updated_id)
                        {
                            *existing = updated;
                        } else {
                            this.snapshot.workspaces.push(updated);
                        }
                        this.alias_migration_retry_after.remove(&updated_id);
                        if this.session_group_aliases.remove(&updated_id).is_some() {
                            this.persist_ui_prefs();
                        }
                    }
                    Err(e) if is_rename_workspace_unsupported_error(&e) => {
                        if let Some(ref owner_id) = owner_server_id {
                            this.rename_workspace_unsupported_owners
                                .insert(owner_id.clone(), owner_ver.clone());
                        }
                        this.apply_local_workspace_alias_fallback(&workspace_id, name.as_deref());
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Rename workspace failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn reset_workspace_auto_name(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.session_context_menu = None;
        self.submit_rename_workspace(group_id, None, cx);
        cx.notify();
    }

    /// One-time idempotent migration of legacy client-local `session_group_aliases` entries into
    /// owner-authoritative `WorkspaceRecord` names (`name_pinned = true`).
    ///
    /// Each local entry is removed from `ui-prefs.conf` ONLY after the owner daemon confirms the
    /// write (or another client already pinned the workspace on the owner). For N-1 owners that
    /// do not support `RenameWorkspace`, the local entry is retained and displayed without retry
    /// spam until the owner's `daemon_version` changes.
    pub(crate) fn migrate_legacy_workspace_aliases(&mut self, cx: &mut Context<Self>) {
        if self.session_group_aliases.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let mut already_pinned = Vec::new();
        let mut candidates = Vec::new();
        for (ws_id, alias) in &self.session_group_aliases {
            let trimmed = alias.trim();
            if trimmed.is_empty() || self.alias_migration_in_flight.contains(ws_id) {
                continue;
            }
            let Some(ws) = self.workspace_record_for_key(ws_id) else {
                continue;
            };
            // Another client (or a newer explicit rename) already pinned this workspace on the
            // owner — never overwrite it with a stale local alias; drop the superseded local entry.
            if ws.name_pinned {
                already_pinned.push(ws_id.clone());
                continue;
            }
            let owner_id = ws.primary_server_id.clone();
            let owner_ver = self.owner_version_signature(&owner_id);
            if is_owner_marked_unsupported(
                &self.rename_workspace_unsupported_owners,
                &owner_id,
                &owner_ver,
            ) {
                continue;
            }
            if self
                .alias_migration_retry_after
                .get(ws_id)
                .is_some_and(|until| *until > now)
            {
                continue;
            }
            let owner_online = self.is_local_server_id(&owner_id)
                || self
                    .server_record_for_id(&owner_id)
                    .is_some_and(|s| s.status == tmate_domain::ServerStatus::Online);
            if owner_online {
                candidates.push((ws_id.clone(), trimmed.to_string(), owner_id, owner_ver));
            }
        }
        if !already_pinned.is_empty() {
            for ws_id in already_pinned {
                self.session_group_aliases.remove(&ws_id);
                self.alias_migration_retry_after.remove(&ws_id);
            }
            self.persist_ui_prefs();
        }

        for (ws_id, alias, owner_id, owner_ver) in candidates {
            self.alias_migration_in_flight.insert(ws_id.clone());
            let client = Arc::clone(&self.client);
            let rt = Arc::clone(&self.runtime);
            let ws_id_req = ws_id.clone();
            cx.spawn(async move |weak, cx| {
                let res = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(
                            async move { client.rename_workspace(ws_id_req, Some(alias)).await },
                        )
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    this.alias_migration_in_flight.remove(&ws_id);
                    match res {
                        Ok(updated) => {
                            this.rename_workspace_unsupported_owners.remove(&owner_id);
                            if let Some(existing) = this
                                .snapshot
                                .workspaces
                                .iter_mut()
                                .find(|w| w.id == updated.id)
                            {
                                *existing = updated;
                            } else {
                                this.snapshot.workspaces.push(updated);
                            }
                            this.alias_migration_retry_after.remove(&ws_id);
                            if this.session_group_aliases.remove(&ws_id).is_some() {
                                this.persist_ui_prefs();
                            }
                            cx.notify();
                        }
                        Err(e) if is_rename_workspace_unsupported_error(&e) => {
                            // N-1 owner: retain local alias and stop retrying until owner's
                            // daemon_version changes.
                            this.rename_workspace_unsupported_owners
                                .insert(owner_id, owner_ver);
                        }
                        Err(_) => {
                            // Transient failure: retain local entry and back off 60s.
                            this.alias_migration_retry_after.insert(
                                ws_id,
                                std::time::Instant::now() + std::time::Duration::from_secs(60),
                            );
                        }
                    }
                });
            })
            .detach();
        }
    }

    pub(crate) fn active_server_id(&self) -> Option<String> {
        self.active_pane().map(|s| s.server_id.clone())
    }

    pub(crate) fn active_pane_group_id(&self) -> Option<String> {
        Self::active_pane_group_id_for(&self.snapshot.sessions, self.selected_pane_id.as_deref())
    }

    pub(crate) fn pane_group_display_name(&self, first_tab: &PaneRecord) -> String {
        let key = first_tab.workspace_key();
        let ws = self.workspace_record_for_key(key);
        let cwd = self.workspace_root_dir(key, first_tab);
        let owner_server = self.server_record_for_id(&first_tab.server_id);
        let is_local_owner = self.is_local_server_id(&first_tab.server_id);
        let pending_local_alias = self.session_group_aliases.get(key).map(String::as_str);
        resolve_workspace_display_name(ws, &cwd, owner_server, is_local_owner, pending_local_alias)
    }

    /// On-demand, non-blocking workspace inspector refresh:
    /// - No-op when the right inspector panel is closed.
    /// - Only fetches data for the currently active tab (`Files` vs `Changes`) so `git diff`
    ///   is never spawned when the Changes panel isn't open.
    pub(crate) fn refresh_workspace_inspector(&mut self, cx: &mut Context<Self>) {
        if !self.right_panel_open {
            return;
        }
        let tab = self.right_tab;
        let dir = self.active_working_dir();
        let srv = self.active_server_id();
        let sub = self.current_files_dir.clone();
        let expected_dir = dir.clone();
        let expected_srv = srv.clone();
        let expected_sub = sub.clone();
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| match tab {
            RightInspectorTab::Files => {
                let files = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(async move {
                            client
                                .list_workspace_files(dir, srv, Some(sub), Some(400))
                                .await
                                .unwrap_or_default()
                        })
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if this.active_working_dir() == expected_dir
                        && this.active_server_id() == expected_srv
                        && this.current_files_dir == expected_sub
                        && this.workspace_files != files
                    {
                        this.workspace_files = files;
                        cx.notify();
                    }
                });
            }
            RightInspectorTab::Changes => {
                let diffs = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(async move {
                            client
                                .get_workspace_diff(dir, srv)
                                .await
                                .unwrap_or_default()
                        })
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if this.active_working_dir() == expected_dir
                        && this.active_server_id() == expected_srv
                        && this.workspace_diffs != diffs
                    {
                        this.workspace_diffs = diffs;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn compute_desired_file_watch(
        active_view: ActiveView,
        right_panel_open: bool,
        right_tab: RightInspectorTab,
        active_pane: Option<&PaneRecord>,
        working_dir: String,
        current_files_dir: &str,
    ) -> Option<crate::ActiveFileWatch> {
        if active_view != ActiveView::Sessions
            || !right_panel_open
            || right_tab != RightInspectorTab::Files
        {
            return None;
        }
        let pane = active_pane?;
        let workspace_id = pane.workspace_key().trim();
        if workspace_id.is_empty() || working_dir.trim().is_empty() {
            return None;
        }
        let rel_dir = current_files_dir
            .trim()
            .replace('\\', "/")
            .trim_matches('/')
            .to_string();
        Some(crate::ActiveFileWatch {
            workspace_id: workspace_id.to_string(),
            working_dir,
            server_id: Some(pane.server_id.clone()),
            rel_dir,
        })
    }

    pub(crate) fn matches_files_changed_invalidation(
        active: Option<&crate::ActiveFileWatch>,
        workspace_id: &str,
        rel_dir: &str,
    ) -> bool {
        let Some(cur) = active else {
            return false;
        };
        let norm_rel = rel_dir.trim().replace('\\', "/");
        let norm_rel = norm_rel.trim_matches('/');
        cur.workspace_id == workspace_id && cur.rel_dir == norm_rel
    }

    pub(crate) fn sync_workspace_file_watch_if_changed(&mut self, cx: &mut Context<Self>) {
        if self.local_protocol_mismatch.is_some() {
            return;
        }
        let working_dir = self.active_working_dir();
        let desired = Self::compute_desired_file_watch(
            self.active_view,
            self.right_panel_open,
            self.right_tab,
            self.active_pane(),
            working_dir,
            &self.current_files_dir,
        );
        if desired == self.active_file_watch {
            return;
        }
        if let Some(prev) = self.active_file_watch.take() {
            let client = Arc::clone(&self.client);
            let viewer_id = self.file_watch_viewer_id.clone();
            self.runtime.spawn(async move {
                let _ = client
                    .unwatch_workspace_files(
                        prev.workspace_id,
                        prev.server_id,
                        prev.rel_dir,
                        viewer_id,
                    )
                    .await;
            });
        }
        self._file_watch_lease_task = None;

        if let Some(next) = desired {
            self.active_file_watch = Some(next.clone());
            self.send_watch_workspace_files(&next);
            let client = Arc::clone(&self.client);
            let rt = Arc::clone(&self.runtime);
            let viewer_id = self.file_watch_viewer_id.clone();
            let target = next;
            self._file_watch_lease_task = Some(cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(30))
                        .await;
                    let still_active = weak
                        .update(cx, |this, _| {
                            this.active_file_watch.as_ref() == Some(&target)
                        })
                        .unwrap_or(false);
                    if !still_active {
                        break;
                    }
                    let c = Arc::clone(&client);
                    let t = target.clone();
                    let vid = viewer_id.clone();
                    rt.spawn(async move {
                        let _ = c
                            .watch_workspace_files(
                                t.workspace_id,
                                t.working_dir,
                                t.server_id,
                                t.rel_dir,
                                vid,
                                Some(60),
                            )
                            .await;
                    });
                }
            }));
        }
    }

    pub(crate) fn resubscribe_active_file_watch(&self) {
        if let Some(cur) = &self.active_file_watch {
            self.send_watch_workspace_files(cur);
        }
    }

    fn send_watch_workspace_files(&self, target: &crate::ActiveFileWatch) {
        let client = Arc::clone(&self.client);
        let viewer_id = self.file_watch_viewer_id.clone();
        let t = target.clone();
        self.runtime.spawn(async move {
            let _ = client
                .watch_workspace_files(
                    t.workspace_id,
                    t.working_dir,
                    t.server_id,
                    t.rel_dir,
                    viewer_id,
                    Some(60),
                )
                .await;
        });
    }

    pub(crate) fn enter_workspace_dir(&mut self, rel_dir: String, cx: &mut Context<Self>) {
        self.current_files_dir = rel_dir.trim_matches('/').to_string();
        self.refresh_workspace_inspector(cx);
        cx.notify();
    }

    pub(crate) fn enter_workspace_dir_clearing_filter(
        &mut self,
        rel_dir: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.files_filter_input.update(cx, |inp, cx| {
            if !inp.value().is_empty() {
                inp.set_value(String::new(), window, cx);
            }
        });
        self.enter_workspace_dir(rel_dir, cx);
    }

    pub(crate) fn navigate_workspace_dir_up(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.current_files_dir.is_empty() {
            return;
        }
        self.files_filter_input.update(cx, |inp, cx| {
            if !inp.value().is_empty() {
                inp.set_value(String::new(), window, cx);
            }
        });
        match self.current_files_dir.rsplit_once('/') {
            Some((parent, _)) => self.current_files_dir = parent.to_string(),
            None => self.current_files_dir.clear(),
        }
        self.refresh_workspace_inspector(cx);
        cx.notify();
    }

    /// Fuzzy match score for file/folder names (lower is better; `None` = no match).
    pub(crate) fn fuzzy_file_score(query: &str, candidate: &str) -> Option<u32> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Some(0);
        }
        let c = candidate.to_ascii_lowercase();
        if c == q {
            return Some(1);
        }
        if c.starts_with(&q) {
            return Some(2);
        }
        if let Some(pos) = c.find(&q) {
            return Some(10 + pos as u32);
        }
        // Ordered subsequence match (e.g. `tcr` -> `team_chat.rs`).
        let mut c_chars = c.char_indices();
        let mut prev_idx: Option<usize> = None;
        let mut gap_penalty: u32 = 0;
        for qc in q.chars() {
            let mut found = None;
            for (idx, cc) in c_chars.by_ref() {
                if cc == qc {
                    found = Some(idx);
                    break;
                }
            }
            let idx = found?;
            if let Some(prev) = prev_idx {
                gap_penalty = gap_penalty.saturating_add(idx.saturating_sub(prev + 1) as u32);
            } else {
                gap_penalty = gap_penalty.saturating_add(idx as u32);
            }
            prev_idx = Some(idx);
        }
        Some(1000 + gap_penalty)
    }

    /// Return current directory entries filtered & ranked by `files_filter_input`.
    pub(crate) fn filtered_workspace_files<'a>(
        &'a self,
        cx: &Context<Self>,
    ) -> Vec<&'a WorkspaceFileEntry> {
        let query = self.files_filter_input.read(cx).value().to_string();
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.workspace_files.iter().take(400).collect();
        }
        let mut scored: Vec<(u32, usize, &WorkspaceFileEntry)> = self
            .workspace_files
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                let name = entry
                    .relative_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&entry.relative_path);
                let score = Self::fuzzy_file_score(trimmed, name)
                    .or_else(|| Self::fuzzy_file_score(trimmed, &entry.relative_path))?;
                Some((score, idx, entry))
            })
            .collect();
        scored.sort_by_key(|(score, idx, _)| (*score, *idx));
        scored.into_iter().take(400).map(|(_, _, e)| e).collect()
    }

    pub(crate) fn confirm_files_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(first) = self
            .filtered_workspace_files(cx)
            .into_iter()
            .next()
            .cloned()
        else {
            return;
        };
        if first.is_dir {
            self.enter_workspace_dir_clearing_filter(first.relative_path, window, cx);
        } else {
            self.open_workspace_file_preview(first.relative_path, cx);
        }
    }

    pub(crate) fn open_workspace_file_preview(&mut self, rel_path: String, cx: &mut Context<Self>) {
        let dir = self.active_working_dir();
        let srv = self.active_server_id();
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let rel = rel_path.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move { client.read_workspace_file(dir, srv, rel).await })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(file) => {
                        let lower = file.relative_path.to_ascii_lowercase();
                        this.preview =
                            Some(if lower.ends_with(".md") || lower.ends_with(".markdown") {
                                PreviewContent::Markdown {
                                    path: file.relative_path,
                                    content: file.content,
                                    truncated: file.truncated,
                                }
                            } else if lower.ends_with(".html") || lower.ends_with(".htm") {
                                PreviewContent::Html {
                                    path: file.relative_path,
                                    content: file.content,
                                    truncated: file.truncated,
                                }
                            } else {
                                PreviewContent::Code {
                                    path: file.relative_path,
                                    content: file.content,
                                    truncated: file.truncated,
                                }
                            });
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Failed to open {rel_path}: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_quick_switcher(
        &mut self,
        commands: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            self.active_modal,
            Some(ActiveModal::QuickSwitcher { commands: cur }) if cur == commands
        ) {
            self.active_modal = None;
            window.focus(&self.term_focus_handle, cx);
            cx.notify();
            return;
        }
        self.open_quick_switcher(commands, window, cx);
    }

    pub(crate) fn open_quick_switcher(
        &mut self,
        commands: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let loc = self.locale;
        self.active_modal = Some(ActiveModal::QuickSwitcher { commands });
        self.session_context_menu = None;
        self.quick_switcher_selected = 0;
        self.quick_switcher_scroll_handle
            .set_offset(point(px(0.0), px(0.0)));
        let placeholder = if commands {
            t(loc, TextKey::CommandPalettePlaceholder)
        } else {
            t(loc, TextKey::QuickSwitcherPlaceholder)
        };
        self.quick_switcher_input.update(cx, |inp, cx| {
            inp.set_placeholder(placeholder, window, cx);
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn quick_switcher_effective_commands_mode(&self, cx: &Context<Self>) -> bool {
        let explicit_commands = matches!(
            self.active_modal,
            Some(ActiveModal::QuickSwitcher { commands: true })
        );
        if explicit_commands {
            return true;
        }
        self.quick_switcher_input
            .read(cx)
            .value()
            .trim_start()
            .starts_with('>')
    }

    pub(crate) fn quick_switcher_items(&self, cx: &Context<Self>) -> Vec<QuickSwitcherItem> {
        let loc = self.locale;
        let raw_query = self.quick_switcher_input.read(cx).value().to_string();
        let commands_mode = self.quick_switcher_effective_commands_mode(cx);
        let query = if let Some(stripped) = raw_query.trim_start().strip_prefix('>') {
            stripped.trim().to_string()
        } else {
            raw_query.trim().to_string()
        };

        if !commands_mode {
            // Ctrl+K Quick Switcher: strictly LIVE (non-completed/failed) panes & workspaces,
            // matching the sidebar 1:1 so closed historical sessions never pollute the list.
            let active_panes: Vec<&PaneRecord> = self
                .snapshot
                .sessions
                .iter()
                .filter(|s| {
                    !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
                        && !Self::is_self_evolve_pane(s)
                })
                .collect();

            let server_display = |server_id: &str| -> String {
                if let Some(srv) = self.snapshot.servers.iter().find(|s| s.id == server_id)
                    && !srv.display_name.trim().is_empty()
                {
                    return srv.display_name.clone();
                }
                if self.is_local_server_id(server_id) {
                    t(loc, TextKey::LocalServerLabel).to_string()
                } else {
                    server_id.to_string()
                }
            };

            let mut sessions = active_panes;
            sessions.sort_by(|a, b| {
                let a_local = !self.is_local_server_id(&a.server_id);
                let b_local = !self.is_local_server_id(&b.server_id);
                a_local
                    .cmp(&b_local)
                    .then_with(|| {
                        server_display(&a.server_id)
                            .to_ascii_lowercase()
                            .cmp(&server_display(&b.server_id).to_ascii_lowercase())
                    })
                    .then_with(|| a.workspace_num.cmp(&b.workspace_num))
                    .then_with(|| a.tab_num.cmp(&b.tab_num))
                    .then_with(|| a.pane_num.cmp(&b.pane_num))
            });

            let has_query = !query.is_empty();
            let mut items = Vec::with_capacity(sessions.len());
            for sess in sessions {
                let ws_name = self.pane_group_display_name(sess);
                let detected_agent = self.pane_detected_agent(sess);
                let tab_title = clean_terminal_tab_title(&sess.title);
                let (title, short_addr) = format_quick_switcher_pane_labels(
                    &ws_name,
                    detected_agent.as_deref(),
                    &tab_title,
                    &sess.workspace_label(),
                    &sess.tab_label(),
                );

                let srv_label = server_display(&sess.server_id);
                let is_local = self.is_local_server_id(&sess.server_id);
                let live_cwd = self.pane_display_cwd(sess);
                let short_dir = shorten_quick_switcher_path(&live_cwd, is_local);
                let right_label = if has_query {
                    format!("{srv_label} · {short_addr}")
                } else {
                    short_addr.clone()
                };
                let addr = sess.addr().to_string();
                let is_active = self.selected_pane_id.as_deref() == Some(sess.id.as_str());

                items.push(QuickSwitcherItem {
                    id: format!("qs-pane-{}", sess.id),
                    kind: QuickSwitcherKind::Pane,
                    group_label: srv_label.clone(),
                    is_active,
                    is_agent: detected_agent.is_some(),
                    title,
                    meta: short_dir,
                    right_label,
                    search_text: format!(
                        "{ws_name} {tab_title} {srv_label} {} {addr} {short_addr} {live_cwd} {}",
                        sess.server_id,
                        detected_agent.as_deref().unwrap_or("")
                    ),
                    action: QuickSwitcherAction::SelectSession(sess.id.clone()),
                });
            }
            return rank_quick_switcher_items(&query, items);
        }

        // Ctrl+Shift+P Command Palette: all Teammate commands with live keymap shortcut hints.
        let hint = |id: crate::keymap::ActionId| self.keymap.hint_for(id);
        let mut actions: Vec<(&str, &str, String, &str, QuickSwitcherAction)> = vec![
            (
                "cmd-new-tab",
                t(loc, TextKey::QuickSwitcherActionNewTab),
                hint(crate::keymap::ActionId::TabNew),
                "new tab terminal shell",
                QuickSwitcherAction::NewTerminalTab,
            ),
            (
                "cmd-close-tab",
                t(loc, TextKey::QuickSwitcherActionCloseTab),
                hint(crate::keymap::ActionId::TabClose),
                "close tab terminal stop session",
                QuickSwitcherAction::CloseActiveTab,
            ),
            (
                "cmd-split-pane-right",
                t(loc, TextKey::SplitPaneRight),
                hint(crate::keymap::ActionId::PaneSplitRight),
                "split pane right horizontal row vertical divider terminal",
                QuickSwitcherAction::SplitPaneRight,
            ),
            (
                "cmd-split-pane-down",
                t(loc, TextKey::SplitPaneDown),
                hint(crate::keymap::ActionId::PaneSplitDown),
                "split pane down below column stack terminal",
                QuickSwitcherAction::SplitPaneDown,
            ),
            (
                "cmd-focus-next-pane",
                t(loc, TextKey::FocusNextPane),
                String::new(),
                "focus next pane switch split terminal",
                QuickSwitcherAction::FocusNextPane,
            ),
            (
                "cmd-toggle-pane-zoom",
                t(loc, TextKey::PaneZoomToggle),
                hint(crate::keymap::ActionId::PaneZoom),
                "zoom unzoom maximize restore pane split terminal",
                QuickSwitcherAction::TogglePaneZoom,
            ),
            (
                "cmd-close-pane",
                t(loc, TextKey::ClosePane),
                hint(crate::keymap::ActionId::TabClose),
                "close pane split terminal stop",
                QuickSwitcherAction::CloseActivePane,
            ),
            (
                "cmd-new-session",
                t(loc, TextKey::NewWorkspace),
                String::new(),
                "new workspace session create",
                QuickSwitcherAction::OpenNewSessionModal,
            ),
            (
                "cmd-rename-ws",
                t(loc, TextKey::QuickSwitcherActionRenameWorkspace),
                String::new(),
                "rename workspace session alias",
                QuickSwitcherAction::RenameActiveWorkspace,
            ),
            (
                "cmd-next-tab",
                t(loc, TextKey::QuickSwitcherActionNextTab),
                hint(crate::keymap::ActionId::TabNext),
                "next tab cycle workspace",
                QuickSwitcherAction::NextTerminalTab,
            ),
            (
                "cmd-prev-tab",
                t(loc, TextKey::QuickSwitcherActionPrevTab),
                hint(crate::keymap::ActionId::TabPrev),
                "previous tab cycle workspace",
                QuickSwitcherAction::PrevTerminalTab,
            ),
            (
                "cmd-search-term",
                t(loc, TextKey::QuickSwitcherActionSearchTerminal),
                hint(crate::keymap::ActionId::SearchFind),
                "search find terminal scrollback output",
                QuickSwitcherAction::SearchTerminal,
            ),
            (
                "cmd-zoom-in",
                t(loc, TextKey::QuickSwitcherActionZoomIn),
                hint(crate::keymap::ActionId::FontZoomIn),
                "font zoom increase larger terminal",
                QuickSwitcherAction::ZoomInTerminal,
            ),
            (
                "cmd-zoom-out",
                t(loc, TextKey::QuickSwitcherActionZoomOut),
                hint(crate::keymap::ActionId::FontZoomOut),
                "font zoom decrease smaller terminal",
                QuickSwitcherAction::ZoomOutTerminal,
            ),
            (
                "cmd-zoom-reset",
                t(loc, TextKey::QuickSwitcherActionZoomReset),
                hint(crate::keymap::ActionId::FontZoomReset),
                "font zoom reset default terminal",
                QuickSwitcherAction::ZoomResetTerminal,
            ),
            (
                "cmd-toggle-inspector",
                t(loc, TextKey::QuickSwitcherActionToggleInspector),
                String::new(),
                "inspector files changes sidebar toggle",
                QuickSwitcherAction::ToggleRightInspector,
            ),
            (
                "cmd-open-files",
                t(loc, TextKey::TabFiles),
                String::new(),
                "inspector files tree explorer",
                QuickSwitcherAction::OpenInspectorFiles,
            ),
            (
                "cmd-open-changes",
                t(loc, TextKey::TabChanges),
                String::new(),
                "inspector git diff changes",
                QuickSwitcherAction::OpenInspectorChanges,
            ),
            (
                "cmd-open-teams",
                t(loc, TextKey::NavTeams),
                String::new(),
                "teams chat mention agents",
                QuickSwitcherAction::OpenTeamChat,
            ),
            (
                "cmd-open-servers",
                t(loc, TextKey::NavServers),
                String::new(),
                "servers nodes mesh machines",
                QuickSwitcherAction::OpenServersNodes,
            ),
            (
                "cmd-open-env",
                t(loc, TextKey::NavCredentials),
                String::new(),
                "environment env variables credentials aliases",
                QuickSwitcherAction::OpenServersEnvironment,
            ),
            (
                "cmd-add-machine",
                t(loc, TextKey::AddServer),
                String::new(),
                "add machine server ssh connect",
                QuickSwitcherAction::OpenAddMachineModal,
            ),
            (
                "cmd-pair-mesh",
                t(loc, TextKey::ActionPairMesh),
                String::new(),
                "pair mesh token join invite",
                QuickSwitcherAction::OpenPairMeshModal,
            ),
            (
                "cmd-check-updates",
                t(loc, TextKey::UpdatesCheckNowAction),
                String::new(),
                "check updates release upgrade version",
                QuickSwitcherAction::CheckUpdates,
            ),
            (
                "cmd-open-settings",
                t(loc, TextKey::NavSettings),
                String::new(),
                "settings preferences language font labs",
                QuickSwitcherAction::OpenSettings,
            ),
            (
                "cmd-switch-lang",
                t(loc, TextKey::QuickSwitcherActionSwitchLanguage),
                String::new(),
                "language locale english chinese en zh",
                QuickSwitcherAction::SwitchLanguage,
            ),
        ];
        if self.labs_memory_enabled {
            actions.push((
                "cmd-open-memory",
                t(loc, TextKey::NavSync),
                String::new(),
                "memory hindsight sqlite fts5",
                QuickSwitcherAction::OpenMemory,
            ));
        }

        let items = actions
            .into_iter()
            .map(
                |(id, label, shortcut, keywords, action)| QuickSwitcherItem {
                    id: id.to_string(),
                    kind: QuickSwitcherKind::Action,
                    group_label: String::new(),
                    is_active: false,
                    is_agent: false,
                    title: label.to_string(),
                    meta: String::new(),
                    right_label: shortcut,
                    search_text: format!("{label} {keywords}"),
                    action,
                },
            )
            .collect();

        rank_quick_switcher_items(&query, items)
    }

    pub(crate) fn step_quick_switcher(&mut self, delta: isize, cx: &mut Context<Self>) {
        let items = self.quick_switcher_items(cx);
        let len = items.len();
        if len == 0 {
            self.quick_switcher_selected = 0;
            return;
        }
        let next =
            (self.quick_switcher_selected as isize + delta).rem_euclid(len as isize) as usize;
        self.quick_switcher_selected = next;
        let commands_mode = self.quick_switcher_effective_commands_mode(cx);
        let has_query = !self.quick_switcher_input.read(cx).value().trim().is_empty();
        let (target_top, target_bottom) =
            quick_switcher_item_bounds(&items, commands_mode, has_query, next);
        let cur_top = -f32::from(self.quick_switcher_scroll_handle.offset().y);
        let view_h = QUICK_SWITCHER_VIEWPORT_HEIGHT;
        if next == 0 {
            self.quick_switcher_scroll_handle
                .set_offset(point(px(0.0), px(0.0)));
        } else if target_top < cur_top {
            self.quick_switcher_scroll_handle
                .set_offset(point(px(0.0), px(-target_top)));
        } else if target_bottom > cur_top + view_h {
            self.quick_switcher_scroll_handle
                .set_offset(point(px(0.0), px(-(target_bottom - view_h))));
        }
        cx.notify();
    }

    pub(crate) fn confirm_quick_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.quick_switcher_items(cx);
        if items.is_empty() {
            return;
        }
        let idx = self.quick_switcher_selected.min(items.len() - 1);
        let action = items[idx].action.clone();
        self.execute_quick_switcher_action(action, window, cx);
    }

    pub(crate) fn execute_quick_switcher_action(
        &mut self,
        action: QuickSwitcherAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_modal = None;
        match action {
            QuickSwitcherAction::SelectSession(sid) => {
                self.active_view = ActiveView::Sessions;
                self.select_pane(sid, cx);
                window.focus(&self.term_focus_handle, cx);
            }
            QuickSwitcherAction::NewTerminalTab => {
                self.active_view = ActiveView::Sessions;
                self.quick_new_terminal(cx);
                window.focus(&self.term_focus_handle, cx);
            }
            QuickSwitcherAction::CloseActiveTab | QuickSwitcherAction::CloseActivePane => {
                if let Some(sid) = self.selected_pane_id.clone() {
                    self.close_terminal_tab(sid, cx);
                }
            }
            QuickSwitcherAction::SplitPaneRight => {
                self.active_view = ActiveView::Sessions;
                self.split_selected_pane(tmate_domain::SplitDirection::Row, cx);
                window.focus(&self.term_focus_handle, cx);
            }
            QuickSwitcherAction::SplitPaneDown => {
                self.active_view = ActiveView::Sessions;
                self.split_selected_pane(tmate_domain::SplitDirection::Column, cx);
                window.focus(&self.term_focus_handle, cx);
            }
            QuickSwitcherAction::FocusNextPane => {
                self.active_view = ActiveView::Sessions;
                self.focus_next_pane(cx);
                window.focus(&self.term_focus_handle, cx);
            }
            QuickSwitcherAction::TogglePaneZoom => {
                self.active_view = ActiveView::Sessions;
                let _ = self.toggle_zoom_selected_pane(cx);
                window.focus(&self.term_focus_handle, cx);
            }
            QuickSwitcherAction::SearchTerminal => {
                self.active_view = ActiveView::Sessions;
                self.open_terminal_search(window, cx);
            }
            QuickSwitcherAction::ZoomInTerminal => {
                self.set_terminal_font_size(self.terminal_font_size + 1.0, cx);
            }
            QuickSwitcherAction::ZoomOutTerminal => {
                self.set_terminal_font_size(self.terminal_font_size - 1.0, cx);
            }
            QuickSwitcherAction::ZoomResetTerminal => {
                self.set_terminal_font_size(DEFAULT_TERMINAL_FONT_SIZE, cx);
            }
            QuickSwitcherAction::NextTerminalTab => {
                self.active_view = ActiveView::Sessions;
                self.cycle_active_workspace_tab(1, cx);
                window.focus(&self.term_focus_handle, cx);
            }
            QuickSwitcherAction::PrevTerminalTab => {
                self.active_view = ActiveView::Sessions;
                self.cycle_active_workspace_tab(-1, cx);
                window.focus(&self.term_focus_handle, cx);
            }
            QuickSwitcherAction::OpenNewSessionModal => {
                self.open_new_pane_modal(None, window, cx);
            }
            QuickSwitcherAction::RenameActiveWorkspace => {
                if let Some(gid) = self.active_pane_group_id() {
                    self.open_rename_pane_modal(gid, window, cx);
                }
            }
            QuickSwitcherAction::ToggleRightInspector => {
                self.right_panel_open = !self.right_panel_open;
                if !self.right_panel_open {
                    self.preview = None;
                } else {
                    self.refresh_workspace_inspector(cx);
                }
            }
            QuickSwitcherAction::OpenInspectorFiles => {
                self.active_view = ActiveView::Sessions;
                self.right_panel_open = true;
                self.right_tab = RightInspectorTab::Files;
                self.preview = None;
                self.refresh_workspace_inspector(cx);
            }
            QuickSwitcherAction::OpenInspectorChanges => {
                self.active_view = ActiveView::Sessions;
                self.right_panel_open = true;
                self.right_tab = RightInspectorTab::Changes;
                self.preview = None;
                self.refresh_workspace_inspector(cx);
            }
            QuickSwitcherAction::OpenTeamChat => {
                self.active_view = ActiveView::TeamChat;
            }
            QuickSwitcherAction::OpenServersNodes => {
                self.active_view = ActiveView::Servers;
                self.server_sub_tab = ServerSubTab::Nodes;
                self.trigger_check_updates(false, cx);
            }
            QuickSwitcherAction::OpenServersEnvironment => {
                self.active_view = ActiveView::Servers;
                self.server_sub_tab = ServerSubTab::Environment;
            }
            QuickSwitcherAction::OpenAddMachineModal => {
                self.open_add_machine_modal(cx);
            }
            QuickSwitcherAction::OpenPairMeshModal => {
                self.active_modal = Some(ActiveModal::PairMesh);
            }
            QuickSwitcherAction::CheckUpdates => {
                self.active_view = ActiveView::Servers;
                self.server_sub_tab = ServerSubTab::Nodes;
                self.trigger_check_updates(true, cx);
            }
            QuickSwitcherAction::OpenMemory => {
                self.labs_memory_enabled = true;
                self.active_view = ActiveView::Memory;
            }
            QuickSwitcherAction::OpenSettings => {
                self.active_view = ActiveView::Settings;
            }
            QuickSwitcherAction::SwitchLanguage => {
                let next = match self.locale {
                    Locale::En => Locale::ZhCn,
                    Locale::ZhCn => Locale::En,
                };
                self.set_locale(next, window, cx);
                return;
            }
        }
        cx.notify();
    }
}

/// Returns `true` when an error from `ClientRequest::RenameWorkspace` is an explicit
/// daemon-emitted `code == "unsupported"` capability rejection (N-1 owner peer).
/// Transport/forwarding errors (such as `mesh_forward`) stay transient so real outages are
/// never misclassified as permanent N-1 incompatibility.
pub(crate) fn is_rename_workspace_unsupported_error(err: &tmate_client::ClientError) -> bool {
    matches!(
        err,
        tmate_client::ClientError::Remote { code, .. } if code == "unsupported"
    )
}

/// Build a change-detection signature for a workspace owner combining its `daemon_version` and
/// whether it advertises the L3 `workspace_rename` capability. Including the capability ensures
/// Desktop re-arms migration/RPC after an owner upgrades even if `daemon_version` is absent.
pub(crate) fn owner_capability_signature(server: Option<&ServerRecord>) -> String {
    let ver = server
        .and_then(|s| s.daemon_version.as_deref())
        .unwrap_or("");
    let has_rename = server.is_some_and(|s| {
        s.capabilities
            .has_mesh_capability(tmate_domain::MESH_CAP_WORKSPACE_RENAME)
    });
    format!("{ver}|rename={has_rename}")
}

/// Returns `true` when `owner_id` was previously observed rejecting `RenameWorkspace` at the
/// exact same `daemon_version` signature (`owner_ver`). Once the owner upgrades and its version
/// changes, this returns `false` so migration/RPC resumes automatically with zero periodic spam.
pub(crate) fn is_owner_marked_unsupported(
    unsupported: &std::collections::HashMap<String, String>,
    owner_id: &str,
    owner_ver: &str,
) -> bool {
    unsupported
        .get(owner_id)
        .is_some_and(|recorded_ver| recorded_ver == owner_ver)
}

/// Resolve the sidebar display name for a Workspace.
///
/// Precedence:
/// 1. If the owner has explicitly pinned the name (`ws.name_pinned`), always render `ws.name`.
/// 2. Otherwise, if a legacy/N-1 local alias (`pending_local_alias`) is still pending migration or
///    active as an N-1 fallback, render it so user aliases never vanish from the UI.
/// 3. Otherwise, render the owner-authoritative `WorkspaceRecord.name` when non-empty.
/// 4. Finally, fall back to `compute_workspace_auto_name` using the **owner's** OS
///    (`ServerRecord.capabilities.os`) — never the viewer's OS or `HOME` for remote workspaces.
pub(crate) fn resolve_workspace_display_name(
    ws: Option<&WorkspaceRecord>,
    cwd: &str,
    owner_server: Option<&ServerRecord>,
    is_local_owner: bool,
    pending_local_alias: Option<&str>,
) -> String {
    let owner_pinned = ws.is_some_and(|w| w.name_pinned);
    if !owner_pinned
        && let Some(alias) = pending_local_alias.map(str::trim).filter(|s| !s.is_empty())
    {
        return alias.to_string();
    }
    if let Some(record) = ws {
        let name = record.name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    let owner_is_windows = owner_server
        .map(|s| s.capabilities.os.eq_ignore_ascii_case("windows"))
        .unwrap_or_else(|| {
            if is_local_owner {
                cfg!(windows)
            } else {
                // Best-effort inference when ServerRecord is absent for an N-1 remote peer.
                let bytes = cwd.trim().as_bytes();
                (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
                    || cwd.trim().starts_with(r"\\")
            }
        });
    let home = if is_local_owner {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|v| v.to_string_lossy().to_string())
    } else {
        None
    };
    tmate_domain::compute_workspace_auto_name(cwd, home.as_deref(), owner_is_windows)
}

#[cfg(test)]
mod tests {
    use super::{
        is_owner_marked_unsupported, is_rename_workspace_unsupported_error,
        owner_capability_signature, resolve_workspace_display_name,
    };
    use tmate_domain::{
        MESH_CAP_WORKSPACE_RENAME, ServerCapabilities, ServerRecord, ServerStatus, WorkspaceRecord,
    };

    fn dummy_server(id: &str, os: &str) -> ServerRecord {
        ServerRecord {
            id: id.to_string(),
            server_slug: Some(id.to_string()),
            display_name: id.to_string(),
            status: ServerStatus::Online,
            capabilities: ServerCapabilities {
                os: os.to_string(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn dummy_workspace(id: &str, name: &str, name_pinned: bool) -> WorkspaceRecord {
        WorkspaceRecord {
            id: id.to_string(),
            workspace_num: 1,
            name: name.to_string(),
            name_pinned,
            primary_server_id: "win-peer".to_string(),
            root_path: r"C:\Users\majian\code".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn resolve_workspace_display_name_prefers_owner_authoritative_record_name() {
        let ws = dummy_workspace("ws-1", "my-pinned-project", true);
        let win_srv = dummy_server("win-peer", "windows");
        assert_eq!(
            resolve_workspace_display_name(
                Some(&ws),
                r"C:\Users\majian\other",
                Some(&win_srv),
                false,
                Some("stale-local-alias"),
            ),
            "my-pinned-project"
        );
    }

    #[test]
    fn resolve_workspace_display_name_shows_pending_or_n_minus_1_local_alias_when_unpinned() {
        let ws_unpinned = dummy_workspace("ws-1", "code", false);
        let win_srv = dummy_server("win-peer", "windows");
        assert_eq!(
            resolve_workspace_display_name(
                Some(&ws_unpinned),
                r"C:\Users\majian\code",
                Some(&win_srv),
                false,
                Some("Legacy Alias"),
            ),
            "Legacy Alias"
        );
    }

    #[test]
    fn resolve_workspace_display_name_n_minus_1_fallback_uses_owner_windows_os() {
        let ws_empty = dummy_workspace("ws-1", "", false);
        let win_srv = dummy_server("win-peer", "windows");
        assert_eq!(
            resolve_workspace_display_name(
                Some(&ws_empty),
                r"C:\Users\majian\code",
                Some(&win_srv),
                false,
                None,
            ),
            "code"
        );
        assert_eq!(
            resolve_workspace_display_name(None, r"C:\", Some(&win_srv), false, None),
            r"C:\"
        );
        assert_eq!(
            resolve_workspace_display_name(None, r"\\filesrv\share", Some(&win_srv), false, None),
            "share"
        );
    }

    #[test]
    fn n_minus_1_unsupported_detection_and_capability_gated_retry() {
        let unsupported_code = tmate_client::ClientError::Remote {
            code: "unsupported".into(),
            message: "workspace owner does not advertise workspace_rename".into(),
        };
        let mesh_forward_err = tmate_client::ClientError::Remote {
            code: "mesh_forward".into(),
            message: "unexpected eof".into(),
        };
        let protocol_err = tmate_client::ClientError::Protocol(tmate_protocol::ProtocolError::Io(
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof"),
        ));
        let string_only_err = tmate_client::ClientError::Remote {
            code: "mesh_rejected".into(),
            message: "unknown variant `rename_workspace`".into(),
        };
        assert!(is_rename_workspace_unsupported_error(&unsupported_code));
        assert!(!is_rename_workspace_unsupported_error(&mesh_forward_err));
        assert!(!is_rename_workspace_unsupported_error(&protocol_err));
        assert!(!is_rename_workspace_unsupported_error(&string_only_err));

        // Even when daemon_version is absent, gaining `workspace_rename` capability changes
        // the owner signature and re-arms migration/RPC automatically.
        let old_peer = dummy_server("node-old", "linux");
        let mut upgraded_peer = dummy_server("node-old", "linux");
        upgraded_peer.capabilities.mesh_capabilities = vec![MESH_CAP_WORKSPACE_RENAME.to_string()];

        let old_sig = owner_capability_signature(Some(&old_peer));
        let new_sig = owner_capability_signature(Some(&upgraded_peer));
        assert_ne!(old_sig, new_sig);

        let mut unsupported = std::collections::HashMap::new();
        unsupported.insert("node-old".to_string(), old_sig.clone());
        // Same signature -> stays skipped (no periodic retry spam).
        assert!(is_owner_marked_unsupported(
            &unsupported,
            "node-old",
            &old_sig
        ));
        // Owner upgrades and advertises capability -> signature changes -> retries automatically.
        assert!(!is_owner_marked_unsupported(
            &unsupported,
            "node-old",
            &new_sig
        ));
    }
}
