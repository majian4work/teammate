use crate::*;

impl TmatedEngine {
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

    pub(crate) fn handle_scan_workspace(
        &self,
        server_id: String,
        root_path: String,
        name: Option<String>,
    ) -> ClientResponse {
        let server_id = self.canonical_server_id(&server_id);
        match scan_workspace(&server_id, &root_path, name) {
            Ok(mut ws) => {
                if let Ok(Some(existing)) = self
                    .store
                    .find_workspace_by_server_and_path(&server_id, &ws.root_path)
                {
                    ws.id = existing.id;
                    ws.workspace_num = existing.workspace_num;
                    ws.auto_checkpoint_enabled = existing.auto_checkpoint_enabled;
                    ws.tab_layouts = existing.tab_layouts;
                } else {
                    ws.workspace_num = self.store.alloc_workspace_num(&server_id).unwrap_or(1);
                }
                if let Err(e) = self.store.upsert_workspace(&ws) {
                    return err_resp("storage", e);
                }
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "workspace",
                    &ws.id,
                    &serde_json::to_string(&ws).unwrap_or_default(),
                );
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
        let Ok(Some(mut ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&ws.primary_server_id) {
            let remote_resp = self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::SetWorkspaceAutoCheckpoint {
                        workspace_id: workspace_id.clone(),
                        enabled,
                    },
                )
                .await;
            if let ClientResponse::Workspace(mut updated) = remote_resp {
                updated.primary_server_id = ws.primary_server_id;
                let _ = self.store.upsert_workspace(&updated);
                return ClientResponse::Workspace(updated);
            }
            return remote_resp;
        }
        ws.auto_checkpoint_enabled = enabled;
        ws.updated_at = Utc::now();
        if let Err(e) = self.store.upsert_workspace(&ws) {
            return err_resp("storage", e);
        }
        let _ = self.store.append_local_causal_event(
            &self.node_id,
            "workspace",
            &ws.id,
            &serde_json::to_string(&ws).unwrap_or_default(),
        );
        self.emit_event(
            "workspace.checkpoint_policy",
            &ws.id,
            format!("Auto-checkpoint set to {enabled} for '{}'", ws.name),
            serde_json::json!({ "enabled": enabled }),
        );
        ClientResponse::Workspace(ws)
    }

    pub(crate) async fn handle_handoff_workspace(
        &self,
        workspace_id: String,
        target_server_id: String,
        target_root_path: Option<String>,
    ) -> ClientResponse {
        let Ok(Some(mut ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        let mut delta = match package_workspace_delta(&ws) {
            Ok(d) => d,
            Err(e) => return err_resp("delta_package", e),
        };

        // Layer 1 Agent Memory: bundle a deterministic, secret-scrubbed `HANDOFF.md` inside
        // every Workspace Delta so the agent on the destination server resumes seamlessly even
        // offline without external memory services.
        let hs_cfg = self.load_hindsight_config();
        let hs_mcp_url = if hs_cfg.enabled {
            Some(HindsightProvider::new(hs_cfg.clone(), None).mcp_endpoint(&ws.name))
        } else {
            None
        };
        let recent_notes: Vec<String> = self
            .memory
            .recall(Some(&ws.name), "", 8)
            .unwrap_or_default()
            .into_iter()
            .map(|e| format!("[{:?}] {}", e.kind, e.content))
            .collect();
        let touched_repos: Vec<String> = delta
            .repos
            .iter()
            .map(|r| {
                format!(
                    "{} ({})",
                    r.relative_path,
                    r.branch.as_deref().unwrap_or("HEAD")
                )
            })
            .collect();
        let from_canonical = self.canonical_server_id(&ws.primary_server_id);
        let to_canonical = self.canonical_server_id(&target_server_id);
        let dossier = HandoffDossier {
            workspace_name: ws.name.clone(),
            from_server_id: from_canonical,
            to_server_id: to_canonical.clone(),
            goal: format!(
                "Continue workspace '{}' on '{}' with {} packaged repositories.",
                ws.name,
                to_canonical,
                delta.repos.len()
            ),
            touched_repos,
            recent_notes,
            next_steps: vec![],
            hindsight_mcp_url: hs_mcp_url,
            generated_at: Utc::now(),
        };
        let handoff_md = dossier.render_markdown();
        delta.root_files.retain(|f| f.relative_path != "HANDOFF.md");
        delta.root_files.push(InlineFile {
            relative_path: "HANDOFF.md".to_string(),
            content: handoff_md.as_bytes().to_vec(),
        });

        let _ = self.memory.remember(
            &ws.name,
            MemoryKind::Handoff,
            &format!(
                "Handed off '{}' from {} to {} ({} repos)",
                ws.name,
                ws.primary_server_id,
                target_server_id,
                delta.repos.len()
            ),
            vec!["handoff".to_string(), target_server_id.clone()],
            &ws.primary_server_id,
        );
        if hs_cfg.enabled && hs_cfg.auto_retain_on_handoff {
            let provider = HindsightProvider::new(hs_cfg, None);
            let bank = provider.workspace_bank_id(&ws.name);
            let tags = vec!["handoff".to_string(), target_server_id.clone()];
            if let Err(e) = provider
                .retain(&bank, &handoff_md, "workspace-handoff", &tags, true)
                .await
            {
                tracing::warn!("Hindsight retain on handoff failed (non-fatal): {e}");
            }
        }

        let delta_json = match serde_json::to_string(&delta) {
            Ok(j) => j,
            Err(e) => return err_resp("delta_serialize", e),
        };
        let delta_bytes = delta_json.len();

        let (target_path_str, patches) =
            if let Some(peer_addr) = self.peer_mesh_addr(&target_server_id) {
                // Real cross-server Mesh transfer!
                let frame = MeshFrame::ApplyWorkspaceDelta {
                    workspace_name: ws.name.clone(),
                    target_root: target_root_path,
                    delta_json,
                    read_only_slot: false,
                };
                match self.mesh.send_frame(&peer_addr, &frame).await {
                    Ok(MeshFrame::ApplyWorkspaceDeltaAck {
                        target_path,
                        patches_applied,
                        workspace,
                    }) => {
                        if let Some(mut remote_ws) = workspace {
                            remote_ws.primary_server_id = target_server_id.clone();
                            let _ = self.store.upsert_workspace(&remote_ws);
                        }
                        (target_path, patches_applied)
                    }
                    Ok(MeshFrame::Reject { reason }) => {
                        return ClientResponse::Error {
                            code: "remote_delta_rejected".into(),
                            message: reason,
                        };
                    }
                    Ok(other) => {
                        return ClientResponse::Error {
                            code: "mesh_protocol".into(),
                            message: format!("unexpected delta ack: {other:?}"),
                        };
                    }
                    Err(e) => return err_resp("mesh_delta_push", e),
                }
            } else {
                let isolated_fallback = self
                    .config
                    .data_dir
                    .join("handoff-targets")
                    .join(&target_server_id)
                    .join(&ws.name);
                let requested = target_root_path.map(|raw| {
                    let trimmed = raw.trim();
                    if trimmed == "~" {
                        dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
                    } else if let Some(rest) = trimmed.strip_prefix("~/") {
                        dirs::home_dir()
                            .map(|h| h.join(rest))
                            .unwrap_or_else(|| PathBuf::from(trimmed))
                    } else {
                        PathBuf::from(trimmed)
                    }
                });
                let home_dir = dirs::home_dir();
                let outcome = match resolve_and_apply_workspace_delta(
                    &delta,
                    requested.as_deref(),
                    &isolated_fallback,
                    home_dir.as_deref(),
                ) {
                    Ok(o) => o,
                    Err(e) => return err_resp("delta_apply", e),
                };
                let target_dir = outcome.target_path;
                let patches = outcome.patches_applied;
                if let Ok(new_ws) =
                    scan_workspace(&target_server_id, &target_dir, Some(ws.name.clone()))
                {
                    let _ = self.store.upsert_workspace(&new_ws);
                }
                (target_dir.to_string_lossy().to_string(), patches)
            };

        let from_server_label = self.display_server_slug(&ws.primary_server_id);
        let target_server_label = self.display_server_slug(&target_server_id);
        ws.ownership = WorkspaceOwnership::HandedOffReadOnly;
        ws.updated_at = Utc::now();
        let _ = self.store.upsert_workspace(&ws);

        let report = HandoffReport {
            workspace_id: ws.id.clone(),
            from_server_id: from_server_label,
            to_server_id: target_server_label.clone(),
            target_path: target_path_str,
            repos_packaged: delta.repos.len(),
            patches_packaged: patches,
            delta_bytes,
            source_marked_read_only: true,
        };
        self.emit_event(
            "workspace.handed_off",
            &ws.id,
            format!(
                "Handed off '{}' to {} ({} patches, {} bytes)",
                ws.name, target_server_label, patches, delta_bytes
            ),
            serde_json::json!({ "target_server": target_server_label, "patches": patches }),
        );
        ClientResponse::Handoff(report)
    }

    pub(crate) async fn handle_remote_verify(
        &self,
        workspace_id: String,
        target_server_id: String,
        command: String,
    ) -> ClientResponse {
        let Ok(Some(ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        let delta = match package_workspace_delta(&ws) {
            Ok(d) => d,
            Err(e) => return err_resp("delta_package", e),
        };
        let delta_json = match serde_json::to_string(&delta) {
            Ok(j) => j,
            Err(e) => return err_resp("delta_serialize", e),
        };
        let delta_bytes = delta_json.len();

        let (slot_path_str, patches) =
            if let Some(peer_addr) = self.peer_mesh_addr(&target_server_id) {
                let frame = MeshFrame::ApplyWorkspaceDelta {
                    workspace_name: ws.name.clone(),
                    target_root: None,
                    delta_json,
                    read_only_slot: true,
                };
                match self.mesh.send_frame(&peer_addr, &frame).await {
                    Ok(MeshFrame::ApplyWorkspaceDeltaAck {
                        target_path,
                        patches_applied,
                        ..
                    }) => (target_path, patches_applied),
                    Ok(MeshFrame::Reject { reason }) => {
                        return ClientResponse::Error {
                            code: "remote_verify_rejected".into(),
                            message: reason,
                        };
                    }
                    Ok(other) => {
                        return ClientResponse::Error {
                            code: "mesh_protocol".into(),
                            message: format!("unexpected verify delta ack: {other:?}"),
                        };
                    }
                    Err(e) => return err_resp("mesh_delta_push", e),
                }
            } else {
                let slot_dir = self
                    .config
                    .data_dir
                    .join("remote-verify-slots")
                    .join(&target_server_id)
                    .join(format!("{}--ro", ws.name));
                let patches = match apply_workspace_delta(&delta, &slot_dir) {
                    Ok(n) => n,
                    Err(e) => return err_resp("delta_apply", e),
                };
                (slot_dir.to_string_lossy().to_string(), patches)
            };

        let from_server_label = self.display_server_slug(&ws.primary_server_id);
        let target_server_label = self.display_server_slug(&target_server_id);
        self.emit_event(
            "workspace.remote_verify",
            &ws.id,
            format!(
                "Prepared read-only Remote Verify slot on {} for `{command}`",
                target_server_label
            ),
            serde_json::json!({ "target_server": target_server_label, "command": command }),
        );
        ClientResponse::Handoff(HandoffReport {
            workspace_id: ws.id,
            from_server_id: from_server_label,
            to_server_id: target_server_label,
            target_path: slot_path_str,
            repos_packaged: delta.repos.len(),
            patches_packaged: patches,
            delta_bytes,
            source_marked_read_only: false,
        })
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
                "Planned Self-Evolve branch {} ({})",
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
        let title = format!("Self-Evolve · {}", plan.slug);
        let worktree_str = prov.worktree_path.to_string_lossy().to_string();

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
                None,
                None,
                None,
                None,
                false,
            )
            .await;

        let session = match sess_resp {
            ClientResponse::Pane(s) => s,
            other => return other,
        };

        self.emit_event(
            "self_evolve.launched",
            &plan.slug,
            format!(
                "Launched Self-Evolve pane '{}' in isolated worktree {}",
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

        let Some(slug) = ws.name.strip_prefix("self-evolve-") else {
            return ClientResponse::Error {
                code: "invalid_workspace".into(),
                message: format!("workspace '{}' is not a Self-Evolve workspace", ws.name),
            };
        };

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

        let branch = format!("self-evolve/{slug}");
        if let Err(e) = validate_self_evolve_branch(&branch) {
            return err_resp("invalid_branch", e);
        }

        let worktrees_root = self.config.data_dir.join("self-evolve-worktrees");
        let worktree_path = PathBuf::from(&ws.root_path);
        if let Err(e) = validate_self_evolve_worktree_path(&worktrees_root, &worktree_path) {
            return err_resp("invalid_worktree_path", e);
        }

        // Stop any live panes inside this worktree first so Windows/Unix processes release
        // open directory handles before `git worktree remove --force`.
        let mut stopped_any = false;
        for pane in &panes_in_ws {
            if pane.status == tmate_domain::PaneStatus::Running {
                let _ = self.handle_stop_pane(pane.id.clone(), false).await;
                stopped_any = true;
            }
        }
        if stopped_any {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }

        let repo_root = self.resolve_self_evolve_repo_root();
        let branch_for_git = branch.clone();
        let worktree_for_git = worktree_path.clone();
        let git_res = tokio::task::spawn_blocking(move || {
            remove_worktree_and_branch(
                &repo_root,
                &worktrees_root,
                &worktree_for_git,
                &branch_for_git,
            )
        })
        .await;

        match git_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return err_resp("self_evolve_delete", e),
            Err(e) => return err_resp("self_evolve_join", e),
        }

        if let Err(e) = self.store.delete_workspace_and_panes(&workspace_id) {
            return err_resp("store_error", e);
        }

        let worktree_str = worktree_path.to_string_lossy().to_string();
        self.emit_event(
            "self_evolve.deleted",
            slug,
            format!(
                "Deleted Self-Evolve worktree {} and branch '{}'",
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
}
