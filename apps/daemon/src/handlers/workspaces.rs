use crate::*;

/// The `updated_at` stamp for an owner-side update of an existing workspace record: the wall
/// clock, but always strictly after the previous stamp, so a wall clock stepped back (NTP)
/// never makes a valid update look older to mirrors and Desktop, which drop older records.
pub(crate) fn next_monotonic_updated_at(prev: DateTime<Utc>) -> DateTime<Utc> {
    monotonic_after(prev, Utc::now())
}

fn monotonic_after(prev: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    now.max(prev + chrono::Duration::milliseconds(1))
}

impl TmatedEngine {
    /// Owner-side update of an existing workspace: re-read, change (`update` returns whether
    /// anything changed; it is then stamped with [`next_monotonic_updated_at`]), persist and
    /// append the `"workspace"` causal event all in one storage transaction, so concurrent
    /// owner updates (rename, lead/name sync, layout, settings) never act on a stale copy.
    /// Skips the write if the record is no longer owned by `primary_server_id`.
    /// `update` runs under the store lock: read everything it needs beforehand.
    pub(crate) fn update_local_workspace(
        &self,
        workspace_id: &str,
        primary_server_id: &str,
        update: impl FnOnce(&mut tmate_domain::WorkspaceRecord) -> bool,
    ) -> Result<Option<(tmate_domain::WorkspaceRecord, bool)>, tmate_storage::StorageError> {
        self.store
            .update_workspace_atomic(workspace_id, Some(&self.node_id), |ws| {
                if ws.primary_server_id != primary_server_id || !update(ws) {
                    return false;
                }
                ws.updated_at = next_monotonic_updated_at(ws.updated_at);
                true
            })
    }

    /// Persist an owner-local workspace record and append a `"workspace"` causal event.
    pub(crate) fn persist_local_workspace(
        &self,
        ws: &tmate_domain::WorkspaceRecord,
    ) -> Result<(), tmate_storage::StorageError> {
        self.store.upsert_workspace(ws)?;
        if self.is_local_server_id(&ws.primary_server_id)
            && let Ok(payload) = serde_json::to_string(ws)
        {
            let _ =
                self.store
                    .append_local_causal_event(&self.node_id, "workspace", &ws.id, &payload);
        }
        Ok(())
    }

    /// Persist a mirrored workspace belonging to a remote peer without emitting a causal event.
    /// Call with [`tmate_storage::Store::lock_server_bindings`] held (Team rebind reads bindings).
    /// A workspace the owner already deleted is never revived by a late response or snapshot.
    pub(crate) fn persist_remote_workspace_mirror(
        &self,
        ws: &tmate_domain::WorkspaceRecord,
    ) -> Result<(), tmate_storage::StorageError> {
        let owner = self.mirror_owner_node_id(&ws.primary_server_id);
        self.persist_remote_workspace_mirror_from(ws, owner.as_deref())
    }

    /// [`Self::persist_remote_workspace_mirror`] with a known owner `NodeId`.
    pub(crate) fn persist_remote_workspace_mirror_from(
        &self,
        ws: &tmate_domain::WorkspaceRecord,
        owner_node_id: Option<&str>,
    ) -> Result<(), tmate_storage::StorageError> {
        if self
            .store
            .upsert_mirror_workspace_unless_deleted(ws, owner_node_id)?
        {
            // A Team that arrived before this mirror still names the peer's key; move it here.
            self.mesh.rebind_teams_referencing_mirror(None, &ws.id);
        }
        Ok(())
    }

    /// Mesh node that owns records hosted on `server_id`, used to accept only the owner's
    /// tombstones. `None` when the server is unknown (any origin's tombstone then counts).
    pub(crate) fn mirror_owner_node_id(&self, server_id: &str) -> Option<String> {
        self.store
            .get_server(server_id)
            .ok()
            .flatten()
            .and_then(|s| s.node_id)
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
    }

    /// Delete an owner-local workspace and its panes and emit a `"workspace_deleted"` tombstone.
    pub(crate) fn delete_local_workspace_and_panes(
        &self,
        workspace_id: &str,
    ) -> Result<usize, tmate_storage::StorageError> {
        let is_owner = self
            .store
            .get_workspace(workspace_id)
            .ok()
            .flatten()
            .is_none_or(|ws| self.is_local_server_id(&ws.primary_server_id));
        let deleted = self.store.delete_workspace_and_panes(workspace_id)?;
        if is_owner {
            let _ = self.store.append_local_causal_event(
                &self.node_id,
                "workspace_deleted",
                workspace_id,
                "{}",
            );
        }
        Ok(deleted)
    }

    pub(crate) async fn handle_list_workspace_files(
        &self,
        working_dir: String,
        server_id: Option<String>,
        subpath: Option<String>,
        max_entries: Option<usize>,
        is_forwarded: bool,
    ) -> ClientResponse {
        if !is_forwarded
            && let Some(sid) = server_id.as_deref()
            && let Some(peer_addr) = self.peer_mesh_addr(sid)
        {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::ListWorkspaceFiles {
                        working_dir,
                        server_id: Some("local".into()),
                        subpath,
                        max_entries,
                    },
                )
                .await;
        }
        let cap = max_entries.unwrap_or(400);
        let result = match subpath.as_deref() {
            Some(sub) => list_workspace_dir(Path::new(&working_dir), sub, cap),
            None => list_workspace_files(Path::new(&working_dir), cap),
        };
        match result {
            Ok(entries) => ClientResponse::WorkspaceFiles(
                entries
                    .into_iter()
                    .map(|e| WorkspaceFileEntry {
                        relative_path: e.relative_path,
                        is_dir: e.is_dir,
                        size_bytes: e.size_bytes,
                    })
                    .collect(),
            ),
            Err(e) => err_resp("workspace_files", e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_watch_workspace_files(
        &self,
        workspace_id: String,
        working_dir: String,
        server_id: Option<String>,
        rel_dir: String,
        viewer_id: String,
        viewer_node_id: Option<String>,
        lease_secs: Option<u64>,
        is_forwarded: bool,
    ) -> ClientResponse {
        if !is_forwarded
            && let Some(sid) = server_id.as_deref()
            && let Some(peer_addr) = self.peer_mesh_addr(sid)
        {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::WatchWorkspaceFiles {
                        workspace_id,
                        working_dir,
                        server_id: Some("local".into()),
                        rel_dir,
                        viewer_id,
                        viewer_node_id: Some(self.node_id.clone()),
                        lease_secs,
                    },
                )
                .await;
        }
        let resolved_working_dir = if !working_dir.trim().is_empty() {
            working_dir
        } else if let Ok(Some(ws)) = self.store.get_workspace(&workspace_id) {
            ws.root_path
        } else {
            return err_resp(
                "workspace_watch",
                "working_dir or known workspace_id required",
            );
        };
        let Some(fw) = self.file_watcher.get() else {
            return err_resp("workspace_watch", "file watcher not initialized");
        };
        let effective_viewer_node = if is_forwarded {
            viewer_node_id.filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        match fw.watch(
            &workspace_id,
            Path::new(&resolved_working_dir),
            &rel_dir,
            &viewer_id,
            effective_viewer_node,
            lease_secs,
        ) {
            Ok(norm_rel) => ClientResponse::Ok {
                message: format!("watching {workspace_id}:{norm_rel}"),
            },
            Err(msg) => ClientResponse::Error {
                code: if msg.contains("limit reached") {
                    "watch_limit_reached".into()
                } else {
                    "workspace_watch".into()
                },
                message: msg,
            },
        }
    }

    pub(crate) async fn handle_unwatch_workspace_files(
        &self,
        workspace_id: String,
        server_id: Option<String>,
        rel_dir: String,
        viewer_id: String,
        viewer_node_id: Option<String>,
        is_forwarded: bool,
    ) -> ClientResponse {
        if !is_forwarded
            && let Some(sid) = server_id.as_deref()
            && let Some(peer_addr) = self.peer_mesh_addr(sid)
        {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::UnwatchWorkspaceFiles {
                        workspace_id,
                        server_id: Some("local".into()),
                        rel_dir,
                        viewer_id,
                        viewer_node_id: Some(self.node_id.clone()),
                    },
                )
                .await;
        }
        let effective_viewer_node = if is_forwarded {
            viewer_node_id.filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        if let Some(fw) = self.file_watcher.get() {
            fw.unwatch(&workspace_id, &rel_dir, &viewer_id, effective_viewer_node);
        }
        ClientResponse::Ok {
            message: "unwatched".into(),
        }
    }

    pub(crate) fn dispatch_workspace_files_invalidation(
        &self,
        inv: crate::file_watcher::WatchInvalidation,
    ) {
        if inv.has_local_viewer {
            self.emit_event(
                "workspace.files_changed",
                &inv.workspace_id,
                format!("Files changed in {}:{}", inv.workspace_id, inv.rel_dir),
                serde_json::json!({
                    "workspace_id": inv.workspace_id,
                    "rel_dir": inv.rel_dir,
                }),
            );
        }
        for remote_node_id in inv.remote_viewer_nodes {
            if let Some(peer_addr) = self.peer_mesh_addr(&remote_node_id) {
                let mesh = self.mesh.clone();
                let frame = MeshFrame::WorkspaceFilesChanged {
                    workspace_id: inv.workspace_id.clone(),
                    rel_dir: inv.rel_dir.clone(),
                };
                tokio::spawn(async move {
                    if let Err(err) = mesh.send_frame(&peer_addr, &frame).await {
                        tracing::debug!(
                            peer = %peer_addr,
                            %err,
                            "failed to push workspace.files_changed invalidation to remote viewer"
                        );
                    }
                });
            }
        }
    }

    pub(crate) async fn handle_read_workspace_file(
        &self,
        working_dir: String,
        server_id: Option<String>,
        relative_path: String,
        is_forwarded: bool,
    ) -> ClientResponse {
        if !is_forwarded
            && let Some(sid) = server_id.as_deref()
            && let Some(peer_addr) = self.peer_mesh_addr(sid)
        {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::ReadWorkspaceFile {
                        working_dir,
                        server_id: Some("local".into()),
                        relative_path,
                    },
                )
                .await;
        }
        match read_workspace_file_safe(Path::new(&working_dir), &relative_path) {
            Ok(f) => ClientResponse::WorkspaceFileContent(WorkspaceFileContent {
                relative_path: f.relative_path,
                content: f.content,
                truncated: f.truncated,
                size_bytes: f.size_bytes,
            }),
            Err(e) => err_resp("workspace_read", e),
        }
    }

    pub(crate) async fn handle_get_workspace_diff(
        &self,
        working_dir: String,
        server_id: Option<String>,
        is_forwarded: bool,
    ) -> ClientResponse {
        if !is_forwarded
            && let Some(sid) = server_id.as_deref()
            && let Some(peer_addr) = self.peer_mesh_addr(sid)
        {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::GetWorkspaceDiff {
                        working_dir,
                        server_id: Some("local".into()),
                    },
                )
                .await;
        }
        match collect_workspace_diffs(Path::new(&working_dir)) {
            Ok(diffs) => ClientResponse::WorkspaceDiff(
                diffs
                    .into_iter()
                    .map(|d| RepoDiffFile {
                        repo: d.repo,
                        relative_path: d.relative_path,
                        status: d.status,
                        diff_text: d.diff_text,
                    })
                    .collect(),
            ),
            Err(e) => err_resp("workspace_diff", e),
        }
    }

    pub(crate) async fn handle_inspect_devcontainer(
        &self,
        working_dir: String,
        server_id: Option<String>,
        is_forwarded: bool,
    ) -> ClientResponse {
        if !is_forwarded
            && let Some(sid) = server_id.as_deref()
            && let Some(peer_addr) = self.peer_mesh_addr(sid)
        {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::InspectDevContainer {
                        working_dir,
                        server_id: Some("local".into()),
                    },
                )
                .await;
        }
        let engine = self.store.get_server("local").ok().flatten().and_then(|s| {
            s.capabilities
                .preferred_container_engine()
                .map(str::to_string)
        });
        let dir_clone = working_dir.clone();
        let info = tokio::task::spawn_blocking(move || {
            inspect_workspace_devcontainer(Path::new(&dir_clone), engine.as_deref())
        })
        .await;
        match info {
            Ok(i) => ClientResponse::DevContainerInfo(DevContainerInfoView {
                detected: i.detected,
                config_path: i.config_path,
                name: i.name,
                image: i.image,
                workspace_folder: i.workspace_folder,
                remote_user: i.remote_user,
                forward_ports: i.forward_ports,
                container_engine: i.container_engine,
                running_container: i.running_container,
            }),
            Err(e) => err_resp("devcontainer_inspect", e),
        }
    }

    /// Merge a scan of `existing`'s root into its latest stored record, atomically. Refused
    /// (the scan handed back) when the stored root no longer matches the scanned one: a Lead
    /// `cd` committed after `existing` was picked, and the stale scan must not move the
    /// workspace back nor restore its old unpinned name.
    pub(crate) fn merge_scan_into_local_workspace(
        &self,
        existing: &tmate_domain::WorkspaceRecord,
        scanned: tmate_domain::WorkspaceRecord,
        explicit_name: bool,
    ) -> ScanMerge {
        let target = tmate_storage::Store::normalize_workspace_path(&scanned.root_path);
        let mut scanned = Some(scanned);
        let merged =
            self.update_local_workspace(&existing.id, &existing.primary_server_id, |cur| {
                if tmate_storage::Store::normalize_workspace_path(&cur.root_path) != target {
                    return false;
                }
                let Some(mut next) = scanned.take() else {
                    return false;
                };
                next.id = std::mem::take(&mut cur.id);
                next.workspace_num = cur.workspace_num;
                next.primary_server_id = std::mem::take(&mut cur.primary_server_id);
                next.lead_pane_id = cur.lead_pane_id.take();
                next.auto_checkpoint_enabled = cur.auto_checkpoint_enabled;
                next.tab_layouts = std::mem::take(&mut cur.tab_layouts);
                if explicit_name {
                    next.name_pinned = true;
                } else {
                    next.name_pinned = cur.name_pinned;
                    if cur.name_pinned {
                        next.name = std::mem::take(&mut cur.name);
                    }
                }
                next.extra = std::mem::take(&mut cur.extra);
                next.updated_at = cur.updated_at;
                *cur = next;
                true
            });
        match merged {
            Ok(Some((ws, true))) => ScanMerge::Merged(ws),
            // Still ours, so the merge itself declined: the root moved.
            Ok(Some((ws, false))) => match scanned {
                Some(scanned) if ws.primary_server_id == existing.primary_server_id => {
                    ScanMerge::RootMoved(scanned)
                }
                _ => ScanMerge::Response(Box::new(not_workspace_owner(&ws))),
            },
            Ok(None) => ScanMerge::Response(Box::new(ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {} not found", existing.id),
            })),
            Err(e) => ScanMerge::Response(Box::new(err_resp("storage", e))),
        }
    }

    pub(crate) fn handle_scan_workspace(
        &self,
        server_id: String,
        root_path: String,
        name: Option<String>,
    ) -> ClientResponse {
        let server_id = self.canonical_server_id(&server_id);
        if self.path_is_being_deleted(&root_path) {
            return ClientResponse::Error {
                code: "busy".into(),
                message: format!("{root_path} is inside a worktree being deleted"),
            };
        }
        let explicit_name = name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some();
        match scan_workspace(&server_id, &root_path, name) {
            Ok(mut ws) => {
                // A concurrent Lead `cd` may move the picked workspace away from the scanned
                // root before the merge commits: pick again from the latest state, exactly as
                // if the scan had run after the `cd`.
                let mut attempts = 0;
                loop {
                    let existing = self.pick_workspace_for_path(&server_id, &ws.root_path);
                    if let Some(existing) = existing
                        .as_ref()
                        .filter(|e| self.is_local_server_id(&e.primary_server_id))
                    {
                        match self.merge_scan_into_local_workspace(existing, ws, explicit_name) {
                            ScanMerge::Merged(merged) => ws = merged,
                            ScanMerge::RootMoved(scanned) if attempts < 3 => {
                                attempts += 1;
                                ws = scanned;
                                continue;
                            }
                            ScanMerge::RootMoved(_) => {
                                return ClientResponse::Error {
                                    code: "busy".into(),
                                    message: format!(
                                        "workspace {} keeps moving away from {root_path}",
                                        existing.id
                                    ),
                                };
                            }
                            ScanMerge::Response(resp) => return *resp,
                        }
                    } else if let Some(existing) = existing {
                        ws.id = existing.id;
                        ws.workspace_num = existing.workspace_num;
                        ws.lead_pane_id = existing.lead_pane_id;
                        ws.auto_checkpoint_enabled = existing.auto_checkpoint_enabled;
                        ws.tab_layouts = existing.tab_layouts;
                        if explicit_name {
                            ws.name_pinned = true;
                        } else {
                            ws.name_pinned = existing.name_pinned;
                            if existing.name_pinned {
                                ws.name = existing.name;
                            }
                        }
                        if let Err(e) = self.persist_local_workspace(&ws) {
                            return err_resp("storage", e);
                        }
                    } else {
                        ws.workspace_num = self.store.alloc_workspace_num(&server_id).unwrap_or(1);
                        if let Err(e) = self.persist_local_workspace(&ws) {
                            return err_resp("storage", e);
                        }
                    }
                    break;
                }
                self.emit_event(
                    "workspace.scanned",
                    &ws.id,
                    format!("Scanned workspace '{}' ({} repos)", ws.name, ws.repos.len()),
                    serde_json::json!({ "repos": ws.repos.len() }),
                );
                ClientResponse::Workspace(ws)
            }
            Err(e) => err_resp("workspace_scan", e),
        }
    }

    pub(crate) async fn handle_set_auto_checkpoint(
        &self,
        workspace_id: String,
        enabled: bool,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        if !is_forwarded && let Some(pin) = self.forward_target(&ws.primary_server_id) {
            let remote_resp = self
                .forward_request_pinned(
                    &pin,
                    ClientRequest::SetWorkspaceAutoCheckpoint {
                        workspace_id: workspace_id.clone(),
                        enabled,
                    },
                )
                .await;
            if let ClientResponse::Workspace(mut updated) = remote_resp {
                updated.primary_server_id = ws.primary_server_id;
                self.persist_forwarded_workspace_mirror(&pin, &mut updated);
                return ClientResponse::Workspace(updated);
            }
            return remote_resp;
        }
        let ws = match self.update_local_workspace(&workspace_id, &ws.primary_server_id, |ws| {
            ws.auto_checkpoint_enabled = enabled;
            true
        }) {
            Ok(Some((ws, true))) => ws,
            Ok(Some((ws, false))) => return not_workspace_owner(&ws),
            Ok(None) => {
                return ClientResponse::Error {
                    code: "not_found".into(),
                    message: format!("workspace {workspace_id} not found"),
                };
            }
            Err(e) => return err_resp("storage", e),
        };
        self.emit_event(
            "workspace.checkpoint_policy",
            &ws.id,
            format!("Auto-checkpoint set to {enabled} for '{}'", ws.name),
            serde_json::json!({ "enabled": enabled }),
        );
        ClientResponse::Workspace(ws)
    }

    pub(crate) fn handle_plan_self_evolve(&self, idea: String) -> ClientResponse {
        let repo_root = self
            .config
            .repo_root_hint
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let worktrees_root = self.config.data_dir.join("self-evolve-worktrees");
        let plan = build_self_evolve_plan(&repo_root, &idea, &worktrees_root);
        self.emit_event(
            "self_evolve.planned",
            &plan.slug,
            format!(
                "Planned Self-Improve branch {} ({})",
                plan.branch,
                plan.trial_mode.as_label()
            ),
            serde_json::json!({ "branch": plan.branch, "trial_mode": plan.trial_mode.as_label() }),
        );
        ClientResponse::SelfEvolvePlan(SelfEvolvePlanView {
            slug: plan.slug,
            branch: plan.branch,
            worktree_path: plan.worktree_path.to_string_lossy().to_string(),
            trial_mode: plan.trial_mode.as_label().to_string(),
            bootstrap_prompt: plan.bootstrap_prompt,
        })
    }

    pub(crate) fn resolve_self_evolve_repo_root(&self) -> PathBuf {
        if let Some(hint) = &self.config.repo_root_hint
            && hint.join("AGENTS.md").exists()
        {
            return hint.clone();
        }
        if let Some(compile_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            && compile_root.join("AGENTS.md").exists()
        {
            return compile_root.to_path_buf();
        }
        self.config
            .repo_root_hint
            .clone()
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub(crate) async fn handle_launch_self_evolve(
        &self,
        idea: String,
        agent: tmate_domain::RuntimeKind,
        target_server_id: String,
        agent_profile: Option<String>,
    ) -> ClientResponse {
        let repo_root = self.resolve_self_evolve_repo_root();
        let worktrees_root = self.config.data_dir.join("self-evolve-worktrees");
        let trimmed_idea = idea.trim();
        let effective_idea = if trimmed_idea.is_empty() {
            format!("interactive-{}", Utc::now().format("%H%M%S"))
        } else {
            trimmed_idea.to_string()
        };
        let plan = build_self_evolve_plan(&repo_root, &effective_idea, &worktrees_root);

        let plan_for_git = plan.clone();
        let repo_for_git = repo_root.clone();
        let provision =
            tokio::task::spawn_blocking(move || materialize_worktree(&repo_for_git, &plan_for_git))
                .await;

        let prov = match provision {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return err_resp("self_evolve_worktree", e),
            Err(e) => return err_resp("self_evolve_join", e),
        };

        let ws_name = format!("self-evolve-{}", plan.slug);
        let title = format!("Self-Improve · {}", plan.slug);
        let worktree_str = prov.worktree_path.to_string_lossy().to_string();
        let repo_root_owned = prov.repo_root.to_string_lossy().to_string();
        let repo_root_str = Some((
            repo_root_owned.as_str(),
            prov.repo_id.as_str(),
            prov.worktree_id.as_str(),
        ));

        // Build a concise interactive bootstrap prompt so any supported agent automatically
        // loads AGENTS.md, .agents/skills/self-evolve/SKILL.md, and .tm/self-evolve-brief.md.
        let bootstrap_prompt = if trimmed_idea.is_empty() {
            format!(
                "You are running inside an isolated Teammate Self-Improve git worktree on branch `{}` at `{}`. \
                 Read `.tm/self-evolve-brief.md`, `AGENTS.md`, and `.agents/skills/self-evolve/SKILL.md`. \
                 Greet the user in 2 short lines confirming the isolated branch/worktree is ready, \
                 and ask what they want to improve in Teammate. Once they reply, implement the change \
                 strictly inside this worktree, run cargo fmt/test/clippy, and trial safely without touching main.",
                plan.branch, worktree_str
            )
        } else {
            format!(
                "You are running inside an isolated Teammate Self-Improve git worktree on branch `{}` at `{}`. \
                 Read `.tm/self-evolve-brief.md`, `AGENTS.md`, and `.agents/skills/self-evolve/SKILL.md`, \
                 then implement, verify (cargo fmt/test/clippy), and safely trial this improvement: {}",
                plan.branch, worktree_str, trimmed_idea
            )
        };

        let default_profile_id = match agent {
            tmate_domain::RuntimeKind::CopilotCli => "copilot",
            tmate_domain::RuntimeKind::OpenCode => "opencode",
            tmate_domain::RuntimeKind::ClaudeCode => "claude",
            tmate_domain::RuntimeKind::CodexCli => "codex",
            tmate_domain::RuntimeKind::GeminiCli => "gemini",
            _ => "shell",
        };
        let profile = agent_profile
            .as_deref()
            .and_then(tmate_agent_adapters::find_self_improve_agent)
            .or_else(|| tmate_agent_adapters::find_self_improve_agent(default_profile_id))
            .expect("built-in shell profile always exists");

        let caps = self
            .store
            .get_server(&target_server_id)
            .ok()
            .flatten()
            .map(|s| s.capabilities)
            .unwrap_or_default();
        let (effective_runtime, extra_args) =
            tmate_agent_adapters::build_self_improve_launch_args(profile, &bootstrap_prompt, &caps);

        // A local Self-Evolve workspace is created and marked (with its branch and worktree)
        // before its first pane exists, so a daemon stop or a retirement in between can never
        // leave it unclassified. A remote owner keeps classifying its own workspaces.
        let local_server = if self.peer_mesh_addr(&target_server_id).is_none() {
            self.resolve_server(&target_server_id)
                .map(|srv| self.canonical_server_id(&srv.id))
        } else {
            None
        };
        let mut precreated_ws: Option<String> = None;
        if let Some(server_id) = &local_server {
            let ws =
                match self
                    .store
                    .create_workspace(server_id, &worktree_str, Some(ws_name.clone()))
                {
                    Ok(ws) => ws,
                    Err(e) => return err_resp("storage", e),
                };
            if let Err(e) =
                self.mark_self_evolve_workspace(&ws.id, &plan.branch, &worktree_str, repo_root_str)
            {
                let _ = self.delete_fenced_workspace(&ws.id);
                return err_resp("storage", e);
            }
            precreated_ws = Some(ws.id);
        }

        let sess_resp = self
            .handle_create_pane(
                target_server_id,
                worktree_str.clone(),
                Some(ws_name),
                Some(title),
                effective_runtime,
                false,
                vec![],
                None,
                extra_args,
                precreated_ws.clone(),
                None,
                None,
                None,
                precreated_ws.is_none(),
                false,
            )
            .await;

        let session = match sess_resp {
            ClientResponse::Pane(s) => *s,
            other => {
                if let Some(ws_id) = &precreated_ws {
                    // Never leave an empty marked workspace behind a failed launch.
                    let _ = self.delete_fenced_workspace(ws_id);
                }
                return other;
            }
        };
        if precreated_ws.is_none()
            && let Err(e) = self.mark_self_evolve_workspace(
                &session.workspace_id,
                &plan.branch,
                &worktree_str,
                repo_root_str,
            )
        {
            tracing::warn!(workspace_id = %session.workspace_id, error = %e, "failed to mark Self-Evolve workspace");
        }

        self.emit_event(
            "self_evolve.launched",
            &plan.slug,
            format!(
                "Launched Self-Improve pane '{}' in isolated worktree {}",
                plan.branch, worktree_str
            ),
            serde_json::json!({
                "branch": plan.branch,
                "worktree_path": worktree_str,
                "pane_id": session.id,
                "created_new": prov.created_new
            }),
        );

        ClientResponse::SelfEvolveLaunched(Box::new(SelfEvolveLaunchView {
            plan: SelfEvolvePlanView {
                slug: plan.slug,
                branch: plan.branch,
                worktree_path: worktree_str,
                trial_mode: plan.trial_mode.as_label().to_string(),
                bootstrap_prompt: plan.bootstrap_prompt,
            },
            worktree_created: prov.created_new,
            brief_path: prov.brief_path.to_string_lossy().to_string(),
            pane: session,
        }))
    }

    pub(crate) async fn handle_delete_self_evolve_worktree(
        &self,
        workspace_id: String,
    ) -> ClientResponse {
        let workspace_id = workspace_id.trim().to_string();
        if workspace_id.is_empty() {
            return ClientResponse::Error {
                code: "invalid_request".into(),
                message: "workspace_id is required".into(),
            };
        }

        let ws = match self.store.get_workspace(&workspace_id) {
            Ok(Some(ws)) => ws,
            Ok(None) => {
                return ClientResponse::Error {
                    code: "not_found".into(),
                    message: format!("workspace {workspace_id} not found"),
                };
            }
            Err(e) => return err_resp("store_error", e),
        };

        // Only the branch and worktree recorded at launch are deletion targets; a rename or `cd`
        // never changes them, and a name or root path alone never grants one (legacy
        // workspaces are only classified, never given a target).
        let Some((branch, worktree_path)) = self.self_evolve_metadata(&workspace_id) else {
            return ClientResponse::Error {
                code: "invalid_workspace".into(),
                message: format!(
                    "workspace '{}' has no recorded Self-Improve worktree; remove it manually",
                    ws.name
                ),
            };
        };
        let worktree_path = PathBuf::from(worktree_path);
        let slug = branch
            .strip_prefix("self-evolve/")
            .unwrap_or(branch.as_str())
            .to_string();

        // Fence new `CreatePane` calls for the whole deletion and let creates that reserved the
        // workspace earlier finish, so the pane set below is complete.
        let Some(_delete_fence) = self.begin_workspace_delete(&workspace_id) else {
            return ClientResponse::Error {
                code: "busy".into(),
                message: format!("workspace {workspace_id} is already being deleted"),
            };
        };
        if !self
            .wait_pane_creates_drained(&workspace_id, std::time::Duration::from_secs(60))
            .await
        {
            return ClientResponse::Error {
                code: "busy".into(),
                message: format!("a pane is still being created in workspace {workspace_id}"),
            };
        }

        let panes_in_ws: Vec<PaneRecord> = match self.store.list_panes() {
            Ok(panes) => panes
                .into_iter()
                .filter(|p| p.workspace_id == workspace_id)
                .collect(),
            Err(e) => return err_resp("store_error", e),
        };

        // Ownership guard: never touch Mesh-synced remote peer Self-Evolve workspaces or panes.
        if let Err(msg) = validate_local_self_evolve_ownership(&self.node_id, &ws, &panes_in_ws) {
            return ClientResponse::Error {
                code: "not_local_owner".into(),
                message: msg,
            };
        }

        if let Err(e) = validate_self_evolve_branch(&branch) {
            return err_resp("invalid_branch", e);
        }

        let worktrees_root = self.config.data_dir.join("self-evolve-worktrees");
        if let Err(e) = validate_self_evolve_worktree_path(&worktrees_root, &worktree_path) {
            return err_resp("invalid_worktree_path", e);
        }
        // The worktree and branch must belong to this workspace alone: never remove what
        // another workspace owns or works in (its root, or any live pane's current directory).
        // The path stays locked against new panes and workspaces until the removal finished.
        let _path_lock = match self.lock_self_evolve_target(
            &workspace_id,
            &branch,
            &worktree_path.to_string_lossy(),
        ) {
            Ok(Ok(lock)) => lock,
            Ok(Err(conflict)) => {
                return ClientResponse::Error {
                    code: "shared_worktree".into(),
                    message: format!("{conflict}; nothing was deleted"),
                };
            }
            Err(e) => return err_resp("store_error", e),
        };

        // Stop any live panes inside this worktree first so Windows/Unix processes release
        // open directory handles before `git worktree remove --force`. A failed stop aborts
        // the deletion with nothing removed.
        let mut stopped_any = false;
        for pane in &panes_in_ws {
            if pane.status.is_live() {
                match self.handle_stop_pane(pane.id.clone(), false).await {
                    ClientResponse::Error { code, message } if code != "not_found" => {
                        return ClientResponse::Error {
                            code,
                            message: format!("failed to stop pane {}: {message}", pane.id),
                        };
                    }
                    _ => stopped_any = true,
                }
            }
        }
        // Every runner that may still hold the worktree (bound, or with a pending termination)
        // must be confirmed gone before anything is removed.
        match self.workspace_runner_endpoints(&workspace_id) {
            Ok(runners) => {
                for (pane_id, endpoint) in runners {
                    if !self.terminate_retired_runner(&pane_id, &endpoint).await {
                        return ClientResponse::Error {
                            code: "runner_alive".into(),
                            message: format!(
                                "runner of pane {pane_id} did not confirm termination; nothing was deleted"
                            ),
                        };
                    }
                    stopped_any = true;
                }
            }
            Err(e) => return err_resp("store_error", e),
        }
        if stopped_any {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }
        // Final re-check right before removal: a pane of another workspace may have entered
        // the worktree (`cd`) after the lock was taken.
        match self.recheck_locked_self_evolve_target(
            &workspace_id,
            &branch,
            &worktree_path.to_string_lossy(),
        ) {
            Ok(None) => {}
            Ok(Some(conflict)) => {
                return ClientResponse::Error {
                    code: "shared_worktree".into(),
                    message: format!("{conflict}; nothing was deleted"),
                };
            }
            Err(e) => return err_resp("store_error", e),
        }

        // Git cleanup runs only in the repository recorded at launch, and only while it still
        // carries the identity recorded then, on the worktree instance recorded then:
        // re-resolving it (e.g. when the worktree directory is gone), or trusting a path
        // another repository or a re-created worktree took over, could delete a same-named
        // branch or force-remove someone else's worktree. Otherwise git is skipped and only
        // the workspace record is cleared.
        let recorded_repo = self.self_evolve_repo(&workspace_id);
        let branch_for_git = branch.clone();
        let worktree_for_git = worktree_path.clone();
        let git_res = tokio::task::spawn_blocking(move || {
            let Some((repo_root, repo_id, worktree_id)) = recorded_repo else {
                return Ok(WorktreeRemoval::Skipped(
                    "repository root unrecorded".into(),
                ));
            };
            remove_worktree_and_branch(
                std::path::Path::new(&repo_root),
                &repo_id,
                &worktree_id,
                &worktrees_root,
                &worktree_for_git,
                &branch_for_git,
            )
        })
        .await;

        match git_res {
            Ok(Ok(WorktreeRemoval::Removed)) => {}
            Ok(Ok(WorktreeRemoval::Skipped(reason))) => {
                tracing::warn!(
                    workspace_id = %workspace_id,
                    %reason,
                    "Self-Evolve git cleanup skipped; clearing the workspace record only"
                );
            }
            Ok(Err(e)) => return err_resp("self_evolve_delete", e),
            Err(e) => return err_resp("self_evolve_join", e),
        }

        // Re-check under the pane write lock: stop any pane that became live meanwhile, then
        // delete atomically and terminate every runner still bound to a deleted pane.
        let mut attempts = 0u8;
        loop {
            attempts += 1;
            match self.delete_fenced_workspace(&workspace_id) {
                Ok(crate::handlers::lifecycle::FencedDelete::Deleted(runners)) => {
                    for (pane_id, endpoint) in runners {
                        self.terminate_retired_runner(&pane_id, &endpoint).await;
                    }
                    break;
                }
                Ok(crate::handlers::lifecycle::FencedDelete::Busy(live)) if attempts < 5 => {
                    for pane_id in live {
                        let _ = self.handle_stop_pane(pane_id, false).await;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Ok(crate::handlers::lifecycle::FencedDelete::Busy(live)) => {
                    return ClientResponse::Error {
                        code: "busy".into(),
                        message: format!(
                            "workspace {workspace_id} still has live panes: {}",
                            live.join(", ")
                        ),
                    };
                }
                Ok(crate::handlers::lifecycle::FencedDelete::RunnersPending(runners))
                    if attempts < 5 =>
                {
                    for (pane_id, endpoint) in runners {
                        self.terminate_retired_runner(&pane_id, &endpoint).await;
                    }
                }
                Ok(crate::handlers::lifecycle::FencedDelete::RunnersPending(runners)) => {
                    let panes: Vec<String> = runners.into_iter().map(|(p, _)| p).collect();
                    return ClientResponse::Error {
                        code: "runner_alive".into(),
                        message: format!(
                            "runners of panes {} did not confirm termination",
                            panes.join(", ")
                        ),
                    };
                }
                Err(e) => return err_resp("store_error", e),
            }
        }

        let worktree_str = worktree_path.to_string_lossy().to_string();
        self.emit_event(
            "self_evolve.deleted",
            &slug,
            format!(
                "Deleted Self-Improve worktree {} and branch '{}'",
                worktree_str, branch
            ),
            serde_json::json!({
                "workspace_id": workspace_id,
                "branch": branch,
                "worktree_path": worktree_str,
            }),
        );

        ClientResponse::Ok {
            message: format!("Deleted worktree & branch {branch}"),
        }
    }

    /// Sticky owner-side Lead pane election (single source of truth for all clients and Mesh peers).
    ///
    /// Rules:
    /// 1. Keep `prev_lead_id` if it is still a live non-self-evolve pane in `workspace_id`.
    /// 2. If `prev_lead_id` exited, promote the next live pane in the same `tab_num`
    ///    (`pane_num > prev.pane_num`, wrapping to lowest in `prev.tab_num`).
    /// 3. If `prev.tab_num` has no live panes left, promote the first live pane in the next
    ///    `tab_num > prev.tab_num` (wrapping to lowest `(tab_num, pane_num, created_at, id)`).
    /// 4. Otherwise pick the lowest live pane by `(tab_num, pane_num, created_at, id)`.
    pub(crate) fn elect_lead_pane_for_workspace(
        prev_lead_id: Option<&str>,
        all_panes: &[PaneRecord],
        workspace_id: &str,
    ) -> Option<PaneRecord> {
        let mut live: Vec<&PaneRecord> = all_panes
            .iter()
            .filter(|p| {
                p.workspace_id == workspace_id
                    && !matches!(p.status, PaneStatus::Completed | PaneStatus::Failed)
                    && !p.workspace_name.starts_with("self-evolve-")
            })
            .collect();
        if live.is_empty() {
            return None;
        }
        live.sort_by(|a, b| {
            a.tab_num
                .cmp(&b.tab_num)
                .then_with(|| a.pane_num.cmp(&b.pane_num))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });

        if let Some(prev_id) = prev_lead_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(cur) = live.iter().find(|p| p.id == prev_id) {
                return Some((*cur).clone());
            }
            if let Some(prev) = all_panes
                .iter()
                .find(|p| p.id == prev_id && p.workspace_id == workspace_id)
            {
                let same_tab: Vec<&PaneRecord> = live
                    .iter()
                    .copied()
                    .filter(|p| p.tab_num == prev.tab_num)
                    .collect();
                if !same_tab.is_empty() {
                    let chosen = same_tab
                        .iter()
                        .copied()
                        .find(|p| p.pane_num > prev.pane_num)
                        .unwrap_or(same_tab[0]);
                    return Some(chosen.clone());
                }
                let chosen = live
                    .iter()
                    .copied()
                    .find(|p| p.tab_num > prev.tab_num)
                    .unwrap_or(live[0]);
                return Some(chosen.clone());
            }
        }

        Some(live[0].clone())
    }

    /// Resolve a workspace selector (`ws-*` stable ID or `wN` short number on `server_id`).
    pub(crate) fn resolve_workspace_selector(
        &self,
        server_id: &str,
        selector: &str,
    ) -> Option<tmate_domain::WorkspaceRecord> {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(Some(ws)) = self.store.get_workspace(trimmed) {
            return Some(ws);
        }
        let rest = trimmed
            .strip_prefix('w')
            .or_else(|| trimmed.strip_prefix('W'))?;
        let num: u32 = rest.parse().ok()?;
        if num == 0 {
            return None;
        }
        let target_server = self.resolve_server(server_id);
        let target_node_id = target_server
            .as_ref()
            .and_then(|s| s.node_id.clone())
            .or_else(|| {
                self.is_local_server_id(server_id)
                    .then(|| self.node_id.clone())
            });
        let target_srv_id = target_server.map(|s| s.id);
        self.store.list_workspaces().ok()?.into_iter().find(|w| {
            w.workspace_num == num
                && (w.primary_server_id == server_id
                    || target_node_id.as_deref() == Some(w.primary_server_id.as_str())
                    || target_srv_id.as_deref() == Some(w.primary_server_id.as_str()))
        })
    }

    /// Pick a single existing Workspace on `server_id` matching `path` for the default CLI/MCP
    /// join convenience rule: prefers the workspace whose Lead pane was most recently active
    /// (`lead.updated_at` desc), tie-breaking by `ws.updated_at` desc, then lowest `workspace_num`.
    pub(crate) fn pick_workspace_for_path(
        &self,
        server_id: &str,
        path: &str,
    ) -> Option<tmate_domain::WorkspaceRecord> {
        let mut candidates = self
            .store
            .find_workspaces_by_server_and_path(server_id, path)
            .ok()?;
        if candidates.len() <= 1 {
            return candidates.pop();
        }
        let live_panes: std::collections::HashMap<String, chrono::DateTime<Utc>> = self
            .store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !matches!(p.status, PaneStatus::Completed | PaneStatus::Failed))
            .map(|p| (p.id, p.updated_at))
            .collect();
        candidates.sort_by(|a, b| {
            let a_lead_ts = a
                .lead_pane_id
                .as_deref()
                .and_then(|id| live_panes.get(id))
                .copied();
            let b_lead_ts = b
                .lead_pane_id
                .as_deref()
                .and_then(|id| live_panes.get(id))
                .copied();
            b_lead_ts
                .cmp(&a_lead_ts)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.workspace_num.cmp(&b.workspace_num))
                .then_with(|| a.id.cmp(&b.id))
        });
        candidates.into_iter().next()
    }

    /// Re-elect the sticky Lead pane, update live `root_path` to the Lead pane's `working_dir`,
    /// and recompute the auto display `name` (unless `name_pinned`) on the Workspace's owner daemon.
    ///
    /// - Strictly a no-op on non-owner nodes (owner-only write invariant).
    /// - Multiple Workspaces may freely share the same `root_path`; updating `root_path` on `cd`
    ///   never deletes or collides with another Workspace.
    /// - When `ws.name_pinned` is `true`, `lead_pane_id` and `root_path` still update normally
    ///   while `ws.name` remains locked.
    pub(crate) fn sync_workspace_auto_name_on_owner(&self, workspace_id: &str, reason: &str) {
        if workspace_id.trim().is_empty() {
            return;
        }
        let Ok(Some(ws)) = self.store.get_workspace(workspace_id) else {
            return;
        };
        if !self.is_local_server_id(&ws.primary_server_id) {
            return;
        }
        let all_panes = self.store.list_panes().unwrap_or_default();
        let ws = match self.update_local_workspace(workspace_id, &ws.primary_server_id, |ws| {
            let elected_lead = Self::elect_lead_pane_for_workspace(
                ws.lead_pane_id.as_deref(),
                &all_panes,
                workspace_id,
            );
            let next_lead_id = elected_lead.as_ref().map(|p| p.id.clone());
            let next_root_path = elected_lead
                .as_ref()
                .map(|p| canonicalize_workspace_root_path(&p.working_dir))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| ws.root_path.clone());
            let next_name = if ws.name_pinned {
                ws.name.clone()
            } else {
                tmate_domain::compute_local_workspace_auto_name(&next_root_path)
            };
            if ws.lead_pane_id == next_lead_id
                && ws.root_path == next_root_path
                && ws.name == next_name
            {
                return false;
            }
            ws.lead_pane_id = next_lead_id;
            ws.root_path = next_root_path;
            ws.name = next_name;
            true
        }) {
            Ok(Some((ws, true))) => ws,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!(
                    workspace_id,
                    "failed to persist workspace lead/root/name: {e}"
                );
                return;
            }
        };
        self.emit_event(
            "workspace.updated",
            &ws.id,
            format!("Updated workspace '{}' ({reason})", ws.name),
            serde_json::json!({
                "workspace_id": ws.id,
                "name": ws.name,
                "name_pinned": ws.name_pinned,
                "root_path": ws.root_path,
                "lead_pane_id": ws.lead_pane_id,
                "reason": reason,
            }),
        );
    }

    /// Re-elect Lead panes and re-derive live `root_path` / auto names for all locally owned
    /// workspaces on daemon startup so persisted records converge immediately across Mesh.
    pub(crate) fn backfill_local_workspace_auto_names(&self) {
        let Ok(workspaces) = self.store.list_workspaces() else {
            return;
        };
        for ws in workspaces {
            if self.is_local_server_id(&ws.primary_server_id) {
                self.sync_workspace_auto_name_on_owner(&ws.id, "startup_backfill");
            }
        }
    }

    /// Rename (pin) a Workspace or reset it to auto-naming (`name: None` / empty) on the owner daemon.
    pub(crate) async fn handle_rename_workspace(
        &self,
        workspace_id: String,
        name: Option<String>,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };

        if !is_forwarded && let Some(pin) = self.forward_target(&ws.primary_server_id) {
            let peer_supports_rename =
                self.resolve_server(&ws.primary_server_id).is_some_and(|s| {
                    s.capabilities
                        .has_mesh_capability(tmate_domain::MESH_CAP_WORKSPACE_RENAME)
                });
            if !peer_supports_rename {
                return ClientResponse::Error {
                    code: "unsupported".into(),
                    message: format!(
                        "workspace owner '{}' does not advertise '{}' capability",
                        ws.primary_server_id,
                        tmate_domain::MESH_CAP_WORKSPACE_RENAME
                    ),
                };
            }
            let remote_resp = self
                .forward_request_pinned(
                    &pin,
                    ClientRequest::RenameWorkspace {
                        workspace_id: workspace_id.clone(),
                        name,
                    },
                )
                .await;
            if let ClientResponse::Workspace(mut updated) = remote_resp {
                updated.primary_server_id = ws.primary_server_id;
                self.persist_forwarded_workspace_mirror(&pin, &mut updated);
                return ClientResponse::Workspace(updated);
            }
            return remote_resp;
        }

        if !self.is_local_server_id(&ws.primary_server_id) {
            return ClientResponse::Error {
                code: "not_workspace_owner".into(),
                message: format!(
                    "workspace '{}' is owned by '{}' which is not reachable",
                    ws.id, ws.primary_server_id
                ),
            };
        }

        let trimmed = name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let all_panes = if trimmed.is_none() {
            self.store.list_panes().unwrap_or_default()
        } else {
            Vec::new()
        };

        let ws = match self.update_local_workspace(&workspace_id, &ws.primary_server_id, |ws| {
            match trimmed {
                Some(pinned) => {
                    ws.name = pinned;
                    ws.name_pinned = true;
                }
                None => {
                    ws.name_pinned = false;
                    let lead = Self::elect_lead_pane_for_workspace(
                        ws.lead_pane_id.as_deref(),
                        &all_panes,
                        &ws.id,
                    );
                    ws.lead_pane_id = lead.as_ref().map(|p| p.id.clone());
                    let effective_dir = lead
                        .as_ref()
                        .map(|p| p.working_dir.trim())
                        .filter(|d| !d.is_empty())
                        .unwrap_or(ws.root_path.as_str())
                        .to_string();
                    ws.root_path = effective_dir.clone();
                    ws.name = tmate_domain::compute_local_workspace_auto_name(&effective_dir);
                }
            }
            true
        }) {
            Ok(Some((ws, true))) => ws,
            Ok(Some((ws, false))) => return not_workspace_owner(&ws),
            Ok(None) => {
                return ClientResponse::Error {
                    code: "not_found".into(),
                    message: format!("workspace {workspace_id} not found"),
                };
            }
            Err(e) => return err_resp("storage", e),
        };
        self.emit_event(
            "workspace.renamed",
            &ws.id,
            format!(
                "Workspace {} '{}' (pinned={})",
                ws.id, ws.name, ws.name_pinned
            ),
            serde_json::json!({
                "workspace_id": ws.id,
                "name": ws.name,
                "name_pinned": ws.name_pinned,
            }),
        );
        ClientResponse::Workspace(ws)
    }
}

/// Outcome of [`TmatedEngine::merge_scan_into_local_workspace`].
pub(crate) enum ScanMerge {
    Merged(tmate_domain::WorkspaceRecord),
    /// The workspace moved off the scanned root meanwhile; the scan is handed back.
    RootMoved(tmate_domain::WorkspaceRecord),
    Response(Box<ClientResponse>),
}

/// The owner of `ws` changed while an owner-side update was being applied.
pub(crate) fn not_workspace_owner(ws: &tmate_domain::WorkspaceRecord) -> ClientResponse {
    ClientResponse::Error {
        code: "not_workspace_owner".into(),
        message: format!(
            "workspace '{}' is owned by '{}' which is not reachable",
            ws.id, ws.primary_server_id
        ),
    }
}

/// Normalize a Lead pane's live working directory into a Workspace `root_path` without
/// corrupting root paths: preserves Unix `/` and Windows drive roots `X:\` (never trimming
/// `C:\` down to drive-relative `C:`), while stripping trailing slashes from non-root paths.
pub(crate) fn canonicalize_workspace_root_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &trimmed[2..];
        if rest.is_empty() || rest.chars().all(|c| c == '\\' || c == '/') {
            return format!("{}:\\", (bytes[0] as char).to_ascii_uppercase());
        }
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        "/".to_string()
    } else {
        stripped.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonConfig;
    use tmate_domain::WorkspaceRecord;

    #[test]
    fn monotonic_stamp_follows_the_clock_but_never_goes_back() {
        let t0 = Utc::now();
        let later = t0 + chrono::Duration::seconds(5);
        assert_eq!(monotonic_after(t0, later), later);
        // Wall clock stepped back an hour, or still on the same millisecond.
        let rolled_back = t0 - chrono::Duration::hours(1);
        assert_eq!(
            monotonic_after(t0, rolled_back),
            t0 + chrono::Duration::milliseconds(1)
        );
        assert_eq!(
            monotonic_after(t0, t0),
            t0 + chrono::Duration::milliseconds(1)
        );
    }

    /// An owner whose wall clock stepped back (record stamped "in the future") still stamps
    /// every update of an existing workspace strictly after the previous one.
    #[tokio::test]
    async fn owner_workspace_updates_stay_monotonic_after_a_wall_clock_step_back() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("wsclock-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let node_id = engine.node_id.clone();
        let ahead = Utc::now() + chrono::Duration::hours(1);
        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-clock".into(),
                workspace_num: 1,
                name: "alpha".into(),
                primary_server_id: node_id.clone(),
                root_path: "/tmp/alpha".into(),
                updated_at: ahead,
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-clock".into(),
                workspace_id: "ws-clock".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: node_id.clone(),
                working_dir: "/tmp/beta".into(),
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
        let stamp = || {
            engine
                .store
                .get_workspace("ws-clock")
                .unwrap()
                .unwrap()
                .updated_at
        };

        engine.sync_workspace_auto_name_on_owner("ws-clock", "test_clock");
        let after_sync = stamp();
        assert_eq!(
            engine
                .store
                .get_workspace("ws-clock")
                .unwrap()
                .unwrap()
                .name,
            "beta"
        );
        assert!(after_sync > ahead, "lead/name sync went back in time");

        let resp = engine
            .handle_rename_workspace("ws-clock".into(), Some("renamed".into()), false)
            .await;
        assert!(matches!(resp, ClientResponse::Workspace(ref w) if w.name == "renamed"));
        let after_rename = stamp();
        assert!(after_rename > after_sync, "rename went back in time");

        let resp = engine
            .handle_set_auto_checkpoint("ws-clock".into(), true, false)
            .await;
        assert!(matches!(resp, ClientResponse::Workspace(_)));
        assert!(
            stamp() > after_rename,
            "auto-checkpoint toggle went back in time"
        );
    }

    #[tokio::test]
    async fn owner_auto_name_tracks_lead_cwd_and_respects_pin_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("wsname-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let node_id = engine.node_id.clone();

        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-name-1".into(),
                workspace_num: 1,
                name: "alpha".into(),
                name_pinned: false,
                primary_server_id: node_id.clone(),
                root_path: "/tmp/alpha".into(),
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-lead".into(),
                title: "shell".into(),
                workspace_id: "ws-name-1".into(),
                workspace_name: "alpha".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: node_id.clone(),
                working_dir: "/tmp/alpha".into(),
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();

        // 1. Unpinned workspace follows Lead pane CWD change.
        engine.apply_runner_output_metadata(
            "pane-lead",
            Some("/tmp/beta".into()),
            None,
            false,
            false,
            None,
        );
        let ws = engine.store.get_workspace("ws-name-1").unwrap().unwrap();
        assert_eq!(ws.name, "beta");
        assert!(!ws.name_pinned);
        assert_eq!(ws.root_path, "/tmp/beta");

        // 1b. Idle Lead agent pane retains leadership over a secondary Running pane.
        let mut lead_idle = engine.store.get_pane("pane-lead").unwrap().unwrap();
        lead_idle.status = PaneStatus::Idle;
        engine.store.upsert_pane(&lead_idle).unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-second".into(),
                title: "shell2".into(),
                workspace_id: "ws-name-1".into(),
                workspace_name: "beta".into(),
                workspace_num: 1,
                tab_num: 2,
                pane_num: 1,
                server_id: node_id.clone(),
                working_dir: "/tmp/secondary".into(),
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
        engine.sync_workspace_auto_name_on_owner("ws-name-1", "test_idle_lead");
        let ws = engine.store.get_workspace("ws-name-1").unwrap().unwrap();
        assert_eq!(ws.name, "beta");
        assert_eq!(ws.root_path, "/tmp/beta");

        // 2. Pinning via RenameWorkspace locks the name across Lead CWD changes,
        // while live `root_path` continues following the Lead pane.
        let resp = engine
            .handle_rename_workspace("ws-name-1".into(), Some("code1".into()), false)
            .await;
        match resp {
            ClientResponse::Workspace(w) => {
                assert_eq!(w.name, "code1");
                assert!(w.name_pinned);
            }
            other => panic!("expected Workspace, got {other:?}"),
        }

        engine.apply_runner_output_metadata(
            "pane-lead",
            Some("/tmp/gamma".into()),
            None,
            false,
            false,
            None,
        );
        let ws = engine.store.get_workspace("ws-name-1").unwrap().unwrap();
        assert_eq!(ws.name, "code1");
        assert!(ws.name_pinned);
        assert_eq!(ws.root_path, "/tmp/gamma");

        // 3. Resetting to auto name (`name: None`) unpins and re-derives from Lead CWD.
        let reset_resp = engine
            .handle_rename_workspace("ws-name-1".into(), None, false)
            .await;
        match reset_resp {
            ClientResponse::Workspace(w) => {
                assert_eq!(w.name, "gamma");
                assert!(!w.name_pinned);
            }
            other => panic!("expected Workspace, got {other:?}"),
        }

        // 4. Non-owner workspace cannot be renamed locally when owner is unreachable.
        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-remote".into(),
                workspace_num: 1,
                name: "remote".into(),
                name_pinned: false,
                primary_server_id: "node-other-offline".into(),
                root_path: "/tmp/remote".into(),
                ..Default::default()
            })
            .unwrap();
        let err = engine
            .handle_rename_workspace("ws-remote".into(), Some("hack".into()), false)
            .await;
        assert!(matches!(
            err,
            ClientResponse::Error { code, .. } if code == "not_workspace_owner"
        ));
    }

    #[tokio::test]
    async fn lead_cd_into_another_workspace_root_preserves_both_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("wsname-cd-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let node_id = engine.node_id.clone();

        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-a".into(),
                workspace_num: 1,
                name: "proj-a".into(),
                name_pinned: false,
                primary_server_id: node_id.clone(),
                root_path: "/tmp/proj-a".into(),
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-b".into(),
                workspace_num: 2,
                name: "proj-b".into(),
                name_pinned: false,
                primary_server_id: node_id.clone(),
                root_path: "/tmp/proj-b".into(),
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-a".into(),
                title: "shell".into(),
                workspace_id: "ws-a".into(),
                workspace_name: "proj-a".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: node_id.clone(),
                working_dir: "/tmp/proj-a".into(),
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();

        // Lead pane of ws-a cd's into ws-b's root_path: ws-b MUST survive, and ws-a's
        // live `root_path` + auto `name` both follow its Lead pane without deleting ws-b.
        engine.apply_runner_output_metadata(
            "pane-a",
            Some("/tmp/proj-b".into()),
            None,
            false,
            false,
            None,
        );
        let ws_a = engine
            .store
            .get_workspace("ws-a")
            .unwrap()
            .expect("ws-a must survive");
        let ws_b = engine
            .store
            .get_workspace("ws-b")
            .unwrap()
            .expect("ws-b must NOT be deleted when ws-a Lead cd's into ws-b root_path");
        assert_eq!(ws_a.name, "proj-b");
        assert_eq!(ws_a.root_path, "/tmp/proj-b");
        assert_eq!(ws_b.name, "proj-b");
        assert_eq!(ws_b.root_path, "/tmp/proj-b");

        // Pin ws-a then reset auto name while Lead is still in /tmp/proj-b: ws-b MUST still survive.
        let _ = engine
            .handle_rename_workspace("ws-a".into(), Some("custom-a".into()), false)
            .await;
        let reset = engine
            .handle_rename_workspace("ws-a".into(), None, false)
            .await;
        assert!(
            matches!(reset, ClientResponse::Workspace(w) if w.name == "proj-b" && !w.name_pinned)
        );
        let ws_a2 = engine.store.get_workspace("ws-a").unwrap().unwrap();
        let ws_b2 = engine
            .store
            .get_workspace("ws-b")
            .unwrap()
            .expect("ws-b must survive reset auto name");
        assert_eq!(ws_a2.root_path, "/tmp/proj-b");
        assert_eq!(ws_b2.root_path, "/tmp/proj-b");
    }

    #[tokio::test]
    async fn lead_stickiness_close_t1_moves_to_t2_and_new_t1_does_not_steal_lead() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("lead-sticky-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let node_id = engine.node_id.clone();

        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-sticky".into(),
                workspace_num: 1,
                name: "alpha".into(),
                name_pinned: false,
                primary_server_id: node_id.clone(),
                root_path: "/tmp/alpha".into(),
                lead_pane_id: Some("pane-t1".into()),
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-t1".into(),
                title: "shell".into(),
                workspace_id: "ws-sticky".into(),
                workspace_name: "alpha".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: node_id.clone(),
                working_dir: "/tmp/alpha".into(),
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-t2".into(),
                title: "shell".into(),
                workspace_id: "ws-sticky".into(),
                workspace_name: "alpha".into(),
                workspace_num: 1,
                tab_num: 2,
                pane_num: 1,
                server_id: node_id.clone(),
                working_dir: "/tmp/beta".into(),
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();

        // Close t1 -> Lead must move to t2 and sync root_path + auto name to /tmp/beta.
        let mut p1 = engine.store.get_pane("pane-t1").unwrap().unwrap();
        p1.status = PaneStatus::Completed;
        engine.store.upsert_pane(&p1).unwrap();
        engine.sync_workspace_auto_name_on_owner("ws-sticky", "pane_closed");
        let ws = engine.store.get_workspace("ws-sticky").unwrap().unwrap();
        assert_eq!(ws.lead_pane_id.as_deref(), Some("pane-t2"));
        assert_eq!(ws.root_path, "/tmp/beta");
        assert_eq!(ws.name, "beta");

        // Opening a new Tab reuses t1, but MUST NOT steal Lead from t2.
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-t1-new".into(),
                title: "shell".into(),
                workspace_id: "ws-sticky".into(),
                workspace_name: "beta".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: node_id.clone(),
                working_dir: "/tmp/gamma".into(),
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
        engine.sync_workspace_auto_name_on_owner("ws-sticky", "pane_created");
        let ws2 = engine.store.get_workspace("ws-sticky").unwrap().unwrap();
        assert_eq!(ws2.lead_pane_id.as_deref(), Some("pane-t2"));
        assert_eq!(ws2.root_path, "/tmp/beta");
        assert_eq!(ws2.name, "beta");

        // cd in new t1 (non-Lead) changes neither root_path nor name.
        engine.apply_runner_output_metadata(
            "pane-t1-new",
            Some("/tmp/non-lead-dir".into()),
            None,
            false,
            false,
            None,
        );
        let ws3 = engine.store.get_workspace("ws-sticky").unwrap().unwrap();
        assert_eq!(ws3.lead_pane_id.as_deref(), Some("pane-t2"));
        assert_eq!(ws3.root_path, "/tmp/beta");
        assert_eq!(ws3.name, "beta");

        // cd in t2 (Lead) updates both root_path and auto name.
        engine.apply_runner_output_metadata(
            "pane-t2",
            Some("/tmp/delta".into()),
            None,
            false,
            false,
            None,
        );
        let ws4 = engine.store.get_workspace("ws-sticky").unwrap().unwrap();
        assert_eq!(ws4.root_path, "/tmp/delta");
        assert_eq!(ws4.name, "delta");

        // Pin name, then cd in t2 (Lead): root_path still updates while pinned name stays locked.
        let _ = engine
            .handle_rename_workspace("ws-sticky".into(), Some("Pinned Name".into()), false)
            .await;
        engine.apply_runner_output_metadata(
            "pane-t2",
            Some("/tmp/epsilon".into()),
            None,
            false,
            false,
            None,
        );
        let ws5 = engine.store.get_workspace("ws-sticky").unwrap().unwrap();
        assert_eq!(ws5.root_path, "/tmp/epsilon");
        assert_eq!(ws5.name, "Pinned Name");
        assert!(ws5.name_pinned);
    }

    #[tokio::test]
    async fn create_pane_rejects_new_workspace_with_workspace_id() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("create-pane-conflict-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let resp = engine
            .handle_create_pane(
                "local".into(),
                dir.path().to_string_lossy().into_owned(),
                None,
                None,
                tmate_domain::RuntimeKind::LoginShell,
                false,
                vec![],
                None,
                vec![],
                Some("ws-1".into()),
                None,
                None,
                None,
                true,
                false,
            )
            .await;
        assert!(
            matches!(resp, ClientResponse::Error { ref code, .. } if code == "invalid_request"),
            "expected invalid_request when new_workspace=true and workspace_id is set, got {resp:?}"
        );
    }

    #[tokio::test]
    async fn explicit_workspace_name_pins_and_survives_auto_name_sync() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("wsname-explicit-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let node_id = engine.node_id.clone();

        // 1. StartPane/CreatePane path (`create_workspace_with_id` with explicit name) pins it.
        let ws_dir = dir.path().join("repo-one");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let ws = engine
            .store
            .create_workspace_with_id(
                None,
                &node_id,
                &ws_dir.to_string_lossy(),
                Some("  Backend API  ".into()),
            )
            .unwrap();
        assert_eq!(ws.name, "Backend API");
        assert!(ws.name_pinned);
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-exp".into(),
                title: "shell".into(),
                workspace_id: ws.id.clone(),
                workspace_name: ws.name.clone(),
                workspace_num: ws.workspace_num,
                tab_num: 1,
                pane_num: 1,
                server_id: node_id.clone(),
                working_dir: dir.path().join("other").to_string_lossy().into_owned(),
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
        engine.sync_workspace_auto_name_on_owner(&ws.id, "pane_created");
        let after_sync = engine.store.get_workspace(&ws.id).unwrap().unwrap();
        assert_eq!(after_sync.name, "Backend API");
        assert!(after_sync.name_pinned);

        // 2. ScanWorkspace with explicit name pins both new and existing workspaces.
        let scan_dir = dir.path().join("repo-two");
        std::fs::create_dir_all(&scan_dir).unwrap();
        let resp = engine.handle_scan_workspace(
            node_id.clone(),
            scan_dir.to_string_lossy().into_owned(),
            Some("ML Pipeline".into()),
        );
        let scanned = match resp {
            ClientResponse::Workspace(w) => w,
            other => panic!("expected Workspace, got {other:?}"),
        };
        assert_eq!(scanned.name, "ML Pipeline");
        assert!(scanned.name_pinned);
        engine.sync_workspace_auto_name_on_owner(&scanned.id, "after_scan");
        let scanned_after = engine.store.get_workspace(&scanned.id).unwrap().unwrap();
        assert_eq!(scanned_after.name, "ML Pipeline");
        assert!(scanned_after.name_pinned);

        // Re-scanning an unpinned workspace with an explicit name pins it too.
        let scan_dir3 = dir.path().join("repo-three");
        std::fs::create_dir_all(&scan_dir3).unwrap();
        let resp3 = engine.handle_scan_workspace(
            node_id.clone(),
            scan_dir3.to_string_lossy().into_owned(),
            None,
        );
        let ws3 = match resp3 {
            ClientResponse::Workspace(w) => w,
            other => panic!("expected Workspace, got {other:?}"),
        };
        assert!(!ws3.name_pinned);
        let resp3_pin = engine.handle_scan_workspace(
            node_id,
            scan_dir3.to_string_lossy().into_owned(),
            Some("Custom Three".into()),
        );
        let ws3_pin = match resp3_pin {
            ClientResponse::Workspace(w) => w,
            other => panic!("expected Workspace, got {other:?}"),
        };
        assert_eq!(ws3_pin.id, ws3.id);
        assert_eq!(ws3_pin.name, "Custom Three");
        assert!(ws3_pin.name_pinned);
    }

    #[tokio::test]
    async fn rename_workspace_blocks_forward_and_returns_unsupported_for_n_minus_1_peer() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("wsname-cap-gate-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        // Bind a real TCP listener to verify that zero connections/frames are sent to an N-1 peer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap().to_string();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_bg = std::sync::Arc::clone(&accepted);
        let accept_task = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                accepted_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let n_minus_1_peer = ServerRecord {
            id: "peer-n-minus-1".to_string(),
            node_id: Some("node-n-minus-1".to_string()),
            server_slug: Some("peer-n-minus-1".to_string()),
            display_name: "Old Peer".to_string(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some(peer_addr),
            daemon_version: Some("0.4.0".to_string()),
            // No `workspace_rename` in mesh_capabilities (N-1 peer).
            capabilities: tmate_domain::ServerCapabilities::default(),
            ..Default::default()
        };
        engine.store.upsert_server(&n_minus_1_peer).unwrap();

        let ws = WorkspaceRecord {
            id: "ws-remote-n1".to_string(),
            workspace_num: 1,
            name: "old-repo".to_string(),
            name_pinned: false,
            primary_server_id: "peer-n-minus-1".to_string(),
            root_path: "/home/dev/old-repo".to_string(),
            ..Default::default()
        };
        engine.store.upsert_workspace(&ws).unwrap();

        // Both pin-rename and reset-to-auto must short-circuit with `code == "unsupported"`.
        for req_name in [Some("Pinned Name".to_string()), None] {
            let resp = engine
                .handle_rename_workspace("ws-remote-n1".to_string(), req_name, false)
                .await;
            match resp {
                ClientResponse::Error { code, .. } => assert_eq!(code, "unsupported"),
                other => panic!("expected Error(unsupported), got {other:?}"),
            }
        }

        // Yield briefly and assert the N-1 peer listener never even received a TCP connection.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "daemon must not forward RenameWorkspace to an N-1 peer lacking workspace_rename"
        );
        accept_task.abort();
    }

    #[test]
    fn canonicalize_workspace_root_path_preserves_windows_drive_and_unix_roots() {
        assert_eq!(canonicalize_workspace_root_path(r"C:\"), r"C:\");
        assert_eq!(canonicalize_workspace_root_path("c:/"), r"C:\");
        assert_eq!(canonicalize_workspace_root_path(r"D:\\\"), r"D:\");
        assert_eq!(canonicalize_workspace_root_path("E:"), r"E:\");
        assert_eq!(canonicalize_workspace_root_path("/"), "/");
        assert_eq!(canonicalize_workspace_root_path("///"), "/");
        assert_eq!(canonicalize_workspace_root_path(r"C:\foo\"), r"C:\foo");
        assert_eq!(canonicalize_workspace_root_path("/tmp/bar/"), "/tmp/bar");
        assert_eq!(canonicalize_workspace_root_path("   "), "");
    }

    #[tokio::test]
    async fn remote_create_pane_resolves_wn_locally_and_rejects_unresolved_without_forwarding() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("remote-wn-resolve-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap().to_string();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_bg = std::sync::Arc::clone(&accepted);
        let accept_task = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                accepted_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        engine
            .store
            .upsert_server(&ServerRecord {
                id: "bmg-dev".into(),
                node_id: Some("node-bmg-dev".into()),
                server_slug: Some("bmg-dev".into()),
                display_name: "bmg-dev".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(peer_addr),
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-bmg-1".into(),
                workspace_num: 1,
                name: "teammate".into(),
                primary_server_id: "node-bmg-dev".into(),
                root_path: "/home/dev/teammate".into(),
                ..Default::default()
            })
            .unwrap();

        // Resolving `w1` by peer slug must find the mirrored workspace keyed by peer `node_id`.
        let resolved = engine
            .resolve_workspace_selector("bmg-dev", "w1")
            .expect("w1 on bmg-dev should resolve to ws-bmg-1");
        assert_eq!(resolved.id, "ws-bmg-1");

        // Unresolved `w99` must return `not_found` locally without forwarding to the peer.
        let resp = engine
            .handle_create_pane(
                "bmg-dev".into(),
                "/home/dev/teammate".into(),
                None,
                None,
                tmate_domain::RuntimeKind::LoginShell,
                false,
                vec![],
                None,
                vec![],
                Some("w99".into()),
                None,
                None,
                None,
                false,
                false,
            )
            .await;
        assert!(
            matches!(resp, ClientResponse::Error { ref code, .. } if code == "not_found"),
            "expected not_found for unresolved remote w99, got {resp:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "unresolved remote wN must not be forwarded to the peer"
        );
        accept_task.abort();
    }

    /// Fixed interleaving on a real SQLite store: a scan picks `ws` at `/repo/old`, then a Lead
    /// `cd` commits `/repo/new` before the scan merges. The late scan must not move the
    /// workspace back nor restore the old unpinned name; a fresh scan picks from the latest
    /// state instead.
    #[tokio::test]
    async fn late_scan_never_reverts_a_concurrent_lead_cd() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let (old_root, new_root) = (repo.join("old"), repo.join("new"));
        std::fs::create_dir_all(&old_root).unwrap();
        std::fs::create_dir_all(&new_root).unwrap();
        let (old_root, new_root) = (
            old_root.to_string_lossy().into_owned(),
            new_root.to_string_lossy().into_owned(),
        );
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("wsscan-test".to_string()),
            runner_binary: None,
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let node_id = engine.node_id.clone();
        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-scan".into(),
                workspace_num: 1,
                name: "old".into(),
                primary_server_id: node_id.clone(),
                root_path: old_root.clone(),
                ..Default::default()
            })
            .unwrap();

        // 1. The scan picks the workspace at the old root ...
        let scanned = scan_workspace(&node_id, &old_root, None).unwrap();
        let picked = engine
            .pick_workspace_for_path(&node_id, &scanned.root_path)
            .expect("picked at the old root");
        // 2. ... then the Lead `cd` commits first ...
        let cd = engine
            .update_local_workspace("ws-scan", &node_id, |cur| {
                cur.root_path = new_root.clone();
                cur.name = "new".into();
                true
            })
            .unwrap();
        assert!(matches!(cd, Some((_, true))));
        let after_cd = engine.store.get_workspace("ws-scan").unwrap().unwrap();
        // 3. ... and the late scan merge is abandoned without touching the record.
        assert!(matches!(
            engine.merge_scan_into_local_workspace(&picked, scanned, false),
            ScanMerge::RootMoved(_)
        ));
        let stored = engine.store.get_workspace("ws-scan").unwrap().unwrap();
        assert_eq!(stored.root_path, new_root);
        assert_eq!(stored.name, "new");
        assert_eq!(stored.updated_at, after_cd.updated_at);

        // A scan of the new root (trailing separator normalized) still merges in place.
        let rescanned = scan_workspace(&node_id, format!("{new_root}/"), None).unwrap();
        assert!(matches!(
            engine.merge_scan_into_local_workspace(&after_cd, rescanned, false),
            ScanMerge::Merged(ws) if ws.id == "ws-scan"
                && tmate_storage::Store::normalize_workspace_path(&ws.root_path) == new_root
        ));

        // The full handler re-picks from the latest state: the old root becomes its own
        // workspace and `ws-scan` stays at the new root.
        let ClientResponse::Workspace(old) =
            engine.handle_scan_workspace(node_id.clone(), old_root.clone(), None)
        else {
            panic!("scan of the old root failed");
        };
        assert_ne!(old.id, "ws-scan");
        assert_eq!(old.root_path, old_root);
        let stored = engine.store.get_workspace("ws-scan").unwrap().unwrap();
        assert_eq!(
            tmate_storage::Store::normalize_workspace_path(&stored.root_path),
            new_root
        );
    }
}
