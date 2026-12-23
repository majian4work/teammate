//! Dark-first GPUI + `gpui-kit` desktop workbench UI for Teammate.
//!
//! Strictly follows `gpui-kit-design-guides`:
//! - All colors, borders, and radii read from `cx.theme()` (zero raw hex/RGB literals).
//! - Single session list ownership in the left sidebar (no duplicate top session tab bar).
//! - Native Markdown / HTML / Diff / Code preview via `gpui-kit` (zero WebView/Chromium).
//! - Communicates exclusively through `teammate-client` (zero dependency on `server-core`/`storage`).

extern crate gpui_kit as gpui;

pub mod ansi;
mod modals;
pub mod theme;
mod views;

use ansi::append_bounded_terminal_text;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputEvent, InputState},
    theme::{Theme, ThemeMode},
    v_flex,
};
use gpui_kit::*;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use teammate_client::TeammateClient;
use teammate_domain::{
    ApprovalItem, AuditEntry, BotRule, BotRun, BotTrigger, ConfirmationPolicy,
    DynamicCredentialKind, ForwardingMode, MemoryEntry, MemoryKind, PathAlias, PrRecord,
    RuntimeKind, ServerRecord, ServerStatus, SessionRecord, WorkspaceRecord, new_id,
};
use teammate_i18n::{Locale, TextKey, t};
use teammate_protocol::{
    BootstrapPlanSummary, CredentialCatalogView, DaemonStatus, DevContainerInfoView, HandoffReport,
    MemoryConfigView, RemoteBootstrapOutcome, RemoteSshProbeResult, RepoDiffFile,
    SelfEvolvePlanView, WorkspaceFileEntry,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Sessions,
    NeedsYou,
    PullRequests,
    Bots,
    Servers,
    Credentials,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMode {
    ByWorkspace,
    ByServer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightInspectorTab {
    Files,
    Changes,
    Env,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerSubTab {
    Nodes,
    Aliases,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchMode {
    Handoff,
    RemoteVerify,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveModal {
    NewSession,
    AddServer,
    SetupServer { server_id: String },
    PairMesh,
    SwitchServer { mode: SwitchMode },
    SelfEvolve,
}

#[derive(Debug, Clone)]
pub enum PreviewContent {
    Markdown {
        path: String,
        content: String,
        truncated: bool,
    },
    Html {
        path: String,
        content: String,
        truncated: bool,
    },
    Code {
        path: String,
        content: String,
        truncated: bool,
    },
    Diff {
        repo: String,
        path: String,
        diff_text: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct SessionTerminalBuffer {
    pub next_offset: u64,
    pub text: String,
    pub exited: bool,
}

#[derive(Debug, Clone, Default)]
pub struct WorkbenchSnapshot {
    pub status: Option<DaemonStatus>,
    pub servers: Vec<ServerRecord>,
    pub workspaces: Vec<WorkspaceRecord>,
    pub sessions: Vec<SessionRecord>,
    pub prs: Vec<PrRecord>,
    pub credentials: Option<CredentialCatalogView>,
    pub bot_rules: Vec<BotRule>,
    pub bot_runs: Vec<BotRun>,
    pub approvals: Vec<ApprovalItem>,
    pub audit_log: Vec<AuditEntry>,
    pub memory_config: Option<MemoryConfigView>,
    pub recent_memories: Vec<MemoryEntry>,
    pub last_error: Option<String>,
}

pub struct TeammateApp {
    pub(crate) client: Arc<TeammateClient>,
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
    pub(crate) locale: Locale,
    pub(crate) active_view: ActiveView,
    pub(crate) group_mode: GroupMode,
    pub(crate) right_tab: RightInspectorTab,
    pub(crate) server_sub_tab: ServerSubTab,
    pub(crate) terminal_drawer_open: bool,
    pub(crate) active_modal: Option<ActiveModal>,
    pub(crate) selected_session_id: Option<String>,
    pub(crate) terminal_buffers: BTreeMap<String, SessionTerminalBuffer>,
    pub(crate) current_files_dir: String,
    pub(crate) workspace_files: Vec<WorkspaceFileEntry>,
    pub(crate) workspace_diffs: Vec<RepoDiffFile>,
    pub(crate) workspace_devcontainer: Option<DevContainerInfoView>,
    pub(crate) preview: Option<PreviewContent>,
    pub(crate) snapshot: WorkbenchSnapshot,
    pub(crate) banner_message: Option<String>,

    // Interactive inputs
    pub(crate) composer_input: Entity<InputState>,
    pub(crate) drawer_term_input: Entity<InputState>,
    pub(crate) diff_comment_input: Entity<InputState>,

    // New Session modal state
    pub(crate) ns_server_id: String,
    pub(crate) ns_cwd_input: Entity<InputState>,
    pub(crate) ns_title_input: Entity<InputState>,
    pub(crate) ns_runtime: RuntimeKind,
    pub(crate) ns_use_devcontainer: bool,
    pub(crate) ns_selected_aliases: Vec<String>,

    // Add Custom Server modal state
    pub(crate) add_srv_id_input: Entity<InputState>,
    pub(crate) add_srv_host_input: Entity<InputState>,
    pub(crate) add_srv_user_input: Entity<InputState>,
    pub(crate) add_srv_root_input: Entity<InputState>,

    // Setup Server (GitHub Releases + manual fallback) modal state
    pub(crate) bootstrap_os: String,
    pub(crate) bootstrap_arch: String,
    pub(crate) bootstrap_plan: Option<BootstrapPlanSummary>,
    pub(crate) bootstrap_probe: Option<RemoteSshProbeResult>,
    pub(crate) bootstrap_outcome: Option<RemoteBootstrapOutcome>,

    // Switch Server / Remote Verify modal state
    pub(crate) switch_target_server: String,
    pub(crate) verify_cmd_input: Entity<InputState>,
    pub(crate) last_handoff_report: Option<HandoffReport>,

    // Self-Evolve modal state
    pub(crate) evolve_idea_input: Entity<InputState>,
    pub(crate) last_evolve_plan: Option<SelfEvolvePlanView>,

    // Servers -> Path Aliases form state
    pub(crate) alias_target_server: String,
    pub(crate) alias_name_input: Entity<InputState>,
    pub(crate) alias_path_input: Entity<InputState>,

    // Credentials -> Custom secret & Audit filter state
    pub(crate) cred_name_input: Entity<InputState>,
    pub(crate) cred_domains_input: Entity<InputState>,
    pub(crate) cred_secret_input: Entity<InputState>,
    pub(crate) audit_filter_input: Entity<InputState>,
    pub(crate) cred_new_mode: ForwardingMode,

    // PRs -> Quick link & filter state
    pub(crate) pr_repo_input: Entity<InputState>,
    pub(crate) pr_number_input: Entity<InputState>,
    pub(crate) pr_title_input: Entity<InputState>,
    pub(crate) hide_draft_prs: bool,

    // Bots -> Quick add rule form state
    pub(crate) bot_name_input: Entity<InputState>,
    pub(crate) bot_cron_input: Entity<InputState>,
    // Agent Memory & Hindsight inputs
    pub(crate) memory_note_input: Entity<InputState>,
    pub(crate) hindsight_url_input: Entity<InputState>,
    pub(crate) hindsight_prefix_input: Entity<InputState>,

    pub(crate) bot_precheck_input: Entity<InputState>,

    // Pair / Join Mesh modal state
    pub(crate) mesh_generated_token: Option<(String, String)>,
    pub(crate) mesh_peer_addr_input: Entity<InputState>,
    pub(crate) mesh_peer_token_input: Entity<InputState>,

    _subscriptions: Vec<Subscription>,
    _poll_task: Task<()>,
    _event_task: Task<()>,
}

impl TeammateApp {
    pub fn new(client: TeammateClient, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime for teammate-client"),
        );

        // Enforce dark-first developer theme on launch.
        Theme::change(ThemeMode::Dark, Some(window), cx);

        let default_cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string());

        let composer_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Send input or command to active session (Enter)…")
        });
        let drawer_term_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Run shell command in terminal drawer (Enter)…")
        });
        let diff_comment_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Add inline review comment for the agent…")
        });

        let ns_cwd_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/path/to/workspace")
                .default_value(default_cwd)
        });
        let ns_title_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Optional session title (auto-generated if empty)")
        });

        let add_srv_id_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. gpu-lab"));
        let add_srv_host_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 10.0.0.24 or gpu.lan"));
        let add_srv_user_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. mlops"));
        let add_srv_root_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. /srv/workspaces"));

        let verify_cmd_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("e.g. cargo test")
                .default_value("cargo test")
        });
        let evolve_idea_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("e.g. Add a filter in the PR panel to hide Draft PRs")
        });

        let alias_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Alias (e.g. models)"));
        let alias_path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Server-local path (e.g. /mnt/nvme/models)")
        });

        let cred_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Name (e.g. HF_TOKEN)"));
        let cred_domains_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Allowlist domains (comma-separated, e.g. huggingface.co)")
        });
        let cred_secret_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Secret value (stored only in local 0600 vault)")
                .masked(true)
        });
        let audit_filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter audit log (action, actor, target, detail)…")
        });

        let pr_repo_input = cx.new(|cx| InputState::new(window, cx).placeholder("owner/repo"));
        let pr_number_input = cx.new(|cx| InputState::new(window, cx).placeholder("#"));
        let pr_title_input = cx.new(|cx| InputState::new(window, cx).placeholder("PR title"));

        let bot_name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Bot rule name"));
        let bot_cron_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Optional cron (e.g. */5 * * * *)"));
        let bot_precheck_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Optional Precheck command (exit 0 to run)")
        });

        let memory_note_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Save workspace decision/fact (secrets auto-redacted)…")
        });
        let hindsight_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("http://localhost:8888")
                .default_value("http://localhost:8888")
        });
        let hindsight_prefix_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("tm-ws-")
                .default_value("tm-ws-")
        });

        let mesh_peer_addr_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("e.g. 10.0.0.15:47890 or gpu.lan:47890")
        });
        let mesh_peer_token_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("tmjoin-…"));

        // Subscribe to Enter key inside primary composer & bottom terminal drawer.
        let sub_composer = cx.subscribe_in(
            &composer_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.send_composer_input(window, cx);
                }
            },
        );
        let sub_drawer = cx.subscribe_in(
            &drawer_term_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.send_drawer_terminal_input(window, cx);
                }
            },
        );

        let client = Arc::new(client);

        let poll_task = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;

                let maybe_req = weak
                    .read_with(cx, |this, _| {
                        let sid = this.selected_session_id.clone()?;
                        let offset = this
                            .terminal_buffers
                            .get(&sid)
                            .map(|b| b.next_offset)
                            .unwrap_or(0);
                        Some((
                            Arc::clone(&this.client),
                            Arc::clone(&this.runtime),
                            sid,
                            offset,
                        ))
                    })
                    .ok()
                    .flatten();

                let Some((client, rt, sid, offset)) = maybe_req else {
                    if weak.upgrade().is_none() {
                        break;
                    }
                    continue;
                };

                let chunk = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(async move { client.read_terminal(sid.clone(), offset).await })
                    })
                    .await;

                if let Ok(chunk) = chunk
                    && (!chunk.data.is_empty() || chunk.exited)
                {
                    let _ = weak.update(cx, |this, cx| {
                        let buf = this
                            .terminal_buffers
                            .entry(chunk.session_id.clone())
                            .or_default();
                        if chunk.next_offset > buf.next_offset {
                            append_bounded_terminal_text(&mut buf.text, &chunk.data);
                            buf.next_offset = chunk.next_offset;
                        }
                        buf.exited = chunk.exited;
                        cx.notify();
                    });
                }
            }
        });

        // Live Mesh & daemon event stream (auto-reconnects cleanly across online `teammated`
        // upgrades and refreshes the workbench snapshot off the UI thread).
        let (ev_tx, ev_rx) = std::sync::mpsc::channel::<teammate_protocol::DaemonEvent>();
        let ev_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let ev_client = Arc::clone(&client);
            let stop_bg = Arc::clone(&ev_stop);
            runtime.spawn(async move {
                let mut last_seq = 0u64;
                while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                    let tx = ev_tx.clone();
                    let stop_cb = Arc::clone(&stop_bg);
                    let res = ev_client
                        .stream_events(last_seq, |ev| {
                            if ev.seq > last_seq {
                                last_seq = ev.seq;
                            }
                            if tx.send(ev).is_err() {
                                stop_cb.store(true, std::sync::atomic::Ordering::Relaxed);
                                return false;
                            }
                            !stop_cb.load(std::sync::atomic::Ordering::Relaxed)
                        })
                        .await;
                    if stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    if res.is_err() {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            });
        }

        let event_task = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(350))
                    .await;

                if weak.upgrade().is_none() {
                    ev_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    break;
                }

                let mut latest_banner: Option<String> = None;
                let mut got_events = false;
                while let Ok(ev) = ev_rx.try_recv() {
                    got_events = true;
                    if matches!(
                        ev.event_type.as_str(),
                        "approval.created"
                            | "pr.auto_linked"
                            | "mesh.peer_joined"
                            | "workspace.handed_off"
                    ) {
                        latest_banner = Some(ev.summary);
                    }
                }

                if !got_events {
                    continue;
                }

                let maybe_ctx = weak
                    .read_with(cx, |this, _| {
                        (Arc::clone(&this.client), Arc::clone(&this.runtime))
                    })
                    .ok();
                let Some((c, rt)) = maybe_ctx else {
                    break;
                };

                let snap_res = cx
                    .background_executor()
                    .spawn(async move { rt.block_on(fetch_snapshot(c)) })
                    .await;

                if let Ok(snap) = snap_res {
                    let _ = weak.update(cx, |this, cx| {
                        if this.selected_session_id.is_none() {
                            this.selected_session_id = snap.sessions.first().map(|s| s.id.clone());
                        }
                        this.snapshot = snap;
                        if let Some(msg) = latest_banner {
                            this.banner_message = Some(msg);
                        }
                        cx.notify();
                    });
                }
            }
        });

        let mut app = Self {
            client,
            runtime,
            locale: Locale::En,
            active_view: ActiveView::Sessions,
            group_mode: GroupMode::ByWorkspace,
            right_tab: RightInspectorTab::Files,
            server_sub_tab: ServerSubTab::Nodes,
            terminal_drawer_open: false,
            active_modal: None,
            selected_session_id: None,
            terminal_buffers: BTreeMap::new(),
            current_files_dir: String::new(),
            workspace_files: Vec::new(),
            workspace_diffs: Vec::new(),
            workspace_devcontainer: None,
            preview: None,
            snapshot: WorkbenchSnapshot::default(),
            banner_message: None,
            composer_input,
            drawer_term_input,
            diff_comment_input,
            ns_server_id: "local".to_string(),
            ns_cwd_input,
            ns_title_input,
            ns_runtime: RuntimeKind::LoginShell,
            ns_use_devcontainer: false,
            ns_selected_aliases: Vec::new(),
            add_srv_id_input,
            add_srv_host_input,
            add_srv_user_input,
            add_srv_root_input,
            bootstrap_os: "linux".to_string(),
            bootstrap_arch: "x86_64".to_string(),
            bootstrap_plan: None,
            bootstrap_probe: None,
            bootstrap_outcome: None,
            switch_target_server: "local".to_string(),
            verify_cmd_input,
            memory_note_input,
            hindsight_url_input,
            hindsight_prefix_input,
            last_handoff_report: None,
            evolve_idea_input,
            last_evolve_plan: None,
            alias_target_server: "local".to_string(),
            alias_name_input,
            alias_path_input,
            cred_name_input,
            cred_domains_input,
            cred_secret_input,
            audit_filter_input,
            cred_new_mode: ForwardingMode::HttpProxyHeader,
            pr_repo_input,
            pr_number_input,
            pr_title_input,
            hide_draft_prs: false,
            bot_name_input,
            bot_cron_input,
            bot_precheck_input,
            mesh_generated_token: None,
            mesh_peer_addr_input,
            mesh_peer_token_input,
            _subscriptions: vec![sub_composer, sub_drawer],
            _poll_task: poll_task,
            _event_task: event_task,
        };

        app.refresh_sync();
        app.refresh_workspace_inspector();
        app
    }

    pub(crate) fn active_session(&self) -> Option<&SessionRecord> {
        let id = self.selected_session_id.as_deref()?;
        self.snapshot.sessions.iter().find(|s| s.id == id)
    }

    pub(crate) fn active_working_dir(&self) -> String {
        if let Some(sess) = self.active_session() {
            return sess.working_dir.clone();
        }
        std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string())
    }

    pub(crate) fn refresh_sync(&mut self) {
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(fetch_snapshot(client));

        match res {
            Ok(snap) => {
                if self.selected_session_id.is_none() {
                    self.selected_session_id = snap.sessions.first().map(|s| s.id.clone());
                }
                self.snapshot = snap;
            }
            Err(err) => {
                self.snapshot.last_error = Some(err.to_string());
            }
        }
    }

    pub(crate) fn active_server_id(&self) -> Option<String> {
        self.active_session().map(|s| s.server_id.clone())
    }

    pub(crate) fn refresh_workspace_inspector(&mut self) {
        let dir = self.active_working_dir();
        let srv = self.active_server_id();
        let sub = self.current_files_dir.clone();
        let client = Arc::clone(&self.client);
        let (files, diffs, dc) = self.runtime.block_on(async move {
            let files = client
                .list_workspace_files(dir.clone(), srv.clone(), Some(sub), Some(400))
                .await
                .unwrap_or_default();
            let diffs = client
                .get_workspace_diff(dir.clone(), srv.clone())
                .await
                .unwrap_or_default();
            let dc = client.inspect_devcontainer(dir, srv).await.ok();
            (files, diffs, dc)
        });
        self.workspace_files = files;
        self.workspace_diffs = diffs;
        self.workspace_devcontainer = dc;
    }

    pub(crate) fn enter_workspace_dir(&mut self, rel_dir: String, cx: &mut Context<Self>) {
        self.current_files_dir = rel_dir.trim_matches('/').to_string();
        self.refresh_workspace_inspector();
        cx.notify();
    }

    pub(crate) fn navigate_workspace_dir_up(&mut self, cx: &mut Context<Self>) {
        if self.current_files_dir.is_empty() {
            return;
        }
        match self.current_files_dir.rsplit_once('/') {
            Some((parent, _)) => self.current_files_dir = parent.to_string(),
            None => self.current_files_dir.clear(),
        }
        self.refresh_workspace_inspector();
        cx.notify();
    }

    pub(crate) fn select_session(&mut self, sid: String, cx: &mut Context<Self>) {
        self.selected_session_id = Some(sid);
        self.current_files_dir.clear();
        self.refresh_workspace_inspector();
        cx.notify();
    }

    pub(crate) fn open_workspace_file_preview(&mut self, rel_path: String, cx: &mut Context<Self>) {
        let dir = self.active_working_dir();
        let srv = self.active_server_id();
        let client = Arc::clone(&self.client);
        let rel = rel_path.clone();
        let res = self
            .runtime
            .block_on(async move { client.read_workspace_file(dir, srv, rel).await });

        match res {
            Ok(file) => {
                let lower = file.relative_path.to_ascii_lowercase();
                self.preview = Some(if lower.ends_with(".md") || lower.ends_with(".markdown") {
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
                self.banner_message = Some(format!("Failed to open {rel_path}: {e}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn send_text_to_active_session(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(sid) = self.selected_session_id.clone() else {
            self.banner_message = Some("No active session selected.".into());
            cx.notify();
            return;
        };
        let mut bytes = text.into_bytes();
        bytes.push(b'\n');
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.write_terminal(sid, bytes).await });
        if let Err(e) = res {
            self.banner_message = Some(format!("Send failed: {e}"));
        }
        cx.notify();
    }

    pub(crate) fn send_composer_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer_input.read(cx).value().to_string();
        if text.is_empty() {
            return;
        }
        self.composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.send_text_to_active_session(text, cx);
    }

    pub(crate) fn send_drawer_terminal_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = self.drawer_term_input.read(cx).value().to_string();
        if text.is_empty() {
            return;
        }
        self.drawer_term_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.send_text_to_active_session(text, cx);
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
        self.send_text_to_active_session(formatted, cx);
        self.banner_message = Some(format!("Sent diff review note on {path}."));
        cx.notify();
    }

    pub(crate) fn stop_active_session(&mut self, cx: &mut Context<Self>) {
        let Some(sid) = self.selected_session_id.clone() else {
            return;
        };
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.stop_session(sid).await });
        match res {
            Ok(s) => {
                self.banner_message = Some(format!("Stopped session {}", s.id));
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Stop error: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn open_new_session_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Default to whatever server the user picked last time this session; fall back to
        // "local" if nothing was picked yet or that server has since disappeared from the list.
        if self.ns_server_id.is_empty()
            || !self
                .snapshot
                .servers
                .iter()
                .any(|s| s.id == self.ns_server_id)
        {
            self.ns_server_id = "local".to_string();
        }
        self.ns_runtime = RuntimeKind::LoginShell;
        self.ns_use_devcontainer = false;
        self.ns_selected_aliases.clear();
        let cwd = self.active_working_dir();
        self.ns_cwd_input
            .update(cx, |s, cx| s.set_value(cwd, window, cx));
        self.active_modal = Some(ActiveModal::NewSession);
        cx.notify();
    }

    pub(crate) fn select_new_session_server(
        &mut self,
        server_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ns_server_id = server_id.clone();
        self.ns_runtime = RuntimeKind::LoginShell;
        self.ns_use_devcontainer = false;
        self.ns_selected_aliases.clear();
        if let Some(srv) = self.snapshot.servers.iter().find(|s| s.id == server_id)
            && let Some(root) = srv.default_workspace_root.clone()
        {
            self.ns_cwd_input
                .update(cx, |s, cx| s.set_value(root, window, cx));
        }
        cx.notify();
    }

    pub(crate) fn submit_new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let server_id = self.ns_server_id.clone();
        let cwd = self.ns_cwd_input.read(cx).value().trim().to_string();
        let title_raw = self.ns_title_input.read(cx).value().trim().to_string();
        let title = if title_raw.is_empty() {
            None
        } else {
            Some(title_raw)
        };
        let runtime = self.ns_runtime;
        let use_devcontainer = self.ns_use_devcontainer;
        let aliases = self.ns_selected_aliases.clone();

        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .create_session(
                    server_id,
                    if cwd.is_empty() { ".".into() } else { cwd },
                    None,
                    title,
                    runtime,
                    use_devcontainer,
                    aliases,
                    None,
                    Vec::new(),
                )
                .await
        });

        match res {
            Ok(sess) => {
                self.selected_session_id = Some(sess.id.clone());
                self.active_modal = None;
                self.ns_title_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.banner_message = Some(format!("Started {} on {}", sess.title, sess.server_id));
                self.refresh_sync();
                self.refresh_workspace_inspector();
            }
            Err(e) => {
                self.banner_message = Some(format!("Failed to start session: {e}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn submit_add_custom_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.add_srv_id_input.read(cx).value().trim().to_string();
        let host = self.add_srv_host_input.read(cx).value().trim().to_string();
        let user_raw = self.add_srv_user_input.read(cx).value().trim().to_string();
        let root_raw = self.add_srv_root_input.read(cx).value().trim().to_string();
        if id.is_empty() || host.is_empty() {
            self.banner_message = Some("Server ID and Hostname are required.".into());
            cx.notify();
            return;
        }
        let user = (!user_raw.is_empty()).then_some(user_raw);
        let root = (!root_raw.is_empty()).then_some(root_raw);
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .add_custom_server(id.clone(), id, host, user, None, None, root)
                .await
        });
        match res {
            Ok(srv) => {
                self.active_modal = None;
                self.add_srv_id_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.add_srv_host_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.banner_message = Some(format!("Saved '{}' to Teammate servers.toml", srv.id));
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Add server failed: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn open_setup_server_modal(&mut self, server_id: String, cx: &mut Context<Self>) {
        self.bootstrap_probe = None;
        self.bootstrap_outcome = None;
        self.refresh_bootstrap_plan(&server_id);
        self.active_modal = Some(ActiveModal::SetupServer { server_id });
        cx.notify();
    }

    pub(crate) fn refresh_bootstrap_plan(&mut self, server_id: &str) {
        let client = Arc::clone(&self.client);
        let sid = server_id.to_string();
        let os = self.bootstrap_os.clone();
        let arch = self.bootstrap_arch.clone();
        self.bootstrap_plan = self
            .runtime
            .block_on(async move { client.build_bootstrap_plan(sid, os, arch, None).await })
            .ok();
    }

    pub(crate) fn run_remote_ssh_probe(&mut self, server_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let sid = server_id.clone();
        match self
            .runtime
            .block_on(async move { client.probe_remote_ssh(sid).await })
        {
            Ok(probe) => {
                if let Some(os) = &probe.detected_os {
                    self.bootstrap_os = os.clone();
                }
                if let Some(arch) = &probe.detected_arch {
                    self.bootstrap_arch = arch.clone();
                }
                self.banner_message = Some(probe.detail.clone());
                self.bootstrap_probe = Some(probe);
                self.refresh_bootstrap_plan(&server_id);
            }
            Err(e) => {
                self.banner_message = Some(format!("SSH probe error: {e}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn run_remote_github_bootstrap(
        &mut self,
        server_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let os = self.bootstrap_os.clone();
        let arch = self.bootstrap_arch.clone();
        match self.runtime.block_on(async move {
            client
                .execute_remote_bootstrap(server_id, os, arch, None)
                .await
        }) {
            Ok(outcome) => {
                self.bootstrap_plan = Some(outcome.plan.clone());
                self.banner_message = Some(if outcome.succeeded {
                    format!(
                        "Bootstrapped {} from GitHub Releases.",
                        outcome.plan.server_id
                    )
                } else {
                    format!(
                        "Auto-download failed for {} — copy manual fallback commands.",
                        outcome.plan.server_id
                    )
                });
                self.bootstrap_outcome = Some(outcome);
                self.refresh_sync();
            }
            Err(e) => {
                self.banner_message = Some(format!("Bootstrap error: {e}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn open_switch_server_modal(&mut self, mode: SwitchMode, cx: &mut Context<Self>) {
        self.last_handoff_report = None;
        if let Some(other) = self.snapshot.servers.iter().find(|s| s.id != "local") {
            self.switch_target_server = other.id.clone();
        }
        self.active_modal = Some(ActiveModal::SwitchServer { mode });
        cx.notify();
    }

    pub(crate) fn execute_server_switch(&mut self, mode: SwitchMode, cx: &mut Context<Self>) {
        let dir = self.active_working_dir();
        let target_server = self.switch_target_server.clone();
        let verify_cmd = self.verify_cmd_input.read(cx).value().trim().to_string();
        let client = Arc::clone(&self.client);

        let res = self.runtime.block_on(async move {
            let ws = client.scan_workspace("local".into(), dir, None).await?;
            match mode {
                SwitchMode::Handoff => client.handoff_workspace(ws.id, target_server, None).await,
                SwitchMode::RemoteVerify => {
                    client
                        .remote_verify(
                            ws.id,
                            target_server,
                            if verify_cmd.is_empty() {
                                "cargo test".into()
                            } else {
                                verify_cmd
                            },
                        )
                        .await
                }
            }
        });

        match res {
            Ok(report) => {
                self.banner_message = Some(format!(
                    "Packaged {} patch(es) ({} bytes) -> {}",
                    report.patches_packaged, report.delta_bytes, report.to_server_id
                ));
                self.last_handoff_report = Some(report);
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Switch failed: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn submit_self_evolve_plan(&mut self, cx: &mut Context<Self>) {
        let idea = self.evolve_idea_input.read(cx).value().trim().to_string();
        if idea.is_empty() {
            self.banner_message = Some("Please describe an improvement idea first.".into());
            cx.notify();
            return;
        }
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .plan_self_evolve(idea, RuntimeKind::CopilotCli, "local".into())
                .await
        });
        match res {
            Ok(plan) => {
                self.banner_message = Some(format!(
                    "Self-Evolve planned: {} ({})",
                    plan.branch, plan.trial_mode
                ));
                self.last_evolve_plan = Some(plan);
            }
            Err(e) => self.banner_message = Some(format!("Self-Evolve error: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn submit_launch_self_evolve(&mut self, cx: &mut Context<Self>) {
        let idea = self.evolve_idea_input.read(cx).value().trim().to_string();
        if idea.is_empty() {
            self.banner_message = Some("Please describe an improvement idea first.".into());
            cx.notify();
            return;
        }
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .launch_self_evolve(idea, RuntimeKind::CopilotCli, "local".into())
                .await
        });
        match res {
            Ok(launched) => {
                self.banner_message = Some(format!(
                    "Self-Evolve worktree ready ({}) — session launched!",
                    launched.plan.branch
                ));
                self.last_evolve_plan = Some(launched.plan);
                self.selected_session_id = Some(launched.session.id.clone());
                self.current_files_dir.clear();
                self.active_view = ActiveView::Sessions;
                self.active_modal = None;
                self.refresh_sync();
                self.refresh_workspace_inspector();
            }
            Err(e) => self.banner_message = Some(format!("Self-Evolve launch failed: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn reprobe_local_server(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let _ = self
            .runtime
            .block_on(async move { client.probe_local_server().await });
        self.banner_message = Some("Re-probed local server capabilities.".into());
        self.refresh_sync();
        cx.notify();
    }

    pub(crate) fn submit_add_path_alias(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.alias_name_input.read(cx).value().trim().to_string();
        let path = self.alias_path_input.read(cx).value().trim().to_string();
        if name.is_empty() || path.is_empty() {
            return;
        }
        let Some(srv) = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == self.alias_target_server)
            .cloned()
        else {
            return;
        };
        let mut aliases = srv.path_aliases;
        aliases.retain(|a| a.name != name);
        aliases.push(PathAlias {
            name: name.clone(),
            local_path: path,
            read_only: true,
            description: "Server-local alias".into(),
        });
        let venvs = srv.local_venvs;
        let sid = srv.id;
        let client = Arc::clone(&self.client);
        let _ = self
            .runtime
            .block_on(async move { client.set_server_aliases(sid, aliases, venvs).await });
        self.alias_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.alias_path_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.banner_message = Some(format!("Saved server-local alias .tm/{name}"));
        self.refresh_sync();
        cx.notify();
    }

    pub(crate) fn remove_path_alias(&mut self, alias_name: &str, cx: &mut Context<Self>) {
        let Some(srv) = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == self.alias_target_server)
            .cloned()
        else {
            return;
        };
        let mut aliases = srv.path_aliases;
        aliases.retain(|a| a.name != alias_name);
        let venvs = srv.local_venvs;
        let sid = srv.id;
        let client = Arc::clone(&self.client);
        let _ = self
            .runtime
            .block_on(async move { client.set_server_aliases(sid, aliases, venvs).await });
        self.refresh_sync();
        cx.notify();
    }

    pub(crate) fn toggle_dynamic_cred(
        &mut self,
        kind: DynamicCredentialKind,
        enabled: bool,
        policy: Option<ConfirmationPolicy>,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let _ = self.runtime.block_on(async move {
            client
                .toggle_dynamic_credential(kind, enabled, policy)
                .await
        });
        self.refresh_sync();
        cx.notify();
    }

    pub(crate) fn submit_add_custom_credential(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.cred_name_input.read(cx).value().trim().to_string();
        let domains_raw = self.cred_domains_input.read(cx).value().trim().to_string();
        let secret_raw = self.cred_secret_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let secret_value = if secret_raw.is_empty() {
            None
        } else {
            Some(secret_raw)
        };
        let domains: Vec<String> = domains_raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let mode = self.cred_new_mode;
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .upsert_custom_credential(
                    name.clone(),
                    true,
                    mode,
                    domains,
                    "Authorization".into(),
                    "Bearer ".into(),
                    secret_value,
                )
                .await
        });
        if res.is_ok() {
            self.cred_name_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.cred_domains_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.cred_secret_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.banner_message =
                Some("Saved custom credential (secret isolated to client 0600 vault).".into());
            self.refresh_sync();
        }
        cx.notify();
    }

    pub(crate) fn delete_custom_credential(&mut self, name: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let _ = self
            .runtime
            .block_on(async move { client.delete_custom_credential(name).await });
        self.refresh_sync();
        cx.notify();
    }

    pub(crate) fn submit_link_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo = self.pr_repo_input.read(cx).value().trim().to_string();
        let num_str = self.pr_number_input.read(cx).value().trim().to_string();
        let title = self.pr_title_input.read(cx).value().trim().to_string();
        let Ok(number) = num_str.parse::<u64>() else {
            self.banner_message = Some("Enter a valid numeric PR number.".into());
            cx.notify();
            return;
        };
        if repo.is_empty() || title.is_empty() {
            return;
        }
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .link_pr(repo, number, title, "main".into(), None, None)
                .await
        });
        if res.is_ok() {
            self.pr_number_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.pr_title_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.refresh_sync();
        }
        cx.notify();
    }

    pub(crate) fn sync_github_prs(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.sync_prs(None).await });
        match res {
            Ok(report) => {
                if let Some(warn) = report.warning {
                    self.banner_message = Some(format!(
                        "PR sync: {} updated across {} repo(s) ({warn})",
                        report.prs_updated,
                        report.repos_synced.len()
                    ));
                } else {
                    self.banner_message = Some(format!(
                        "Synced {} PRs across {} GitHub repo(s).",
                        report.prs_updated,
                        report.repos_synced.len()
                    ));
                }
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("PR sync failed: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn submit_add_bot_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.bot_name_input.read(cx).value().trim().to_string();
        let cron_raw = self.bot_cron_input.read(cx).value().trim().to_string();
        let precheck_raw = self.bot_precheck_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let trigger = if cron_raw.is_empty() {
            BotTrigger::Manual
        } else {
            BotTrigger::Schedule { cron: cron_raw }
        };
        let rule = BotRule {
            id: new_id("bot"),
            name,
            enabled: false, // New rules always start paused for safety.
            trigger,
            target_server_id: "local".into(),
            precheck_command: (!precheck_raw.is_empty()).then_some(precheck_raw),
            instructions_md: "Review failing checks and propose minimal fix.".into(),
            ..Default::default()
        };
        let client = Arc::clone(&self.client);
        let _ = self
            .runtime
            .block_on(async move { client.upsert_bot_rule(rule).await });
        self.bot_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.bot_cron_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.bot_precheck_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.refresh_sync();
        cx.notify();
    }

    pub(crate) fn toggle_bot_rule_enabled(
        &mut self,
        mut rule: BotRule,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        rule.enabled = enabled;
        let name = rule.name.clone();
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.upsert_bot_rule(rule).await });
        match res {
            Ok(_) => {
                self.banner_message = Some(format!(
                    "Bot '{name}' {}",
                    if enabled { "enabled" } else { "paused" }
                ));
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Bot update failed: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn delete_bot_rule_by_id(&mut self, rule_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let _ = self
            .runtime
            .block_on(async move { client.delete_bot_rule(rule_id).await });
        self.refresh_sync();
        cx.notify();
    }

    pub(crate) fn trigger_bot_rule_now(&mut self, rule_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.trigger_bot_now(rule_id).await });
        if let Ok(run) = res {
            self.banner_message = Some(format!("Bot run {:?}: {}", run.status, run.summary));
            self.refresh_sync();
        }
        cx.notify();
    }

    pub(crate) fn resolve_approval_item(
        &mut self,
        id: String,
        approved: bool,
        expected_version: u64,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .resolve_approval(id, approved, expected_version)
                .await
        });
        match res {
            Ok(_) => self.refresh_sync(),
            Err(e) => self.banner_message = Some(format!("Approval conflict: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn toggle_workspace_auto_checkpoint(
        &mut self,
        workspace_id: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let _ = self.runtime.block_on(async move {
            client
                .set_workspace_auto_checkpoint(workspace_id, enabled)
                .await
        });
        self.refresh_sync();
        cx.notify();
    }

    pub(crate) fn active_workspace_name(&self) -> String {
        if let Some(sess) = self.active_session()
            && let Some(wid) = sess.workspace_id.as_deref()
            && let Some(ws) = self.snapshot.workspaces.iter().find(|w| w.id == wid)
        {
            return ws.name.clone();
        }
        std::path::Path::new(&self.active_working_dir())
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "default".to_string())
    }

    pub(crate) fn submit_remember_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let note = self.memory_note_input.read(cx).value().trim().to_string();
        if note.is_empty() {
            return;
        }
        let ws_name = self.active_workspace_name();
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .remember_note(ws_name, MemoryKind::Decision, note, vec!["ui".to_string()])
                .await
        });
        match res {
            Ok(_) => {
                self.memory_note_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.banner_message =
                    Some("Saved scrubbed memory note (Layer 1 SQLite FTS5)".to_string());
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Memory save failed: {e}")),
        }
        cx.notify();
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
        let res = self
            .runtime
            .block_on(async move { client.set_memory_config(cfg).await });
        match res {
            Ok(_) => {
                self.banner_message = Some(format!(
                    "Hindsight MCP integration {}",
                    if enabled { "enabled" } else { "disabled" }
                ));
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Hindsight config failed: {e}")),
        }
        cx.notify();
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

    pub(crate) fn sync_mesh_now(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.sync_mesh_now().await });
        match res {
            Ok(rep) => {
                self.banner_message = Some(format!(
                    "Mesh sync complete: {}/{} peers online (pulled {}, pushed {})",
                    rep.peers_online, rep.peers_checked, rep.events_pulled, rep.events_pushed
                ));
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Mesh sync failed: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn remove_server(&mut self, server_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.remove_server(server_id).await });
        match res {
            Ok(msg) => {
                self.banner_message = Some(msg);
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Remove server failed: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn generate_mesh_join_token(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.create_join_token().await });
        match res {
            Ok((token, mesh_addr)) => {
                self.mesh_generated_token = Some((token, mesh_addr));
                self.banner_message =
                    Some("Generated one-time mTLS Mesh pairing token.".to_string());
            }
            Err(e) => self.banner_message = Some(format!("Join token generation failed: {e}")),
        }
        cx.notify();
    }

    pub(crate) fn submit_join_mesh_peer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let peer_addr = self
            .mesh_peer_addr_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let token = self
            .mesh_peer_token_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if peer_addr.is_empty() || token.is_empty() {
            self.banner_message =
                Some("Enter both Peer Mesh Address and Join Token first.".to_string());
            cx.notify();
            return;
        }
        let client = Arc::clone(&self.client);
        let res = self
            .runtime
            .block_on(async move { client.join_peer(peer_addr, token).await });
        match res {
            Ok(msg) => {
                self.mesh_peer_addr_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.mesh_peer_token_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.banner_message = Some(msg);
                self.active_modal = None;
                self.refresh_sync();
            }
            Err(e) => self.banner_message = Some(format!("Mesh join failed: {e}")),
        }
        cx.notify();
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mesh_label = self
            .snapshot
            .status
            .as_ref()
            .map(|s| {
                format!(
                    "Mesh {}/{} online{}",
                    s.online_servers,
                    s.total_servers,
                    if s.mesh_tls { " · mTLS" } else { "" }
                )
            })
            .unwrap_or_else(|| "Connecting to teammated…".to_string());

        TitleBar::new().child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .px_3()
                .child(
                    h_flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(cx.theme().foreground)
                                .child(t(loc, TextKey::AppTitle)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(mesh_label),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("improve-teammate")
                                .ghost()
                                .xsmall()
                                .label(t(loc, TextKey::ImproveTeammate))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.active_modal = Some(ActiveModal::SelfEvolve);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("refresh-all")
                                .ghost()
                                .xsmall()
                                .icon(IconName::RefreshCw)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_sync();
                                    this.refresh_workspace_inspector();
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }

    fn render_activity_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let items = [
            (
                ActiveView::Sessions,
                IconName::SquareTerminal,
                t(loc, TextKey::NavSessions),
            ),
            (
                ActiveView::NeedsYou,
                IconName::Bell,
                t(loc, TextKey::NavNeedsYou),
            ),
            (
                ActiveView::PullRequests,
                IconName::Github,
                t(loc, TextKey::NavPullRequests),
            ),
            (ActiveView::Bots, IconName::Bot, t(loc, TextKey::NavBots)),
            (
                ActiveView::Servers,
                IconName::Network,
                t(loc, TextKey::NavServers),
            ),
            (
                ActiveView::Credentials,
                IconName::EyeOff,
                t(loc, TextKey::NavCredentials),
            ),
            (
                ActiveView::Settings,
                IconName::Settings,
                t(loc, TextKey::NavSettings),
            ),
        ];

        let mut bar = v_flex()
            .w_12()
            .min_w_12()
            .flex_shrink_0()
            .h_full()
            .py_2()
            .gap_2()
            .items_center()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border);

        for (idx, (view, icon, label)) in items.into_iter().enumerate() {
            let active = self.active_view == view;
            let btn = Button::new(("nav", idx))
                .ghost()
                .w_8()
                .h_8()
                .flex_shrink_0()
                .icon(Icon::new(icon).small())
                .tooltip(label)
                .selected(active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.active_view = view;
                    cx.notify();
                }));
            bar = bar.child(btn);
        }

        bar
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let right = self
            .banner_message
            .as_deref()
            .or(self.snapshot.last_error.as_deref())
            .unwrap_or("Detached teammated · Local IPC active");
        h_flex()
            .h_6()
            .flex_shrink_0()
            .pl_3()
            .pr_1()
            .items_center()
            .justify_between()
            .bg(cx.theme().sidebar)
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "Sessions: {} · Servers: {}/{} · PRs: {} · Bots: {}",
                        self.snapshot.sessions.len(),
                        self.snapshot
                            .servers
                            .iter()
                            .filter(|s| s.status == ServerStatus::Online)
                            .count(),
                        self.snapshot.servers.len(),
                        self.snapshot.prs.len(),
                        self.snapshot.bot_rules.len()
                    )),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(cx.theme().muted_foreground)
                            .child(right.to_string()),
                    )
                    .child(
                        div()
                            .id("window-resize-grip")
                            .flex()
                            .items_center()
                            .justify_center()
                            .w_5()
                            .h_5()
                            .cursor(CursorStyle::ResizeUpLeftDownRight)
                            .text_color(cx.theme().muted_foreground)
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                cx.stop_propagation();
                                window.start_window_resize(ResizeEdge::BottomRight);
                            })
                            .child(Icon::new(IconName::ResizeCorner).xsmall()),
                    ),
            )
    }
}

impl Render for TeammateApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let main_body = match self.active_view {
            ActiveView::Sessions => self.render_sessions_view(cx).into_any_element(),
            ActiveView::NeedsYou => self.render_needs_you_view(cx).into_any_element(),
            ActiveView::PullRequests => self.render_prs_view(cx).into_any_element(),
            ActiveView::Bots => self.render_bots_view(cx).into_any_element(),
            ActiveView::Servers => self.render_servers_view(cx).into_any_element(),
            ActiveView::Credentials => self.render_credentials_view(cx).into_any_element(),
            ActiveView::Settings => self.render_settings_view(cx).into_any_element(),
        };

        let modal = self.render_active_modal(cx);

        div()
            .relative()
            .size_full()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" && this.active_modal.is_some() {
                    this.active_modal = None;
                    cx.notify();
                }
            }))
            .child(
                v_flex()
                    .size_full()
                    .overflow_hidden()
                    .bg(cx.theme().background)
                    .text_color(cx.theme().foreground)
                    .child(self.render_title_bar(cx))
                    .child(
                        h_flex()
                            .flex_1()
                            .size_full()
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .child(self.render_activity_bar(cx))
                            .child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .h_full()
                                    .overflow_hidden()
                                    .child(main_body),
                            ),
                    )
                    .child(self.render_status_bar(cx)),
            )
            .children(modal)
    }
}

async fn fetch_snapshot(
    client: Arc<TeammateClient>,
) -> Result<WorkbenchSnapshot, teammate_client::ClientError> {
    let status = client.status().await?;
    let servers = client.list_servers().await.unwrap_or_default();
    let workspaces = client.list_workspaces().await.unwrap_or_default();
    let sessions = client.list_sessions().await.unwrap_or_default();
    let prs = client.list_prs().await.unwrap_or_default();
    let credentials = client.list_credentials().await.ok();
    let (bot_rules, bot_runs) = client.list_bots().await.unwrap_or_default();
    let approvals = client.list_approvals().await.unwrap_or_default();
    let audit_log = client.list_audit_log(60).await.unwrap_or_default();
    let memory_config = client.get_memory_config().await.ok();
    let recent_memories = client
        .recall_memory(None, String::new(), Some(12))
        .await
        .unwrap_or_default();
    Ok(WorkbenchSnapshot {
        status: Some(status),
        servers,
        workspaces,
        sessions,
        prs,
        credentials,
        bot_rules,
        bot_runs,
        approvals,
        audit_log,
        memory_config,
        recent_memories,
        last_error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::WorkbenchSnapshot;
    use teammate_domain::{
        CiStatus, ConfirmationPolicy, CustomCredentialMetadata, DynamicCredentialKind,
        DynamicCredentialState, ForwardingMode, PrRecord, PrState, ReviewDecision, RuntimeKind,
        ServerRecord, ServerSource, ServerStatus, SessionRecord, SessionStatus,
    };
    use teammate_i18n::{Locale, TextKey, t};
    use teammate_protocol::CredentialCatalogView;

    #[test]
    fn workbench_snapshot_models_two_zone_creds_and_repo_prs() {
        let snap = WorkbenchSnapshot {
            status: None,
            servers: vec![
                ServerRecord {
                    id: "local".into(),
                    display_name: "local (workstation)".into(),
                    source: ServerSource::Local,
                    status: ServerStatus::Online,
                    ..Default::default()
                },
                ServerRecord {
                    id: "gpu-03".into(),
                    display_name: "gpu-03".into(),
                    source: ServerSource::SshConfig,
                    status: ServerStatus::NotInitialized,
                    ..Default::default()
                },
            ],
            workspaces: Vec::new(),
            sessions: vec![SessionRecord {
                id: "sess-1".into(),
                title: "copilot-cli · rag-platform".into(),
                workspace_name: "rag-platform".into(),
                server_id: "local".into(),
                working_dir: "/srv/ws/rag-platform".into(),
                runtime: RuntimeKind::CopilotCli,
                agent_label: "copilot-cli".into(),
                status: SessionStatus::Running,
                ..Default::default()
            }],
            prs: vec![PrRecord {
                id: "majian4work/teammate#1".into(),
                repo: "majian4work/teammate".into(),
                number: 1,
                title: "Initial GPUI workbench".into(),
                branch: "feat/ui".into(),
                url: "https://github.com/majian4work/teammate/pull/1".into(),
                state: PrState::Open,
                ci_status: CiStatus::Passing,
                review_decision: ReviewDecision::Approved,
                workspace_name: Some("teammate-dev".into()),
                ..Default::default()
            }],
            credentials: Some(CredentialCatalogView {
                dynamic: vec![DynamicCredentialState {
                    id: "dyn-ssh-agent".into(),
                    kind: DynamicCredentialKind::SshAgent,
                    display_name: "Local SSH Agent".into(),
                    enabled: true,
                    detected_locally: true,
                    policy: ConfirmationPolicy::ConfirmEveryUse,
                    provider_clients: vec!["local".into()],
                }],
                custom: vec![CustomCredentialMetadata {
                    id: "custom-hf_token".into(),
                    name: "HF_TOKEN".into(),
                    enabled: true,
                    mode: ForwardingMode::HttpProxyHeader,
                    domain_allowlist: vec!["huggingface.co".into()],
                    ..Default::default()
                }],
                secret_stored_locally: vec!["HF_TOKEN".into()],
                proxy_url: Some("http://127.0.0.1:45555".into()),
            }),
            bot_rules: Vec::new(),
            bot_runs: Vec::new(),
            approvals: Vec::new(),
            audit_log: Vec::new(),
            memory_config: None,
            recent_memories: Vec::new(),
            last_error: None,
        };

        assert_eq!(snap.servers.len(), 2);
        assert_eq!(snap.prs[0].repo, "majian4work/teammate");
        assert_eq!(snap.credentials.as_ref().unwrap().dynamic.len(), 1);
        assert_eq!(snap.credentials.as_ref().unwrap().custom.len(), 1);
        assert_eq!(t(Locale::En, TextKey::NavSessions), "Sessions");
        assert_eq!(t(Locale::ZhCn, TextKey::NavSessions), "会话");
    }
}
