use super::catchup::{
    CatchupReply, DeferredLive, LiveChunkAction, RetryTicket, classify_live_chunk, runner_replaced,
};
use crate::app::on_demand::OnDemandPanel;
use crate::*;

/// Returns `true` when `sess.title` was explicitly provided by the user (e.g.
/// `tmate run --title lead ...`), rather than left empty, set to a generic shell label,
/// auto-generated as `{agent_label} · {workspace_name}` by the daemon, or set to a bare
/// agent/shell command name itself.
pub(crate) fn is_user_specified_pane_title(sess: &PaneRecord) -> bool {
    let raw = sess.title.trim();
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("login shell")
        || raw.starts_with("Login Shell")
        || raw.eq_ignore_ascii_case("shell")
    {
        return false;
    }

    // Daemon default title when `--title` is omitted: `"{agent_label} · {workspace_name}"`.
    if !sess.agent_label.trim().is_empty()
        && !sess.workspace_name.trim().is_empty()
        && raw.eq_ignore_ascii_case(&format!(
            "{} · {}",
            sess.agent_label.trim(),
            sess.workspace_name.trim()
        ))
    {
        return false;
    }

    let cleaned = clean_terminal_tab_title(raw);
    let lower = cleaned.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }

    if !sess.agent_label.trim().is_empty() && lower == sess.agent_label.trim().to_ascii_lowercase()
    {
        return false;
    }
    if let Some(detected) = sess.detected_agent.as_deref()
        && !detected.trim().is_empty()
        && lower == detected.trim().to_ascii_lowercase()
    {
        return false;
    }
    if let Some(agent_name) = detect_agent_from_title(&cleaned)
        && lower == agent_name.to_ascii_lowercase()
    {
        return false;
    }

    !matches!(
        lower.as_str(),
        "copilot"
            | "copilot-cli"
            | "github copilot"
            | "claude"
            | "claude-code"
            | "claude code"
            | "codex"
            | "codex-cli"
            | "gemini"
            | "gemini-cli"
            | "opencode"
            | "open-code"
            | "aider"
            | "goose"
            | "amp"
            | "cursor"
            | "kiro"
            | "cline"
            | "bash"
            | "zsh"
            | "fish"
            | "sh"
            | "pwsh"
            | "powershell"
            | "cmd"
    )
}

/// Resolve the display title for a terminal tab in strict priority order:
/// 1. User-specified pane title (`--title ...`),
/// 2. Live OSC 0/2 terminal title,
/// 3. Working directory basename,
/// 4. Server default shell basename (fallback `"shell"`).
pub(crate) fn resolve_pane_display_title(
    sess: &PaneRecord,
    osc_title: Option<&str>,
    cwd: &str,
    default_shell: Option<&str>,
) -> String {
    if is_user_specified_pane_title(sess) {
        return clean_terminal_tab_title(sess.title.trim());
    }
    if let Some(osc) = osc_title {
        let cleaned = clean_terminal_tab_title(osc);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    let trimmed_cwd = cwd.trim().trim_end_matches(['/', '\\']);
    if let Some(name) = trimmed_cwd
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    default_shell
        .and_then(|s| s.rsplit(['/', '\\']).next())
        .filter(|s| !s.is_empty())
        .unwrap_or("shell")
        .to_string()
}

impl TmateApp {
    pub(crate) fn is_self_evolve_pane(sess: &PaneRecord) -> bool {
        sess.workspace_name.starts_with("self-evolve-")
    }

    pub(crate) fn active_pane_in<'a>(
        sessions: &'a [PaneRecord],
        selected_pane_id: Option<&str>,
    ) -> Option<&'a PaneRecord> {
        let id = selected_pane_id?;
        sessions
            .iter()
            .find(|s| s.id == id && !Self::is_self_evolve_pane(s))
    }

    pub(crate) fn active_pane(&self) -> Option<&PaneRecord> {
        Self::active_pane_in(&self.snapshot.sessions, self.selected_pane_id.as_deref())
    }

    pub(crate) fn active_pane_group_id_for(
        sessions: &[PaneRecord],
        selected_pane_id: Option<&str>,
    ) -> Option<String> {
        Self::active_pane_in(sessions, selected_pane_id).map(|s| s.workspace_key().to_string())
    }

    /// Insert `pane` into `sessions` only if no entry with the same `id` is already present.
    /// Never overwrites an existing entry, because an L1 push or fresh snapshot may already
    /// carry a newer record (`Running`, updated `working_dir`, etc.).
    pub(crate) fn insert_pane_if_absent_in_sessions(
        sessions: &mut Vec<PaneRecord>,
        pane: PaneRecord,
    ) {
        if !sessions.iter().any(|s| s.id == pane.id) {
            sessions.push(pane);
        }
    }

    pub(crate) fn insert_pane_if_absent_in_snapshot(&mut self, pane: PaneRecord) {
        Self::insert_pane_if_absent_in_sessions(&mut self.snapshot.sessions, pane);
    }

    /// Pure state transition for selecting a pane: ensures it is in `open_terminal_tabs` and
    /// `terminal_buffers`, updates `selected_pane_id`, and returns `true` iff the active
    /// workspace group changed (meaning workspace inspector state should be reset).
    pub(crate) fn select_pane_in_state(
        sessions: &[PaneRecord],
        open_terminal_tabs: &mut Vec<String>,
        terminal_buffers: &mut BTreeMap<String, PaneTerminalBuffer>,
        selected_pane_id: &mut Option<String>,
        sid: String,
        size: Option<(u16, u16)>,
    ) -> bool {
        let prev_group = Self::active_pane_group_id_for(sessions, selected_pane_id.as_deref());
        if !open_terminal_tabs.contains(&sid) {
            open_terminal_tabs.push(sid.clone());
        }
        terminal_buffers
            .entry(sid.clone())
            .or_insert_with(|| match size {
                Some((cols, rows)) => PaneTerminalBuffer::with_size(cols, rows),
                None => PaneTerminalBuffer::new(),
            });
        *selected_pane_id = Some(sid);
        let next_group = Self::active_pane_group_id_for(sessions, selected_pane_id.as_deref());
        prev_group != next_group
    }

    /// Apply a newly created/split `PaneRecord` and select it without a transient `None` frame.
    ///
    /// - When `applied_fresh_snapshot` is `true`, `sessions` already reflects a fresh snapshot
    ///   fetched *after* creation: if `pane` is absent from `sessions`, skip both insert and
    ///   select (`None`) so a purged pane is never resurrected as a ghost tab; if present
    ///   (including `Completed`/`Failed` so immediate command errors stay visible), select it
    ///   without overwriting the fresher snapshot record.
    /// - When `applied_fresh_snapshot` is `false`, insert `pane` only if absent (never overwriting
    ///   a fresher push), then select it.
    ///
    /// Returns `Some(group_changed)` when selected, or `None` when skipped.
    pub(crate) fn apply_created_pane_in_state(
        sessions: &mut Vec<PaneRecord>,
        open_terminal_tabs: &mut Vec<String>,
        terminal_buffers: &mut BTreeMap<String, PaneTerminalBuffer>,
        selected_pane_id: &mut Option<String>,
        pane: PaneRecord,
        size: Option<(u16, u16)>,
        applied_fresh_snapshot: bool,
    ) -> Option<bool> {
        let new_id = pane.id.clone();
        if applied_fresh_snapshot {
            if !sessions.iter().any(|s| s.id == new_id) {
                return None;
            }
        } else {
            Self::insert_pane_if_absent_in_sessions(sessions, pane);
        }
        Some(Self::select_pane_in_state(
            sessions,
            open_terminal_tabs,
            terminal_buffers,
            selected_pane_id,
            new_id,
            size,
        ))
    }

    /// Display title priority:
    /// 1. Explicit user-specified pane title (e.g. `tmate run --title lead ...`),
    /// 2. Live OSC 0/2 terminal title,
    /// 3. Current working directory basename,
    /// 4. Default shell basename (fallback `"shell"`).
    pub(crate) fn pane_display_title(&self, sess: &PaneRecord) -> String {
        let osc_title = self
            .terminal_buffers
            .get(&sess.id)
            .and_then(|b| b.grid.title());
        let cwd = self.pane_display_cwd(sess);
        let default_shell = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == sess.server_id)
            .map(|s| s.capabilities.default_shell.as_str());
        resolve_pane_display_title(sess, osc_title.as_deref(), &cwd, default_shell)
    }

    /// Cleaned live OSC 0/2 terminal title, if any.
    pub(crate) fn pane_osc_title(&self, sess: &PaneRecord) -> Option<String> {
        self.terminal_buffers
            .get(&sess.id)
            .and_then(|b| b.grid.title())
            .map(|t| clean_terminal_tab_title(&t))
            .filter(|t| !t.is_empty())
    }

    /// Prefer the live OSC 7 working directory reported by the shell when available.
    pub(crate) fn pane_display_cwd(&self, sess: &PaneRecord) -> String {
        if let Some(cwd) = self
            .terminal_buffers
            .get(&sess.id)
            .and_then(|b| b.grid.cwd())
        {
            return cwd.to_string();
        }
        sess.working_dir.clone()
    }

    /// Return the live coding agent running in this tab, falling back to live OSC title
    /// detection for remote sessions where local process-tree inspection is unavailable.
    pub(crate) fn pane_detected_agent(&self, sess: &PaneRecord) -> Option<String> {
        if let Some(agent) = sess.detected_agent.as_deref()
            && !agent.trim().is_empty()
        {
            return Some(agent.to_string());
        }
        if let Some(osc_title) = self
            .terminal_buffers
            .get(&sess.id)
            .and_then(|b| b.grid.title())
            && let Some(agent) = detect_agent_from_title(&osc_title)
        {
            return Some(agent.to_string());
        }
        detect_agent_from_title(&sess.title).map(ToString::to_string)
    }

    /// Non-blocking snapshot refresh that runs all IPC calls off the UI thread.
    pub(crate) fn refresh_async(&self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(fetch_snapshot(client)) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(snap) => {
                        this.local_protocol_mismatch = None;
                        this.apply_snapshot(snap, cx);
                    }
                    Err(tmate_client::ClientError::ProtocolMismatch {
                        daemon_version,
                        protocol_version,
                        min_compat_version,
                        l0_overlap,
                        foreign,
                        pid,
                    }) => {
                        this.local_protocol_mismatch = Some(LocalProtocolMismatch {
                            daemon_version,
                            protocol_version,
                            min_compat_version,
                            l0_overlap,
                            foreign,
                            pid,
                            busy: false,
                            restart_failed: false,
                            error: None,
                        });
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

    pub(crate) fn sync_tabs_with_snapshot(&mut self, snap: &mut WorkbenchSnapshot) {
        self.pane_needs_you
            .guard_approvals(&self.snapshot.approvals, snap);
        self.pane_needs_you.prune(&snap.approvals);
        // Incompatible / Foreign servers are surfaced inline on their server cards
        // rather than auto-opening a modal dialog over the current view.
        self.open_terminal_tabs.retain(|id| {
            snap.sessions.iter().any(|s| {
                &s.id == id
                    && !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
                    && !Self::is_self_evolve_pane(s)
            })
        });

        if !self.tabs_initialized && !snap.sessions.is_empty() {
            self.tabs_initialized = true;
            let mut active_rows: Vec<&PaneRecord> = snap
                .sessions
                .iter()
                .filter(|s| {
                    !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
                        && !Self::is_self_evolve_pane(s)
                })
                .collect();
            // Sort ascending by creation time so tab order matches creation order across restarts
            // (`tmated` returns sessions ordered by `created_at DESC`).
            active_rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
            let active: Vec<String> = active_rows.into_iter().map(|s| s.id.clone()).collect();
            if !active.is_empty() {
                self.open_terminal_tabs = active;
                self.selected_pane_id = self.open_terminal_tabs.first().cloned();
            }
        }

        if let Some(sid) = self.selected_pane_id.clone() {
            let is_active = snap.sessions.iter().any(|s| {
                s.id == sid
                    && !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
                    && !Self::is_self_evolve_pane(s)
            });
            if is_active {
                if !self.open_terminal_tabs.contains(&sid) {
                    self.open_terminal_tabs.push(sid.clone());
                }
                self.terminal_buffers
                    .entry(sid)
                    .or_insert_with(PaneTerminalBuffer::new);
            } else {
                self.selected_pane_id = self.open_terminal_tabs.first().cloned();
            }
        }

        self.reconcile_terminal_search();

        Self::reconcile_pending_split_with_snapshot(
            &mut self.pending_split_root,
            &mut self.pending_split_wait_pane_id,
            snap,
        );
        Self::reconcile_pending_connect_servers(
            &mut self.pending_connect_servers,
            &mut self.connect_notice,
            &snap.servers,
        );
    }

    pub(crate) fn close_pane_group(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.session_context_menu = None;
        let group_tabs: Vec<(String, String, bool)> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| !Self::is_self_evolve_pane(s) && s.workspace_key() == group_id)
            .map(|s| (s.id.clone(), s.server_id.clone(), s.status.is_live()))
            .collect();

        let closed_server_id = group_tabs.first().map(|(_, srv, _)| srv.clone());
        let mut closed_selected = false;
        let mut ids_to_stop: Vec<String> = Vec::new();

        for (sid, _, is_running) in group_tabs {
            if self.selected_pane_id.as_deref() == Some(sid.as_str()) {
                closed_selected = true;
            }
            self.open_terminal_tabs.retain(|id| id != &sid);
            self.terminal_buffers.remove(&sid);
            self.catchup.remove(&sid);
            self.input_txs.remove(&sid);
            // Optimistically mark completed so the sidebar & tabs update immediately without
            // waiting on remote Mesh/SSH stop round-trips.
            if let Some(sess) = self.snapshot.sessions.iter_mut().find(|s| s.id == sid) {
                sess.status = PaneStatus::Completed;
            }
            if is_running {
                ids_to_stop.push(sid);
            }
        }

        if closed_selected {
            let same_server_next = closed_server_id.as_deref().and_then(|srv_id| {
                self.open_terminal_tabs
                    .iter()
                    .find(|tid| {
                        self.snapshot
                            .sessions
                            .iter()
                            .find(|s| &s.id == *tid)
                            .is_some_and(|s| s.server_id == srv_id)
                    })
                    .cloned()
            });
            self.selected_pane_id =
                same_server_next.or_else(|| self.open_terminal_tabs.first().cloned());
        }
        self.reconcile_terminal_search();

        cx.notify();

        if !ids_to_stop.is_empty() {
            let client = Arc::clone(&self.client);
            let rt = Arc::clone(&self.runtime);
            cx.spawn(async move |weak, cx| {
                let first_err = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(async move {
                            let mut err_msg: Option<String> = None;
                            for stop_id in ids_to_stop {
                                if let Err(e) = client.stop_pane(stop_id).await
                                    && err_msg.is_none()
                                {
                                    err_msg = Some(e.to_string());
                                }
                            }
                            err_msg
                        })
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if let Some(e) = first_err {
                        this.banner_message = Some(format!("Close workspace error: {e}"));
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    pub(crate) fn open_rename_pane_modal(
        &mut self,
        group_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session_context_menu = None;
        let current_name = self
            .snapshot
            .sessions
            .iter()
            .find(|s| !Self::is_self_evolve_pane(s) && s.workspace_key() == group_id)
            .map(|s| self.pane_group_display_name(s))
            .unwrap_or_default();
        self.rename_session_input.update(cx, |input, cx| {
            input.set_value(current_name, window, cx);
            input.focus(window, cx);
        });
        self.active_modal = Some(ActiveModal::RenamePane { group_id });
        cx.notify();
    }

    pub(crate) fn confirm_rename_pane(&mut self, cx: &mut Context<Self>) {
        let Some(ActiveModal::RenamePane { group_id }) = self.active_modal.clone() else {
            return;
        };
        let next_name = self.rename_session_input.read(cx).value().to_string();
        let trimmed = next_name.trim();
        let target_name = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self.active_modal = None;
        self.submit_rename_workspace(group_id, target_name, cx);
        cx.notify();
    }

    pub(crate) fn close_terminal_tab(&mut self, sid: String, cx: &mut Context<Self>) {
        self.terminal_pane_context_menu = None;
        let removed_idx = self.open_terminal_tabs.iter().position(|id| id == &sid);
        if let Some(idx) = removed_idx {
            self.open_terminal_tabs.remove(idx);
        }
        self.input_txs.remove(&sid);

        let closed_tab_key = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map(|s| (s.workspace_id.clone(), s.tab_num));

        let closed_group_id = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map(|s| s.workspace_key().to_string());
        let closed_server_id = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map(|s| s.server_id.clone());
        let is_running = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map(|s| s.status.is_live())
            .unwrap_or(false);

        // Optimistically mark completed so the tab disappears immediately without UI stall.
        if let Some(sess) = self.snapshot.sessions.iter_mut().find(|s| s.id == sid) {
            sess.status = PaneStatus::Completed;
        }
        self.terminal_buffers.remove(&sid);
        self.catchup.remove(&sid);

        // Clear client-local zoom if the zoomed pane was closed or <= 1 live pane remains in the tab.
        if self.zoomed_pane_id.as_deref() == Some(sid.as_str()) {
            self.zoomed_pane_id = None;
        } else if let Some((ref ws_id, tab_num)) = closed_tab_key {
            let remaining_in_tab = self
                .snapshot
                .sessions
                .iter()
                .filter(|s| {
                    s.workspace_id == *ws_id
                        && s.tab_num == tab_num
                        && s.status.is_live()
                        && !Self::is_self_evolve_pane(s)
                })
                .count();
            if remaining_in_tab <= 1 {
                self.zoomed_pane_id = None;
            }
        }

        if self.selected_pane_id.as_deref() == Some(sid.as_str()) {
            let same_group_next = closed_group_id.as_deref().and_then(|gid| {
                self.open_terminal_tabs
                    .iter()
                    .find(|tid| {
                        self.snapshot
                            .sessions
                            .iter()
                            .find(|s| &s.id == *tid)
                            .is_some_and(|s| s.workspace_key() == gid)
                    })
                    .cloned()
            });
            let same_server_next = closed_server_id.as_deref().and_then(|srv_id| {
                self.open_terminal_tabs
                    .iter()
                    .find(|tid| {
                        self.snapshot
                            .sessions
                            .iter()
                            .find(|s| &s.id == *tid)
                            .is_some_and(|s| s.server_id == srv_id)
                    })
                    .cloned()
            });
            let next_sid = same_group_next.or(same_server_next).or_else(|| {
                if self.open_terminal_tabs.is_empty() {
                    None
                } else {
                    let next_idx = removed_idx
                        .unwrap_or(0)
                        .min(self.open_terminal_tabs.len() - 1);
                    self.open_terminal_tabs.get(next_idx).cloned()
                }
            });
            self.selected_pane_id = next_sid;
        }
        self.reconcile_terminal_search();

        cx.notify();

        if is_running {
            let client = Arc::clone(&self.client);
            let rt = Arc::clone(&self.runtime);
            let stop_id = sid;
            cx.spawn(async move |weak, cx| {
                let err_msg = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(async move {
                            client.stop_pane(stop_id).await.err().map(|e| e.to_string())
                        })
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if let Some(e) = err_msg {
                        this.banner_message = Some(format!("Close terminal error: {e}"));
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Return all live (`Running` / `Starting`) pane IDs belonging to the same
    /// `(workspace_id, tab_num)` as `pane_id`, deterministically ordered by `(pane_num, id)`.
    pub(crate) fn tab_live_pane_ids(&self, pane_id: &str) -> Vec<String> {
        let Some(active) = self.snapshot.sessions.iter().find(|s| s.id == pane_id) else {
            return Vec::new();
        };
        let ws_id = active.workspace_id.as_str();
        let tab_num = active.tab_num;
        let mut panes: Vec<&PaneRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| {
                s.workspace_id == ws_id
                    && s.tab_num == tab_num
                    && s.status.is_live()
                    && !Self::is_self_evolve_pane(s)
            })
            .collect();
        panes.sort_by(|a, b| a.pane_num.cmp(&b.pane_num).then_with(|| a.id.cmp(&b.id)));
        panes.into_iter().map(|s| s.id.clone()).collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_optimistic_split_root(
        workspaces: &[tmate_domain::WorkspaceRecord],
        sessions: &[PaneRecord],
        pending_split_root: Option<&(String, u32, tmate_domain::LayoutNode)>,
        workspace_id: &str,
        tab_num: u32,
        target_pane_id: &str,
        new_pane_id: &str,
        direction: tmate_domain::SplitDirection,
    ) -> tmate_domain::LayoutNode {
        let mut live_panes: Vec<&PaneRecord> = sessions
            .iter()
            .filter(|s| {
                s.workspace_id == workspace_id
                    && s.tab_num == tab_num
                    && s.id != new_pane_id
                    && s.status.is_live()
                    && !Self::is_self_evolve_pane(s)
            })
            .collect();
        live_panes.sort_by(|a, b| a.pane_num.cmp(&b.pane_num).then_with(|| a.id.cmp(&b.id)));
        let live_without_new: Vec<String> = live_panes.into_iter().map(|s| s.id.clone()).collect();

        let existing_root = pending_split_root
            .filter(|(p_ws, p_tab, _)| p_ws == workspace_id && *p_tab == tab_num)
            .map(|(_, _, r)| r.clone())
            .or_else(|| {
                workspaces
                    .iter()
                    .find(|w| w.id == workspace_id)
                    .and_then(|w| w.tab_layouts.get(&tab_num))
                    .map(|l| l.root.clone())
            });
        let mut root =
            tmate_domain::LayoutNode::reconcile_with_panes(existing_root, &live_without_new)
                .unwrap_or_else(|| tmate_domain::LayoutNode::Leaf {
                    pane_id: target_pane_id.to_string(),
                });
        if !root.split_leaf(target_pane_id, new_pane_id.to_string(), direction) {
            root = tmate_domain::LayoutNode::Split {
                direction,
                ratio_milli: tmate_domain::DEFAULT_SPLIT_RATIO_MILLI,
                first: Box::new(root),
                second: Box::new(tmate_domain::LayoutNode::Leaf {
                    pane_id: new_pane_id.to_string(),
                }),
            };
        }
        root
    }

    pub(crate) fn reconcile_pending_split_with_snapshot(
        pending_split_root: &mut Option<(String, u32, tmate_domain::LayoutNode)>,
        pending_split_wait_pane_id: &mut Option<String>,
        snap: &WorkbenchSnapshot,
    ) {
        let Some(wait_pane_id) = pending_split_wait_pane_id.as_deref() else {
            return;
        };
        let Some((p_ws, p_tab, _)) = pending_split_root.as_ref() else {
            *pending_split_wait_pane_id = None;
            return;
        };
        let layout_has_pane = snap
            .workspaces
            .iter()
            .find(|w| w.id == *p_ws)
            .and_then(|w| w.tab_layouts.get(p_tab))
            .is_some_and(|l| l.root.contains_pane(wait_pane_id));
        let pane_finished = snap
            .sessions
            .iter()
            .find(|s| s.id == wait_pane_id)
            .is_some_and(|s| matches!(s.status, PaneStatus::Completed | PaneStatus::Failed));
        if layout_has_pane || pane_finished {
            *pending_split_root = None;
            *pending_split_wait_pane_id = None;
        }
    }

    pub(crate) fn resolve_tab_layout_for_render(
        workspaces: &[tmate_domain::WorkspaceRecord],
        pending_split_root: Option<&(String, u32, tmate_domain::LayoutNode)>,
        ws_id: &str,
        tab_num: u32,
        live_ids: &[String],
    ) -> Option<(Option<u64>, tmate_domain::LayoutNode)> {
        if live_ids.is_empty() {
            return None;
        }
        let ws = workspaces.iter().find(|w| w.id == ws_id);
        let rev = ws
            .and_then(|w| w.tab_layouts.get(&tab_num))
            .map(|l| l.revision);
        let existing_root = pending_split_root
            .filter(|(p_ws, p_tab, _)| p_ws == ws_id && *p_tab == tab_num)
            .map(|(_, _, r)| r.clone())
            .or_else(|| {
                ws.and_then(|w| w.tab_layouts.get(&tab_num))
                    .map(|l| l.root.clone())
            });
        let reconciled = tmate_domain::LayoutNode::reconcile_with_panes(existing_root, live_ids)?;
        Some((rev, reconciled))
    }

    pub(crate) fn split_selected_pane(
        &mut self,
        direction: tmate_domain::SplitDirection,
        cx: &mut Context<Self>,
    ) {
        let Some(target_pane_id) = self.selected_pane_id.clone() else {
            return;
        };
        let target_pane_for_optimistic = target_pane_id.clone();
        self.zoomed_pane_id = None;
        let client = self.client.clone();
        let rt = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(client.split_pane(
                        target_pane_id,
                        direction,
                        None,
                        None,
                        Vec::new(),
                    ))
                })
                .await;
            let _ = weak.update(cx, |this, cx| match res {
                Ok(new_pane) => {
                    let optimistic_root = Self::build_optimistic_split_root(
                        &this.snapshot.workspaces,
                        &this.snapshot.sessions,
                        this.pending_split_root.as_ref(),
                        &new_pane.workspace_id,
                        new_pane.tab_num,
                        &target_pane_for_optimistic,
                        &new_pane.id,
                        direction,
                    );
                    this.pending_split_root = Some((
                        new_pane.workspace_id.clone(),
                        new_pane.tab_num,
                        optimistic_root,
                    ));
                    this.pending_split_wait_pane_id = Some(new_pane.id.clone());
                    this.select_created_pane(new_pane, None, false, cx);
                    this.refresh_async(cx);
                }
                Err(e) => {
                    this.banner_message = Some(format!("Split pane error: {e}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn commit_tab_layout(
        &mut self,
        workspace_id: String,
        tab_num: u32,
        root: tmate_domain::LayoutNode,
        expected_revision: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.pending_split_wait_pane_id = None;
        self.pending_split_root = Some((workspace_id.clone(), tab_num, root.clone()));
        let client = self.client.clone();
        let rt = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(client.update_tab_layout(
                        workspace_id,
                        tab_num,
                        root,
                        expected_revision,
                    ))
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.pending_split_root = None;
                match res {
                    Ok(updated_ws) => {
                        Self::apply_layout_reply(&mut this.snapshot.workspaces, updated_ws);
                        cx.notify();
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Update split layout error: {e}"));
                        this.refresh_async(cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn active_tab_layout_node(&self, pane_id: &str) -> Option<tmate_domain::LayoutNode> {
        let active = self.snapshot.sessions.iter().find(|s| s.id == pane_id)?;
        let ws_id = active.workspace_id.as_str();
        let tab_num = active.tab_num;
        if let Some((p_ws, p_tab, root)) = &self.pending_split_root
            && p_ws == ws_id
            && *p_tab == tab_num
        {
            return Some(root.clone());
        }
        self.snapshot
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .and_then(|w| w.tab_layouts.get(&tab_num))
            .map(|l| l.root.clone())
    }

    /// Move focus to the geometric neighbor pane in the active Tab.
    /// Returns `false` when the active Tab has <= 1 live pane so single-pane shells keep
    /// `Alt+Arrow` word-navigation keys untouched.
    pub(crate) fn focus_neighbor_pane(
        &mut self,
        dir: tmate_domain::PaneNavDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(sid) = self.selected_pane_id.clone() else {
            return false;
        };
        let live_panes = self.tab_live_pane_ids(&sid);
        if live_panes.len() <= 1 {
            return false;
        }
        let target = self
            .active_tab_layout_node(&sid)
            .and_then(|root| root.neighbor_pane(&sid, dir))
            .filter(|id| live_panes.iter().any(|live| live == id));
        if let Some(next_id) = target {
            self.zoomed_pane_id = None;
            self.select_pane(next_id, cx);
        }
        true
    }

    /// Cycle focus to the next live pane in the active Tab (used by Command Palette).
    pub(crate) fn focus_next_pane(&mut self, cx: &mut Context<Self>) {
        let Some(sid) = self.selected_pane_id.clone() else {
            return;
        };
        let live_panes = self.tab_live_pane_ids(&sid);
        if live_panes.len() <= 1 {
            return;
        }
        let cur_idx = live_panes.iter().position(|id| id == &sid).unwrap_or(0);
        let next_id = live_panes[(cur_idx + 1) % live_panes.len()].clone();
        self.zoomed_pane_id = None;
        self.select_pane(next_id, cx);
    }

    pub(crate) fn toggle_zoom_selected_pane(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(sid) = self.selected_pane_id.clone() else {
            return false;
        };
        if self.zoomed_pane_id.as_deref() == Some(sid.as_str()) {
            self.zoomed_pane_id = None;
        } else if self.tab_live_pane_ids(&sid).len() > 1 {
            self.zoomed_pane_id = Some(sid);
        } else {
            return false;
        }
        self.sync_visible_panes_if_changed(cx);
        cx.notify();
        true
    }

    /// Decide whether an L1 subscription `Connected` signal must trigger a full snapshot refresh.
    ///
    /// Required when:
    /// 1. Initial Stage-1/Stage-2 snapshot failed or has not populated `status` yet (e.g. first
    ///    paint fast-failed during an active upgrade/rollback lasting >25s), or
    /// 2. Reconnecting after a drop (the new `tmated` starts `event_seq` at 0 with no replay).
    pub(crate) fn should_refresh_snapshot_on_l1_connect(
        conn_state_change: Option<bool>,
        reconnected_from_drop: bool,
        snapshot_status_present: bool,
    ) -> bool {
        conn_state_change == Some(false) && (reconnected_from_drop || !snapshot_status_present)
    }

    /// Start the single long-lived L1 push subscription stream (Epoch 1).
    /// Replaces all periodic polling timers; reconnects with 50ms -> 1s exponential backoff
    /// and immediately surfaces a subtle "Reconnecting…" indicator while disconnected.
    pub(crate) fn start_l1_subscription(&mut self, cx: &mut Context<Self>) {
        // Signal any prior subscription loop to stop before starting a fresh one
        // (e.g. after recovering from a LocalProtocolMismatch restart).
        let _ = self.sub_stop_tx.send(true);
        let (fresh_stop_tx, _) = tokio::sync::watch::channel(false);
        self.sub_stop_tx = fresh_stop_tx;

        enum DesktopSubSignal {
            Connected,
            Reconnecting,
            ProtocolMismatch(LocalProtocolMismatch),
            Message(tmate_client::SubscriptionMessage),
        }

        let initial_rev = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.current_revision)
            .unwrap_or(0);
        let initial_inst = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.instance_id.clone())
            .filter(|id| !id.is_empty());

        let (sig_tx, mut sig_rx) = tokio::sync::mpsc::channel::<DesktopSubSignal>(256);
        let sub_client = Arc::clone(&self.client);
        let mut vis_rx = self.sub_vis_tx.subscribe();
        let mut stop_rx = self.sub_stop_tx.subscribe();

        self.runtime.spawn(async move {
            let mut last_rev = initial_rev;
            let mut last_instance_id = initial_inst;
            let mut backoff_ms: u64 = 50;

            'outer: loop {
                if *stop_rx.borrow() {
                    break;
                }
                let cur_vis = vis_rx.borrow().clone();
                match sub_client
                    .subscribe(last_rev, last_instance_id.clone(), cur_vis)
                    .await
                {
                    Ok(mut sub) => {
                        let connected_at = std::time::Instant::now();
                        let mut received_valid_frame = false;
                        if sig_tx.send(DesktopSubSignal::Connected).await.is_err() {
                            break;
                        }
                        loop {
                            tokio::select! {
                                maybe_msg = sub.next() => {
                                    match maybe_msg {
                                        Some(tmate_client::SubscriptionMessage::ProtocolMismatch {
                                            message,
                                            ..
                                        }) => {
                                            // AGENTS.md §6.8: never spin-retry on L1 protocol mismatch;
                                            // surface explicit incompatible-daemon UI and exit loop.
                                            let mismatch = match sub_client.status().await {
                                                Ok(st) => LocalProtocolMismatch {
                                                    daemon_version: st.daemon_version,
                                                    protocol_version: st.protocol_version,
                                                    min_compat_version: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                                                    l0_overlap: true,
                                                    foreign: false,
                                                    pid: st.pid,
                                                    busy: false,
                                                    restart_failed: false,
                                                    error: Some(message),
                                                },
                                                Err(tmate_client::ClientError::ProtocolMismatch {
                                                    daemon_version,
                                                    protocol_version,
                                                    min_compat_version,
                                                    l0_overlap,
                                                    foreign,
                                                    pid,
                                                }) => LocalProtocolMismatch {
                                                    daemon_version,
                                                    protocol_version,
                                                    min_compat_version,
                                                    l0_overlap,
                                                    foreign,
                                                    pid,
                                                    busy: false,
                                                    restart_failed: false,
                                                    error: Some(message),
                                                },
                                                Err(_) => LocalProtocolMismatch {
                                                    daemon_version: "unknown".to_string(),
                                                    protocol_version: 0,
                                                    min_compat_version: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                                                    l0_overlap: true,
                                                    foreign: false,
                                                    pid: 0,
                                                    busy: false,
                                                    restart_failed: false,
                                                    error: Some(message),
                                                },
                                            };
                                            let _ = sig_tx
                                                .send(DesktopSubSignal::ProtocolMismatch(mismatch))
                                                .await;
                                            break 'outer;
                                        }
                                        Some(tmate_client::SubscriptionMessage::Error {
                                            ..
                                        }) => {
                                            break;
                                        }
                                        Some(msg) => {
                                            received_valid_frame = true;
                                            backoff_ms = 50;
                                            match &msg {
                                                tmate_client::SubscriptionMessage::Event(ev) => {
                                                    if ev.seq > last_rev {
                                                        last_rev = ev.seq;
                                                    }
                                                }
                                                tmate_client::SubscriptionMessage::Resync {
                                                    current_revision,
                                                    instance_id,
                                                    ..
                                                } => {
                                                    last_rev = *current_revision;
                                                    if !instance_id.is_empty() {
                                                        last_instance_id = Some(instance_id.clone());
                                                    }
                                                }
                                                _ => {}
                                            }
                                            if sig_tx.send(DesktopSubSignal::Message(msg)).await.is_err() {
                                                return;
                                            }
                                        }
                                        None => {
                                            if received_valid_frame
                                                || connected_at.elapsed() >= Duration::from_secs(2)
                                            {
                                                backoff_ms = 50;
                                            }
                                            break;
                                        }
                                    }
                                }
                                changed = vis_rx.changed() => {
                                    if changed.is_err() {
                                        return;
                                    }
                                    let next_vis = vis_rx.borrow().clone();
                                    if sub.set_visible_panes(next_vis).await.is_err() {
                                        break;
                                    }
                                }
                                _ = stop_rx.changed() => {
                                    if *stop_rx.borrow() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Err(tmate_client::ClientError::ProtocolMismatch {
                        daemon_version,
                        protocol_version,
                        min_compat_version,
                        l0_overlap,
                        foreign,
                        pid,
                    }) => {
                        let _ = sig_tx
                            .send(DesktopSubSignal::ProtocolMismatch(LocalProtocolMismatch {
                                daemon_version,
                                protocol_version,
                                min_compat_version,
                                l0_overlap,
                                foreign,
                                pid,
                                busy: false,
                                restart_failed: false,
                                error: None,
                            }))
                            .await;
                        break 'outer;
                    }
                    Err(_) => {}
                }

                if *stop_rx.borrow() {
                    break;
                }
                if sig_tx.send(DesktopSubSignal::Reconnecting).await.is_err() {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                }
                backoff_ms = (backoff_ms * 2).min(1000);
            }
        });

        // Dedicated coalesced snapshot refresher so multi-RPC `fetch_snapshot` calls never
        // head-of-line block live `PaneOutput` delivery in `_sub_task`.
        let snapshot_notify = Arc::new(tokio::sync::Notify::new());
        let pending_banner: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let snap_notify_bg = Arc::clone(&snapshot_notify);
        let snap_banner_bg = Arc::clone(&pending_banner);
        let snap_client = Arc::clone(&self.client);
        let snap_rt = Arc::clone(&self.runtime);
        let mut snap_stop_rx = self.sub_stop_tx.subscribe();
        self._snapshot_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                tokio::select! {
                    _ = snap_notify_bg.notified() => {}
                    _ = snap_stop_rx.changed() => {
                        if *snap_stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                }
                if weak.upgrade().is_none() || *snap_stop_rx.borrow() {
                    break;
                }
                let c = Arc::clone(&snap_client);
                let rt = Arc::clone(&snap_rt);
                let snap_res = cx
                    .background_executor()
                    .spawn(async move { rt.block_on(fetch_snapshot(c)) })
                    .await;
                if let Ok(snap) = snap_res {
                    let banner = snap_banner_bg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    if weak
                        .update(cx, |this, cx| {
                            this.apply_snapshot(snap, cx);
                            this.migrate_legacy_workspace_aliases(cx);
                            if this.active_view == ActiveView::TeamChat {
                                this.refresh_active_team_messages(cx);
                            }
                            if let Some(msg) = banner {
                                this.banner_message = Some(msg);
                            }
                            this.sync_status_notice_timer(cx);
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }));

        let stop_tx = self.sub_stop_tx.clone();
        self._sub_task = cx.spawn(async move |weak, cx| {
            while let Some(first) = sig_rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = sig_rx.try_recv() {
                    batch.push(more);
                }

                if weak.upgrade().is_none() {
                    let _ = stop_tx.send(true);
                    break;
                }

                let mut terminal_chunks: Vec<tmate_protocol::TerminalChunk> = Vec::new();
                let mut dirty_panes: Vec<(String, u64, bool)> = Vec::new();
                let mut bootstrap_progress_updates: Vec<(String, Option<BootstrapProgressUi>)> =
                    Vec::new();
                let mut files_changed_events: Vec<(String, String)> = Vec::new();
                let mut dispatch_updates: Vec<tmate_domain::Dispatch> = Vec::new();
                let mut todo_updates: Vec<tmate_domain::TodoItem> = Vec::new();
                let mut invalidated_panels: Vec<OnDemandPanel> = Vec::new();
                let mut latest_banner: Option<String> = None;
                let mut need_snapshot_refresh = false;
                let mut need_resync_catchup = false;
                let mut conn_state_change: Option<bool> = None;
                let mut protocol_mismatch_signal: Option<LocalProtocolMismatch> = None;

                for sig in batch {
                    match sig {
                        DesktopSubSignal::Connected => conn_state_change = Some(false),
                        DesktopSubSignal::Reconnecting => conn_state_change = Some(true),
                        DesktopSubSignal::ProtocolMismatch(mismatch) => {
                            protocol_mismatch_signal = Some(mismatch);
                            conn_state_change = None;
                            need_snapshot_refresh = false;
                            need_resync_catchup = false;
                        }
                        DesktopSubSignal::Message(tmate_client::SubscriptionMessage::Event(ev)) => {
                            if ev.event_type == "server.bootstrap.progress" {
                                if let Some(stage) =
                                    ev.payload.get("stage").and_then(|v| v.as_str())
                                {
                                    bootstrap_progress_updates.push((
                                        ev.entity_id,
                                        Some(BootstrapProgressUi {
                                            stage: stage.to_string(),
                                            peer: ev
                                                .payload
                                                .get("peer")
                                                .and_then(|v| v.as_str())
                                                .map(str::to_string),
                                            fetched_bytes: ev
                                                .payload
                                                .get("fetched_bytes")
                                                .and_then(|v| v.as_u64()),
                                            total_bytes: ev
                                                .payload
                                                .get("total_bytes")
                                                .and_then(|v| v.as_u64()),
                                        }),
                                    ));
                                }
                            } else if ev.event_type == "workspace.files_changed" {
                                let ws_id = ev
                                    .payload
                                    .get("workspace_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(&ev.entity_id)
                                    .to_string();
                                let rel_dir = ev
                                    .payload
                                    .get("rel_dir")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                files_changed_events.push((ws_id, rel_dir));
                            } else if ev.event_type == "dispatch.updated" {
                                if let Ok(d) =
                                    serde_json::from_value::<tmate_domain::Dispatch>(ev.payload)
                                {
                                    dispatch_updates.push(d);
                                } else {
                                    need_snapshot_refresh = true;
                                }
                            } else if ev.event_type == "todo.updated" {
                                // Todo items live outside the core snapshot; apply the pushed
                                // item directly instead of forcing a snapshot refresh.
                                if let Some(item) = ev.payload.get("todo").and_then(|v| {
                                    serde_json::from_value::<tmate_domain::TodoItem>(v.clone()).ok()
                                }) {
                                    todo_updates.push(item);
                                }
                            } else if let panels @ [_, ..] =
                                crate::app::on_demand::panels_for_event(&ev.event_type)
                            {
                                // Low-frequency data lives outside the core snapshot: invalidate
                                // only its own panels (refetched only while visible).
                                for panel in panels {
                                    if !invalidated_panels.contains(panel) {
                                        invalidated_panels.push(*panel);
                                    }
                                }
                            } else {
                                if ev.event_type == "server.bootstrap" {
                                    bootstrap_progress_updates.push((ev.entity_id, None));
                                }
                                need_snapshot_refresh = true;
                                if matches!(
                                    ev.event_type.as_str(),
                                    "pr.auto_linked" | "mesh.peer_joined" | "workspace.handed_off"
                                ) || crate::views::pane_needs_you::approval_event_wants_banner(
                                    &ev.event_type,
                                    &ev.payload,
                                ) {
                                    latest_banner = Some(ev.summary);
                                }
                            }
                        }
                        DesktopSubSignal::Message(tmate_client::SubscriptionMessage::Resync {
                            ..
                        }) => {
                            need_snapshot_refresh = true;
                            need_resync_catchup = true;
                        }
                        DesktopSubSignal::Message(
                            tmate_client::SubscriptionMessage::PaneOutput(chunk),
                        ) => {
                            terminal_chunks.push(chunk);
                        }
                        DesktopSubSignal::Message(
                            tmate_client::SubscriptionMessage::PaneOutputAvailable {
                                pane_id,
                                next_offset,
                                exited,
                                ..
                            },
                        ) => {
                            dirty_panes.push((pane_id, next_offset, exited));
                        }
                        DesktopSubSignal::Message(
                            tmate_client::SubscriptionMessage::ProtocolMismatch { .. }
                            | tmate_client::SubscriptionMessage::Error { .. },
                        ) => {}
                    }
                }

                let answerbacks_res = weak.update(cx, |this, cx| {
                    let mut changed = false;
                    let mut reconnected_from_drop = false;
                    if let Some(mismatch) = protocol_mismatch_signal {
                        this.daemon_reconnecting = false;
                        this.local_protocol_mismatch = Some(mismatch);
                        changed = true;
                    } else if let Some(reconnecting) = conn_state_change
                        && this.daemon_reconnecting != reconnecting
                    {
                        if this.daemon_reconnecting && !reconnecting {
                            reconnected_from_drop = true;
                        }
                        this.daemon_reconnecting = reconnecting;
                        changed = true;
                    }
                    for d in dispatch_updates {
                        this.apply_dispatch_update(d, cx);
                        changed = true;
                    }
                    if !todo_updates.is_empty() && this.apply_todo_events(todo_updates, cx) {
                        changed = true;
                    }
                    for (sid, progress_opt) in bootstrap_progress_updates {
                        match progress_opt {
                            Some(p) => {
                                if this.bootstrap_progress.get(&sid) != Some(&p) {
                                    this.bootstrap_progress.insert(sid, p);
                                    changed = true;
                                }
                            }
                            None => {
                                if this.bootstrap_progress.remove(&sid).is_some() {
                                    changed = true;
                                }
                            }
                        }
                    }
                    let mut visible_catchup_ids: Vec<String> = Vec::new();
                    for (pid, end, exited) in dirty_panes {
                        // The announced end keeps an earlier live prefix of this batch from
                        // clearing the pane's dirty mark before the screen reaches it.
                        this.catchup.note_announced_end(&pid, end);
                        this.dirty_output_panes.insert(pid.clone());
                        if exited && let Some(buf) = this.terminal_buffers.get_mut(&pid) {
                            buf.exited = true;
                            buf.grid.set_exited(true);
                            changed = true;
                        }
                        // If a visible pane received `PaneOutputAvailable` (e.g. after daemon
                        // broadcast lag), immediately schedule a lossless catch-up read.
                        if this.last_synced_visible_panes.contains(&pid) {
                            visible_catchup_ids.push(pid);
                        }
                    }
                    let answerbacks = if !terminal_chunks.is_empty() {
                        changed = true;
                        this.apply_terminal_chunks(&terminal_chunks, true, cx)
                    } else {
                        Vec::new()
                    };
                    if need_resync_catchup || reconnected_from_drop {
                        let vis = this.last_synced_visible_panes.clone();
                        for pid in vis {
                            this.request_pane_catchup(pid, cx);
                        }
                        if reconnected_from_drop {
                            this.resubscribe_active_file_watch();
                        }
                    } else {
                        for pid in visible_catchup_ids {
                            this.request_pane_catchup(pid, cx);
                        }
                    }
                    if !files_changed_events.is_empty()
                        && this.right_panel_open
                        && this.right_tab == RightInspectorTab::Files
                        && files_changed_events.iter().any(|(ws_id, rel_dir)| {
                            Self::matches_files_changed_invalidation(
                                this.active_file_watch.as_ref(),
                                ws_id,
                                rel_dir,
                            )
                        })
                    {
                        this.refresh_workspace_inspector(cx);
                    }
                    let connect_needs_snapshot = Self::should_refresh_snapshot_on_l1_connect(
                        conn_state_change,
                        reconnected_from_drop,
                        this.snapshot.status.is_some(),
                    );
                    if connect_needs_snapshot || need_resync_catchup {
                        // Deltas may have been missed: reload the on-demand lists that are on
                        // screen; hidden ones load on their next visible edge.
                        this.invalidate_all_on_demand(cx);
                        if this.shown_right_tool() == Some(RightInspectorTab::Todo) {
                            this.refresh_todos_async(cx);
                        }
                    } else {
                        for panel in invalidated_panels {
                            this.invalidate_on_demand_panel(panel, cx);
                        }
                    }
                    if changed {
                        this.sync_status_notice_timer(cx);
                        cx.notify();
                    }
                    (
                        answerbacks,
                        connect_needs_snapshot,
                        Arc::clone(&this.client),
                        Arc::clone(&this.runtime),
                    )
                });

                let Ok((answerbacks, connect_needs_snapshot, c, rt)) = answerbacks_res else {
                    let _ = stop_tx.send(true);
                    break;
                };

                for (sid, bytes) in answerbacks {
                    let client = Arc::clone(&c);
                    let rt_ans = Arc::clone(&rt);
                    cx.background_executor()
                        .spawn(async move {
                            let _ = rt_ans
                                .block_on(async move { client.write_terminal(sid, bytes).await });
                        })
                        .detach();
                }

                if need_snapshot_refresh || connect_needs_snapshot {
                    if let Some(msg) = latest_banner {
                        *pending_banner.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                    }
                    snapshot_notify.notify_one();
                }
            }
            let _ = stop_tx.send(true);
        });
    }

    /// Apply a freshly fetched `WorkbenchSnapshot` and react to authoritative Lead/root changes
    /// on the currently active workspace (keeping Files/Changes inspector & file watcher in sync).
    pub(crate) fn apply_snapshot(&mut self, mut snap: WorkbenchSnapshot, cx: &mut Context<Self>) {
        Self::keep_newer_workspaces(&self.snapshot.workspaces, &mut snap.workspaces);
        let active_gid = self.active_pane_group_id();
        let root_or_lead_changed = active_gid.as_deref().is_some_and(|gid| {
            let prev = self.snapshot.workspaces.iter().find(|w| w.id == gid);
            let next = snap.workspaces.iter().find(|w| w.id == gid);
            Self::workspace_root_or_lead_changed(prev, next)
        });
        self.sync_tabs_with_snapshot(&mut snap);
        let prev = std::mem::replace(&mut self.snapshot, snap);
        let next = std::mem::take(&mut self.snapshot.sessions);
        self.reset_replaced_runner_buffers(&prev.sessions, &next, cx);
        self.snapshot.sessions = next;
        if root_or_lead_changed {
            self.current_files_dir.clear();
            self.sync_workspace_file_watch_if_changed(cx);
            if self.right_panel_open {
                self.refresh_workspace_inspector(cx);
            }
        }
    }

    /// A snapshot fetched before a rename was confirmed may land after it: for every workspace
    /// still in `incoming`, keep the record already shown when it is strictly newer (owner
    /// `updated_at`). Workspaces missing from `incoming` stay deleted; new ones are taken.
    pub(crate) fn keep_newer_workspaces(
        current: &[tmate_domain::WorkspaceRecord],
        incoming: &mut [tmate_domain::WorkspaceRecord],
    ) {
        for ws in incoming.iter_mut() {
            if let Some(newer) = current
                .iter()
                .find(|c| c.id == ws.id && c.updated_at > ws.updated_at)
            {
                *ws = newer.clone();
            }
        }
    }

    /// Apply a layout RPC reply: only its tab layouts. The record's `updated_at` guards its
    /// name and lead against stale snapshots, and a layout reply must neither lower it (a
    /// late reply) nor raise it over fields this client has not synced yet.
    pub(crate) fn apply_layout_reply(
        workspaces: &mut [tmate_domain::WorkspaceRecord],
        updated: tmate_domain::WorkspaceRecord,
    ) {
        if let Some(ws) = workspaces.iter_mut().find(|w| w.id == updated.id) {
            ws.tab_layouts = updated.tab_layouts;
        }
    }

    /// Apply an owner-confirmed workspace record (rename response) to a workspace still
    /// shown, unless the one shown is already strictly newer. A reply for a workspace no
    /// longer shown (deleted meanwhile) never brings it back.
    pub(crate) fn upsert_confirmed_workspace(
        workspaces: &mut [tmate_domain::WorkspaceRecord],
        updated: tmate_domain::WorkspaceRecord,
    ) {
        if let Some(existing) = workspaces
            .iter_mut()
            .find(|w| w.id == updated.id && w.updated_at <= updated.updated_at)
        {
            *existing = updated;
        }
    }

    pub(crate) fn workspace_root_or_lead_changed(
        prev: Option<&tmate_domain::WorkspaceRecord>,
        next: Option<&tmate_domain::WorkspaceRecord>,
    ) -> bool {
        match (prev, next) {
            (Some(a), Some(b)) => a.root_path != b.root_path || a.lead_pane_id != b.lead_pane_id,
            _ => false,
        }
    }

    pub(crate) fn apply_terminal_chunks(
        &mut self,
        chunks: &[tmate_protocol::TerminalChunk],
        is_live_push: bool,
        cx: &mut Context<Self>,
    ) -> Vec<(String, Vec<u8>)> {
        let mut all_answerbacks: Vec<(String, Vec<u8>)> = Vec::new();
        let viewport_size = self.last_viewport_size;
        let mut gap_panes: Vec<String> = Vec::new();
        let mut scrolled_back_panes: Vec<String> = Vec::new();
        let mut sync_panes: Vec<String> = Vec::new();

        for chunk in chunks {
            if is_live_push && self.catchup.defers_live(&chunk.pane_id) {
                // Defer live frames while an authoritative catch-up RPC is in flight (or a
                // restart awaits its read from 0) so live chunks can never race ahead of and
                // invalidate the catch-up offset; anything that would not be ignored reads again.
                let cur_offset = self
                    .terminal_buffers
                    .get(&chunk.pane_id)
                    .map(|b| b.next_offset)
                    .unwrap_or(0);
                let deferred = self.catchup.defer_live(&chunk.pane_id, cur_offset, chunk);
                if matches!(
                    deferred,
                    DeferredLive::RestartFromZero | DeferredLive::ResumeFromZero
                ) {
                    self.dirty_output_panes.insert(chunk.pane_id.clone());
                    gap_panes.push(chunk.pane_id.clone());
                } else if let Some(buf) = self.terminal_buffers.get_mut(&chunk.pane_id)
                    && buf.absorb_deferred_history_generation(chunk.history_generation)
                    && buf.virtual_display_offset > 0
                {
                    // The old generation's pages are gone: re-read the view's rows.
                    scrolled_back_panes.push(chunk.pane_id.clone());
                }
                continue;
            }

            let buf = self
                .terminal_buffers
                .entry(chunk.pane_id.clone())
                .or_insert_with(PaneTerminalBuffer::new);
            if buf.negotiated_cols == 0
                && let Some((cols, rows)) = viewport_size
            {
                buf.grid.resize(cols as usize, rows as usize);
            }

            let start_offset = chunk.next_offset.saturating_sub(chunk.data.len() as u64);

            if is_live_push {
                match classify_live_chunk(buf.next_offset, chunk) {
                    LiveChunkAction::Apply => {}
                    LiveChunkAction::Ignore => continue,
                    LiveChunkAction::CatchUp => {
                        // Never feed bytes that do not continue our stream into VT state; read
                        // authoritatively from `buf.next_offset` instead (missing bytes, or a
                        // fresh snapshot when the runner was replaced).
                        self.catchup
                            .note_reported_end(&chunk.pane_id, chunk.next_offset);
                        self.dirty_output_panes.insert(chunk.pane_id.clone());
                        gap_panes.push(chunk.pane_id.clone());
                        continue;
                    }
                    LiveChunkAction::RestartFromZero => {
                        // The stream restarted behind our end with no bytes to rebuild from:
                        // keep the cached screen until the authoritative read from 0 replaces it.
                        self.catchup.restart_from_zero(&chunk.pane_id);
                        self.dirty_output_panes.insert(chunk.pane_id.clone());
                        gap_panes.push(chunk.pane_id.clone());
                        continue;
                    }
                }
            }

            if chunk.next_offset < buf.next_offset {
                // An authoritative catch-up behind us, or a replacement runner's live stream
                // restarting at byte 0 (which also voids catch-up state of the old stream).
                let (cols, rows) = viewport_size.unwrap_or((120, 32));
                buf.reset_for_runner_restart(cols as usize, rows as usize);
                if is_live_push {
                    self.catchup.reset(&chunk.pane_id);
                } else {
                    self.catchup
                        .stream_rebuilt(&chunk.pane_id, chunk.next_offset);
                }
            }

            // A catch-up reply is authoritative, yet one whose snapshot predates a newer
            // announcement keeps the pane dirty. A live frame settles a dirty pane (a failed
            // read's retry, owed bytes, an owed re-search below) only once its bytes advance the
            // screen through every end the runner reported; metadata, exit or a short prefix
            // keeps it dirty.
            let settled = if is_live_push {
                self.catchup
                    .caught_up_live(&chunk.pane_id, buf.next_offset, chunk.next_offset)
            } else {
                self.catchup
                    .reply_reaches_reported_end(&chunk.pane_id, chunk.next_offset)
            };
            if settled {
                self.dirty_output_panes.remove(&chunk.pane_id);
            }
            if chunk.next_offset > buf.next_offset {
                let is_initial_replay = buf.next_offset == 0;
                let slice: &[u8] = if is_live_push && start_offset < buf.next_offset {
                    let overlap = (buf.next_offset - start_offset) as usize;
                    chunk.data.get(overlap..).unwrap_or(&[])
                } else {
                    &chunk.data
                };
                if !slice.is_empty() {
                    let generated = buf.feed_output(slice);
                    buf.scrollbar.sync_alt_screen(buf.grid.is_alt_screen());
                    if !is_initial_replay {
                        for bytes in generated {
                            all_answerbacks.push((chunk.pane_id.clone(), bytes));
                        }
                    }
                }
                buf.next_offset = chunk.next_offset;
                if buf.virtual_display_offset > 0 {
                    scrolled_back_panes.push(chunk.pane_id.clone());
                }
                if buf.grid.is_sync_updating() {
                    sync_panes.push(chunk.pane_id.clone());
                }
            }
            if (chunk.total_history_lines.is_some()
                || chunk.history_oldest_seq.is_some()
                || chunk.history_generation.is_some())
                && buf.apply_history_metadata(
                    chunk.total_history_lines,
                    chunk.history_oldest_seq,
                    chunk.history_generation,
                )
                && buf.virtual_display_offset > 0
            {
                // A reflow or clear at the same byte offset still replaces the paged rows.
                scrolled_back_panes.push(chunk.pane_id.clone());
            }
            buf.exited = chunk.exited;
            if chunk.exited {
                buf.grid.set_exited(true);
            }
        }

        // One catch-up request per pane, however many of the batch's frames asked for it.
        let mut seen = std::collections::HashSet::new();
        gap_panes.retain(|pid| seen.insert(pid.clone()));
        for pid in gap_panes {
            self.request_pane_catchup(pid, cx);
        }
        // Output may push visible local rows past the local/page seam; re-read any that the
        // seam retention did not keep instead of leaving placeholders until the next scroll.
        scrolled_back_panes.sort();
        scrolled_back_panes.dedup();
        for pid in scrolled_back_panes {
            self.maybe_prefetch_terminal_history(&pid, cx);
        }
        for pid in sync_panes {
            self.schedule_sync_update_flush(pid, cx);
        }
        self.merge_caught_up_search_hits(cx);
        all_answerbacks
    }

    /// Fold held-back runner search hits into the current search once output covers them. The
    /// hold is bound to one search: a closed search, another pane, another query, or another
    /// generation drops it.
    fn merge_caught_up_search_hits(&mut self, cx: &mut Context<Self>) {
        let Some(ahead) = self.term_search_ahead.as_ref() else {
            return;
        };
        let current = self.terminal_search_pane() == Some(ahead.pane_id.as_str())
            && self.term_search_input.read(cx).value().as_str() == ahead.query;
        let Some(buf) = self
            .terminal_buffers
            .get(&ahead.pane_id)
            .filter(|_| current)
        else {
            self.term_search_ahead = None;
            self.term_search_refresh_owed = false;
            return;
        };
        let regenerated = ahead.generation != buf.history_generation;
        let catching_up = self.catchup.catching_up(&ahead.pane_id);
        let Some(ahead) = self.term_search_ahead.as_mut() else {
            return;
        };
        if ahead.merge_caught_up(
            buf,
            &mut self.term_search_matches,
            &mut self.term_search_active_idx,
        ) {
            cx.notify();
        }
        // Old-generation matches were dropped: search the new history for the same query.
        if crate::search_refresh_due(&mut self.term_search_refresh_owed, regenerated, catching_up) {
            self.refresh_terminal_search(cx);
        }
    }

    /// One-shot safety timer for DEC Mode 2026 synchronized output (flushes stale `sync_buf`
    /// if a TUI omits the closing `\x1b[?2026l`, with zero idle polling).
    pub(crate) fn schedule_sync_update_flush(&mut self, pane_id: String, cx: &mut Context<Self>) {
        if !self.sync_flush_timers.insert(pane_id.clone()) {
            return;
        }
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(260))
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.sync_flush_timers.remove(&pane_id);
                if let Some(buf) = this.terminal_buffers.get_mut(&pane_id) {
                    if buf.flush_stale_sync_update() {
                        cx.notify();
                    } else if buf.grid.is_sync_updating() {
                        this.schedule_sync_update_flush(pane_id, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// One-shot expiry timer for Mosh-style speculative local echo on remote panes (e.g. when
    /// typing at a password prompt with `ECHO` disabled, with zero idle polling).
    pub(crate) fn schedule_prediction_expiry(&mut self, pane_id: String, cx: &mut Context<Self>) {
        if !self.predict_expire_timers.insert(pane_id.clone()) {
            return;
        }
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(620))
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.predict_expire_timers.remove(&pane_id);
                if let Some(buf) = this.terminal_buffers.get_mut(&pane_id)
                    && buf.grid.expire_stale_predictions()
                {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Keep the daemon L1 subscription's `visible_panes` in sync with the active view/tab
    /// and perform a single one-shot catch-up read when a newly visible pane needs replay.
    pub(crate) fn sync_visible_panes_if_changed(&mut self, cx: &mut Context<Self>) {
        let mut desired: Vec<String> = Vec::new();
        if self.last_viewport_size.is_some() {
            let primary_sid = if self.active_view == ActiveView::SelfImproveDebug
                && self.self_improve_tab == SelfImproveSubTab::SelfImprove
            {
                self.active_self_evolve_pane().map(|s| s.id.clone())
            } else if self.active_view == ActiveView::Sessions {
                if let Some(sid) = self.selected_pane_id.clone() {
                    if self.zoomed_pane_id.as_deref() == Some(sid.as_str()) {
                        desired.push(sid);
                    } else {
                        let tab_panes = self.tab_live_pane_ids(&sid);
                        if tab_panes.is_empty() {
                            desired.push(sid);
                        } else {
                            for pid in tab_panes {
                                self.terminal_buffers
                                    .entry(pid.clone())
                                    .or_insert_with(PaneTerminalBuffer::new);
                                desired.push(pid);
                            }
                        }
                    }
                }
                None
            } else {
                None
            };
            if let Some(sid) = primary_sid {
                desired.push(sid);
            }
        }
        if desired == self.last_synced_visible_panes {
            return;
        }
        self.last_synced_visible_panes = desired.clone();
        let _ = self.sub_vis_tx.send(desired.clone());
        for sid in desired {
            let needs_catchup = self.dirty_output_panes.contains(&sid)
                || self
                    .terminal_buffers
                    .get(&sid)
                    .map(|b| b.next_offset == 0)
                    .unwrap_or(true);
            if needs_catchup {
                self.request_pane_catchup(sid, cx);
            }
        }
    }

    pub(crate) fn request_pane_catchup(&mut self, pane_id: String, cx: &mut Context<Self>) {
        let Some(ticket) = self.catchup.begin(&pane_id) else {
            return;
        };
        let offset = ticket.read_offset(
            self.terminal_buffers
                .get(&pane_id)
                .map(|b| b.next_offset)
                .unwrap_or(0),
        );
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let pid_bg = pane_id.clone();
        cx.spawn(async move |weak, cx| {
            let chunk_res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move { client.read_terminal(pid_bg, offset).await })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                let rerun = match this.catchup.finish(&ticket, chunk_res.is_ok()) {
                    // Issued for a buffer that was since reset or closed.
                    CatchupReply::Stale => return,
                    CatchupReply::Failed { retry } => {
                        this.dirty_output_panes.insert(pane_id.clone());
                        if let Some((delay, timer)) = retry {
                            this.schedule_catchup_retry(delay, timer, cx);
                        }
                        false
                    }
                    CatchupReply::Apply { rerun } => {
                        if ticket.replaces_buffer() {
                            // The authoritative read from 0 replaces whatever the cached screen
                            // showed, even when the new stream's end is at or past the old one.
                            let (cols, rows) = this.last_viewport_size.unwrap_or((120, 32));
                            if let Some(buf) = this.terminal_buffers.get_mut(&pane_id) {
                                buf.reset_for_runner_restart(cols as usize, rows as usize);
                            }
                            if let Ok(chunk) = &chunk_res {
                                this.catchup.stream_rebuilt(&pane_id, chunk.next_offset);
                            }
                            this.dirty_output_panes.remove(&pane_id);
                            cx.notify();
                        }
                        // Settling does not depend on painting: a reply with nothing new that
                        // reaches every reported end clears the pane, or each show reads again.
                        if !rerun
                            && let Ok(chunk) = &chunk_res
                            && this
                                .catchup
                                .reply_reaches_reported_end(&pane_id, chunk.next_offset)
                        {
                            this.dirty_output_panes.remove(&pane_id);
                        }
                        if let Ok(chunk) = chunk_res
                            && (!chunk.data.is_empty()
                                || chunk.exited
                                || chunk.next_offset != offset
                                || this
                                    .terminal_buffers
                                    .get(&pane_id)
                                    .is_none_or(|b| b.history_metadata_differs(&chunk)))
                        {
                            let answerbacks = this.apply_terminal_chunks(&[chunk], false, cx);
                            for (sid, bytes) in answerbacks {
                                let c = Arc::clone(&this.client);
                                let rt_ans = Arc::clone(&this.runtime);
                                cx.background_executor()
                                    .spawn(async move {
                                        let _ = rt_ans.block_on(async move {
                                            c.write_terminal(sid, bytes).await
                                        });
                                    })
                                    .detach();
                            }
                            cx.notify();
                        }
                        rerun
                    }
                };
                if rerun {
                    if this.last_synced_visible_panes.contains(&pane_id) {
                        this.request_pane_catchup(pane_id, cx);
                    } else {
                        // Hidden: the owed read runs when the pane is shown again.
                        this.dirty_output_panes.insert(pane_id);
                    }
                }
                // A re-search owed to a history clear runs once the catch-up settles, even when
                // its last reply carried nothing new.
                this.merge_caught_up_search_hits(cx);
            });
        })
        .detach();
    }

    /// A failed catch-up read leaves nothing that would re-announce the pane (the daemon's pump
    /// already moved past the announced end), so a still-visible pane retries with bounded
    /// backoff; after that it stays dirty and the next show or announcement reads again. The
    /// timer only fires if no newer read, reset or close superseded it.
    fn schedule_catchup_retry(
        &mut self,
        delay: Duration,
        timer: RetryTicket,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(delay).await;
            let _ = weak.update(cx, |this, cx| {
                if this.catchup.retry_due(&timer)
                    && this.dirty_output_panes.contains(&timer.pane_id)
                    && this.last_synced_visible_panes.contains(&timer.pane_id)
                {
                    this.request_pane_catchup(timer.pane_id, cx);
                }
            });
        })
        .detach();
    }

    /// Drop cached screens whose runner was replaced under the same pane ID: they belong to
    /// another byte stream, and offsets alone cannot tell when the new end equals ours.
    pub(crate) fn reset_replaced_runner_buffers(
        &mut self,
        prev: &[PaneRecord],
        next: &[PaneRecord],
        cx: &mut Context<Self>,
    ) {
        let (cols, rows) = self.last_viewport_size.unwrap_or((120, 32));
        let mut replaced = Vec::new();
        for pane in next {
            let Some(old) = prev.iter().find(|p| p.id == pane.id) else {
                continue;
            };
            if !runner_replaced(old.runner_id.as_deref(), pane.runner_id.as_deref()) {
                continue;
            }
            if let Some(buf) = self.terminal_buffers.get_mut(&pane.id)
                && buf.next_offset > 0
            {
                buf.reset_for_runner_restart(cols as usize, rows as usize);
            }
            // Void reads and retry timers of the old runner even when nothing was cached yet,
            // so an in-flight read of the old stream can neither fill nor block the new one,
            // and read the new stream from its start.
            self.catchup.reset(&pane.id);
            replaced.push(pane.id.clone());
        }
        for pid in replaced {
            if self.last_synced_visible_panes.contains(&pid) {
                self.request_pane_catchup(pid, cx);
            } else {
                self.dirty_output_panes.insert(pid);
            }
        }
    }

    pub(crate) fn select_pane(&mut self, sid: String, cx: &mut Context<Self>) {
        let group_changed = Self::select_pane_in_state(
            &self.snapshot.sessions,
            &mut self.open_terminal_tabs,
            &mut self.terminal_buffers,
            &mut self.selected_pane_id,
            sid.clone(),
            None,
        );
        self.finish_select_pane(sid, group_changed, cx);
    }

    pub(crate) fn select_created_pane(
        &mut self,
        pane: PaneRecord,
        size: Option<(u16, u16)>,
        applied_fresh_snapshot: bool,
        cx: &mut Context<Self>,
    ) {
        let sid = pane.id.clone();
        if let Some(group_changed) = Self::apply_created_pane_in_state(
            &mut self.snapshot.sessions,
            &mut self.open_terminal_tabs,
            &mut self.terminal_buffers,
            &mut self.selected_pane_id,
            pane,
            size,
            applied_fresh_snapshot,
        ) {
            self.finish_select_pane(sid, group_changed, cx);
        }
    }

    fn finish_select_pane(&mut self, sid: String, group_changed: bool, cx: &mut Context<Self>) {
        self.clear_all_scrollbar_hovers(None, true, cx);
        self.reconcile_terminal_search();
        self.mark_pane_read(&sid);
        if group_changed {
            self.current_files_dir.clear();
            self.discard_preview();
            self.workspace_files.clear();
            self.workspace_diffs.clear();
            self.pending_clear_files_filter = true;
            self.clear_todo_transient();
        }
        if self.right_panel_open {
            self.refresh_workspace_inspector(cx);
        }
        cx.notify();
    }

    pub(crate) fn cycle_terminal_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let active_group = self.active_pane_group_id();
        let visible_tabs: Vec<String> = self
            .open_terminal_tabs
            .iter()
            .filter(|tid| {
                let Some(ref gid) = active_group else {
                    return true;
                };
                self.snapshot
                    .sessions
                    .iter()
                    .find(|s| &s.id == *tid)
                    .is_some_and(|s| s.workspace_key() == gid)
            })
            .cloned()
            .collect();
        if visible_tabs.len() <= 1 {
            return;
        }
        let current = self
            .selected_pane_id
            .as_deref()
            .and_then(|sid| visible_tabs.iter().position(|id| id == sid))
            .unwrap_or(0);
        let len = visible_tabs.len() as isize;
        let next = ((current as isize + delta).rem_euclid(len)) as usize;
        if let Some(sid) = visible_tabs.get(next).cloned() {
            self.select_pane(sid, cx);
        }
    }

    pub(crate) fn is_pane_remote(&self, pane_id: &str) -> bool {
        self.snapshot
            .sessions
            .iter()
            .find(|s| s.id == pane_id)
            .is_some_and(|s| s.server_id != "local")
    }

    pub(crate) fn maybe_prefetch_terminal_history(
        &mut self,
        pane_id: &str,
        cx: &mut Context<Self>,
    ) {
        let is_remote = self.is_pane_remote(pane_id);
        let req = self.terminal_buffers.get_mut(pane_id).and_then(|buf| {
            let before_seq = buf.desired_prefetch_before_seq(is_remote)?;
            if buf.history_fetch_in_flight {
                buf.history_pending_before_seq = Some(before_seq);
                return None;
            }
            buf.history_fetch_in_flight = true;
            buf.history_pending_before_seq = None;
            Some((before_seq, buf.history_generation))
        });
        if let Some((before_seq, generation)) = req {
            self.dispatch_terminal_history_fetch(pane_id.to_string(), before_seq, generation, cx);
        }
    }

    pub(crate) fn dispatch_terminal_history_fetch(
        &mut self,
        pane_id: String,
        before_seq: u64,
        expected_generation: u64,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = self.runtime.clone();
        let pid = pane_id.clone();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(client.read_terminal_history(
                        pid,
                        Some(before_seq),
                        crate::HISTORY_PAGE_SIZE,
                        (expected_generation > 0).then_some(expected_generation),
                    ))
                    .map_err(|e| e.to_string())
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                let mut next_req: Option<(u64, u64)> = None;
                if let Some(buf) = this.terminal_buffers.get_mut(&pane_id) {
                    buf.history_fetch_in_flight = false;
                    match result {
                        Ok((lines, _total, _oldest_seq, generation, _has_more)) => {
                            buf.insert_history_page(&lines, generation);
                            // If a newer scroll arrived while in-flight, coalesce and dispatch it now.
                            if let Some(pending_before) = buf.history_pending_before_seq.take() {
                                buf.history_fetch_in_flight = true;
                                next_req = Some((pending_before, buf.history_generation));
                            }
                        }
                        Err(err) => {
                            let lower = err.to_ascii_lowercase();
                            if lower.contains("unsupported")
                                || lower.contains("unexpected response")
                                || lower.contains("unknown variant")
                            {
                                // Older runner or daemon without `scrollback_paging`: silently
                                // degrade to local-buffer-only scrolling with zero retries/errors.
                                buf.history_paging_supported = false;
                                buf.history_pending_before_seq = None;
                                buf.history_pages.clear();
                                let clamped = buf.effective_display_offset();
                                buf.set_virtual_display_offset(clamped);
                            }
                        }
                    }
                    cx.notify();
                }
                if let Some((next_before, next_gen)) = next_req {
                    this.dispatch_terminal_history_fetch(pane_id, next_before, next_gen, cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn schedule_drag_history_fetch(&mut self, pane_id: &str, cx: &mut Context<Self>) {
        let debounce_gen = self.terminal_buffers.get_mut(pane_id).map(|buf| {
            buf.history_drag_debounce_gen = buf.history_drag_debounce_gen.wrapping_add(1);
            buf.history_drag_debounce_gen
        });
        let Some(debounce_gen) = debounce_gen else {
            return;
        };
        let pid = pane_id.to_string();
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(
                    crate::SCROLLBAR_DRAG_FETCH_DEBOUNCE_MS,
                ))
                .await;
            let _ = weak.update(cx, |this, cx| {
                let is_latest = this
                    .terminal_buffers
                    .get(&pid)
                    .is_some_and(|b| b.history_drag_debounce_gen == debounce_gen);
                if is_latest {
                    this.maybe_prefetch_terminal_history(&pid, cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn scroll_terminal(
        &mut self,
        pane_id: &str,
        delta_lines: i32,
        cx: &mut Context<Self>,
    ) {
        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            buf.scroll_virtual_display(delta_lines);
            self.notify_terminal_scrollbar_activity(pane_id, cx);
            self.maybe_prefetch_terminal_history(pane_id, cx);
            cx.notify();
        }
    }

    fn point_in_scrollbar_hit_zone(layout: &TerminalLayout, pos: Point<Pixels>) -> bool {
        if layout.bounds_width <= px(0.0) || layout.bounds_height <= px(0.0) {
            return false;
        }
        let hit_width =
            px(tmate_term::SCROLLBAR_HOVER_ZONE_PX + tmate_term::SCROLLBAR_MARGIN_RIGHT);
        let right = layout.bounds_x + layout.bounds_width;
        let bottom = layout.bounds_y + layout.bounds_height;
        pos.x >= right - hit_width && pos.x <= right && pos.y >= layout.bounds_y && pos.y <= bottom
    }

    pub(crate) fn scroll_terminal_to_bottom(
        &mut self,
        pane_id: &str,
        clear_selection: bool,
        cx: &mut Context<Self>,
    ) {
        let should_notify = if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            if clear_selection {
                buf.selection = None;
            }
            let was_scrolled_or_visible =
                buf.effective_display_offset() > 0 || buf.scrollbar.is_visible();
            buf.set_virtual_display_offset(0);
            was_scrolled_or_visible
        } else {
            false
        };
        if should_notify {
            self.notify_terminal_scrollbar_activity(pane_id, cx);
        }
    }

    pub(crate) fn set_terminal_scrollbar_hovered(
        &mut self,
        pane_id: &str,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        if hovered {
            self.clear_all_scrollbar_hovers(Some(pane_id), false, cx);
        }
        let now = std::time::Instant::now();
        let reduced = tmate_term::prefers_reduced_motion();
        let mut spawn_gen: Option<u64> = None;
        let mut changed = false;
        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            let (hover_changed, needs_timer) =
                buf.scrollbar
                    .set_hovered(hovered, buf.grid.is_alt_screen(), now, reduced);
            changed = hover_changed;
            if needs_timer {
                spawn_gen = Some(buf.scrollbar.anim_generation);
            }
        }
        if changed {
            cx.notify();
        }
        if let Some(gen_id) = spawn_gen {
            self.spawn_terminal_scrollbar_driver(pane_id.to_string(), gen_id, cx);
        }
    }

    pub(crate) fn clear_all_scrollbar_hovers(
        &mut self,
        except_pane: Option<&str>,
        cancel_drag: bool,
        cx: &mut Context<Self>,
    ) {
        let now = std::time::Instant::now();
        let reduced = tmate_term::prefers_reduced_motion();
        let mut timers: Vec<(String, u64)> = Vec::new();
        let mut any_changed = false;
        for (pid, buf) in &mut self.terminal_buffers {
            if except_pane.is_some_and(|ex| ex == pid.as_str()) {
                continue;
            }
            if cancel_drag && buf.scrollbar.dragging {
                buf.scrollbar.hovered = false;
                let needs_timer = buf.scrollbar.end_drag(buf.grid.is_alt_screen(), now);
                any_changed = true;
                if needs_timer {
                    timers.push((pid.clone(), buf.scrollbar.anim_generation));
                }
                continue;
            }
            if buf.scrollbar.dragging || !buf.scrollbar.hovered {
                continue;
            }
            let (changed, needs_timer) =
                buf.scrollbar
                    .set_hovered(false, buf.grid.is_alt_screen(), now, reduced);
            if changed {
                any_changed = true;
            }
            if needs_timer {
                timers.push((pid.clone(), buf.scrollbar.anim_generation));
            }
        }
        if any_changed {
            cx.notify();
        }
        for (pid, gen_id) in timers {
            self.spawn_terminal_scrollbar_driver(pid, gen_id, cx);
        }
    }

    pub(crate) fn notify_terminal_scrollbar_activity(
        &mut self,
        pane_id: &str,
        cx: &mut Context<Self>,
    ) {
        let now = std::time::Instant::now();
        let reduced = tmate_term::prefers_reduced_motion();
        let spawn_gen = self.terminal_buffers.get_mut(pane_id).and_then(|buf| {
            let needs_timer =
                buf.scrollbar
                    .on_scroll_activity(buf.grid.is_alt_screen(), now, reduced);
            needs_timer.then_some(buf.scrollbar.anim_generation)
        });
        if let Some(gen_id) = spawn_gen {
            self.spawn_terminal_scrollbar_driver(pane_id.to_string(), gen_id, cx);
        }
    }

    pub(crate) fn spawn_terminal_scrollbar_driver(
        &mut self,
        pane_id: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let reduced = tmate_term::prefers_reduced_motion();
        cx.spawn(async move |weak, cx| {
            loop {
                let next_wake = weak
                    .update(cx, |this, cx| {
                        let buf = this.terminal_buffers.get_mut(&pane_id)?;
                        if buf.scrollbar.anim_generation != generation {
                            return None;
                        }
                        let tick = buf.scrollbar.tick(
                            buf.grid.is_alt_screen(),
                            std::time::Instant::now(),
                            reduced,
                        );
                        if tick.changed {
                            cx.notify();
                        }
                        tick.next_wake
                    })
                    .ok()
                    .flatten();

                match next_wake {
                    Some(delay) => cx.background_executor().timer(delay).await,
                    None => break,
                }
            }
        })
        .detach();
    }

    pub(crate) fn handle_scrollbar_mouse_down(
        &mut self,
        pane_id: &str,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.term_focus_handle, cx);
        self.terminal_pane_context_menu = None;
        cx.stop_propagation();

        let now = std::time::Instant::now();
        let reduced = tmate_term::prefers_reduced_motion();
        let mut spawn_gen: Option<u64> = None;
        let mut did_page = false;

        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            let Some(metrics) = buf.scrollbar_metrics() else {
                return;
            };
            let layout = buf.layout.get();
            let click_y =
                f32::from(ev.position.y - layout.bounds_y) - tmate_term::SCROLLBAR_MARGIN_Y;
            let page_step = buf.grid.rows().saturating_sub(1).max(1) as i32;
            match metrics.track_click_action(click_y) {
                tmate_term::TrackClickAction::HitThumb { grab_offset } => {
                    if buf.scrollbar.start_drag(grab_offset, now, reduced) {
                        spawn_gen = Some(buf.scrollbar.anim_generation);
                    }
                }
                tmate_term::TrackClickAction::PageUp => {
                    buf.scroll_virtual_display(page_step);
                    did_page = true;
                    if buf
                        .scrollbar
                        .on_scroll_activity(buf.grid.is_alt_screen(), now, reduced)
                    {
                        spawn_gen = Some(buf.scrollbar.anim_generation);
                    }
                }
                tmate_term::TrackClickAction::PageDown => {
                    buf.scroll_virtual_display(-page_step);
                    did_page = true;
                    if buf
                        .scrollbar
                        .on_scroll_activity(buf.grid.is_alt_screen(), now, reduced)
                    {
                        spawn_gen = Some(buf.scrollbar.anim_generation);
                    }
                }
            }
            cx.notify();
        }
        if did_page {
            self.maybe_prefetch_terminal_history(pane_id, cx);
        }
        if let Some(gen_id) = spawn_gen {
            self.spawn_terminal_scrollbar_driver(pane_id.to_string(), gen_id, cx);
        }
    }

    pub(crate) fn handle_scrollbar_mouse_move(
        &mut self,
        pane_id: &str,
        ev: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        let now = std::time::Instant::now();
        let reduced = tmate_term::prefers_reduced_motion();
        let mut spawn_gen: Option<u64> = None;
        let mut changed = false;
        let mut dragged_offset = false;
        let mut entered_hover = false;

        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            let layout = buf.layout.get();
            let in_hit_zone = Self::point_in_scrollbar_hit_zone(&layout, ev.position);
            if buf.scrollbar.dragging {
                if ev.pressed_button != Some(MouseButton::Left) {
                    buf.scrollbar.hovered = in_hit_zone;
                    if buf.scrollbar.end_drag(buf.grid.is_alt_screen(), now) {
                        spawn_gen = Some(buf.scrollbar.anim_generation);
                    }
                    changed = true;
                } else if let Some(metrics) = buf.scrollbar_metrics() {
                    let track_y = f32::from(ev.position.y - layout.bounds_y)
                        - tmate_term::SCROLLBAR_MARGIN_Y
                        - buf.scrollbar.drag_grab_offset;
                    let target_offset = metrics.offset_for_thumb_top(track_y);
                    if target_offset != buf.effective_display_offset() {
                        buf.set_virtual_display_offset(target_offset);
                        changed = true;
                        dragged_offset = true;
                    }
                }
            } else {
                let (hover_changed, needs_timer) =
                    buf.scrollbar
                        .set_hovered(in_hit_zone, buf.grid.is_alt_screen(), now, reduced);
                if hover_changed {
                    changed = true;
                    if in_hit_zone {
                        entered_hover = true;
                    }
                }
                if needs_timer {
                    spawn_gen = Some(buf.scrollbar.anim_generation);
                }
            }
        }
        if entered_hover {
            self.clear_all_scrollbar_hovers(Some(pane_id), false, cx);
        }
        if dragged_offset {
            self.schedule_drag_history_fetch(pane_id, cx);
        }
        if changed {
            cx.notify();
        }
        if let Some(gen_id) = spawn_gen {
            self.spawn_terminal_scrollbar_driver(pane_id.to_string(), gen_id, cx);
        }
    }

    pub(crate) fn handle_scrollbar_mouse_up(
        &mut self,
        pane_id: &str,
        ev: &MouseUpEvent,
        cx: &mut Context<Self>,
    ) {
        if ev.button != MouseButton::Left {
            return;
        }
        let now = std::time::Instant::now();
        let mut ended_drag = false;
        let spawn_gen = self.terminal_buffers.get_mut(pane_id).and_then(|buf| {
            if buf.scrollbar.dragging {
                ended_drag = true;
                let layout = buf.layout.get();
                buf.scrollbar.hovered = Self::point_in_scrollbar_hit_zone(&layout, ev.position);
                let needs_timer = buf.scrollbar.end_drag(buf.grid.is_alt_screen(), now);
                cx.notify();
                needs_timer.then_some(buf.scrollbar.anim_generation)
            } else {
                None
            }
        });
        if ended_drag {
            self.maybe_prefetch_terminal_history(pane_id, cx);
        }
        if let Some(gen_id) = spawn_gen {
            self.spawn_terminal_scrollbar_driver(pane_id.to_string(), gen_id, cx);
        }
    }

    pub(crate) fn paste_clipboard_to_terminal(&mut self, pane_id: &str, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(text) = item.text() else {
            return;
        };
        self.paste_text_to_terminal(pane_id, &text, cx);
    }

    pub(crate) fn paste_text_to_terminal(
        &mut self,
        pane_id: &str,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return;
        }
        let bracketed = self
            .terminal_buffers
            .get(pane_id)
            .map(|b| b.grid.bracketed_paste())
            .unwrap_or(false);
        let bytes = encode_terminal_paste(text, bracketed);
        self.send_terminal_bytes(pane_id, bytes, cx);
    }

    pub(crate) fn handle_terminal_external_paths_drop(
        &mut self,
        pane_id: &str,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_is_windows = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == pane_id)
            .and_then(|sess| {
                self.snapshot
                    .servers
                    .iter()
                    .find(|srv| srv.id == sess.server_id)
                    .map(|srv| srv.capabilities.os.eq_ignore_ascii_case("windows"))
            })
            .unwrap_or(cfg!(windows));
        let formatted = format_dropped_paths_for_shell(paths.paths(), target_is_windows);
        if formatted.is_empty() {
            return;
        }
        self.scroll_terminal_to_bottom(pane_id, true, cx);
        self.paste_text_to_terminal(pane_id, &formatted, cx);
        window.focus(&self.term_focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn cycle_active_workspace_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(active) = self.active_pane().cloned() else {
            return;
        };
        let ws_key = active.workspace_key().to_string();
        let ws_tabs: Vec<String> = self
            .open_terminal_tabs
            .iter()
            .filter(|sid| {
                self.snapshot
                    .sessions
                    .iter()
                    .find(|s| &s.id == *sid)
                    .is_some_and(|s| s.workspace_key() == ws_key)
            })
            .cloned()
            .collect();
        if ws_tabs.len() < 2 {
            return;
        }
        let cur_idx = ws_tabs
            .iter()
            .position(|sid| sid == &active.id)
            .unwrap_or(0);
        let next_idx = (cur_idx as isize + delta).rem_euclid(ws_tabs.len() as isize) as usize;
        self.select_pane(ws_tabs[next_idx].clone(), cx);
    }

    pub(crate) fn set_terminal_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let clamped = size.clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);
        if (self.terminal_font_size - clamped).abs() < f32::EPSILON {
            return;
        }
        self.terminal_font_size = clamped;
        self.persist_ui_prefs();
        cx.notify();
    }

    pub(crate) fn set_terminal_scrollback_lines(&mut self, lines: u32, cx: &mut Context<Self>) {
        let clamped = tmate_protocol::clamp_scrollback_lines(lines);
        if self.terminal_scrollback_lines == clamped {
            return;
        }
        self.terminal_scrollback_lines = clamped;
        let client = self.client.clone();
        let rt = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(client.set_terminal_scrollback_lines(clamped)) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Ok(status) = res {
                    let applied = status
                        .terminal_scrollback_lines
                        .map(tmate_protocol::clamp_scrollback_lines)
                        .unwrap_or(clamped);
                    this.terminal_scrollback_lines = applied;
                    this.snapshot.status = Some(status);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn copy_terminal_selection(
        &mut self,
        pane_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(buf) = self.terminal_buffers.get(pane_id) else {
            return false;
        };
        let Some(sel) = buf.selection else {
            return false;
        };
        let text = buf.grid.extract_text(sel);
        if text.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    pub(crate) fn active_terminal_pane_id(&self) -> Option<String> {
        Self::terminal_view_pane(
            self.active_view,
            self.self_improve_tab,
            self.selected_pane_id.as_deref(),
            self.self_evolve_pane_id.as_deref(),
        )
        .map(str::to_string)
    }

    /// Pure rule: only a visible terminal view (Workspaces, or the Self-Improve sub-tab) has an
    /// active terminal pane. Team Chat, Settings, Debug, etc. have none, so a search bound to a
    /// now-hidden pane goes stale: replies are dropped and `Esc` is left to the current page.
    pub(crate) fn terminal_view_pane<'a>(
        view: ActiveView,
        self_improve_tab: crate::SelfImproveSubTab,
        selected: Option<&'a str>,
        self_evolve: Option<&'a str>,
    ) -> Option<&'a str> {
        match view {
            ActiveView::Sessions => selected,
            ActiveView::SelfImproveDebug
                if self_improve_tab == crate::SelfImproveSubTab::SelfImprove =>
            {
                self_evolve
            }
            _ => None,
        }
    }

    /// Pure rule for which pane shows the terminal search bar: the bound pane, and only while it
    /// is still the active terminal pane. At most one pane in a split Tab can ever match.
    pub(crate) fn terminal_search_target<'a>(
        bound: Option<&'a str>,
        active: Option<&str>,
    ) -> Option<&'a str> {
        bound.filter(|b| active == Some(*b))
    }

    pub(crate) fn terminal_search_pane(&self) -> Option<&str> {
        Self::terminal_search_target(
            self.term_search_pane_id.as_deref(),
            self.active_terminal_pane_id().as_deref(),
        )
    }

    /// Pure rule: a search binding is stale once its pane stops being the active terminal pane
    /// (selection moved, view switched) or the pane's terminal buffer is gone (closed/completed).
    pub(crate) fn terminal_search_binding_stale(
        bound: Option<&str>,
        active: Option<&str>,
        bound_alive: bool,
    ) -> bool {
        bound.is_some() && (Self::terminal_search_target(bound, active).is_none() || !bound_alive)
    }

    /// Single exit point for every selection change / pane removal path: drops the search binding
    /// and matches when they no longer belong to the active pane. Cheap and I/O-free, so `render`
    /// also runs it as a backstop for entry points that only flip `active_view`.
    pub(crate) fn reconcile_terminal_search(&mut self) {
        let bound = self.term_search_pane_id.as_deref();
        let alive = bound.is_some_and(|sid| self.terminal_buffers.contains_key(sid));
        if Self::terminal_search_binding_stale(
            bound,
            self.active_terminal_pane_id().as_deref(),
            alive,
        ) {
            self.reset_terminal_search();
        }
    }

    /// Pure guard for async search replies: apply only if the reply belongs to the current search
    /// session (`term_search_gen`), the still-bound pane, and the query still in the input.
    pub(crate) fn terminal_search_reply_current(
        reply: (u64, &str, &str),
        current: (u64, Option<&str>, &str),
    ) -> bool {
        let (reply_gen, sid, query) = reply;
        let (cur_gen, cur_sid, cur_query) = current;
        reply_gen == cur_gen && cur_sid == Some(sid) && query == cur_query
    }

    pub(crate) fn open_terminal_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sid) = self.active_terminal_pane_id() else {
            return;
        };
        if self.term_search_pane_id.as_deref() != Some(sid.as_str()) {
            self.reset_terminal_search();
        }
        self.term_search_pane_id = Some(sid);
        self.term_search_input
            .update(cx, |state, cx| state.focus(window, cx));
        self.refresh_terminal_search(cx);
        cx.notify();
    }

    pub(crate) fn close_terminal_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_terminal_search();
        window.focus(&self.term_focus_handle, cx);
        cx.notify();
    }

    /// Drop the search binding and its matches (focus is left untouched).
    pub(crate) fn reset_terminal_search(&mut self) {
        self.term_search_gen = self.term_search_gen.wrapping_add(1);
        self.term_search_pane_id = None;
        self.term_search_matches.clear();
        self.term_search_ahead = None;
        self.term_search_refresh_owed = false;
        self.term_search_active_idx = 0;
    }

    pub(crate) fn refresh_terminal_search(&mut self, cx: &mut Context<Self>) {
        let query = self.term_search_input.read(cx).value().to_string();
        // Every request starts a new search generation, so only the newest reply may land.
        self.term_search_gen = self.term_search_gen.wrapping_add(1);
        let search_gen = self.term_search_gen;
        self.term_search_ahead = None;
        self.term_search_refresh_owed = false;
        let Some(sid) = self.terminal_search_pane().map(str::to_string) else {
            self.term_search_matches.clear();
            self.term_search_active_idx = 0;
            cx.notify();
            return;
        };
        let Some(buf) = self.terminal_buffers.get_mut(&sid) else {
            self.term_search_matches.clear();
            self.term_search_active_idx = 0;
            cx.notify();
            return;
        };
        self.term_search_matches = buf.grid.search_text(&query);
        self.term_search_ahead = (!query.is_empty()).then(|| crate::AheadSearchHits {
            pane_id: sid.clone(),
            query: query.clone(),
            generation: buf.history_generation,
            base_end_seq: buf.stream_history_end_seq(),
            hits: Vec::new(),
        });
        if self.term_search_matches.is_empty() {
            self.term_search_active_idx = 0;
        } else {
            // Default to the newest (bottom-most) match, matching Ghostty/Alacritty UX.
            self.term_search_active_idx = self.term_search_matches.len() - 1;
            let target_line = self.term_search_matches[self.term_search_active_idx].line;
            buf.scroll_virtual_to_line(target_line);
        }
        let should_search_runner = !query.is_empty()
            && buf.history_paging_supported
            && !buf.grid.is_alt_screen()
            && buf.runner_total_history_lines > buf.grid.history_size() as u64;
        if should_search_runner {
            let client = self.client.clone();
            let rt = self.runtime.clone();
            let pane_id = sid.clone();
            let q = query.clone();
            cx.spawn(async move |weak, cx| {
                let res = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(client.search_terminal_history(pane_id, q, false, None))
                            .map_err(|e| e.to_string())
                    })
                    .await;

                let _ = weak.update(cx, |this, cx| {
                    if !Self::terminal_search_reply_current(
                        (search_gen, sid.as_str(), query.as_str()),
                        (
                            this.term_search_gen,
                            this.terminal_search_pane(),
                            this.term_search_input.read(cx).value().as_str(),
                        ),
                    ) {
                        return;
                    }
                    match res {
                        Ok((matches, _total, _oldest_seq, generation, _truncated)) => {
                            let Some(buf) = this.terminal_buffers.get_mut(&sid) else {
                                return;
                            };
                            // A search reply is a snapshot of another instant: never let it
                            // rewrite the output-stream base; map its seqs onto that base.
                            if generation != buf.history_generation {
                                return;
                            }
                            // Hits ahead of the received output are held until it catches up.
                            let end_seq = buf.stream_history_end_seq();
                            let mut ahead = Vec::new();
                            let mut combined: Vec<SearchMatch> = Vec::new();
                            for m in matches {
                                let (start_col, end_col) =
                                    (m.col_start as usize, m.col_end as usize);
                                if let Some(line) = buf.runner_search_hit_line(m.seq) {
                                    combined.push(SearchMatch {
                                        line,
                                        start_col,
                                        end_col,
                                    });
                                } else if m.seq >= end_seq {
                                    ahead.push((m.seq, start_col, end_col));
                                }
                            }
                            this.term_search_ahead = Some(crate::AheadSearchHits {
                                pane_id: sid.clone(),
                                query: query.clone(),
                                generation,
                                base_end_seq: end_seq,
                                hits: ahead,
                            });
                            // Append live viewport (`line >= 0`) matches from local grid.
                            for local_m in buf.grid.search_text(&query) {
                                if local_m.line >= 0 {
                                    combined.push(local_m);
                                }
                            }
                            this.term_search_matches = combined;
                            if this.term_search_matches.is_empty() {
                                this.term_search_active_idx = 0;
                            } else {
                                this.term_search_active_idx = this.term_search_matches.len() - 1;
                                let target_line =
                                    this.term_search_matches[this.term_search_active_idx].line;
                                buf.scroll_virtual_to_line(target_line);
                                this.maybe_prefetch_terminal_history(&sid, cx);
                            }
                            cx.notify();
                        }
                        Err(err) => {
                            let lower = err.to_ascii_lowercase();
                            if (lower.contains("unsupported")
                                || lower.contains("unexpected response")
                                || lower.contains("unknown variant"))
                                && let Some(buf) = this.terminal_buffers.get_mut(&sid)
                            {
                                buf.history_paging_supported = false;
                            }
                        }
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub(crate) fn step_terminal_search(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.term_search_matches.is_empty() {
            return;
        }
        let len = self.term_search_matches.len() as isize;
        let next = ((self.term_search_active_idx as isize + delta).rem_euclid(len)) as usize;
        self.term_search_active_idx = next;
        let target_line = self.term_search_matches[next].line;
        if let Some(sid) = self.terminal_search_pane().map(str::to_string) {
            if let Some(buf) = self.terminal_buffers.get_mut(&sid) {
                buf.scroll_virtual_to_line(target_line);
            }
            self.notify_terminal_scrollbar_activity(&sid, cx);
            self.maybe_prefetch_terminal_history(&sid, cx);
        }
        cx.notify();
    }

    pub(crate) fn handle_terminal_key_down(
        &mut self,
        pane_id: &str,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Keys the IME consumes during composition never reach us as KeyDown. A KeyDown while
        // preedit is shown means the IME passed this key through or the composition ended
        // without a final update (e.g. WM_IME_ENDCOMPOSITION, which GPUI ignores), so the local
        // preedit is stale: drop it and handle the key normally rather than swallowing it.
        if let Some(buf) = self.terminal_buffers.get(pane_id)
            && buf.ime.borrow().is_composing()
        {
            buf.ime.borrow_mut().clear();
            cx.notify();
        }
        let m = &ev.keystroke.modifiers;
        let key = ev.keystroke.key.as_str();

        // Copy: Ctrl+Shift+C (Linux/Win) or Cmd+C (macOS when selection exists).
        if ((m.control && m.shift) || m.platform) && key.eq_ignore_ascii_case("c") {
            if self.copy_terminal_selection(pane_id, cx) {
                cx.stop_propagation();
                window.prevent_default();
                return;
            }
            if m.control && m.shift {
                cx.stop_propagation();
                window.prevent_default();
                return;
            }
        }

        // Paste: Ctrl+Shift+V or Cmd+V.
        if ((m.control && m.shift) || m.platform) && key.eq_ignore_ascii_case("v") {
            let mut jumped_to_bottom = false;
            if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                buf.selection = None;
                if buf.effective_display_offset() > 0 {
                    buf.scroll_virtual_to_bottom();
                    jumped_to_bottom = true;
                }
            }
            if jumped_to_bottom {
                self.notify_terminal_scrollbar_activity(pane_id, cx);
            }
            self.paste_clipboard_to_terminal(pane_id, cx);
            cx.stop_propagation();
            window.prevent_default();
            return;
        }

        // Registered terminal-scoped shortcuts (search, tab new/close, font zoom).
        if let Some(action) = self
            .keymap
            .match_scope(crate::keymap::ActionScope::Terminal, key, m)
        {
            match action {
                crate::keymap::ActionId::SearchFind => {
                    self.open_terminal_search(window, cx);
                }
                crate::keymap::ActionId::TabNew => {
                    self.quick_new_terminal(cx);
                }
                crate::keymap::ActionId::TabClose => {
                    self.close_terminal_tab(pane_id.to_string(), cx);
                }
                crate::keymap::ActionId::FontZoomIn => {
                    self.set_terminal_font_size(self.terminal_font_size + 1.0, cx);
                }
                crate::keymap::ActionId::FontZoomOut => {
                    self.set_terminal_font_size(self.terminal_font_size - 1.0, cx);
                }
                crate::keymap::ActionId::FontZoomReset => {
                    self.set_terminal_font_size(DEFAULT_TERMINAL_FONT_SIZE, cx);
                }
                _ => {}
            }
            cx.stop_propagation();
            window.prevent_default();
            return;
        }

        // Keyboard scrollback navigation: Shift+PageUp / Shift+PageDown / Shift+Home / Shift+End.
        if m.shift && !m.control && !m.alt && !m.platform {
            let scrolled = match key {
                "pageup" => {
                    if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                        let step = buf.grid.rows().saturating_sub(1).max(1) as i32;
                        buf.scroll_virtual_display(step);
                    }
                    true
                }
                "pagedown" => {
                    if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                        let step = buf.grid.rows().saturating_sub(1).max(1) as i32;
                        buf.scroll_virtual_display(-step);
                    }
                    true
                }
                "home" => {
                    if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                        let max_off = buf.effective_total_history_lines();
                        buf.set_virtual_display_offset(max_off);
                    }
                    true
                }
                "end" => {
                    if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                        buf.scroll_virtual_to_bottom();
                    }
                    true
                }
                _ => false,
            };
            if scrolled {
                self.notify_terminal_scrollbar_activity(pane_id, cx);
                self.maybe_prefetch_terminal_history(pane_id, cx);
                cx.notify();
                cx.stop_propagation();
                window.prevent_default();
                return;
            }
        }

        let app_cursor = self
            .terminal_buffers
            .get(pane_id)
            .map(|b| b.grid.app_cursor_keys())
            .unwrap_or(false);
        if let Some(bytes) = tmate_term::encode_keystroke(&ev.keystroke, app_cursor) {
            let mut jumped_to_bottom = false;
            if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                buf.selection = None;
                if buf.effective_display_offset() > 0 {
                    buf.scroll_virtual_to_bottom();
                    jumped_to_bottom = true;
                }
            }
            if jumped_to_bottom {
                self.notify_terminal_scrollbar_activity(pane_id, cx);
            }
            self.send_terminal_bytes(pane_id, bytes, cx);
            cx.stop_propagation();
            window.prevent_default();
        }
    }

    /// Text committed by the platform input handler (IME results and characters the key
    /// handler left unhandled). Written to the PTY as-is, never as a bracketed paste.
    pub(crate) fn handle_terminal_text_input(
        &mut self,
        pane_id: &str,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return;
        }
        let mut jumped_to_bottom = false;
        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            buf.selection = None;
            if buf.effective_display_offset() > 0 {
                buf.scroll_virtual_to_bottom();
                jumped_to_bottom = true;
            }
        }
        if jumped_to_bottom {
            self.notify_terminal_scrollbar_activity(pane_id, cx);
        }
        self.send_terminal_bytes(pane_id, text.as_bytes().to_vec(), cx);
    }

    pub(crate) fn handle_terminal_mouse_down(
        &mut self,
        pane_id: &str,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.term_focus_handle, cx);
        self.terminal_pane_context_menu = None;
        let Some(buf) = self.terminal_buffers.get_mut(pane_id) else {
            return;
        };
        let layout = buf.layout.get();
        let mouse_mode = buf.grid.mouse_mode();
        let cell = layout.point_to_cell(ev.position);

        if mouse_mode.is_active() && !ev.modifiers.shift {
            let Some((row, col)) = cell else {
                return;
            };
            let btn = match ev.button {
                MouseButton::Left => Some(MouseButtonCode::Left),
                MouseButton::Middle => Some(MouseButtonCode::Middle),
                MouseButton::Right => Some(MouseButtonCode::Right),
                _ => None,
            };
            if let Some(btn) = btn
                && let Some(bytes) = encode_mouse_event(
                    btn,
                    col,
                    row,
                    true,
                    false,
                    ev.modifiers.shift,
                    ev.modifiers.alt,
                    ev.modifiers.control,
                    mouse_mode.sgr,
                )
            {
                self.send_terminal_bytes(pane_id, bytes, cx);
            }
            return;
        }

        // Right-click opens the Terminal Pane context menu (works even in pane padding;
        // Shift+Right-click bypasses TUI mouse reporting).
        if ev.button == MouseButton::Right {
            let target_id = pane_id.to_string();
            if self.selected_pane_id.as_deref() != Some(pane_id) {
                self.select_pane(target_id.clone(), cx);
            }
            self.session_context_menu = None;
            self.terminal_pane_context_menu = Some(crate::TerminalPaneContextMenu {
                pane_id: target_id,
                position: ev.position,
            });
            cx.notify();
            cx.stop_propagation();
            return;
        }

        let Some((row, col)) = cell else {
            return;
        };

        // Middle-click paste (classic Unix/X11 terminal ergonomics).
        if ev.button == MouseButton::Middle {
            self.scroll_terminal_to_bottom(pane_id, true, cx);
            self.paste_clipboard_to_terminal(pane_id, cx);
            return;
        }

        if ev.button != MouseButton::Left {
            return;
        }

        // Ctrl+Click (or Cmd+Click on macOS) opens hovered OSC 8 or HTTP(S) hyperlink.
        if (ev.modifiers.control || ev.modifiers.platform)
            && let Some(link) = buf.grid.hyperlink_at(row, col)
        {
            open_external_url(&link.url);
            return;
        }

        let gp = buf.grid.viewport_to_grid_point(row, col);
        match ev.click_count {
            2 => {
                buf.selection = Some(buf.grid.word_bounds_at(gp));
                buf.selecting = false;
                buf.selection_anchor = None;
            }
            n if n >= 3 => {
                buf.selection = Some(buf.grid.line_bounds_at(gp));
                buf.selecting = false;
                buf.selection_anchor = None;
            }
            _ => {
                buf.selection = None;
                buf.selecting = true;
                buf.selection_anchor = Some(gp);
            }
        }
        cx.notify();
    }

    pub(crate) fn handle_terminal_mouse_up(
        &mut self,
        pane_id: &str,
        ev: &MouseUpEvent,
        cx: &mut Context<Self>,
    ) {
        if self
            .terminal_buffers
            .get(pane_id)
            .is_some_and(|b| b.scrollbar.dragging)
        {
            self.handle_scrollbar_mouse_up(pane_id, ev, cx);
            return;
        }
        let Some(buf) = self.terminal_buffers.get_mut(pane_id) else {
            return;
        };
        let layout = buf.layout.get();
        let mouse_mode = buf.grid.mouse_mode();
        if mouse_mode.is_active() && !ev.modifiers.shift {
            if let Some((row, col)) = layout.point_to_cell(ev.position) {
                let btn = match ev.button {
                    MouseButton::Left => Some(MouseButtonCode::Left),
                    MouseButton::Middle => Some(MouseButtonCode::Middle),
                    MouseButton::Right => Some(MouseButtonCode::Right),
                    _ => None,
                };
                if let Some(btn) = btn
                    && let Some(bytes) = encode_mouse_event(
                        btn,
                        col,
                        row,
                        false,
                        false,
                        ev.modifiers.shift,
                        ev.modifiers.alt,
                        ev.modifiers.control,
                        mouse_mode.sgr,
                    )
                {
                    self.send_terminal_bytes(pane_id, bytes, cx);
                }
            }
            return;
        }

        if ev.button == MouseButton::Left && buf.selecting {
            buf.selecting = false;
            buf.selection_anchor = None;
            cx.notify();
        }
    }

    pub(crate) fn handle_terminal_mouse_move(
        &mut self,
        pane_id: &str,
        ev: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        if self
            .terminal_buffers
            .get(pane_id)
            .is_some_and(|b| b.scrollbar.dragging)
        {
            self.handle_scrollbar_mouse_move(pane_id, ev, cx);
            return;
        }

        // Update right-edge hover zone (~12px) for the overlay scrollbar.
        let mut hover_spawn_gen: Option<u64> = None;
        let mut hover_changed = false;
        let mut entered_hover = false;
        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            let layout = buf.layout.get();
            let near_right_edge = Self::point_in_scrollbar_hit_zone(&layout, ev.position);
            let (changed, needs_timer) = buf.scrollbar.set_hovered(
                near_right_edge,
                buf.grid.is_alt_screen(),
                std::time::Instant::now(),
                tmate_term::prefers_reduced_motion(),
            );
            hover_changed = changed;
            if changed && near_right_edge {
                entered_hover = true;
            }
            if needs_timer {
                hover_spawn_gen = Some(buf.scrollbar.anim_generation);
            }
        }
        if entered_hover {
            self.clear_all_scrollbar_hovers(Some(pane_id), false, cx);
        }
        if let Some(gen_id) = hover_spawn_gen {
            self.spawn_terminal_scrollbar_driver(pane_id.to_string(), gen_id, cx);
        }

        let Some(buf) = self.terminal_buffers.get_mut(pane_id) else {
            return;
        };
        let layout = buf.layout.get();
        let Some((row, col)) = layout.point_to_cell(ev.position) else {
            if hover_changed {
                cx.notify();
            }
            return;
        };

        let mouse_mode = buf.grid.mouse_mode();
        if mouse_mode.is_active() && !ev.modifiers.shift {
            if hover_changed {
                cx.notify();
            }
            let pressed_btn = ev.pressed_button.and_then(|b| match b {
                MouseButton::Left => Some(MouseButtonCode::Left),
                MouseButton::Middle => Some(MouseButtonCode::Middle),
                MouseButton::Right => Some(MouseButtonCode::Right),
                _ => None,
            });
            let should_send = mouse_mode.motion || (mouse_mode.drag && pressed_btn.is_some());
            if should_send {
                let btn = pressed_btn.unwrap_or(MouseButtonCode::Left);
                if let Some(bytes) = encode_mouse_event(
                    btn,
                    col,
                    row,
                    true,
                    true,
                    ev.modifiers.shift,
                    ev.modifiers.alt,
                    ev.modifiers.control,
                    mouse_mode.sgr,
                ) {
                    self.send_terminal_bytes(pane_id, bytes, cx);
                }
            }
            return;
        }

        let mut changed = hover_changed;
        if buf.selecting
            && let Some(anchor) = buf.selection_anchor
        {
            let gp = buf.grid.viewport_to_grid_point(row, col);
            let next_sel = Some(SelectionRange::normalized(anchor, gp));
            if buf.selection != next_sel {
                buf.selection = next_sel;
                changed = true;
            }
        }

        let next_link = if ev.modifiers.control || ev.modifiers.platform {
            buf.grid.hyperlink_at(row, col)
        } else {
            None
        };
        if buf.hovered_link != next_link {
            buf.hovered_link = next_link;
            changed = true;
        }

        if changed {
            cx.notify();
        }
    }

    pub(crate) fn handle_terminal_scroll(
        &mut self,
        pane_id: &str,
        ev: &ScrollEvent,
        cx: &mut Context<Self>,
    ) {
        let lines = match ev.delta {
            ScrollDelta::Lines(p) => (p.y * 3.0).round() as i32,
            ScrollDelta::Pixels(p) => (f32::from(p.y) / 16.0).round() as i32,
        };
        if lines == 0 {
            return;
        }
        let mouse_send = self.terminal_buffers.get(pane_id).and_then(|buf| {
            let mm = buf.grid.mouse_mode();
            if mm.is_active() && !ev.modifiers.shift {
                let (row, col) = buf.layout.get().point_to_cell(ev.position)?;
                let btn = if lines > 0 {
                    MouseButtonCode::WheelUp
                } else {
                    MouseButtonCode::WheelDown
                };
                encode_mouse_event(
                    btn,
                    col,
                    row,
                    true,
                    false,
                    ev.modifiers.shift,
                    ev.modifiers.alt,
                    ev.modifiers.control,
                    mm.sgr,
                )
            } else {
                None
            }
        });
        if let Some(bytes) = mouse_send {
            self.send_terminal_bytes(pane_id, bytes, cx);
            return;
        }
        // DECSET 1007: full-screen apps without mouse reporting (e.g. `less`) scroll by lines.
        let alt_scroll = (!ev.modifiers.shift)
            .then(|| {
                self.terminal_buffers
                    .get(pane_id)
                    .and_then(|buf| buf.grid.alternate_scroll_bytes(lines))
            })
            .flatten();
        if let Some(bytes) = alt_scroll {
            self.send_terminal_bytes(pane_id, bytes, cx);
            return;
        }
        self.scroll_terminal(pane_id, lines, cx);
    }

    pub(crate) fn send_text_to_active_pane(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(sid) = self.selected_pane_id.clone() else {
            self.banner_message = Some("No active workspace selected.".into());
            cx.notify();
            return;
        };
        let mut bytes = text.into_bytes();
        bytes.push(b'\n');
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move { client.write_terminal(sid, bytes).await })
                })
                .await;
            if let Err(e) = res {
                let _ = weak.update(cx, |this, cx| {
                    this.banner_message = Some(format!("Send failed: {e}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Send raw, unbuffered bytes straight to a session's PTY — used by the terminal canvas
    /// element's `on_key_down` handler so every keystroke (including control sequences) reaches
    /// the shell immediately, the same way a real terminal emulator works (no forced trailing
    /// newline, no line buffering).
    pub(crate) fn send_terminal_bytes(
        &mut self,
        pane_id: &str,
        bytes: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        if bytes.is_empty() {
            return;
        }
        let is_remote = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == pane_id)
            .is_some_and(|s| !self.is_local_server_id(&s.server_id));

        self.scroll_terminal_to_bottom(pane_id, false, cx);
        let mut scheduled_prediction = false;
        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            // Mosh-style speculative local echo on remote sessions (safe: primary screen only,
            // auto-reconciles on PTY echo and auto-clears on mismatch/password/alt-screen).
            if is_remote {
                buf.grid.predict_local_input(&bytes);
                scheduled_prediction = true;
                cx.notify();
            }
        }
        if scheduled_prediction {
            self.schedule_prediction_expiry(pane_id.to_string(), cx);
        }

        // Route through a per-session ordered FIFO sender that coalesces any back-to-back
        // queued bytes into a single RPC and guarantees strict keystroke ordering.
        if let Some(tx) = self.input_txs.get(pane_id)
            && tx.send(bytes.clone()).is_ok()
        {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let _ = tx.send(bytes);
        self.input_txs.insert(pane_id.to_string(), tx);
        let client = Arc::clone(&self.client);
        let sid = pane_id.to_string();
        self.runtime.spawn(async move {
            while let Some(mut batch) = rx.recv().await {
                // Coalesce any additional keystrokes already queued while the previous RPC was
                // in flight (0ms extra delay for single keystrokes, huge speedup for fast typing).
                while let Ok(more) = rx.try_recv() {
                    batch.extend_from_slice(&more);
                    if batch.len() >= 4096 {
                        break;
                    }
                }
                let _ = client.write_terminal(sid.clone(), batch).await;
            }
        });
    }

    /// Called (cheaply) from every paint of the terminal canvas with the just-measured
    /// viewport size; no-ops unless the negotiated size actually changed, then resizes both the
    /// local VT100 grid and the remote PTY (`ResizeTerminal`) to match.
    pub(crate) fn handle_terminal_resize(
        &mut self,
        pane_id: &str,
        cols: usize,
        rows: usize,
        cx: &mut Context<Self>,
    ) {
        let cols = cols.clamp(1, u16::MAX as usize) as u16;
        let rows = rows.clamp(1, u16::MAX as usize) as u16;
        let first_viewport = self.last_viewport_size.is_none();
        self.last_viewport_size = Some((cols, rows));
        if first_viewport {
            // `render()` skips subscribing visible panes until the viewport is known, and this
            // deferred paint callback triggers no re-render: without this the first terminal
            // stays blank until an unrelated event (e.g. a click) repaints the window.
            self.sync_visible_panes_if_changed(cx);
        }
        let buf = self
            .terminal_buffers
            .entry(pane_id.to_string())
            .or_insert_with(PaneTerminalBuffer::new);
        if buf.negotiated_cols == cols && buf.negotiated_rows == rows {
            return;
        }
        buf.negotiated_cols = cols;
        buf.negotiated_rows = rows;
        buf.grid.resize(cols as usize, rows as usize);
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = pane_id.to_string();
        cx.background_executor()
            .spawn(async move {
                let _ = rt.block_on(async move { client.resize_terminal(sid, cols, rows).await });
            })
            .detach();
    }

    pub(crate) fn send_diff_comment(
        &mut self,
        repo: &str,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let note = self.diff_comment_input.read(cx).value().to_string();
        if note.trim().is_empty() {
            return;
        }
        self.diff_comment_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        let formatted = format!("# Review comment on {repo}/{path}: {}", note.trim());
        self.send_text_to_active_pane(formatted, cx);
        self.banner_message = Some(format!("Sent diff review note on {path}."));
        cx.notify();
    }

    #[allow(dead_code)]
    pub(crate) fn open_new_pane_modal(
        &mut self,
        server_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(sid) = server_id {
            self.ns_server_id = sid;
        } else {
            let active_online = self.active_server_id().filter(|sid| {
                self.snapshot
                    .servers
                    .iter()
                    .any(|s| s.id == *sid && s.status == tmate_domain::ServerStatus::Online)
            });
            if let Some(active_sid) = active_online {
                self.ns_server_id = active_sid;
            } else if self.ns_server_id.is_empty()
                || !self.snapshot.servers.iter().any(|s| {
                    s.id == self.ns_server_id && s.status == tmate_domain::ServerStatus::Online
                })
            {
                self.ns_server_id = self
                    .snapshot
                    .servers
                    .iter()
                    .find(|s| s.status == tmate_domain::ServerStatus::Online)
                    .map(|s| s.id.clone())
                    .unwrap_or_else(|| "local".to_string());
            }
        }
        self.ns_runtime = RuntimeKind::LoginShell;
        self.ns_use_devcontainer = false;
        self.ns_selected_aliases.clear();
        self.ns_advanced_expanded = false;
        let cwd = self.default_cwd_for_server(&self.ns_server_id);
        let focus_cwd = cwd.is_empty();
        self.ns_cwd_input.update(cx, |s, cx| {
            s.set_value(cwd, window, cx);
            if focus_cwd {
                s.focus(window, cx);
            }
        });
        self.active_modal = Some(ActiveModal::NewSession);
        cx.notify();
    }

    pub(crate) fn default_cwd_for_server(&self, server_id: &str) -> String {
        if let Some(srv) = self.snapshot.servers.iter().find(|s| s.id == server_id)
            && let Some(root) = srv.default_workspace_root.as_deref()
        {
            let trimmed = root.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        "~".to_string()
    }

    pub(crate) fn recent_dirs_for_server(&self, server_id: &str) -> Vec<String> {
        let mut dirs: Vec<String> = Vec::new();
        let mut push_unique = |p: String| {
            let trimmed = p.trim().to_string();
            if !trimmed.is_empty() && !dirs.iter().any(|d| d == &trimmed) {
                dirs.push(trimmed);
            }
        };
        if let Some(srv) = self.snapshot.servers.iter().find(|s| s.id == server_id)
            && let Some(root) = &srv.default_workspace_root
        {
            push_unique(root.clone());
        }
        for sess in &self.snapshot.sessions {
            if sess.server_id == server_id && !Self::is_self_evolve_pane(sess) {
                push_unique(sess.working_dir.clone());
            }
        }
        push_unique("~".to_string());
        dirs.truncate(6);
        dirs
    }

    pub(crate) fn browse_local_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let initial_dir = self.ns_cwd_input.read(cx).value().trim().to_string();
        let input = self.ns_cwd_input.clone();

        #[cfg(target_os = "linux")]
        {
            let bg = cx.background_executor().clone();
            cx.spawn_in(window, async move |_weak, cx| {
                let picked: Option<String> = bg
                    .spawn(async move {
                        let start_dir = if initial_dir.is_empty() || initial_dir == "~" {
                            std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
                        } else {
                            initial_dir
                        };
                        let start_with_slash = if start_dir.ends_with('/') {
                            start_dir.clone()
                        } else {
                            format!("{start_dir}/")
                        };
                        if let Ok(out) = std::process::Command::new("zenity")
                            .args([
                                "--file-selection",
                                "--directory",
                                "--title=Select Working Directory",
                                &format!("--filename={start_with_slash}"),
                            ])
                            .output()
                        {
                            if out.status.success() {
                                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                                if !p.is_empty() {
                                    return Some(p);
                                }
                            }
                            return None;
                        }
                        if let Ok(out) = std::process::Command::new("kdialog")
                            .args(["--getexistingdirectory", &start_dir])
                            .output()
                            && out.status.success()
                        {
                            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            if !p.is_empty() {
                                return Some(p);
                            }
                        }
                        None
                    })
                    .await;
                if let Some(path_str) = picked {
                    let _ = cx.update(|window, cx| {
                        input.update(cx, |state, cx| {
                            state.set_value(path_str, window, cx);
                        });
                    });
                }
            })
            .detach();
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = initial_dir;
            let receiver = cx.prompt_for_paths(PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: None,
            });
            cx.spawn_in(window, async move |_weak, cx| {
                if let Ok(Ok(Some(paths))) = receiver.await
                    && let Some(dir) = paths.into_iter().next()
                {
                    let path_str = dir.to_string_lossy().to_string();
                    let _ = cx.update(|window, cx| {
                        input.update(cx, |state, cx| {
                            state.set_value(path_str, window, cx);
                        });
                    });
                }
            })
            .detach();
        }
    }

    pub(crate) fn select_new_pane_server(
        &mut self,
        server_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ns_server_id = server_id.clone();
        self.ns_runtime = RuntimeKind::LoginShell;
        self.ns_use_devcontainer = false;
        self.ns_selected_aliases.clear();
        let cwd = self.default_cwd_for_server(&server_id);
        let focus_cwd = cwd.is_empty();
        self.ns_cwd_input.update(cx, |s, cx| {
            s.set_value(cwd, window, cx);
            if focus_cwd {
                s.focus(window, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn submit_new_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let server_id = self.ns_server_id.clone();
        let cwd = self.ns_cwd_input.read(cx).value().trim().to_string();
        if cwd.is_empty() {
            return;
        }
        let server_online = self
            .snapshot
            .servers
            .iter()
            .any(|s| s.id == server_id && s.status == tmate_domain::ServerStatus::Online);
        if !server_online {
            return;
        }
        let title_raw = self.ns_title_input.read(cx).value().trim().to_string();
        let title = if title_raw.is_empty() {
            None
        } else {
            Some(title_raw)
        };
        let runtime = self.ns_runtime;
        let use_devcontainer = self.ns_use_devcontainer;
        let aliases = self.ns_selected_aliases.clone();

        let viewport_size = self.last_viewport_size;
        let (cols, rows) = match viewport_size {
            Some((c, r)) => (Some(c), Some(r)),
            None => (None, None),
        };
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        self.active_modal = None;
        self.ns_title_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.banner_message = None;
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let sess = client
                            .create_pane_with_options(
                                server_id,
                                if cwd.is_empty() { ".".into() } else { cwd },
                                None,
                                title,
                                runtime,
                                use_devcontainer,
                                aliases,
                                None,
                                Vec::new(),
                                None,
                                None,
                                cols,
                                rows,
                                true,
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((sess, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((sess, maybe_snap)) => {
                        let applied_snap = if let Some(snap) = maybe_snap {
                            this.apply_snapshot(snap, cx);
                            true
                        } else {
                            false
                        };
                        this.select_created_pane(sess, viewport_size, applied_snap, cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Failed to start workspace: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Fast path for the center pane's `+` button: start a new Login Shell terminal on the
    /// same server as the currently active session (or the last-picked new-session server,
    /// falling back to `local`) without going through the full New Session modal.
    /// Create a brand-new logical Session (with its first Login Shell tab in `$HOME`) on `server_id`.
    pub(crate) fn quick_new_terminal(&mut self, cx: &mut Context<Self>) {
        let active_info = self.active_pane().map(|s| {
            let gid = s.workspace_key().to_string();
            let root = self.workspace_root_dir(&gid, s);
            (s.server_id.clone(), gid, root)
        });
        let (server_id, workspace_id, working_dir) = match active_info {
            Some((srv, gid, root)) => (srv, Some(gid), root),
            None => ("local".to_string(), None, "~".to_string()),
        };
        self.spawn_shell_tab(server_id, workspace_id, working_dir, cx);
    }

    pub(crate) fn create_new_pane_on_server(&mut self, server_id: String, cx: &mut Context<Self>) {
        self.spawn_shell_tab(server_id, None, "~".to_string(), cx);
    }

    pub(crate) fn spawn_shell_tab(
        &mut self,
        server_id: String,
        workspace_id: Option<String>,
        working_dir: String,
        cx: &mut Context<Self>,
    ) {
        let viewport_size = self.last_viewport_size;
        let (cols, rows) = match viewport_size {
            Some((c, r)) => (Some(c), Some(r)),
            None => (None, None),
        };
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let new_workspace = workspace_id.is_none();
                        let sess = client
                            .create_pane_with_options(
                                server_id,
                                working_dir,
                                None,
                                None,
                                RuntimeKind::LoginShell,
                                false,
                                Vec::new(),
                                None,
                                Vec::new(),
                                workspace_id,
                                None,
                                cols,
                                rows,
                                new_workspace,
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((sess, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((sess, maybe_snap)) => {
                        this.banner_message = None;
                        let applied_snap = if let Some(snap) = maybe_snap {
                            this.apply_snapshot(snap, cx);
                            true
                        } else {
                            false
                        };
                        this.select_created_pane(sess, viewport_size, applied_snap, cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Failed to start terminal: {e}"));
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
    /// The first terminal measurement arrives from a deferred paint callback that triggers no
    /// re-render, while `render()` only subscribes visible panes once the viewport is known. The
    /// resize handler must therefore sync visible panes itself (before its negotiated-size early
    /// return), or the first pane stays blank until an unrelated repaint such as a click.
    #[test]
    fn first_terminal_measurement_subscribes_visible_panes_without_a_repaint() {
        let src = include_str!("panes.rs");
        let start = src
            .find("pub(crate) fn handle_terminal_resize(")
            .expect("handle_terminal_resize must exist");
        let body = &src[start..];
        let body = &body[..body
            .find("\n    }\n")
            .expect("end of handle_terminal_resize")];
        let sync = body
            .find("self.sync_visible_panes_if_changed(cx);")
            .expect("first measurement must sync visible panes");
        let early_return = body
            .find("if buf.negotiated_cols == cols && buf.negotiated_rows == rows {")
            .expect("negotiated-size early return");
        assert!(
            sync < early_return,
            "sync must not be skipped by the early return"
        );
        assert!(body.contains("let first_viewport = self.last_viewport_size.is_none();"));

        let vis = src
            .find("pub(crate) fn sync_visible_panes_if_changed(")
            .expect("sync_visible_panes_if_changed must exist");
        assert!(
            src[vis..].contains("if self.last_viewport_size.is_some() {"),
            "visible panes stay gated on a known viewport"
        );
    }
}
