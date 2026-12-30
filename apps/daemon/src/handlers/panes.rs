use crate::*;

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
    pub(crate) fn persist_local_pane(
        &self,
        sess: &PaneRecord,
    ) -> Result<(), tmate_storage::StorageError> {
        let prev = self.store.get_pane(&sess.id).ok().flatten();
        self.store.upsert_pane(sess)?;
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
        Ok(())
    }

    /// Persist a mirrored pane belonging to a remote peer without emitting a local causal event.
    pub(crate) fn persist_remote_pane_mirror(
        &self,
        sess: &PaneRecord,
    ) -> Result<(), tmate_storage::StorageError> {
        self.store.upsert_pane(sess)
    }

    pub(crate) async fn handle_list_panes(&self) -> ClientResponse {
        match self.store.list_panes() {
            Ok(mut sessions) => {
                let isolated = self.load_isolated_server_ids();
                sessions.retain(|sess| !self.is_pane_isolated_in(&isolated, sess));
                // Probe all running local runners concurrently so N sessions finish in ~1 RTT.
                let mut probe_set = tokio::task::JoinSet::new();
                for (idx, sess) in sessions.iter().enumerate() {
                    if sess.status == PaneStatus::Running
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
                            live_infos.insert(idx, info);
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
                for (idx, sess) in sessions.iter_mut().enumerate() {
                    if let Some(info) = live_infos.remove(&idx) {
                        let mut dirty = false;
                        if !info.working_dir.is_empty() && info.working_dir != sess.working_dir {
                            sess.working_dir = info.working_dir;
                            dirty = true;
                        }
                        #[allow(unused_mut)]
                        let mut detected = info.detected_agent;
                        #[cfg(target_os = "windows")]
                        if detected.is_none() && info.running && info.pid > 0 {
                            detected = detect_live_agent_windows(info.pid);
                        }
                        if detected != sess.detected_agent {
                            sess.detected_agent = detected;
                            dirty = true;
                        }
                        if !info.running {
                            sess.status = if info.exit_code == Some(0) {
                                PaneStatus::Completed
                            } else {
                                PaneStatus::Failed
                            };
                            sess.updated_at = Utc::now();
                            dirty = true;
                            self.prune_closed_pane_from_teams(&sess.id);
                        }
                        // Populate transient runner diagnostics for the Self-Improve & Debug panel.
                        sess.runner_version = info.runner_version;
                        sess.runner_pid = (info.pid > 0).then_some(info.pid);
                        sess.runner_vt_snapshot = Some(info.vt_snapshot_supported);
                        sess.runner_started_at = info.started_at;
                        sess.runner_build_mtime = info.build_mtime;
                        if dirty {
                            let _ = self.persist_local_pane(sess);
                            if !sess.workspace_id.is_empty() {
                                self.sync_workspace_auto_name_on_owner(
                                    &sess.workspace_id,
                                    "pane_info_refresh",
                                );
                            }
                        }
                    }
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
        if let Ok(Some(mut sess)) = self.store.get_pane(&pane_id) {
            if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
                return self
                    .forward_request_to_peer(&peer_addr, ClientRequest::MarkPaneRead { pane_id })
                    .await;
            }
            if sess.unread_completed {
                sess.unread_completed = false;
                sess.updated_at = Utc::now();
                sess.version = sess.version.saturating_add(1);
                let _ = self.persist_local_pane(&sess);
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

        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&server_id) {
            // Resolve `wN` (or `ws-*`) locally against mirrored workspace records before forwarding
            // so the remote owner always receives a stable `ws-*` ID (avoiding stale `wN` reuse).
            let forwarded_ws_id = match req_ws_id.as_deref() {
                Some(selector) => match self.resolve_workspace_selector(&server_id, selector) {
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
                },
                None => None,
            };
            let req_workspace_id = forwarded_ws_id.clone();
            let req_working_dir = working_dir.clone();
            let req_workspace_name = workspace_name.clone();
            let req_tab_num = tab_num;
            let remote_resp = self
                .forward_request_to_peer(
                    &peer_addr,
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
                    },
                )
                .await;
            if let ClientResponse::Pane(mut sess) = remote_resp {
                sess.server_id = server_id.clone();
                // Runner socket belongs to the remote node's filesystem, never local.
                sess.runner_socket = None;

                // N-1 rolling compatibility: if the remote peer is an older tmated that did not
                // populate workspace_id / wX / tY / pZ, allocate them locally so multi-tab
                // handoffs stay grouped in one Workspace with unique smallest-free addresses.
                if sess.workspace_id.trim().is_empty()
                    || sess.workspace_num == 0
                    || sess.tab_num == 0
                    || sess.pane_num == 0
                {
                    let ws = req_workspace_id
                        .as_deref()
                        .filter(|id| !id.trim().is_empty())
                        .and_then(|id| self.resolve_workspace_selector(&server_id, id))
                        .or_else(|| {
                            let sid = sess.workspace_id.trim();
                            if sid.is_empty() {
                                None
                            } else {
                                self.store.get_workspace(sid).ok().flatten()
                            }
                        })
                        .or_else(|| {
                            let dir = if !sess.working_dir.trim().is_empty() {
                                sess.working_dir.as_str()
                            } else {
                                req_working_dir.as_str()
                            };
                            if new_workspace {
                                self.store
                                    .create_workspace(&server_id, dir, req_workspace_name)
                                    .ok()
                            } else {
                                self.pick_workspace_for_path(&server_id, dir).or_else(|| {
                                    self.store
                                        .create_workspace(&server_id, dir, req_workspace_name)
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
                            sess.pane_num =
                                self.store.alloc_pane_num(&ws.id, sess.tab_num).unwrap_or(1);
                        }
                    }
                }

                let _ = self.persist_remote_pane_mirror(&sess);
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
        let resolved_working_dir = work_path.to_string_lossy().to_string();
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
        let workspace = if let Some(ref selector) = req_ws_id {
            match self.resolve_workspace_selector(&server_id, selector) {
                Some(existing) => existing,
                None => {
                    let display_server = self.display_server_slug(&server_id);
                    return ClientResponse::Error {
                        code: "not_found".into(),
                        message: format!("workspace '{selector}' not found on {display_server}"),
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
            runner_socket: Some(spawned.runner_endpoint),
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
            extra: Default::default(),
        };

        if let Err(e) = self.persist_local_pane(&session) {
            return err_resp("storage", e);
        }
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
        ClientResponse::Pane(session)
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
        // Attach Teammate's pane-scoped Login Shell integration (per-launch agent wrappers for
        // copilot/claude/codex/gemini + zero-fork live `.env` refresh when the proxy is active).
        if runtime == tmate_domain::RuntimeKind::LoginShell
            && extra_args.is_empty()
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
        let hs_cfg = self.load_hindsight_config();
        if hs_cfg.enabled {
            let ws_key = if !workspace_name.trim().is_empty() {
                workspace_name.to_string()
            } else {
                work_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "default".to_string())
            };
            let provider = HindsightProvider::new(hs_cfg, None);
            env_vars.extend(provider.build_agent_env_vars(&ws_key));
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
        // Phase 1: spawn runner in pending mode so it binds its loopback HTTP server & per-runner
        // token before the agent starts.
        spawn_detached_runner_pending(
            runner_bin,
            &runner_id,
            pane_id,
            &runner_endpoint,
            &descriptor_path,
            work_path,
            initial_cols,
            initial_rows,
        )
        .map_err(|e| ("runner_spawn".to_string(), e.to_string()))?;
        let Some(runner_caps) = wait_for_runner_ready(&runner_endpoint).await else {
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
                let _ = send_runner_request(&runner_endpoint, &RunnerRequest::Terminate).await;
                return Err(("runner_spawn".to_string(), message));
            }
            Ok(other) => {
                let _ = send_runner_request(&runner_endpoint, &RunnerRequest::Terminate).await;
                return Err((
                    "runner_spawn".to_string(),
                    format!("unexpected runner response starting pty: {other:?}"),
                ));
            }
            Err(e) => {
                let _ = send_runner_request(&runner_endpoint, &RunnerRequest::Terminate).await;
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
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            let remote_resp = self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::StopPane {
                        pane_id: pane_id.clone(),
                    },
                )
                .await;
            if let ClientResponse::Pane(mut updated) = remote_resp {
                updated.server_id = sess.server_id;
                updated.runner_socket = None;
                let _ = self.persist_remote_pane_mirror(&updated);
                self.prune_closed_pane_from_teams(&updated.id);
                return ClientResponse::Pane(updated);
            }
            return remote_resp;
        }
        // Persist Completed + clear runner_socket BEFORE terminating the runner so the always-on
        // L2 pump or ListPanes cannot mistake an explicit user close for a runner crash.
        let old_endpoint = sess.runner_socket.take();
        sess.status = PaneStatus::Completed;
        sess.updated_at = Utc::now();
        sess.version += 1;
        let _ = self.persist_local_pane(&sess);
        self.prune_closed_pane_from_teams(&sess.id);
        self.sync_workspace_auto_name_on_owner(&sess.workspace_id, "pane_stopped");
        if let Some(endpoint) = old_endpoint.as_deref() {
            let _ = send_runner_request(endpoint, &RunnerRequest::Terminate).await;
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
        ClientResponse::Pane(sess)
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
                            self.apply_runner_output_metadata(
                                &pane_id,
                                working_dir,
                                detected_agent,
                                detected_agent_checked,
                                exited,
                                exit_code,
                            );
                        }
                        self.auto_link_prs_from_terminal_output(&sess, &data);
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
                if !matches!(pane.status, PaneStatus::Running | PaneStatus::Starting) {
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
        match send_runner_request(endpoint, &RunnerRequest::WriteInput { data }).await {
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

    /// Strip every `#[cfg(test)]`-annotated item (whether a `mod tests { ... }` block,
    /// single `fn` helper, or `mod tests;` declaration) while preserving all surrounding
    /// production code and 1-based line numbers.
    fn strip_cfg_test_items(src: &str) -> Vec<(usize, &str)> {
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
                if line.contains(".upsert_pane(") {
                    pane_hits.push(format!("{rel}:{line_no}"));
                }
                if line.contains(".upsert_workspace(") {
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
}
