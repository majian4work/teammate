use crate::*;

/// Runner-observed facts (live CWD, foreground agent, exit) to merge into the latest stored
/// pane record. Built from a runner probe or L2 output metadata; never carries a full record.
#[derive(Debug, Clone, Default)]
pub(crate) struct RunnerProbeDelta {
    /// Empty means "unknown"; never overwrites a known directory.
    pub working_dir: String,
    /// `None` means the probe did not check the foreground process.
    pub detected_agent: Option<Option<String>>,
    /// `Some(status)` when the runner reports its child exited.
    pub exited_status: Option<PaneStatus>,
    /// Runner endpoint that produced these facts. When set, the delta is dropped unless the
    /// pane is still bound to that runner, so a stale observation from a replaced runner can
    /// neither close the pane nor overwrite the new runner's metadata.
    pub observed_socket: Option<String>,
}

/// Result of [`TmatedEngine::update_local_pane`].
#[derive(Debug, Clone)]
pub(crate) enum PaneUpdate {
    /// The mutation changed the record; carries the exact persisted (normalized) record.
    Updated(PaneRecord),
    /// Nothing changed; carries the latest stored record (nothing written).
    Unchanged(PaneRecord),
    Missing,
    /// Storage read or write failed; nothing may be assumed persisted.
    Failed(String),
}

impl PaneUpdate {
    pub(crate) fn updated(self) -> Option<PaneRecord> {
        match self {
            PaneUpdate::Updated(sess) => Some(sess),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RunnerProbeOutcome {
    pub changed: bool,
    pub cwd_changed: bool,
    pub exited: bool,
}

impl RunnerProbeDelta {
    pub(crate) fn apply(&self, cur: &mut PaneRecord) -> RunnerProbeOutcome {
        let mut out = RunnerProbeOutcome::default();
        if self.observed_socket.is_some() && self.observed_socket != cur.runner_socket {
            return out;
        }
        if !self.working_dir.is_empty() && self.working_dir != cur.working_dir {
            cur.working_dir = self.working_dir.clone();
            out.changed = true;
            out.cwd_changed = true;
        }
        if let Some(detected) = &self.detected_agent
            && *detected != cur.detected_agent
        {
            cur.detected_agent = detected.clone();
            out.changed = true;
        }
        // Only a still-live pane can exit; an explicit close that landed meanwhile wins.
        if let Some(status) = self.exited_status
            && cur.status.is_live()
        {
            cur.status = status;
            cur.active_tool = None;
            cur.detected_agent = None;
            cur.agent_turn_active = false;
            out.changed = true;
            out.exited = true;
        }
        if out.changed {
            cur.clear_stale_agent_turn();
        }
        out
    }
}

/// Whether an exited runner holds nothing past `offset` (probed twice, 100 ms apart). Any
/// failed or unexpected probe is not proof of a settled tail: the exit is withheld and the
/// caller's next read reports it (the L2 pump handles a runner that really vanished).
async fn settle_exit_tail(endpoint: &str, offset: u64) -> bool {
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        match send_runner_request(
            endpoint,
            &RunnerRequest::ReadOutput {
                since_offset: offset,
                wait_ms: None,
            },
        )
        .await
        {
            Ok(RunnerResponse::Output {
                next_offset, data, ..
            }) if !data.is_empty() || next_offset != offset => return false,
            Ok(RunnerResponse::Output { .. }) => {}
            _ => return false,
        }
    }
    true
}

/// Whether a launch gets Teammate's host Login Shell integration (rc wrappers, live `.env`
/// refresh). A containerized Login Shell runs the container engine on the host, so nothing
/// on the host is wrapped or materialized for it.
fn wants_host_shell_integration(
    runtime: tmate_domain::RuntimeKind,
    use_devcontainer: bool,
    extra_args: &[String],
) -> bool {
    runtime == tmate_domain::RuntimeKind::LoginShell
        && extra_args.is_empty()
        && !tmate_agent_adapters::is_containerized_launch(runtime, use_devcontainer)
}

/// Strip transient/machine-local runner diagnostic fields so they are neither replicated over
/// Mesh causal logs nor treated as semantic changes that trigger redundant `pane` events.
fn strip_pane_transient_fields(p: &PaneRecord) -> PaneRecord {
    let mut clean = p.clone();
    clean.runner_socket = None;
    clean.runner_version = None;
    clean.runner_pid = None;
    clean.runner_vt_snapshot = None;
    clean.runner_started_at = None;
    clean.runner_build_mtime = None;
    clean
}

fn pane_replicated_fields_differ(prev: &PaneRecord, next: &PaneRecord) -> bool {
    let mut a = strip_pane_transient_fields(prev);
    let mut b = strip_pane_transient_fields(next);
    a.updated_at = DateTime::<Utc>::UNIX_EPOCH;
    b.updated_at = DateTime::<Utc>::UNIX_EPOCH;
    a.version = 0;
    b.version = 0;
    a != b
}

impl TmatedEngine {
    /// Persist an owner-local pane update and emit a causal `"pane"` event whenever any
    /// replicated (non-transient) field changed (or on initial creation).
    ///
    /// All owner-side pane writes in `apps/daemon/src` MUST route through this helper so Mesh
    /// peers never drift out of sync. Remote mirror writes must use `persist_remote_pane_mirror`.
    ///
    /// Prefer [`Self::update_local_pane`] whenever the record was read before an `.await` or the
    /// write only changes a few fields: a whole-record write from a stale snapshot would revert
    /// concurrent updates (turn state, version, unknown `extra` fields).
    #[cfg(test)]
    pub(crate) fn persist_local_pane(
        &self,
        sess: &PaneRecord,
    ) -> Result<(), tmate_storage::StorageError> {
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.persist_local_pane_locked(sess)
    }

    /// Merge a runner observation into `cur` (called inside [`Self::update_local_pane`]).
    /// A complete scan reporting "no agent" clears the agent (and therefore its turn) only when
    /// an agent was positively seen on the same runner; otherwise absence is unknown.
    pub(crate) fn apply_runner_probe(
        &self,
        cur: &mut PaneRecord,
        delta: &RunnerProbeDelta,
    ) -> RunnerProbeOutcome {
        if delta.observed_socket.is_some() && delta.observed_socket != cur.runner_socket {
            return RunnerProbeOutcome::default();
        }
        let socket = cur.runner_socket.clone().unwrap_or_default();
        let mut seen = self
            .agent_scan_seen
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut delta = delta.clone();
        match &delta.detected_agent {
            Some(Some(_)) => {
                seen.insert(cur.id.clone(), socket);
            }
            Some(None) => {
                if seen.get(&cur.id) == Some(&socket) {
                    seen.remove(&cur.id);
                } else {
                    delta.detected_agent = None;
                }
            }
            None => {}
        }
        let out = delta.apply(cur);
        if out.exited {
            seen.remove(&cur.id);
        }
        drop(seen);
        if out.exited && cur.status == PaneStatus::Completed {
            self.mark_exit_retire_pending(cur, None);
        }
        out
    }

    /// Atomic owner-local read-modify-write: re-read the latest stored record, apply `mutate`,
    /// and persist only if it reports a change (bumping `updated_at` and `version`). Runs under
    /// `pane_write_lock`, so `mutate` must be synchronous and must not persist panes itself.
    /// The returned record is exactly what was persisted (owner invariants applied).
    pub(crate) fn update_local_pane(
        &self,
        pane_id: &str,
        mutate: impl FnOnce(&mut PaneRecord) -> bool,
    ) -> PaneUpdate {
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut sess = match self.store.get_pane(pane_id) {
            Ok(Some(sess)) => sess,
            Ok(None) => return PaneUpdate::Missing,
            Err(e) => return PaneUpdate::Failed(e.to_string()),
        };
        if !mutate(&mut sess) {
            return PaneUpdate::Unchanged(sess);
        }
        sess.updated_at = Utc::now();
        sess.version = sess.version.saturating_add(1);
        sess.clear_stale_agent_turn();
        match self.persist_local_pane_locked(&sess) {
            Ok(()) => PaneUpdate::Updated(sess),
            Err(e) => PaneUpdate::Failed(e.to_string()),
        }
    }

    pub(crate) fn persist_local_pane_locked(
        &self,
        sess: &PaneRecord,
    ) -> Result<(), tmate_storage::StorageError> {
        // Owner invariant: a pane that exited or whose agent left the shell is never "working"
        // and has no active tool, whichever lifecycle path produced this write.
        let mut normalized = sess.clone();
        let sess = if normalized.clear_stale_agent_turn() {
            &normalized
        } else {
            sess
        };
        let prev = self.store.get_pane(&sess.id).ok().flatten();
        self.store.upsert_pane(sess)?;
        if !sess.status.is_live() {
            // A closed/exited pane keeps no machine-local runtime tracking.
            self.agent_scan_seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&sess.id);
            self.agent_control.forget_pane(&sess.id);
        } else if !crate::agent_osc::is_copilot_pane(sess) {
            // Copilot left the shell: its OSC state no longer describes this pane.
            self.agent_control.clear_osc_turn(&sess.id);
        }
        let is_owner = self.is_local_server_id(&sess.server_id);
        if is_owner
            && prev
                .as_ref()
                .is_none_or(|old| pane_replicated_fields_differ(old, sess))
        {
            let wire_pane = strip_pane_transient_fields(sess);
            if let Ok(payload) = serde_json::to_string(&wire_pane) {
                let _ =
                    self.store
                        .append_local_causal_event(&self.node_id, "pane", &sess.id, &payload);
            }
        }
        if is_owner {
            self.on_local_pane_persisted(prev.as_ref(), sess);
        }
        Ok(())
    }

    /// Persist a mirrored pane belonging to a remote peer without emitting a local causal event.
    /// Call with [`tmate_storage::Store::lock_server_bindings`] held (Team rebind reads bindings).
    /// A pane (or its workspace) the owner already retired is never revived by a late response
    /// or snapshot.
    pub(crate) fn persist_remote_pane_mirror(
        &self,
        sess: &PaneRecord,
    ) -> Result<(), tmate_storage::StorageError> {
        let owner = self.mirror_owner_node_id(&sess.server_id);
        self.persist_remote_pane_mirror_from(sess, owner.as_deref())
    }

    /// [`Self::persist_remote_pane_mirror`] with a known owner `NodeId` (`None`: any origin's
    /// tombstone counts).
    pub(crate) fn persist_remote_pane_mirror_from(
        &self,
        sess: &PaneRecord,
        owner_node_id: Option<&str>,
    ) -> Result<(), tmate_storage::StorageError> {
        if self
            .store
            .upsert_mirror_pane_unless_deleted(sess, owner_node_id)?
        {
            // A Team that arrived before this mirror still names the peer's key; move it here.
            self.mesh
                .rebind_teams_referencing_mirror(Some(&sess.id), &sess.workspace_id);
        }
        Ok(())
    }

    // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 peers may create panes without workspace_id / wX / tY / pZ)
    /// N-1 rolling compatibility for a pane created on a peer: an older tmated may not populate
    /// workspace_id / wX / tY / pZ, so allocate them locally under the answering node's current
    /// key (`sess.server_id`), keeping multi-tab panes grouped in one Workspace with unique
    /// smallest-free addresses. A workspace found by id is reused only when it belongs to that
    /// key. Call with [`tmate_storage::Store::lock_server_bindings`] held and `sess.server_id`
    /// resolved under it, so the derived writes cannot land on a slug rebound meanwhile.
    pub(crate) fn fill_n1_pane_placement(
        &self,
        sess: &mut PaneRecord,
        req_workspace_id: Option<&str>,
        req_working_dir: &str,
        req_workspace_name: Option<String>,
        req_tab_num: Option<u32>,
        new_workspace: bool,
    ) {
        if !(sess.workspace_id.trim().is_empty()
            || sess.workspace_num == 0
            || sess.tab_num == 0
            || sess.pane_num == 0)
        {
            return;
        }
        let key = sess.server_id.clone();
        let owned_by_key = |ws: &tmate_domain::WorkspaceRecord| ws.primary_server_id == key;
        let ws = req_workspace_id
            .filter(|id| !id.trim().is_empty())
            .and_then(|id| self.resolve_workspace_selector(&key, id))
            .filter(owned_by_key)
            .or_else(|| {
                let sid = sess.workspace_id.trim();
                if sid.is_empty() {
                    None
                } else {
                    self.store.get_workspace(sid).ok().flatten()
                }
                .filter(owned_by_key)
            })
            .or_else(|| {
                let dir = if !sess.working_dir.trim().is_empty() {
                    sess.working_dir.as_str()
                } else {
                    req_working_dir
                };
                if new_workspace {
                    self.store
                        .create_workspace(&key, dir, req_workspace_name)
                        .ok()
                } else {
                    self.pick_workspace_for_path(&key, dir).or_else(|| {
                        self.store
                            .create_workspace(&key, dir, req_workspace_name)
                            .ok()
                    })
                }
            });
        if let Some(ws) = ws {
            sess.workspace_id = ws.id.clone();
            sess.workspace_num = ws.workspace_num;
            if sess.tab_num == 0 {
                sess.tab_num = req_tab_num
                    .filter(|&n| n > 0)
                    .unwrap_or_else(|| self.store.alloc_tab_num(&ws.id).unwrap_or(1));
            }
            if sess.pane_num == 0 {
                sess.pane_num = self.store.alloc_pane_num(&ws.id, sess.tab_num).unwrap_or(1);
            }
        }
    }

    pub(crate) async fn handle_list_panes(&self) -> ClientResponse {
        match self.store.list_panes() {
            Ok(mut sessions) => {
                let isolated = self.load_isolated_server_ids();
                sessions.retain(|sess| !self.is_pane_isolated_in(&isolated, sess));
                // Probe all running local runners concurrently so N sessions finish in ~1 RTT.
                let mut probe_set = tokio::task::JoinSet::new();
                for (idx, sess) in sessions.iter().enumerate() {
                    if sess.status.is_live()
                        && self.is_local_server_id(&sess.server_id)
                        && let Some(sock) = sess.runner_socket.clone()
                    {
                        probe_set.spawn(async move {
                            let info =
                                match send_runner_request(&sock, &RunnerRequest::GetInfo).await {
                                    Ok(RunnerResponse::Info(info)) => Some(info),
                                    _ => None,
                                };
                            (idx, info)
                        });
                    }
                }
                let mut live_infos: std::collections::HashMap<usize, tmate_protocol::RunnerInfo> =
                    std::collections::HashMap::new();
                let mut dead_runner_indices: Vec<usize> = Vec::new();
                while let Some(res) = probe_set.join_next().await {
                    match res {
                        Ok((idx, Some(info))) => {
                            live_infos.insert(idx, *info);
                        }
                        Ok((idx, None)) => {
                            dead_runner_indices.push(idx);
                        }
                        Err(_) => {}
                    }
                }
                if !dead_runner_indices.is_empty()
                    && self.config.runner_binary.is_some()
                    && let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade())
                {
                    for idx in dead_runner_indices {
                        if let Some(dead_sess) = sessions.get(idx).cloned() {
                            let eng = engine.clone();
                            tokio::spawn(async move {
                                eng.restore_orphaned_pane(dead_sess, "runner_crash").await;
                            });
                        }
                    }
                }
                let mut gone: std::collections::HashSet<usize> = std::collections::HashSet::new();
                for (idx, sess) in sessions.iter_mut().enumerate() {
                    if let Some(info) = live_infos.remove(&idx) {
                        #[allow(unused_mut)]
                        let mut detected = info.detected_agent.clone();
                        #[cfg(target_os = "windows")]
                        if detected.is_none() && info.running && info.pid > 0 {
                            detected = detect_live_agent_windows(info.pid);
                        }
                        let probe = RunnerProbeDelta {
                            working_dir: info.working_dir.clone(),
                            // `GetInfo` cannot say whether its scan was complete, so only a
                            // positive detection is a fact; absence stays unknown.
                            detected_agent: detected.map(Some),
                            // The exit is recorded here; the L2 pump (started if missing)
                            // drains the tail output first and then retires the pane.
                            exited_status: (!info.running).then(|| {
                                if info.exit_code == Some(0) {
                                    PaneStatus::Completed
                                } else {
                                    PaneStatus::Failed
                                }
                            }),
                            observed_socket: sess.runner_socket.clone(),
                        };
                        // `sess` is a snapshot taken before the probe `.await`s; apply only the
                        // probe's deltas onto the latest stored record so a concurrent hook
                        // update (turn start/end, version, `extra`) is never reverted, and
                        // always return the latest record rather than the stale snapshot.
                        let mut exited_now = false;
                        match self.update_local_pane(&sess.id, |cur| {
                            let outcome = self.apply_runner_probe(cur, &probe);
                            exited_now = outcome.exited;
                            outcome.changed
                        }) {
                            PaneUpdate::Updated(fresh) => {
                                *sess = fresh;
                                if exited_now {
                                    self.prune_closed_pane_from_teams(&sess.id);
                                }
                                if !sess.workspace_id.is_empty() {
                                    self.sync_workspace_auto_name_on_owner(
                                        &sess.workspace_id,
                                        "pane_info_refresh",
                                    );
                                }
                                // The pump retires only after draining the tail; without a
                                // runtime the record is retired directly.
                                if exited_now && self.retire_exited_after_tail_drain(sess) {
                                    gone.insert(idx);
                                }
                            }
                            PaneUpdate::Unchanged(latest) => *sess = latest,
                            PaneUpdate::Missing => {
                                gone.insert(idx);
                            }
                            PaneUpdate::Failed(err) => {
                                tracing::warn!(pane_id = %sess.id, error = %err, "failed to persist runner probe");
                            }
                        }
                        // Transient runner diagnostics for the Self-Improve & Debug panel; they
                        // are display-only and never persisted from this read path.
                        sess.runner_version = info.runner_version;
                        sess.runner_pid = (info.pid > 0).then_some(info.pid);
                        sess.runner_vt_snapshot = Some(info.vt_snapshot_supported);
                        sess.runner_started_at = info.started_at;
                        sess.runner_build_mtime = info.build_mtime;
                    }
                }
                if !gone.is_empty() {
                    let mut idx = 0usize;
                    sessions.retain(|_| {
                        let keep = !gone.contains(&idx);
                        idx += 1;
                        keep
                    });
                }
                ClientResponse::Panes(sessions)
            }
            Err(e) => err_resp("storage", e),
        }
    }

    pub(crate) async fn handle_enqueue_pane_context(
        &self,
        pane_id: String,
        context: String,
        source: Option<String>,
        is_forwarded: bool,
    ) -> ClientResponse {
        if !is_forwarded
            && let Ok(Some(sess)) = self.store.get_pane(&pane_id)
            && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id)
        {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::EnqueuePaneContext {
                        pane_id,
                        context,
                        source,
                    },
                )
                .await;
        }
        self.agent_control
            .enqueue_context(&pane_id, context, source);
        ClientResponse::Ok {
            message: format!("queued additionalContext for {pane_id}"),
        }
    }

    pub(crate) async fn handle_mark_pane_read(
        &self,
        pane_id: String,
        is_forwarded: bool,
    ) -> ClientResponse {
        if let Ok(Some(sess)) = self.store.get_pane(&pane_id) {
            if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
                return self
                    .forward_request_to_peer(&peer_addr, ClientRequest::MarkPaneRead { pane_id })
                    .await;
            }
            if sess.unread_completed
                && let PaneUpdate::Failed(err) = self
                    .update_local_pane(&pane_id, |cur| std::mem::take(&mut cur.unread_completed))
            {
                return err_resp("storage", err);
            }
        }
        ClientResponse::Ok {
            message: format!("marked {pane_id} read"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_create_pane(
        &self,
        server_id: String,
        working_dir: String,
        workspace_name: Option<String>,
        title: Option<String>,
        runtime: tmate_domain::RuntimeKind,
        use_devcontainer: bool,
        aliases: Vec<String>,
        venv: Option<String>,
        extra_args: Vec<String>,
        workspace_id: Option<String>,
        tab_num: Option<u32>,
        cols: Option<u16>,
        rows: Option<u16>,
        new_workspace: bool,
        is_forwarded: bool,
    ) -> ClientResponse {
        self.handle_create_pane_with_placement(
            server_id,
            working_dir,
            workspace_name,
            title,
            runtime,
            use_devcontainer,
            aliases,
            venv,
            extra_args,
            workspace_id,
            tab_num,
            cols,
            rows,
            new_workspace,
            is_forwarded,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_create_pane_with_placement(
        &self,
        server_id: String,
        working_dir: String,
        workspace_name: Option<String>,
        title: Option<String>,
        runtime: tmate_domain::RuntimeKind,
        use_devcontainer: bool,
        aliases: Vec<String>,
        venv: Option<String>,
        extra_args: Vec<String>,
        workspace_id: Option<String>,
        tab_num: Option<u32>,
        cols: Option<u16>,
        rows: Option<u16>,
        new_workspace: bool,
        is_forwarded: bool,
        split_placement: Option<crate::handlers::layout::SplitPlacement>,
        spawn: Option<crate::delegation::SpawnPlan>,
    ) -> ClientResponse {
        let req_ws_id = workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        if new_workspace && req_ws_id.is_some() {
            return ClientResponse::Error {
                code: "invalid_request".into(),
                message: "cannot specify both workspace_id and new_workspace".into(),
            };
        }

        if !is_forwarded && let Some(pin) = self.forward_target(&server_id) {
            // Resolve `wN` (or `ws-*`) locally against mirrored workspace records before forwarding
            // so the remote owner always receives a stable `ws-*` ID (avoiding stale `wN` reuse).
            // Resolved against the pinned node's current key, owner-checked (see helper).
            let forwarded_ws_id = match req_ws_id.as_deref() {
                Some(selector) => {
                    let resolved = self.resolve_forwarded_workspace(&pin, selector);
                    match resolved {
                        Some(ws) => Some(ws.id),
                        None => {
                            let display_server = self.display_server_slug(&server_id);
                            return ClientResponse::Error {
                                code: "not_found".into(),
                                message: format!(
                                    "workspace '{selector}' not found on {display_server}"
                                ),
                            };
                        }
                    }
                }
                None => None,
            };
            let req_workspace_id = forwarded_ws_id.clone();
            let req_working_dir = working_dir.clone();
            let req_workspace_name = workspace_name.clone();
            let req_tab_num = tab_num;
            let remote_resp = self
                .forward_request_pinned(
                    &pin,
                    ClientRequest::CreatePane {
                        server_id: "local".into(),
                        working_dir,
                        workspace_name,
                        title,
                        runtime,
                        use_devcontainer,
                        aliases,
                        venv,
                        extra_args,
                        workspace_id: forwarded_ws_id,
                        tab_num,
                        cols,
                        rows,
                        new_workspace,
                        spawn: spawn.as_ref().map(|plan| plan.request.clone()),
                    },
                )
                .await;
            if let ClientResponse::Pane(mut sess) = remote_resp {
                // Runner socket belongs to the remote node's filesystem, never local.
                sess.runner_socket = None;
                sess.server_id = server_id.clone();
                {
                    // Resolve the key of the node that actually answered before any local write,
                    // and keep the binding fixed until the derived workspace/numbering writes and
                    // the mirror are persisted, so none of them can land on a slug that was
                    // rebound to another node meanwhile. A node no longer bound is not mirrored
                    // at all (Mesh sync mirrors it later).
                    let _bindings = self.store.lock_server_bindings();
                    if let Some(key) = self.forward_pin_current_key(&pin) {
                        sess.server_id = key;
                        self.fill_n1_pane_placement(
                            &mut sess,
                            req_workspace_id.as_deref(),
                            &req_working_dir,
                            req_workspace_name,
                            req_tab_num,
                            new_workspace,
                        );
                        let _ = self.persist_remote_pane_mirror(&sess);
                    }
                }
                let display_server = self.display_server_slug(&sess.server_id);
                let display_addr = format!(
                    "{}/w{}/t{}/p{}",
                    display_server, sess.workspace_num, sess.tab_num, sess.pane_num
                );
                self.emit_event(
                    "pane.created_remote",
                    &sess.id,
                    format!(
                        "Started remote pane {} ({}) on {}",
                        sess.title, display_addr, display_server
                    ),
                    serde_json::json!({ "server_id": display_server, "addr": display_addr }),
                );
                return ClientResponse::Pane(sess);
            }
            return remote_resp;
        }

        let Some(srv) = self.resolve_server(&server_id) else {
            let label = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("server {label} not found"),
            };
        };
        let server_id = self.canonical_server_id(&srv.id);
        if srv.status != ServerStatus::Online {
            let label = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "server_not_online".into(),
                message: format!(
                    "server {label} is {:?}; initialize/connect it first",
                    srv.status
                ),
            };
        }

        let trimmed_dir = working_dir.trim();
        let work_path = if trimmed_dir.is_empty() || trimmed_dir == "~" {
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
        } else if let Some(rest) = trimmed_dir.strip_prefix("~/") {
            dirs::home_dir()
                .map(|h| h.join(rest))
                .unwrap_or_else(|| PathBuf::from(trimmed_dir))
        } else {
            PathBuf::from(trimmed_dir)
        };
        // A relative directory is resolved once against tmated's cwd, so the deletion fence,
        // reservation, pane record and runner all see the same absolute path.
        let work_path = std::path::absolute(&work_path).unwrap_or(work_path);
        let resolved_working_dir = work_path.to_string_lossy().to_string();
        if self.path_is_being_deleted(&resolved_working_dir) {
            return ClientResponse::Error {
                code: "busy".into(),
                message: format!("{resolved_working_dir} is inside a worktree being deleted"),
            };
        }
        if !work_path.exists()
            && let Err(e) = std::fs::create_dir_all(&work_path)
        {
            return err_resp("io", e);
        }

        let selected_aliases: Vec<PathAlias> = srv
            .path_aliases
            .iter()
            .filter(|a| aliases.is_empty() || aliases.contains(&a.name))
            .cloned()
            .collect();
        let selected_venv: Option<LocalVenv> = venv
            .as_deref()
            .and_then(|vname| srv.local_venvs.iter().find(|v| v.name == vname).cloned());

        let pane_id = new_id("pane");

        // Workspace resolution precedence (docs/design/WORKSPACE.md §4.2):
        // 1. Explicit `workspace_id` (`ws-*` or `wN`) -> join that existing Workspace (or 404).
        // 2. `new_workspace == true` -> always allocate a brand-new Workspace (`ws-*`, smallest-free `wN`).
        // 3. Default (neither specified) -> join matching-`root_path` Workspace (preferring most
        //    recently active Lead if >1), otherwise create a new Workspace.
        // The resolved workspace is reserved before the runner is spawned, so retiring its last
        // pane meanwhile cannot delete it; a workspace deleted before the reservation is
        // re-resolved (default/new paths) or reported (explicit selector).
        let mut resolve_attempts = 0u8;
        let (workspace, create_reservation) = loop {
            resolve_attempts += 1;
            let workspace = if let Some(ref selector) = req_ws_id {
                match self.resolve_workspace_selector(&server_id, selector) {
                    Some(existing) => existing,
                    None => {
                        let display_server = self.display_server_slug(&server_id);
                        return ClientResponse::Error {
                            code: "not_found".into(),
                            message: format!(
                                "workspace '{selector}' not found on {display_server}"
                            ),
                        };
                    }
                }
            } else if new_workspace {
                match self.store.create_workspace(
                    &server_id,
                    &resolved_working_dir,
                    workspace_name.clone(),
                ) {
                    Ok(ws) => ws,
                    Err(e) => return err_resp("storage", e),
                }
            } else {
                match self.pick_workspace_for_path(&server_id, &resolved_working_dir) {
                    Some(existing) => existing,
                    None => match self.store.create_workspace(
                        &server_id,
                        &resolved_working_dir,
                        workspace_name.clone(),
                    ) {
                        Ok(ws) => ws,
                        Err(e) => return err_resp("storage", e),
                    },
                }
            };
            match self.reserve_pane_create_at(&workspace.id, Some(&resolved_working_dir)) {
                Err(message) => {
                    return ClientResponse::Error {
                        code: "busy".into(),
                        message,
                    };
                }
                Ok(Some(reservation)) => break (workspace, reservation),
                Ok(None) if req_ws_id.is_none() && resolve_attempts < 3 => continue,
                Ok(None) => {
                    return ClientResponse::Error {
                        code: "not_found".into(),
                        message: format!("workspace {} was closed", workspace.id),
                    };
                }
            }
        };
        let resolved_tab_num = match tab_num.filter(|&n| n > 0) {
            Some(n) => n,
            None => match self.store.alloc_tab_num(&workspace.id) {
                Ok(n) => n,
                Err(e) => return err_resp("storage", e),
            },
        };
        let resolved_pane_num = match self.store.alloc_pane_num(&workspace.id, resolved_tab_num) {
            Ok(n) => n,
            Err(e) => return err_resp("storage", e),
        };
        let display_server = self.display_server_slug(&server_id);
        let tmate_addr = format!(
            "{}/w{}/t{}/p{}",
            display_server, workspace.workspace_num, resolved_tab_num, resolved_pane_num
        );

        let ws_name = workspace_name.unwrap_or_else(|| workspace.name.clone());
        let initial_cols = cols.unwrap_or(120).max(20);
        let initial_rows = rows.unwrap_or(32).max(8);

        let spawned = match self
            .spawn_runner_for_pane(
                &pane_id,
                &server_id,
                &workspace.id,
                &ws_name,
                &tmate_addr,
                &work_path,
                runtime,
                use_devcontainer,
                &srv.capabilities,
                &selected_aliases,
                selected_venv.as_ref(),
                &extra_args,
                initial_cols,
                initial_rows,
            )
            .await
        {
            Ok(s) => s,
            Err((code, message)) => return ClientResponse::Error { code, message },
        };

        let spawned_endpoint = spawned.runner_endpoint.clone();
        let session_title =
            title.unwrap_or_else(|| format!("{} · {}", spawned.agent_label, ws_name));
        let now = Utc::now();
        let session = PaneRecord {
            id: pane_id.clone(),
            title: session_title,
            workspace_id: workspace.id.clone(),
            workspace_num: workspace.workspace_num,
            tab_num: resolved_tab_num,
            pane_num: resolved_pane_num,
            workspace_name: ws_name,
            server_id,
            working_dir: resolved_working_dir,
            task_folder_path: None,
            runtime,
            agent_label: spawned.agent_label,
            use_devcontainer,
            status: PaneStatus::Running,
            runner_id: Some(spawned.runner_id),
            runner_socket: Some(spawned_endpoint.clone()),
            attached_aliases: selected_aliases.into_iter().map(|a| a.name).collect(),
            selected_venv: selected_venv.map(|v| v.name),
            created_at: now,
            updated_at: now,
            version: 1,
            detected_agent: None,
            runner_version: None,
            runner_pid: None,
            runner_vt_snapshot: None,
            runner_started_at: None,
            runner_build_mtime: None,
            active_tool: None,
            unread_completed: false,
            agent_turn_active: false,
            spawn: spawn.map(|plan| Box::new(plan.record)),
            extra: Default::default(),
        };

        match self.insert_created_local_pane(&session) {
            Ok(true) => {}
            outcome => {
                // The workspace was deleted explicitly (or by its owner) while the runner was
                // starting: never leave a runner without a pane record. The spawn marker keeps
                // the termination durable until it is acknowledged.
                self.terminate_retired_runner(&session.id, &spawned_endpoint)
                    .await;
                return match outcome {
                    Err(e) => err_resp("storage", e),
                    _ => ClientResponse::Error {
                        code: "not_found".into(),
                        message: format!("workspace {} was closed", session.workspace_id),
                    },
                };
            }
        }
        drop(create_reservation);
        if let Some(placement) = split_placement {
            self.apply_split_layout_on_owner(
                &session.workspace_id,
                session.tab_num,
                &placement.target_pane_id,
                &session.id,
                placement.direction,
            );
        } else {
            self.reconcile_tab_layout_on_owner(
                &session.workspace_id,
                session.tab_num,
                "pane_created",
            );
        }
        self.sync_workspace_auto_name_on_owner(&session.workspace_id, "pane_created");
        self.emit_event(
            "pane.created",
            &session.id,
            format!(
                "Started {} ({}) on {}",
                session.title, tmate_addr, display_server
            ),
            serde_json::json!({ "detached_runner": true, "addr": tmate_addr }),
        );
        self.ensure_pane_output_pumps();
        ClientResponse::Pane(Box::new(session))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_runner_for_pane(
        &self,
        pane_id: &str,
        server_id: &str,
        workspace_id: &str,
        workspace_name: &str,
        tmate_addr: &str,
        work_path: &Path,
        runtime: tmate_domain::RuntimeKind,
        use_devcontainer: bool,
        capabilities: &tmate_domain::ServerCapabilities,
        selected_aliases: &[PathAlias],
        selected_venv: Option<&LocalVenv>,
        extra_args: &[String],
        initial_cols: u16,
        initial_rows: u16,
    ) -> Result<SpawnedRunner, (String, String)> {
        let runner_id = new_id("run");

        let launch = resolve_launch_command(
            pane_id,
            runtime,
            use_devcontainer,
            work_path,
            selected_aliases,
            capabilities,
            extra_args,
        )
        .map_err(|e| ("runtime_unavailable".to_string(), e.to_string()))?;

        let projection =
            project_server_local_environment(work_path, selected_aliases, selected_venv)
                .map_err(|e| ("alias_projection".to_string(), e.to_string()))?;

        let mut launch_args = launch.args.clone();
        let mut env_vars = projection.env_vars;
        env_vars.extend(launch.env);
        env_vars.insert("TMATE_ADDR".to_string(), tmate_addr.to_string());
        env_vars.insert("TMATE_SERVER_ID".to_string(), server_id.to_string());
        env_vars.insert("TMATE_WORKSPACE_ID".to_string(), workspace_id.to_string());
        env_vars.insert("TMATE_PANE_ID".to_string(), pane_id.to_string());

        if let Ok(Some(team)) = self.store.find_team_by_workspace(workspace_id) {
            env_vars.insert("TMATE_TEAM_ID".to_string(), team.id);
            let alias = team
                .members
                .iter()
                .find(|m| m.workspace_id == workspace_id)
                .map(|m| m.alias.clone())
                .filter(|a| !a.trim().is_empty())
                .unwrap_or_else(|| workspace_name.to_string());
            env_vars.insert("TMATE_TEAM_ALIAS".to_string(), alias);
            env_vars.insert("TMATE_TEAM_HOP_DEPTH".to_string(), "0".to_string());
        }
        let (dotenv_gen, dotenv_token) = {
            let guard = self.cred_proxy_state.read().expect("cred proxy state lock");
            env_vars.extend(guard.effective_vars());
            (guard.dotenv_generation, guard.dotenv_token.clone())
        };
        self.ssh_relay_launch_env(pane_id, &mut env_vars);
        // Attach Teammate's pane-scoped Login Shell integration (per-launch agent wrappers for
        // copilot/claude/codex/gemini + zero-fork live `.env` refresh when the proxy is active).
        if wants_host_shell_integration(runtime, use_devcontainer, extra_args)
            && let Ok(hooks) = ensure_shell_env_hooks(&self.config.data_dir)
        {
            let prog_stem = Path::new(&launch.program)
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_pwsh = matches!(prog_stem.as_str(), "pwsh" | "powershell");

            if let Some(proxy) = &self.cred_proxy {
                let gen_file = dotenv_gen_file_path(&self.config.data_dir);
                let _ = write_dotenv_gen_file(&self.config.data_dir, dotenv_gen);
                env_vars.insert(
                    "TMATE_ENV_GEN_FILE".to_string(),
                    gen_file.to_string_lossy().to_string(),
                );
                env_vars.insert("TMATE_ENV_GEN".to_string(), dotenv_gen.to_string());
                env_vars.insert("TMATE_ENV_TOKEN".to_string(), dotenv_token);
                env_vars.insert(
                    "TMATE_ENV_URL".to_string(),
                    format!(
                        "{}/_tmate/{}",
                        proxy.proxy_url(),
                        if is_pwsh { "env.ps1" } else { "env.sh" }
                    ),
                );
            }

            if prog_stem == "zsh" {
                if let Ok(orig) = std::env::var("ZDOTDIR")
                    && !orig.is_empty()
                {
                    env_vars.insert("TMATE_ORIG_ZDOTDIR".to_string(), orig);
                }
                env_vars.insert(
                    "ZDOTDIR".to_string(),
                    hooks.zsh_dir.to_string_lossy().to_string(),
                );
            } else if prog_stem == "bash" && launch_args == vec!["-l".to_string()] {
                launch_args = vec![
                    "--rcfile".to_string(),
                    hooks.bash_init.to_string_lossy().to_string(),
                    "-i".to_string(),
                ];
            } else if is_pwsh {
                let ps_init = hooks.pwsh_init.to_string_lossy().replace('\'', "''");
                let dot_source = format!(". '{ps_init}'");
                if let Some(cmd_pos) = launch_args
                    .iter()
                    .position(|a| a.eq_ignore_ascii_case("-Command"))
                    && cmd_pos + 1 < launch_args.len()
                {
                    launch_args[cmd_pos + 1].push_str("; ");
                    launch_args[cmd_pos + 1].push_str(&dot_source);
                } else {
                    launch_args.push("-NoLogo".to_string());
                    launch_args.push("-NoExit".to_string());
                    launch_args.push("-Command".to_string());
                    launch_args.push(dot_source);
                }
            }
        }
        #[cfg(windows)]
        {
            let has_explicit_path = env_vars.keys().any(|k| k.eq_ignore_ascii_case("PATH"));
            if !has_explicit_path && let Some(fresh_path) = rebuild_windows_registry_path() {
                env_vars.insert("PATH".to_string(), fresh_path);
            }
        }

        let runner_endpoint = runner_ipc_endpoint(&self.config.data_dir, &runner_id);
        let descriptor_path = self
            .config
            .data_dir
            .join("runners")
            .join(format!("{runner_id}.json"));

        // Always spawn a detached `tmate-runner` binary so live PTYs (and their loopback Agent
        // HTTP endpoints) survive `tmated` online upgrades.
        let Some(runner_bin) = &self.config.runner_binary else {
            return Err((
                "runner_missing".to_string(),
                "tmate-runner binary not found next to tmated (build with `cargo build -p tmate-runner` or reinstall Teammate)".to_string(),
            ));
        };
        // One terminate intent per pane: an older generation still awaiting termination is
        // reclaimed before its marker would be overwritten (and so forgotten).
        if let Some(previous) = self.terminate_marker(pane_id)
            && previous.endpoint != runner_endpoint
            && !self.runner_is_current_binding(pane_id, &previous.endpoint)
            && !self
                .terminate_retired_runner(pane_id, &previous.endpoint)
                .await
        {
            return Err((
                "runner_alive".to_string(),
                format!(
                    "a previous runner of pane {pane_id} did not confirm termination at {}",
                    previous.endpoint
                ),
            ));
        }
        // Record the reclaim intent before the process exists: until the pane record commits
        // this runner, a daemon stop or a rejected commit leaves it to startup recovery.
        self.mark_runner_spawn_pending(pane_id, &runner_endpoint, workspace_id)
            .map_err(|e| ("storage".to_string(), e.to_string()))
            .and_then(|spawned_at| {
                // Phase 1: spawn runner in pending mode so it binds its loopback HTTP server &
                // per-runner token before the agent starts.
                match spawn_detached_runner_pending(
                    runner_bin,
                    &runner_id,
                    pane_id,
                    &runner_endpoint,
                    &descriptor_path,
                    work_path,
                    initial_cols,
                    initial_rows,
                ) {
                    Ok(pid) => {
                        if let Some(pid) = pid {
                            self.record_runner_spawn_pid(
                                pane_id,
                                &runner_endpoint,
                                spawned_at,
                                pid,
                            );
                        }
                        Ok(())
                    }
                    Err(e) => {
                        self.clear_runner_terminate_pending(pane_id);
                        Err(("runner_spawn".to_string(), e.to_string()))
                    }
                }
            })?;
        let Some(runner_caps) = wait_for_runner_ready(&runner_endpoint).await else {
            // A slow runner may still bind later: its spawn marker keeps it reclaimable, and
            // the termination waits out the startup grace in the background.
            self.spawn_runner_terminate(pane_id, Some(runner_endpoint.clone()));
            return Err((
                "runner_timeout".to_string(),
                format!("detached tmate-runner failed to become ready at {runner_endpoint}"),
            ));
        };
        self.record_runner_control_caps(&runner_endpoint, runner_caps);

        // Phase 2: query runner's loopback Agent HTTP address & per-runner token over L2,
        // materialize non-invasive per-pane Hook & MCP wiring, attach the L2 Agent Bridge,
        // and send `RunnerRequest::StartPty`.
        if let Ok(RunnerResponse::Info(info)) =
            send_runner_request(&runner_endpoint, &RunnerRequest::GetInfo).await
            && let (Some(http_addr), Some(agent_token)) = (info.agent_http_addr, info.agent_token)
        {
            let runner_bin_str = runner_bin.to_string_lossy().to_string();
            let endpoints = tmate_agent_adapters::AgentControlEndpoints {
                hook_url: format!("http://{http_addr}/hook"),
                mcp_url: format!("http://{http_addr}/mcp"),
                token: agent_token,
                pane_id: pane_id.to_string(),
                runner_bin: Some(runner_bin_str.clone()),
                state_dir: self.config.data_dir.join("agent-hooks").join(pane_id),
                skill_scope: self.skill_scope_for_workspace(workspace_id),
                use_devcontainer,
            };
            if let Ok(wiring) = tmate_agent_adapters::materialize_agent_wiring(runtime, &endpoints)
            {
                if !wiring.prepend_args.is_empty() {
                    let mut combined = wiring.prepend_args;
                    combined.extend(launch_args);
                    launch_args = combined;
                }
                env_vars.extend(wiring.env);
            }
        }

        // Ensure agent HTTP clients (MCP / hooks) bypass corporate proxies for loopback.
        let inherited_env: BTreeMap<String, String> = std::env::vars().collect();
        merge_loopback_no_proxy(&mut env_vars, &inherited_env);

        self.attach_runner_agent_bridge(
            runner_id.clone(),
            pane_id.to_string(),
            runner_endpoint.clone(),
        );

        match send_runner_request(
            &runner_endpoint,
            &RunnerRequest::StartPty {
                program: launch.program,
                args: launch_args,
                working_dir: work_path.to_string_lossy().to_string(),
                env: env_vars,
                cols: initial_cols,
                rows: initial_rows,
                scrollback_lines: Some(self.terminal_scrollback_lines()),
            },
        )
        .await
        {
            Ok(RunnerResponse::Ok) => {}
            Ok(RunnerResponse::Error { message }) => {
                self.terminate_retired_runner(pane_id, &runner_endpoint)
                    .await;
                return Err(("runner_spawn".to_string(), message));
            }
            Ok(other) => {
                self.terminate_retired_runner(pane_id, &runner_endpoint)
                    .await;
                return Err((
                    "runner_spawn".to_string(),
                    format!("unexpected runner response starting pty: {other:?}"),
                ));
            }
            Err(e) => {
                self.terminate_retired_runner(pane_id, &runner_endpoint)
                    .await;
                return Err(("runner_spawn".to_string(), e.to_string()));
            }
        }

        Ok(SpawnedRunner {
            runner_id,
            runner_endpoint,
            agent_label: launch.agent_label,
        })
    }

    pub(crate) async fn handle_stop_pane(
        &self,
        pane_id: String,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(mut sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(pin) = self.forward_target(&sess.server_id) {
            let remote_resp = self
                .forward_request_pinned(
                    &pin,
                    ClientRequest::StopPane {
                        pane_id: pane_id.clone(),
                    },
                )
                .await;
            if let ClientResponse::Pane(mut updated) = remote_resp {
                updated.server_id = sess.server_id;
                updated.runner_socket = None;
                self.persist_forwarded_pane_mirror(&pin, &mut updated);
                self.prune_closed_pane_from_teams(&updated.id);
                return ClientResponse::Pane(updated);
            }
            return remote_resp;
        }
        use crate::handlers::lifecycle::RetireReason;
        // The close is confirmed before anything else is written: the durable marker lets a
        // daemon stopped mid-close resume it on startup.
        if let Err(e) = self.mark_retire_pending(
            &pane_id,
            RetireReason::Closed,
            sess.runner_socket.as_deref(),
        ) {
            return err_resp("storage", e);
        }
        // Persist Completed + clear runner_socket BEFORE terminating the runner so the always-on
        // L2 pump or ListPanes cannot mistake an explicit user close for a runner crash.
        let mut old_endpoint = None;
        match self.update_local_pane(&pane_id, |cur| {
            old_endpoint = cur.runner_socket.take();
            cur.status = PaneStatus::Completed;
            true
        }) {
            // The response carries exactly the persisted, normalized record (no turn/tool).
            PaneUpdate::Updated(updated) | PaneUpdate::Unchanged(updated) => sess = updated,
            PaneUpdate::Missing => {
                self.clear_retire_pending(&pane_id);
                return ClientResponse::Error {
                    code: "not_found".into(),
                    message: format!("pane {pane_id} not found"),
                };
            }
            // Nothing persisted: keep the runner alive so the pane is not left live in storage
            // with a dead runner, and report the failure instead of a false success.
            PaneUpdate::Failed(err) => {
                self.clear_retire_pending(&pane_id);
                return err_resp("storage", err);
            }
        }
        self.prune_closed_pane_from_teams(&sess.id);
        self.sync_workspace_auto_name_on_owner(&sess.workspace_id, "pane_stopped");
        // Retire the record (and an emptied workspace) atomically; the response still carries
        // the final record so N-1 callers keep working. A kept record (Self-Evolve) still has
        // its runner terminated. A failed retirement keeps its `retire_pending` marker (with
        // the endpoint) for startup recovery and is reported, after stopping the runner.
        use crate::handlers::lifecycle::RetireOutcome;
        let (endpoint, retire_err) = match self.try_retire_local_pane(
            &pane_id,
            RetireReason::Closed,
            old_endpoint.clone(),
        ) {
            Ok(RetireOutcome::Retired(endpoint)) => (endpoint, None),
            Ok(RetireOutcome::Kept(endpoint)) => (endpoint, None),
            Ok(RetireOutcome::Skipped) => {
                self.clear_retire_pending(&pane_id);
                (old_endpoint, None)
            }
            Err(e) => (old_endpoint, Some(e)),
        };
        if let Some(endpoint) = endpoint.as_deref() {
            self.terminate_retired_runner(&pane_id, endpoint).await;
        }
        if let Some(e) = retire_err {
            tracing::warn!(pane_id = %pane_id, error = %e, "failed to retire closed pane; will resume on startup");
            return err_resp("storage", e);
        }
        let display_server = self.display_server_slug(&sess.server_id);
        let display_addr = format!(
            "{}/w{}/t{}/p{}",
            display_server, sess.workspace_num, sess.tab_num, sess.pane_num
        );
        self.emit_event(
            "pane.stopped",
            &pane_id,
            format!("Stopped pane {pane_id} ({display_addr})"),
            serde_json::json!({ "addr": display_addr }),
        );
        ClientResponse::Pane(Box::new(sess))
    }

    pub(crate) async fn handle_read_terminal(
        &self,
        pane_id: String,
        since_offset: u64,
        wait_ms: Option<u64>,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::ReadTerminal {
                        pane_id,
                        since_offset,
                        wait_ms,
                    },
                )
                .await;
        }

        let wait_deadline = wait_ms
            .filter(|ms| *ms > 0)
            .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms.min(30_000)));

        if let Some(endpoint) = sess.runner_socket.as_deref() {
            let mut legacy_backoff_ms: u64 = 25;
            loop {
                let remaining_ms = wait_deadline.map(|deadline| {
                    deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis() as u64
                });
                let req_wait = remaining_ms.filter(|&ms| ms > 0);
                match send_runner_request(
                    endpoint,
                    &RunnerRequest::ReadOutput {
                        since_offset,
                        wait_ms: req_wait,
                    },
                )
                .await
                {
                    Ok(RunnerResponse::Output {
                        next_offset,
                        data,
                        exited,
                        exit_code,
                        working_dir,
                        detected_agent,
                        detected_agent_checked,
                        last_command_exit_code,
                        total_history_lines,
                        history_oldest_seq,
                        history_generation,
                    }) => {
                        // A runner may report its exit before its reader appended the last
                        // bytes: report the exit only once nothing follows `next_offset`, so
                        // a caller (local or a remote Mesh reader) keeps reading the tail.
                        let exited = exited && settle_exit_tail(endpoint, next_offset).await;
                        let exit_code = if exited { exit_code } else { None };
                        if data.is_empty()
                            && !exited
                            && !detected_agent_checked
                            && working_dir.is_none()
                            && last_command_exit_code.is_none()
                            && total_history_lines.is_none()
                            && history_oldest_seq.is_none()
                            && history_generation.is_none()
                            && let Some(deadline) = wait_deadline
                        {
                            let now = std::time::Instant::now();
                            if now < deadline {
                                // Only reached when talking to an older `tmate-runner` that
                                // ignores `wait_ms` and returns immediately; use adaptive
                                // backoff instead of a tight busy-poll loop.
                                let sleep_ms =
                                    legacy_backoff_ms
                                        .min(deadline.saturating_duration_since(now).as_millis()
                                            as u64);
                                if sleep_ms > 0 {
                                    tokio::time::sleep(std::time::Duration::from_millis(sleep_ms))
                                        .await;
                                }
                                legacy_backoff_ms = (legacy_backoff_ms * 2).min(120);
                                continue;
                            }
                        }
                        if !data.is_empty()
                            || exited
                            || detected_agent_checked
                            || working_dir.is_some()
                        {
                            self.apply_runner_output_metadata_from(
                                &pane_id,
                                Some(endpoint),
                                working_dir,
                                detected_agent,
                                detected_agent_checked,
                                exited,
                                exit_code,
                            );
                        }
                        return ClientResponse::Terminal(TerminalChunk {
                            pane_id,
                            next_offset,
                            data,
                            exited,
                            exit_code,
                            last_command_exit_code,
                            total_history_lines,
                            history_oldest_seq,
                            history_generation,
                        });
                    }
                    Ok(RunnerResponse::Error { message }) => {
                        return ClientResponse::Error {
                            code: "runner_error".into(),
                            message,
                        };
                    }
                    Err(e) => return err_resp("runner_unreachable", e),
                    _ => {
                        return ClientResponse::Error {
                            code: "runner_protocol".into(),
                            message: "unexpected runner response".into(),
                        };
                    }
                }
            }
        }

        ClientResponse::Error {
            code: "pane_inactive".into(),
            message: format!("pane {pane_id} has no live runner"),
        }
    }

    pub(crate) fn record_runner_control_caps(&self, endpoint: &str, caps: Vec<String>) {
        self.runner_control_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(endpoint.to_string(), caps);
    }

    pub(crate) async fn ensure_runner_control_caps(&self, endpoint: &str) -> Vec<String> {
        if let Some(caps) = self
            .runner_control_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(endpoint)
            .cloned()
        {
            return caps;
        }
        if let Ok(RunnerResponse::HelloAck {
            control_capabilities,
            ..
        }) = send_runner_request(
            endpoint,
            &RunnerRequest::Hello {
                epoch: EPOCH,
                l0_supported: L0_SUPPORTED,
                protocol_version: PROTOCOL_VERSION,
                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                app_version: DAEMON_VERSION.to_string(),
                control_capabilities: default_control_capabilities(),
            },
        )
        .await
        {
            self.record_runner_control_caps(endpoint, control_capabilities.clone());
            return control_capabilities;
        }
        Vec::new()
    }

    pub(crate) fn terminal_scrollback_lines(&self) -> u32 {
        self.store
            .get_meta("terminal.scrollback_lines")
            .ok()
            .flatten()
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .map(clamp_scrollback_lines)
            .unwrap_or(DEFAULT_SCROLLBACK_LINES)
    }

    pub(crate) async fn handle_set_terminal_scrollback_lines(&self, lines: u32) -> ClientResponse {
        let clamped = clamp_scrollback_lines(lines);
        if let Err(e) = self
            .store
            .set_meta("terminal.scrollback_lines", &clamped.to_string())
        {
            return err_resp("storage", e);
        }
        // Broadcast live limit update to all local running panes whose runner supports
        // `scrollback_paging`; older runners are silently skipped.
        if let Ok(panes) = self.store.list_panes() {
            for pane in panes {
                if !pane.status.is_live() {
                    continue;
                }
                if self.peer_mesh_addr(&pane.server_id).is_some() {
                    continue;
                }
                let Some(endpoint) = pane.runner_socket.as_deref() else {
                    continue;
                };
                let caps = self.ensure_runner_control_caps(endpoint).await;
                if caps.iter().any(|c| c == CAP_SCROLLBACK_PAGING) {
                    let _ = send_runner_request(
                        endpoint,
                        &RunnerRequest::SetScrollbackLines { lines: clamped },
                    )
                    .await;
                }
            }
        }
        self.emit_event(
            "daemon.status",
            "local",
            format!("terminal scrollback limit set to {clamped} lines"),
            serde_json::json!({ "terminal_scrollback_lines": clamped }),
        );
        self.handle_get_status()
    }

    pub(crate) async fn handle_read_terminal_history(
        &self,
        pane_id: String,
        before_seq: Option<u64>,
        limit: u32,
        generation: Option<u64>,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::ReadTerminalHistory {
                        pane_id,
                        before_seq,
                        limit,
                        generation,
                    },
                )
                .await;
        }
        let Some(endpoint) = sess.runner_socket.as_deref() else {
            return ClientResponse::Error {
                code: "pane_inactive".into(),
                message: format!("pane {pane_id} has no live runner"),
            };
        };
        let caps = self.ensure_runner_control_caps(endpoint).await;
        if !caps.iter().any(|c| c == CAP_SCROLLBACK_PAGING) {
            return ClientResponse::Error {
                code: "unsupported".into(),
                message: "runner does not support scrollback_paging".into(),
            };
        }
        match send_runner_request(
            endpoint,
            &RunnerRequest::ReadHistory {
                before_seq,
                limit,
                generation,
            },
        )
        .await
        {
            Ok(RunnerResponse::HistoryPage {
                lines,
                total_history_lines,
                oldest_seq,
                history_generation,
                has_more,
            }) => ClientResponse::TerminalHistoryPage {
                lines,
                total_history_lines,
                oldest_seq,
                history_generation,
                has_more,
            },
            Ok(RunnerResponse::Error { message }) => ClientResponse::Error {
                code: "runner_error".into(),
                message,
            },
            Err(e) => err_resp("runner_unreachable", e),
            _ => ClientResponse::Error {
                code: "unsupported".into(),
                message: "runner does not support ReadHistory".into(),
            },
        }
    }

    pub(crate) async fn handle_search_terminal_history(
        &self,
        pane_id: String,
        query: String,
        case_sensitive: bool,
        max_matches: Option<u32>,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::SearchTerminalHistory {
                        pane_id,
                        query,
                        case_sensitive,
                        max_matches,
                    },
                )
                .await;
        }
        let Some(endpoint) = sess.runner_socket.as_deref() else {
            return ClientResponse::Error {
                code: "pane_inactive".into(),
                message: format!("pane {pane_id} has no live runner"),
            };
        };
        let caps = self.ensure_runner_control_caps(endpoint).await;
        if !caps.iter().any(|c| c == CAP_SCROLLBACK_PAGING) {
            return ClientResponse::Error {
                code: "unsupported".into(),
                message: "runner does not support scrollback_paging".into(),
            };
        }
        match send_runner_request(
            endpoint,
            &RunnerRequest::SearchHistory {
                query,
                case_sensitive,
                max_matches,
            },
        )
        .await
        {
            Ok(RunnerResponse::SearchMatches {
                matches,
                total_history_lines,
                oldest_seq,
                history_generation,
                truncated,
            }) => ClientResponse::TerminalHistorySearchMatches {
                matches,
                total_history_lines,
                oldest_seq,
                history_generation,
                truncated,
            },
            Ok(RunnerResponse::Error { message }) => ClientResponse::Error {
                code: "runner_error".into(),
                message,
            },
            Err(e) => err_resp("runner_unreachable", e),
            _ => ClientResponse::Error {
                code: "unsupported".into(),
                message: "runner does not support SearchHistory".into(),
            },
        }
    }

    pub(crate) async fn handle_write_terminal(
        &self,
        pane_id: String,
        data: Vec<u8>,
        is_forwarded: bool,
        internal: bool,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            return self
                .forward_request_to_peer(&peer_addr, ClientRequest::WriteTerminal { pane_id, data })
                .await;
        }
        let Some(endpoint) = sess.runner_socket.as_deref() else {
            return ClientResponse::Error {
                code: "pane_inactive".into(),
                message: format!("pane {pane_id} has no live runner"),
            };
        };
        if !internal {
            self.note_human_input(&pane_id);
        }
        match send_runner_request(
            endpoint,
            &RunnerRequest::WriteInput {
                data,
                internal,
                guard: None,
                write_token: None,
            },
        )
        .await
        {
            Ok(RunnerResponse::Ok) => ClientResponse::Ok {
                message: "written".into(),
            },
            Ok(RunnerResponse::Error { message }) => ClientResponse::Error {
                code: "runner_error".into(),
                message,
            },
            Err(e) => err_resp("runner_unreachable", e),
            _ => ClientResponse::Ok {
                message: "written".into(),
            },
        }
    }

    pub(crate) async fn handle_resize_terminal(
        &self,
        pane_id: String,
        cols: u16,
        rows: u16,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::ResizeTerminal {
                        pane_id,
                        cols,
                        rows,
                    },
                )
                .await;
        }
        let Some(endpoint) = sess.runner_socket.as_deref() else {
            return ClientResponse::Error {
                code: "pane_inactive".into(),
                message: format!("pane {pane_id} has no live runner"),
            };
        };
        match send_runner_request(endpoint, &RunnerRequest::Resize { cols, rows }).await {
            Ok(_) => ClientResponse::Ok {
                message: "resized".into(),
            },
            Err(e) => err_resp("runner_unreachable", e),
        }
    }
}

#[cfg(test)]
mod fu68_pane_causal_tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_pane(id: &str, server_id: &str, status: PaneStatus) -> PaneRecord {
        let now = Utc::now();
        PaneRecord {
            id: id.into(),
            title: "shell".into(),
            server_id: server_id.into(),
            workspace_id: "ws-1".into(),
            workspace_name: "ws-1".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            runtime: tmate_domain::RuntimeKind::LoginShell,
            agent_label: "Shell".into(),
            status,
            working_dir: "/tmp".into(),
            runner_id: Some("runner-1".into()),
            runner_socket: Some("/tmp/runner-1.sock".into()),
            runner_version: Some("0.4.0".into()),
            runner_pid: Some(1234),
            runner_vt_snapshot: Some(true),
            runner_started_at: Some(now),
            runner_build_mtime: Some(now),
            created_at: now,
            updated_at: now,
            version: 1,
            ..PaneRecord::default()
        }
    }

    #[tokio::test]
    async fn persist_local_pane_emits_causal_events_and_skips_transient_only_updates() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DaemonConfig::default_paths(true);
        cfg.data_dir = dir.path().join("data");
        cfg.config_dir = dir.path().join("config");
        cfg.ipc_endpoint = dir.path().join("tm.sock").display().to_string();
        cfg.mesh_listen_addr = "127.0.0.1:0".into();
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        let mut pane = sample_pane("pane-local-1", &engine.node_id, PaneStatus::Running);
        engine.persist_local_pane(&pane).unwrap();

        let empty_vv = tmate_domain::VersionVector::default();
        let events = engine.store.events_missing_for(&empty_vv).unwrap();
        let pane_events: Vec<_> = events.iter().filter(|e| e.entity_type == "pane").collect();
        assert_eq!(
            pane_events.len(),
            1,
            "initial create should emit one pane causal event"
        );
        assert_eq!(pane_events[0].entity_id, "pane-local-1");
        let decoded: PaneRecord = serde_json::from_str(&pane_events[0].payload_json).unwrap();
        assert!(
            decoded.runner_socket.is_none(),
            "transient runner_socket must be stripped"
        );
        assert!(
            decoded.runner_pid.is_none(),
            "transient runner_pid must be stripped"
        );

        // Transient-only diagnostic changes must NOT emit a causal event.
        pane.runner_pid = Some(9999);
        pane.runner_socket = Some("/tmp/runner-new.sock".into());
        pane.runner_version = Some("0.4.1".into());
        pane.updated_at = Utc::now();
        pane.version += 1;
        engine.persist_local_pane(&pane).unwrap();
        let events_after_transient = engine.store.events_missing_for(&empty_vv).unwrap();
        assert_eq!(
            events_after_transient
                .iter()
                .filter(|e| e.entity_type == "pane")
                .count(),
            1,
            "transient-only update must not append a causal event"
        );

        // Semantic status change (stop) MUST emit a new causal event.
        pane.status = PaneStatus::Completed;
        pane.runner_socket = None;
        pane.updated_at = Utc::now();
        pane.version += 1;
        engine.persist_local_pane(&pane).unwrap();
        let events_after_stop = engine.store.events_missing_for(&empty_vv).unwrap();
        let pane_events_after_stop: Vec<_> = events_after_stop
            .iter()
            .filter(|e| e.entity_type == "pane")
            .collect();
        assert_eq!(pane_events_after_stop.len(), 2);
        let stopped: PaneRecord =
            serde_json::from_str(&pane_events_after_stop[1].payload_json).unwrap();
        assert_eq!(stopped.status, PaneStatus::Completed);

        // Remote mirror writes must NEVER emit a local causal event.
        let remote = sample_pane("pane-remote-1", "node-other", PaneStatus::Running);
        engine.persist_remote_pane_mirror(&remote).unwrap();
        let events_after_mirror = engine.store.events_missing_for(&empty_vv).unwrap();
        assert_eq!(
            events_after_mirror
                .iter()
                .filter(|e| e.entity_type == "pane")
                .count(),
            2,
            "remote mirror write must not emit local causal event"
        );
    }

    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    /// The file's leading inner attributes (`#![...]`), whitespace removed, skipping comments and
    /// reading strings (plain and raw) as opaque so their text never ends or forms an attribute.
    fn header_inner_attributes(src: &str) -> Vec<String> {
        let b = src.as_bytes();
        let mut i = 0;
        let mut attrs = Vec::new();
        loop {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if b[i..].starts_with(b"//") {
                i += b[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .unwrap_or(b.len() - i);
            } else if b[i..].starts_with(b"/*") {
                let mut depth = 0;
                while i < b.len() {
                    if b[i..].starts_with(b"/*") {
                        depth += 1;
                        i += 2;
                    } else if b[i..].starts_with(b"*/") {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            } else if b[i..].starts_with(b"#![") {
                let start = i;
                let mut depth = 0;
                while i < b.len() {
                    match b[i] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        b'"' => {
                            i += 1;
                            while i < b.len() && b[i] != b'"' {
                                i += if b[i] == b'\\' { 2 } else { 1 };
                            }
                        }
                        b'r' if !b[i - 1].is_ascii_alphanumeric()
                            && b[i - 1] != b'_'
                            && b[i + 1..]
                                .iter()
                                .find(|&&c| c != b'#')
                                .is_some_and(|&c| c == b'"') =>
                        {
                            let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
                            let close: Vec<u8> = std::iter::once(b'"')
                                .chain(std::iter::repeat_n(b'#', hashes))
                                .collect();
                            i += 2 + hashes;
                            i += b[i..]
                                .windows(close.len())
                                .position(|w| w == close.as_slice())
                                .map_or(b.len() - i, |p| p + close.len() - 1);
                        }
                        _ => {}
                    }
                    i += 1;
                }
                i = i.min(b.len());
                let text = String::from_utf8_lossy(&b[start..i]);
                attrs.push(text.split_whitespace().collect());
            } else {
                return attrs;
            }
        }
    }

    /// Strip every `#[cfg(test)]`-annotated item (whether a `mod tests { ... }` block,
    /// single `fn` helper, or `mod tests;` declaration) while preserving all surrounding
    /// production code and 1-based line numbers.
    fn strip_cfg_test_items(src: &str) -> Vec<(usize, &str)> {
        // Whole-file test modules contain no production code. Only a real inner attribute in
        // the file header counts (before any item), never the same text inside another
        // attribute's string, a comment, or later in the file.
        if header_inner_attributes(src)
            .iter()
            .any(|a| a == "#![cfg(test)]")
        {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut skipping = false;
        let mut saw_open_brace = false;
        let mut brace_depth: i32 = 0;

        for (idx, line) in src.lines().enumerate() {
            let trimmed = line.trim();
            if !skipping {
                if trimmed == "#[cfg(test)]" || trimmed.starts_with("#[cfg(test)]") {
                    skipping = true;
                    saw_open_brace = false;
                    brace_depth = 0;
                    // Fall through in case the item starts on the same line.
                } else {
                    out.push((idx + 1, line));
                    continue;
                }
            }

            // Update brace depth while ignoring `//` comments, char literals, and string literals.
            let bytes = line.as_bytes();
            let mut i = 0;
            let mut in_str = false;
            let mut saw_semicolon_at_zero = false;
            while i < bytes.len() {
                if !in_str && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                    break;
                }
                if !in_str && bytes[i] == b'\'' {
                    // Skip char/byte literals like `'{'`, `'"'`, `'\''`, `'\\'`.
                    if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                        i += 4;
                        continue;
                    } else if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                        i += 3;
                        continue;
                    }
                }
                if bytes[i] == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
                    in_str = !in_str;
                } else if !in_str {
                    match bytes[i] {
                        b'{' => {
                            saw_open_brace = true;
                            brace_depth += 1;
                        }
                        b'}' => {
                            brace_depth -= 1;
                        }
                        b';' if !saw_open_brace => {
                            saw_semicolon_at_zero = true;
                        }
                        _ => {}
                    }
                }
                i += 1;
            }

            if (saw_open_brace && brace_depth <= 0) || saw_semicolon_at_zero {
                skipping = false;
                saw_open_brace = false;
                brace_depth = 0;
            }
        }
        out
    }

    #[test]
    fn only_a_header_cfg_test_attribute_skips_a_whole_file() {
        let whole = "//! Tests.\n\n#![cfg(test)]\n\nuse super::*;\nfn t() { x.upsert_pane(); }\n";
        assert!(strip_cfg_test_items(whole).is_empty());
        let later = "fn prod() { x.upsert_pane(); }\nconst S: &str = r\"\n#![cfg(test)]\n\";\n";
        // A multi-line raw doc attribute whose text contains the same line is not the attribute.
        let doc = "#![doc = r#\"\n#![cfg(test)]\n\"#]\nfn prod() { x.upsert_pane(); }\n";
        assert!(
            strip_cfg_test_items(doc)
                .iter()
                .any(|(_, l)| l.contains(".upsert_pane(")),
            "attribute text inside a raw doc string must not hide the file"
        );
        let after_attrs =
            "//! Tests.\n#![doc = \"a ] b\"]\n/* note */\n#![ cfg( test ) ]\nfn t() {}\n";
        assert!(strip_cfg_test_items(after_attrs).is_empty());
        assert!(
            strip_cfg_test_items(later)
                .iter()
                .any(|(_, l)| l.contains(".upsert_pane(")),
            "the attribute text after production code must not hide the file"
        );
    }

    #[test]
    fn daemon_never_calls_raw_upsert_pane_outside_helpers() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        let mut pane_hits = Vec::new();
        let mut ws_hits = Vec::new();
        let mut lib_saw_late_prod_fn = false;

        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let rel = file
                .strip_prefix(&src_dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let prod_lines = strip_cfg_test_items(&text);
            for (line_no, line) in prod_lines {
                if rel == "lib.rs" && line.contains("pub async fn run_daemon") {
                    lib_saw_late_prod_fn = true;
                }
                if line.contains(".upsert_pane(")
                    || line.contains(".upsert_mirror_pane_unless_deleted(")
                {
                    pane_hits.push(format!("{rel}:{line_no}"));
                }
                if line.contains(".upsert_workspace(")
                    || line.contains(".upsert_mirror_workspace_unless_deleted(")
                {
                    ws_hits.push(format!("{rel}:{line_no}"));
                }
            }
        }

        assert!(
            lib_saw_late_prod_fn,
            "strip_cfg_test_items must continue scanning production code after early #[cfg(test)] items in lib.rs"
        );
        assert_eq!(
            pane_hits.len(),
            2,
            "All production daemon pane writes must go through persist_local_pane or \
             persist_remote_pane_mirror; found raw .upsert_pane( at: {pane_hits:?}"
        );
        assert!(
            pane_hits
                .iter()
                .all(|h| h.starts_with("handlers/panes.rs:")),
            "Raw .upsert_pane( calls must live only inside handlers/panes.rs helpers, found: {pane_hits:?}"
        );
        assert_eq!(
            ws_hits.len(),
            2,
            "All production daemon workspace writes must go through persist_local_workspace or \
             persist_remote_workspace_mirror; found raw .upsert_workspace( at: {ws_hits:?}"
        );
        assert!(
            ws_hits
                .iter()
                .all(|h| h.starts_with("handlers/workspaces.rs:")),
            "Raw .upsert_workspace( calls must live only inside handlers/workspaces.rs helpers, found: {ws_hits:?}"
        );
    }

    /// Whole-record owner writes are reserved for brand-new panes. Every update must use
    /// `update_local_pane` so a snapshot read before an `.await` (runner probe, dispatch
    /// verify, respawn) can never revert a concurrent turn/version/`extra` change.
    #[test]
    fn owner_pane_updates_use_atomic_read_modify_write() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        let mut hits = Vec::new();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let rel = file
                .strip_prefix(&src_dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            for (line_no, line) in strip_cfg_test_items(&text) {
                if line.contains(".persist_local_pane(")
                    || line.contains(".insert_created_local_pane(")
                {
                    hits.push(format!("{rel}:{line_no}"));
                }
            }
        }
        assert_eq!(
            hits.len(),
            1,
            "only handle_create_pane may write a whole owner pane record; use \
             update_local_pane for updates. Found whole-record writes at: {hits:?}"
        );
        assert!(hits[0].starts_with("handlers/panes.rs:"), "{hits:?}");
    }
}

/// Deterministic interleaving regressions: a `ListPanes` runner probe snapshots the pane, then
/// awaits `GetInfo`; an agent hook persists meanwhile; the probe result must merge onto the
/// latest record instead of reverting it.
#[cfg(test)]
mod probe_interleave_tests {
    use super::*;
    use std::time::Duration;
    use tmate_protocol::{RunnerInfo, RunnerRequest, RunnerResponse};
    use tokio::sync::oneshot;

    async fn engine(dir: &std::path::Path) -> std::sync::Arc<TmatedEngine> {
        TmatedEngine::initialize(crate::DaemonConfig {
            data_dir: dir.join("data"),
            config_dir: dir.join("config"),
            ipc_endpoint: dir.join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("probe-interleave".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .expect("engine")
    }

    fn runner_endpoint(dir: &std::path::Path, tag: &str) -> String {
        #[cfg(unix)]
        {
            dir.join(format!("{tag}.sock"))
                .to_string_lossy()
                .into_owned()
        }
        #[cfg(windows)]
        {
            let _ = dir;
            format!(
                r"\\.\pipe\tmate-probe-interleave-{}-{tag}",
                std::process::id()
            )
        }
    }

    /// Serve exactly one `GetInfo`: signal `arrived`, then answer only after `release` fires.
    fn spawn_gated_runner(
        endpoint: String,
        pane_id: String,
        working_dir: String,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived_tx, arrived_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(&endpoint).expect("bind gated runner");
        #[cfg(windows)]
        let server = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)
            .expect("create gated runner pipe");
        tokio::spawn(async move {
            #[cfg(unix)]
            let mut stream = listener.accept().await.expect("accept").0;
            #[cfg(windows)]
            let mut stream = {
                server.connect().await.expect("connect");
                server
            };
            let req: RunnerRequest = read_frame(&mut stream).await.expect("read request");
            assert!(matches!(req, RunnerRequest::GetInfo));
            let _ = arrived_tx.send(());
            let _ = release_rx.await;
            let info = RunnerInfo {
                runner_id: format!("run-{pane_id}"),
                pane_id,
                pid: std::process::id(),
                command: "copilot".into(),
                working_dir,
                running: true,
                exit_code: None,
                total_bytes_written: 0,
                ring_start_offset: 0,
                detected_agent: Some("Copilot".into()),
                runner_version: None,
                executable_path: None,
                build_mtime: None,
                vt_snapshot_supported: false,
                started_at: None,
                agent_http_addr: None,
                agent_token: None,
                scrollback_limit: 0,
                total_history_lines: 0,
                history_oldest_seq: 0,
                history_generation: 0,
                human_input: None,
            };
            let _ = write_frame(&mut stream, &RunnerResponse::Info(Box::new(info))).await;
        });
        (arrived_rx, release_tx)
    }

    fn hook(engine: &TmatedEngine, pane: &str, raw: &str) {
        engine.process_agent_hook_event(&tmate_protocol::AgentHookEvent {
            pane_id: pane.to_string(),
            agent_kind: "copilot".to_string(),
            kind: tmate_agent_adapters::hooks::map_vendor_event_name(raw),
            raw_event_name: Some(raw.to_string()),
            ..Default::default()
        });
    }

    /// Seed a busy/idle shell-launched Copilot pane, start `ListPanes`, fire `hook_event` while
    /// the probe is parked, then release the probe (which reports a CWD change).
    async fn run_interleave(turn_active_before: bool, hook_event: &str) -> PaneRecord {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let pane_id = "pane-interleave";
        let endpoint = runner_endpoint(dir.path(), if turn_active_before { "b" } else { "i" });
        let (arrived, release) =
            spawn_gated_runner(endpoint.clone(), pane_id.into(), "/probe/new-cwd".into());
        let mut extra = serde_json::Map::new();
        extra.insert("future_field".into(), serde_json::json!("keep-me"));
        engine
            .persist_local_pane(&PaneRecord {
                id: pane_id.into(),
                server_id: "local".into(),
                workspace_id: "ws-interleave".into(),
                runtime: tmate_domain::RuntimeKind::LoginShell,
                status: if turn_active_before {
                    PaneStatus::Running
                } else {
                    PaneStatus::Idle
                },
                detected_agent: Some("Copilot".into()),
                agent_turn_active: turn_active_before,
                working_dir: "/old".into(),
                runner_socket: Some(endpoint),
                version: 1,
                extra,
                ..Default::default()
            })
            .unwrap();

        let list = tokio::spawn({
            let engine = engine.clone();
            async move { engine.handle_list_panes().await }
        });
        tokio::time::timeout(Duration::from_secs(10), arrived)
            .await
            .expect("probe reached runner")
            .unwrap();
        hook(&engine, pane_id, hook_event);
        let after_hook = engine.store.get_pane(pane_id).unwrap().unwrap();
        assert_eq!(after_hook.agent_turn_active, !turn_active_before);
        release.send(()).unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(10), list)
            .await
            .expect("list finished")
            .unwrap();

        let stored = engine.store.get_pane(pane_id).unwrap().unwrap();
        assert_eq!(stored.working_dir, "/probe/new-cwd", "probe delta applied");
        assert!(stored.version > after_hook.version, "version moves forward");
        assert_eq!(
            stored.extra.get("future_field"),
            Some(&serde_json::json!("keep-me")),
            "unknown fields survive the probe write"
        );
        let ClientResponse::Panes(panes) = resp else {
            panic!("unexpected list response");
        };
        let listed = panes.iter().find(|p| p.id == pane_id).unwrap();
        assert_eq!(listed.agent_turn_active, stored.agent_turn_active);
        stored
    }

    #[tokio::test]
    async fn probe_does_not_revive_turn_completed_during_await() {
        let stored = run_interleave(true, "agentStop").await;
        assert!(
            !stored.agent_turn_active,
            "stale busy snapshot must not win"
        );
        assert_eq!(stored.status, PaneStatus::Idle);
        assert!(stored.unread_completed);
    }

    #[tokio::test]
    async fn probe_does_not_drop_turn_started_during_await() {
        let stored = run_interleave(false, "userPromptSubmitted").await;
        assert!(stored.agent_turn_active, "stale idle snapshot must not win");
        assert_eq!(stored.status, PaneStatus::Running);
    }

    #[test]
    fn probe_delta_exit_never_overrides_explicit_close() {
        let mut closed = PaneRecord {
            status: PaneStatus::Completed,
            ..Default::default()
        };
        let out = RunnerProbeDelta {
            exited_status: Some(PaneStatus::Failed),
            ..Default::default()
        }
        .apply(&mut closed);
        assert!(!out.exited && !out.changed);
        assert_eq!(closed.status, PaneStatus::Completed);

        let mut busy = PaneRecord {
            status: PaneStatus::Running,
            runtime: tmate_domain::RuntimeKind::LoginShell,
            detected_agent: Some("Copilot".into()),
            agent_turn_active: true,
            active_tool: Some("bash".into()),
            ..Default::default()
        };
        let out = RunnerProbeDelta {
            exited_status: Some(PaneStatus::Failed),
            ..Default::default()
        }
        .apply(&mut busy);
        assert!(out.exited);
        assert!(!busy.agent_turn_active && busy.active_tool.is_none());
    }

    fn seed(engine: &TmatedEngine, pane: PaneRecord) -> PaneRecord {
        engine.persist_local_pane(&pane).unwrap();
        engine.store.get_pane(&pane.id).unwrap().unwrap()
    }

    fn busy_shell_copilot(id: &str, socket: Option<String>) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            server_id: "local".into(),
            workspace_id: format!("ws-{id}"),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            detected_agent: Some("Copilot".into()),
            agent_turn_active: true,
            active_tool: Some("bash".into()),
            working_dir: "/old".into(),
            runner_socket: socket,
            version: 1,
            ..Default::default()
        }
    }

    fn team_with_member(engine: &TmatedEngine, pane_id: &str) {
        engine
            .store
            .upsert_team(&tmate_domain::Team {
                id: "team-t".into(),
                name: "t".into(),
                members: vec![tmate_domain::TeamMember {
                    id: "m1".into(),
                    server_id: "local".into(),
                    workspace_id: format!("ws-{pane_id}"),
                    pane_id: Some(pane_id.into()),
                    alias: "a".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
    }

    fn team_member_count(engine: &TmatedEngine) -> usize {
        engine
            .store
            .list_teams()
            .unwrap()
            .into_iter()
            .find(|t| t.id == "team-t")
            .map(|t| t.members.len())
            .unwrap_or(0)
    }

    /// Lead finding A: a probe that changes nothing must still answer with the latest record,
    /// not the snapshot taken before its `.await`.
    #[tokio::test]
    async fn no_change_probe_lists_latest_record_after_interleaved_turn_end() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let pane_id = "pane-nochange";
        let endpoint = runner_endpoint(dir.path(), "nc");
        let (arrived, release) =
            spawn_gated_runner(endpoint.clone(), pane_id.into(), "/old".into());
        let mut pane = busy_shell_copilot(pane_id, Some(endpoint));
        pane.active_tool = None;
        seed(&engine, pane);

        let list = tokio::spawn({
            let engine = engine.clone();
            async move { engine.handle_list_panes().await }
        });
        tokio::time::timeout(Duration::from_secs(10), arrived)
            .await
            .unwrap()
            .unwrap();
        hook(&engine, pane_id, "agentStop");
        let after_hook = engine.store.get_pane(pane_id).unwrap().unwrap();
        release.send(()).unwrap();
        let ClientResponse::Panes(panes) = tokio::time::timeout(Duration::from_secs(10), list)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("unexpected list response");
        };
        let listed = panes.iter().find(|p| p.id == pane_id).unwrap();
        assert!(
            !listed.agent_turn_active,
            "stale busy snapshot leaked into ListPanes"
        );
        assert_eq!(listed.status, PaneStatus::Idle);
        assert_eq!(
            listed.version, after_hook.version,
            "no-change probe must not write"
        );
        assert_eq!(
            engine.store.get_pane(pane_id).unwrap().unwrap().version,
            after_hook.version
        );
    }

    /// Lead finding B / review P3-3: observations from a replaced runner A (output metadata,
    /// delayed exit, dispatch verify failure) never close or alter the pane runner B now serves.
    #[tokio::test]
    async fn stale_runner_observations_never_close_a_pane_served_by_its_successor() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let pane_id = "pane-successor";
        let before = seed(
            &engine,
            busy_shell_copilot(pane_id, Some("/run/b.sock".into())),
        );
        team_with_member(&engine, pane_id);

        engine.apply_runner_output_metadata_from(
            pane_id,
            Some("/run/a.sock"),
            Some("/a/cwd".into()),
            None,
            true,
            true,
            Some(1),
        );
        assert!(!engine.close_pane_after_dead_runner(pane_id, Some("/run/a.sock")));
        assert!(!engine.close_pane_after_dead_runner(pane_id, None));

        let after = engine.store.get_pane(pane_id).unwrap().unwrap();
        assert_eq!(after.status, PaneStatus::Running);
        assert_eq!(after.version, before.version);
        assert_eq!(after.working_dir, "/old");
        assert!(after.agent_turn_active);
        assert_eq!(team_member_count(&engine), 1, "member must not be pruned");

        // The same failure observed on the runner the pane is actually bound to does close it.
        assert!(engine.close_pane_after_dead_runner(pane_id, Some("/run/b.sock")));
        let closed = engine.store.get_pane(pane_id).unwrap().unwrap();
        assert_eq!(closed.status, PaneStatus::Completed);
        assert!(!closed.agent_turn_active && closed.active_tool.is_none());
        assert_eq!(team_member_count(&engine), 0);
        // ...and a second, delayed failure is a no-op.
        assert!(!engine.close_pane_after_dead_runner(pane_id, Some("/run/b.sock")));
    }

    /// Review P2-A: stopping a busy pane answers with exactly the persisted, normalized record.
    #[tokio::test]
    async fn stop_busy_pane_returns_the_normalized_persisted_record() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let pane_id = "pane-stop-busy";
        seed(&engine, busy_shell_copilot(pane_id, None));
        let ClientResponse::Pane(resp) = engine.handle_stop_pane(pane_id.into(), false).await
        else {
            panic!("stop failed");
        };
        let stored = engine.store.get_pane(pane_id).unwrap();
        assert_eq!(resp.status, PaneStatus::Completed);
        assert!(!resp.agent_turn_active && resp.active_tool.is_none());
        assert!(stored.is_none(), "a confirmed close retires the record");
        assert!(
            engine
                .store
                .has_causal_event("pane_deleted", pane_id)
                .unwrap()
        );
        let ClientResponse::Error { code, .. } =
            engine.handle_stop_pane("pane-missing".into(), false).await
        else {
            panic!("missing pane must not report success");
        };
        assert_eq!(code, "not_found");
    }

    /// Review P1-3: a scan that finds no agent is a confirmed exit only after an agent was seen
    /// on the same runner; incomplete scans and unseen runners are unknown and change nothing.
    #[tokio::test]
    async fn agent_scan_absence_clears_turn_only_when_confirmed_on_same_runner() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let pane_id = "pane-scan";
        let sock = Some("/run/s.sock");
        // Agent known only from hooks (never seen by the scanner on this runner).
        let before = seed(&engine, busy_shell_copilot(pane_id, sock.map(Into::into)));
        engine.apply_runner_output_metadata_from(pane_id, sock, None, None, true, false, None);
        let p = engine.store.get_pane(pane_id).unwrap().unwrap();
        assert!(
            p.agent_turn_active && p.detected_agent.is_some(),
            "unknown absence"
        );
        assert_eq!(p.version, before.version);

        // Incomplete scan (reported as unchecked) after the agent was seen: still unknown.
        engine.apply_runner_output_metadata_from(
            pane_id,
            sock,
            None,
            Some("Copilot".into()),
            true,
            false,
            None,
        );
        engine.apply_runner_output_metadata_from(pane_id, sock, None, None, false, false, None);
        let p = engine.store.get_pane(pane_id).unwrap().unwrap();
        assert!(
            p.agent_turn_active,
            "a transient miss must not end the turn"
        );

        // Seen on another runner does not count for this one.
        engine.apply_runner_output_metadata_from(
            pane_id,
            Some("/run/other.sock"),
            None,
            None,
            true,
            false,
            None,
        );
        assert!(
            engine
                .store
                .get_pane(pane_id)
                .unwrap()
                .unwrap()
                .agent_turn_active
        );

        // Complete scan on the same runner after a positive sighting: confirmed agent exit.
        engine.apply_runner_output_metadata_from(pane_id, sock, None, None, true, false, None);
        let p = engine.store.get_pane(pane_id).unwrap().unwrap();
        assert!(!p.agent_turn_active && p.active_tool.is_none());
        assert!(p.detected_agent.is_none());
        assert_eq!(
            p.status,
            PaneStatus::Running,
            "the shell pane itself stays live"
        );
    }

    /// Review P3-1: a storage failure is distinguishable from "nothing changed"; no cleanup
    /// (team prune) runs and stop reports an error instead of a false success.
    #[tokio::test]
    async fn storage_failure_is_reported_and_skips_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let pane_id = "pane-storage-fail";
        seed(
            &engine,
            busy_shell_copilot(pane_id, Some("/run/s.sock".into())),
        );
        team_with_member(&engine, pane_id);
        let db = engine
            .store
            .db_path()
            .expect("file-backed store")
            .to_path_buf();
        let side = rusqlite::Connection::open(&db).unwrap();
        side.execute_batch(
            "CREATE TRIGGER inject_pane_write_failure BEFORE INSERT ON panes \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();

        assert!(matches!(
            engine.update_local_pane(pane_id, |cur| {
                cur.title = "x".into();
                true
            }),
            PaneUpdate::Failed(_)
        ));
        assert!(matches!(
            engine.update_local_pane(pane_id, |_| false),
            PaneUpdate::Unchanged(_)
        ));
        assert!(matches!(
            engine.update_local_pane("pane-nope", |_| true),
            PaneUpdate::Missing
        ));

        assert!(!engine.close_pane_after_dead_runner(pane_id, Some("/run/s.sock")));
        engine.apply_runner_output_metadata_from(
            pane_id,
            Some("/run/s.sock"),
            None,
            None,
            false,
            true,
            Some(1),
        );
        let ClientResponse::Error { code, .. } =
            engine.handle_stop_pane(pane_id.into(), false).await
        else {
            panic!("stop must not report success when nothing was persisted");
        };
        assert_eq!(code, "storage");
        assert_eq!(
            team_member_count(&engine),
            1,
            "no cleanup after a failed write"
        );
        let stored = engine.store.get_pane(pane_id).unwrap().unwrap();
        assert_eq!(stored.status, PaneStatus::Running);
        assert_eq!(stored.runner_socket.as_deref(), Some("/run/s.sock"));

        side.execute_batch("DROP TRIGGER inject_pane_write_failure;")
            .unwrap();
    }
}

#[cfg(test)]
mod host_shell_integration_tests {
    use super::wants_host_shell_integration;
    use tmate_domain::RuntimeKind;

    /// A Login Shell run inside a Dev Container must not get host rc wrappers / env files
    /// (the host process is the container engine), whichever way the container is selected.
    #[test]
    fn containerized_login_shells_skip_host_shell_integration() {
        assert!(wants_host_shell_integration(
            RuntimeKind::LoginShell,
            false,
            &[]
        ));
        assert!(!wants_host_shell_integration(
            RuntimeKind::LoginShell,
            true,
            &[]
        ));
        assert!(!wants_host_shell_integration(
            RuntimeKind::DevContainer,
            false,
            &[]
        ));
        assert!(!wants_host_shell_integration(
            RuntimeKind::LoginShell,
            false,
            &["-c".to_string()]
        ));
        assert!(!wants_host_shell_integration(
            RuntimeKind::CopilotCli,
            false,
            &[]
        ));
    }
}
/// Review round 3 (P2): a live runner whose pane record is final must be neither terminated nor
/// revived on daemon reattach (zero-disruption upgrades, AGENTS.md §1).
#[cfg(test)]
mod reattach_conflict_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tmate_protocol::{
        EPOCH, L0_SUPPORTED, L0_VERSION, PROTOCOL_VERSION, RunnerDescriptor, RunnerInfo,
        RunnerRequest, RunnerResponse,
    };

    async fn engine(dir: &std::path::Path) -> std::sync::Arc<TmatedEngine> {
        TmatedEngine::initialize(crate::DaemonConfig {
            data_dir: dir.join("data"),
            config_dir: dir.join("config"),
            ipc_endpoint: dir.join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("reattach-conflict".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .expect("engine")
    }

    fn runner_endpoint(dir: &std::path::Path, tag: &str) -> String {
        #[cfg(unix)]
        {
            dir.join(format!("{tag}.sock"))
                .to_string_lossy()
                .into_owned()
        }
        #[cfg(windows)]
        {
            let _ = dir;
            format!(
                r"\\.\pipe\tmate-reattach-conflict-{}-{tag}",
                std::process::id()
            )
        }
    }

    struct FakeRunner {
        terminated: Arc<AtomicBool>,
        requests: Arc<AtomicUsize>,
    }

    /// A still-running runner answering `Hello` / `GetInfo` and recording any `Terminate`.
    fn spawn_live_runner(endpoint: String, pane_id: String) -> FakeRunner {
        let terminated = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let (term, reqs) = (terminated.clone(), requests.clone());
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(&endpoint).expect("bind fake runner");
        #[cfg(windows)]
        let mut server = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)
            .expect("create fake runner pipe");
        tokio::spawn(async move {
            loop {
                #[cfg(unix)]
                let mut stream = match listener.accept().await {
                    Ok((s, _)) => s,
                    Err(_) => return,
                };
                #[cfg(windows)]
                let mut stream = {
                    if server.connect().await.is_err() {
                        return;
                    }
                    let next = tokio::net::windows::named_pipe::ServerOptions::new()
                        .create(&endpoint)
                        .expect("next pipe instance");
                    std::mem::replace(&mut server, next)
                };
                let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await else {
                    continue;
                };
                reqs.fetch_add(1, Ordering::SeqCst);
                let resp = match req {
                    RunnerRequest::Hello { .. } => RunnerResponse::HelloAck {
                        epoch: EPOCH,
                        l0_version: L0_VERSION,
                        l0_supported: L0_SUPPORTED,
                        protocol_version: PROTOCOL_VERSION,
                        min_supported_protocol: PROTOCOL_VERSION,
                        app_version: String::new(),
                        control_capabilities: Vec::new(),
                        runner_id: format!("run-{pane_id}"),
                    },
                    RunnerRequest::Terminate => {
                        term.store(true, Ordering::SeqCst);
                        RunnerResponse::Ok
                    }
                    _ => RunnerResponse::Info(Box::new(RunnerInfo {
                        runner_id: format!("run-{pane_id}"),
                        pane_id: pane_id.clone(),
                        pid: std::process::id(),
                        command: "bash".into(),
                        working_dir: "/".into(),
                        running: true,
                        exit_code: None,
                        total_bytes_written: 0,
                        ring_start_offset: 0,
                        detected_agent: None,
                        runner_version: None,
                        executable_path: None,
                        build_mtime: None,
                        vt_snapshot_supported: false,
                        started_at: None,
                        agent_http_addr: None,
                        agent_token: None,
                        scrollback_limit: 0,
                        total_history_lines: 0,
                        history_oldest_seq: 0,
                        history_generation: 0,
                        human_input: None,
                    })),
                };
                let _ = write_frame(&mut stream, &resp).await;
            }
        });
        FakeRunner {
            terminated,
            requests,
        }
    }

    /// Restart a daemon over a final pane record whose runner is still alive.
    async fn restart_over_closed_record(
        tag: &str,
        record_socket_matches: bool,
    ) -> (PaneRecord, FakeRunner, Vec<DaemonEvent>) {
        let dir = tempfile::tempdir().unwrap();
        let pane_id = format!("pane-{tag}");
        let endpoint = runner_endpoint(dir.path(), tag);
        {
            let first = engine(dir.path()).await;
            first
                .persist_local_pane(&PaneRecord {
                    id: pane_id.clone(),
                    server_id: "local".into(),
                    workspace_id: "ws-conflict".into(),
                    runtime: tmate_domain::RuntimeKind::LoginShell,
                    status: PaneStatus::Completed,
                    runner_id: Some(format!("run-{pane_id}")),
                    // Misjudged exit keeps the socket; an explicit StopPane clears it.
                    runner_socket: record_socket_matches.then(|| endpoint.clone()),
                    version: 3,
                    ..Default::default()
                })
                .unwrap();
        }
        let runners = dir.path().join("data").join("runners");
        std::fs::create_dir_all(&runners).unwrap();
        std::fs::write(
            runners.join(format!("run-{pane_id}.json")),
            serde_json::to_string(&RunnerDescriptor {
                runner_id: format!("run-{pane_id}"),
                pane_id: pane_id.clone(),
                endpoint: endpoint.clone(),
                pid: std::process::id(),
                command: "bash".into(),
                working_dir: "/".into(),
                agent_http_addr: None,
                agent_token: None,
            })
            .unwrap(),
        )
        .unwrap();
        let runner = spawn_live_runner(endpoint, pane_id.clone());

        let restarted = engine(dir.path()).await;
        let stored = restarted.store.get_pane(&pane_id).unwrap().unwrap();
        let events = restarted
            .event_history
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.entity_id == pane_id)
            .cloned()
            .collect();
        (stored, runner, events)
    }

    #[tokio::test]
    async fn misjudged_exit_keeps_runner_alive_and_records_conflict() {
        let (stored, runner, events) = restart_over_closed_record("misjudged", true).await;
        assert!(
            runner.requests.load(Ordering::SeqCst) >= 2,
            "Hello + GetInfo"
        );
        assert!(
            !runner.terminated.load(Ordering::SeqCst),
            "a non-live record alone must never terminate a running runner"
        );
        assert_eq!(stored.status, PaneStatus::Completed, "record not revived");
        assert_eq!(stored.version, 3);
        let conflict = events
            .iter()
            .find(|e| e.event_type == "runner.conflict")
            .expect("conflict surfaced");
        assert_eq!(conflict.payload["runner_socket_matches"], true);
        assert!(!events.iter().any(|e| e.event_type == "runner.reattached"));
    }

    #[tokio::test]
    async fn explicitly_closed_pane_is_not_revived_by_leftover_runner() {
        let (stored, runner, events) = restart_over_closed_record("closed", false).await;
        assert!(!runner.terminated.load(Ordering::SeqCst));
        assert_eq!(stored.status, PaneStatus::Completed);
        assert_eq!(stored.runner_socket, None);
        assert_eq!(stored.version, 3);
        let conflict = events
            .iter()
            .find(|e| e.event_type == "runner.conflict")
            .expect("conflict surfaced");
        assert_eq!(conflict.payload["runner_socket_matches"], false);
    }
}
