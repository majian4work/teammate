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
pub mod term;
pub mod theme;
mod views;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::InputState,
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
    RuntimeKind, ServerRecord, ServerStatus, SessionRecord, SessionStatus, WorkspaceRecord, new_id,
};
use teammate_i18n::{Locale, TextKey, t};
use teammate_protocol::{
    BootstrapPlanSummary, CredentialCatalogView, DaemonStatus, DevContainerInfoView, HandoffReport,
    MemoryConfigView, RemoteBootstrapOutcome, RemoteSshProbeResult, RepoDiffFile,
    SelfEvolvePlanView, WorkspaceFileEntry,
};
use term::TermGrid;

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

pub(crate) const DEFAULT_TERMINAL_FONT_SIZE: f32 = 14.0;
pub(crate) const MIN_TERMINAL_FONT_SIZE: f32 = 10.0;
pub(crate) const MAX_TERMINAL_FONT_SIZE: f32 = 28.0;

fn ui_prefs_path() -> Option<std::path::PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(std::path::PathBuf::from(xdg).join("teammate/ui-prefs.conf"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Some(std::path::PathBuf::from(home).join(".config/teammate/ui-prefs.conf"));
    }
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.is_empty()
    {
        return Some(std::path::PathBuf::from(appdata).join("teammate/ui-prefs.conf"));
    }
    None
}

fn load_terminal_font_size() -> f32 {
    let Some(path) = ui_prefs_path() else {
        return DEFAULT_TERMINAL_FONT_SIZE;
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return DEFAULT_TERMINAL_FONT_SIZE;
    };
    raw.lines()
        .find_map(|line| line.strip_prefix("terminal_font_size="))
        .and_then(|v| v.trim().parse::<f32>().ok())
        .map(|v| v.clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE))
        .unwrap_or(DEFAULT_TERMINAL_FONT_SIZE)
}

fn save_terminal_font_size(size: f32) {
    let Some(path) = ui_prefs_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, format!("terminal_font_size={size}\n"));
}

/// Compact working-directory label for sidebar rows and quick-pick directory chips:
/// replaces the user's `$HOME` prefix with `~` and trims deep paths to their tail.
pub(crate) fn shorten_path_display(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "." {
        return ".".to_string();
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok();
    let display = if let Some(home) = home.as_deref()
        && !home.is_empty()
    {
        if trimmed == home {
            "~".to_string()
        } else if let Some(rest) = trimmed.strip_prefix(home)
            && (rest.starts_with('/') || rest.starts_with('\\'))
        {
            format!("~{rest}")
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };
    let parts: Vec<&str> = display
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() > 3 {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        display
    }
}

/// Live terminal state for one session: raw-offset bookkeeping for the 250ms PTY-output poll
/// loop, plus a real VT100 grid (`alacritty_terminal`) fed from that polled output so the
/// center pane can render actual colors/cursor-addressed redraws instead of flat stripped text.
pub struct SessionTerminalBuffer {
    pub next_offset: u64,
    pub exited: bool,
    pub grid: TermGrid,
    /// Last (cols, rows) we told both the grid and the remote PTY about, so repeated
    /// `on_measured` callbacks from every single paint pass can cheaply no-op.
    pub negotiated_cols: u16,
    pub negotiated_rows: u16,
}

impl SessionTerminalBuffer {
    fn new() -> Self {
        const DEFAULT_COLS: usize = 120;
        const DEFAULT_ROWS: usize = 32;
        Self {
            next_offset: 0,
            exited: false,
            grid: TermGrid::new(DEFAULT_COLS, DEFAULT_ROWS),
            negotiated_cols: DEFAULT_COLS as u16,
            negotiated_rows: DEFAULT_ROWS as u16,
        }
    }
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
    pub(crate) right_tab: RightInspectorTab,
    pub(crate) right_panel_open: bool,
    pub(crate) server_sub_tab: ServerSubTab,
    pub(crate) active_modal: Option<ActiveModal>,
    pub(crate) selected_session_id: Option<String>,
    pub(crate) open_terminal_tabs: Vec<String>,
    pub(crate) tabs_initialized: bool,
    pub(crate) terminal_buffers: BTreeMap<String, SessionTerminalBuffer>,
    /// Shared keyboard focus target for the center-pane terminal canvas element (there's only
    /// ever one visible at a time, so a single handle is enough — click-to-focus via
    /// `on_mouse_down`, real-time key capture via `on_key_down`).
    pub(crate) term_focus_handle: FocusHandle,
    pub(crate) terminal_font: Font,
    pub(crate) terminal_font_size: f32,
    pub(crate) poll_boost: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) current_files_dir: String,
    pub(crate) workspace_files: Vec<WorkspaceFileEntry>,
    pub(crate) workspace_diffs: Vec<RepoDiffFile>,
    pub(crate) workspace_devcontainer: Option<DevContainerInfoView>,
    pub(crate) preview: Option<PreviewContent>,
    pub(crate) snapshot: WorkbenchSnapshot,
    pub(crate) banner_message: Option<String>,

    // Interactive inputs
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

        let term_focus_handle = cx.focus_handle();
        let installed_fonts = window.text_system().all_font_names();
        let terminal_font = crate::term::resolve_terminal_font(
            cx.theme().mono_font_family.clone(),
            &installed_fonts,
        );
        let terminal_font_size = load_terminal_font_size();

        let client = Arc::new(client);
        let poll_boost = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let poll_boost_bg = Arc::clone(&poll_boost);

        let poll_task = cx.spawn(async move |weak, cx| {
            let mut active_ticks: u8 = 20;
            let mut poll_tick: u64 = 0;
            let mut bg_cursor: usize = 0;
            loop {
                poll_tick = poll_tick.wrapping_add(1);
                if poll_boost_bg.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    active_ticks = 20;
                }
                let delay = if active_ticks > 0 {
                    active_ticks -= 1;
                    Duration::from_millis(12)
                } else {
                    Duration::from_millis(100)
                };
                cx.background_executor().timer(delay).await;

                let maybe_reqs = weak
                    .read_with(cx, |this, _| {
                        let mut targets: Vec<(String, u64)> = Vec::new();
                        if let Some(sid) = this.selected_session_id.clone() {
                            let offset = this
                                .terminal_buffers
                                .get(&sid)
                                .map(|b| b.next_offset)
                                .unwrap_or(0);
                            targets.push((sid, offset));
                        }
                        // Also round-robin poll one background open tab every 8 ticks so its
                        // dynamic OSC title/cwd stays fresh even when unfocused.
                        if poll_tick.is_multiple_of(8) {
                            let bg_tabs: Vec<&String> = this
                                .open_terminal_tabs
                                .iter()
                                .filter(|id| {
                                    this.selected_session_id.as_deref() != Some(id.as_str())
                                })
                                .collect();
                            if !bg_tabs.is_empty() {
                                let bg_sid = bg_tabs[bg_cursor % bg_tabs.len()].clone();
                                let bg_offset = this
                                    .terminal_buffers
                                    .get(&bg_sid)
                                    .map(|b| b.next_offset)
                                    .unwrap_or(0);
                                targets.push((bg_sid, bg_offset));
                            }
                        }
                        if targets.is_empty() {
                            None
                        } else {
                            Some((Arc::clone(&this.client), Arc::clone(&this.runtime), targets))
                        }
                    })
                    .ok()
                    .flatten();

                let Some((client, rt, targets)) = maybe_reqs else {
                    if weak.upgrade().is_none() {
                        break;
                    }
                    continue;
                };
                if targets.len() > 1 {
                    bg_cursor = bg_cursor.wrapping_add(1);
                }

                let chunks = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(async move {
                            let mut out = Vec::with_capacity(targets.len());
                            for (sid, offset) in targets {
                                if let Ok(mut chunk) =
                                    client.read_terminal(sid.clone(), offset).await
                                    && (!chunk.data.is_empty() || chunk.exited)
                                {
                                    // Burst-coalesce multi-write shell redraws (e.g. zsh-autocomplete
                                    // clear + command output + prompt redraw) over a brief 4ms window
                                    // so intermediate cleared/partial frames are never painted.
                                    if !chunk.exited {
                                        for _ in 0..3 {
                                            tokio::time::sleep(Duration::from_millis(4)).await;
                                            match client
                                                .read_terminal(sid.clone(), chunk.next_offset)
                                                .await
                                            {
                                                Ok(more)
                                                    if !more.data.is_empty() || more.exited =>
                                                {
                                                    chunk.data.extend_from_slice(&more.data);
                                                    chunk.next_offset = more.next_offset;
                                                    chunk.exited = more.exited;
                                                    if more.exited {
                                                        break;
                                                    }
                                                }
                                                _ => break,
                                            }
                                        }
                                    }
                                    out.push(chunk);
                                }
                            }
                            out
                        })
                    })
                    .await;

                if !chunks.is_empty() {
                    active_ticks = 20;
                    let answerbacks = weak.update(cx, |this, cx| {
                        let mut all_answerbacks: Vec<(String, Vec<u8>)> = Vec::new();
                        for chunk in &chunks {
                            let buf = this
                                .terminal_buffers
                                .entry(chunk.session_id.clone())
                                .or_insert_with(SessionTerminalBuffer::new);
                            if chunk.next_offset > buf.next_offset {
                                for bytes in buf.grid.feed(&chunk.data) {
                                    all_answerbacks.push((chunk.session_id.clone(), bytes));
                                }
                                buf.next_offset = chunk.next_offset;
                            }
                            buf.exited = chunk.exited;
                            if chunk.exited {
                                buf.grid.set_exited(true);
                            }
                        }
                        cx.notify();
                        (
                            all_answerbacks,
                            Arc::clone(&this.client),
                            Arc::clone(&this.runtime),
                        )
                    });

                    // Some terminal escape sequences (cursor position reports, OSC color
                    // queries, …) expect an immediate reply written back to the PTY — forward
                    // any the VT100 parser generated while processing this chunk.
                    if let Ok((answerbacks, client, rt)) = answerbacks {
                        for (sid, bytes) in answerbacks {
                            let client = Arc::clone(&client);
                            let rt = Arc::clone(&rt);
                            cx.background_executor()
                                .spawn(async move {
                                    let _ = rt.block_on(async move {
                                        client.write_terminal(sid, bytes).await
                                    });
                                })
                                .detach();
                        }
                    }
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
                        this.sync_tabs_with_snapshot(&snap);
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
            right_tab: RightInspectorTab::Files,
            right_panel_open: false,
            server_sub_tab: ServerSubTab::Nodes,
            active_modal: None,
            selected_session_id: None,
            open_terminal_tabs: Vec::new(),
            tabs_initialized: false,
            terminal_buffers: BTreeMap::new(),
            term_focus_handle,
            terminal_font,
            terminal_font_size,
            poll_boost,
            current_files_dir: String::new(),
            workspace_files: Vec::new(),
            workspace_diffs: Vec::new(),
            workspace_devcontainer: None,
            preview: None,
            snapshot: WorkbenchSnapshot::default(),
            banner_message: None,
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
            _subscriptions: Vec::new(),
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

    /// Prefer the live OSC 0/2 terminal title (e.g. current command or shell prompt title)
    /// when available, falling back to the session's static title.
    pub(crate) fn session_display_title(&self, sess: &SessionRecord) -> String {
        if let Some(title) = self
            .terminal_buffers
            .get(&sess.id)
            .and_then(|b| b.grid.title())
        {
            return title;
        }
        sess.title.clone()
    }

    /// Prefer the live OSC 7 working directory reported by the shell when available.
    pub(crate) fn session_display_cwd(&self, sess: &SessionRecord) -> String {
        if let Some(cwd) = self
            .terminal_buffers
            .get(&sess.id)
            .and_then(|b| b.grid.cwd())
        {
            return cwd.to_string();
        }
        sess.working_dir.clone()
    }

    pub(crate) fn active_working_dir(&self) -> String {
        if let Some(sess) = self.active_session() {
            return self.session_display_cwd(sess);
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
                self.sync_tabs_with_snapshot(&snap);
                self.snapshot = snap;
            }
            Err(err) => {
                self.snapshot.last_error = Some(err.to_string());
            }
        }
    }

    pub(crate) fn sync_tabs_with_snapshot(&mut self, snap: &WorkbenchSnapshot) {
        self.open_terminal_tabs.retain(|id| {
            snap.sessions.iter().any(|s| {
                &s.id == id && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
            })
        });

        if !self.tabs_initialized && !snap.sessions.is_empty() {
            self.tabs_initialized = true;
            let active: Vec<String> = snap
                .sessions
                .iter()
                .filter(|s| !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed))
                .map(|s| s.id.clone())
                .collect();
            if !active.is_empty() {
                self.open_terminal_tabs = active;
                self.selected_session_id = self.open_terminal_tabs.first().cloned();
            }
        }

        if let Some(sid) = self.selected_session_id.clone() {
            let is_active = snap.sessions.iter().any(|s| {
                s.id == sid && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
            });
            if is_active {
                if !self.open_terminal_tabs.contains(&sid) {
                    self.open_terminal_tabs.push(sid.clone());
                }
                self.terminal_buffers
                    .entry(sid)
                    .or_insert_with(SessionTerminalBuffer::new);
            } else {
                self.selected_session_id = self.open_terminal_tabs.first().cloned();
            }
        }
    }

    pub(crate) fn open_session_tab(&mut self, sid: String) {
        if !self.open_terminal_tabs.contains(&sid) {
            self.open_terminal_tabs.push(sid.clone());
        }
        self.terminal_buffers
            .entry(sid.clone())
            .or_insert_with(SessionTerminalBuffer::new);
        self.selected_session_id = Some(sid);
    }

    pub(crate) fn close_terminal_tab(&mut self, sid: String, cx: &mut Context<Self>) {
        let removed_idx = self.open_terminal_tabs.iter().position(|id| id == &sid);
        if let Some(idx) = removed_idx {
            self.open_terminal_tabs.remove(idx);
        }

        let is_running = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map(|s| matches!(s.status, SessionStatus::Running | SessionStatus::Starting))
            .unwrap_or(false);

        if is_running {
            let client = Arc::clone(&self.client);
            let stop_id = sid.clone();
            if let Err(e) = self
                .runtime
                .block_on(async move { client.stop_session(stop_id).await })
            {
                self.banner_message = Some(format!("Close terminal error: {e}"));
            }
        }

        self.terminal_buffers.remove(&sid);

        if self.selected_session_id.as_deref() == Some(sid.as_str()) {
            let next_sid = if self.open_terminal_tabs.is_empty() {
                None
            } else {
                let next_idx = removed_idx
                    .unwrap_or(0)
                    .min(self.open_terminal_tabs.len() - 1);
                self.open_terminal_tabs.get(next_idx).cloned()
            };
            self.selected_session_id = next_sid;
        }

        self.refresh_sync();
        self.refresh_workspace_inspector();
        cx.notify();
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
        self.open_session_tab(sid);
        self.poll_boost
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.current_files_dir.clear();
        if self.right_panel_open {
            self.refresh_workspace_inspector();
        }
        cx.notify();
    }

    pub(crate) fn cycle_terminal_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.open_terminal_tabs.len() <= 1 {
            return;
        }
        let current = self
            .selected_session_id
            .as_deref()
            .and_then(|sid| self.open_terminal_tabs.iter().position(|id| id == sid))
            .unwrap_or(0);
        let len = self.open_terminal_tabs.len() as isize;
        let next = ((current as isize + delta).rem_euclid(len)) as usize;
        if let Some(sid) = self.open_terminal_tabs.get(next).cloned() {
            self.select_session(sid, cx);
        }
    }

    pub(crate) fn scroll_terminal(
        &mut self,
        session_id: &str,
        delta_lines: i32,
        cx: &mut Context<Self>,
    ) {
        if let Some(buf) = self.terminal_buffers.get_mut(session_id) {
            buf.grid.scroll_display(delta_lines);
            cx.notify();
        }
    }

    pub(crate) fn paste_clipboard_to_terminal(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(text) = item.text() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let bracketed = self
            .terminal_buffers
            .get(session_id)
            .map(|b| b.grid.bracketed_paste())
            .unwrap_or(false);
        let mut bytes = Vec::with_capacity(text.len() + 12);
        if bracketed {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(text.as_bytes());
        if bracketed {
            bytes.extend_from_slice(b"\x1b[201~");
        }
        self.send_terminal_bytes(session_id, bytes, cx);
    }

    pub(crate) fn set_terminal_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let clamped = size.clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);
        if (self.terminal_font_size - clamped).abs() < f32::EPSILON {
            return;
        }
        self.terminal_font_size = clamped;
        save_terminal_font_size(clamped);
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

    /// Send raw, unbuffered bytes straight to a session's PTY — used by the terminal canvas
    /// element's `on_key_down` handler so every keystroke (including control sequences) reaches
    /// the shell immediately, the same way a real terminal emulator works (no forced trailing
    /// newline, no line buffering).
    pub(crate) fn send_terminal_bytes(
        &mut self,
        session_id: &str,
        bytes: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        if bytes.is_empty() {
            return;
        }
        if let Some(buf) = self.terminal_buffers.get_mut(session_id) {
            buf.grid.scroll_to_bottom();
        }
        self.poll_boost
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = session_id.to_string();
        cx.background_executor()
            .spawn(async move {
                let _ = rt.block_on(async move { client.write_terminal(sid, bytes).await });
            })
            .detach();
    }

    /// Called (cheaply) from every paint of the terminal canvas with the just-measured
    /// viewport size; no-ops unless the negotiated size actually changed, then resizes both the
    /// local VT100 grid and the remote PTY (`ResizeTerminal`) to match.
    pub(crate) fn handle_terminal_resize(
        &mut self,
        session_id: &str,
        cols: usize,
        rows: usize,
        cx: &mut Context<Self>,
    ) {
        let cols = cols.clamp(1, u16::MAX as usize) as u16;
        let rows = rows.clamp(1, u16::MAX as usize) as u16;
        let buf = self
            .terminal_buffers
            .entry(session_id.to_string())
            .or_insert_with(SessionTerminalBuffer::new);
        if buf.negotiated_cols == cols && buf.negotiated_rows == rows {
            return;
        }
        buf.negotiated_cols = cols;
        buf.negotiated_rows = rows;
        buf.grid.resize(cols as usize, rows as usize);
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = session_id.to_string();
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
        self.send_text_to_active_session(formatted, cx);
        self.banner_message = Some(format!("Sent diff review note on {path}."));
        cx.notify();
    }

    pub(crate) fn open_new_session_modal(
        &mut self,
        server_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(sid) = server_id {
            self.ns_server_id = sid;
        } else if self.ns_server_id.is_empty()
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
        let cwd = self.default_cwd_for_server(&self.ns_server_id);
        self.ns_cwd_input
            .update(cx, |s, cx| s.set_value(cwd, window, cx));
        self.active_modal = Some(ActiveModal::NewSession);
        cx.notify();
    }

    pub(crate) fn default_cwd_for_server(&self, server_id: &str) -> String {
        if let Some(active) = self.active_session()
            && active.server_id == server_id
            && !active.working_dir.is_empty()
        {
            return active.working_dir.clone();
        }
        if let Some(srv) = self.snapshot.servers.iter().find(|s| s.id == server_id)
            && let Some(root) = srv.default_workspace_root.clone()
            && !root.is_empty()
        {
            return root;
        }
        if let Some(sess) = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.server_id == server_id && !s.working_dir.is_empty())
        {
            return sess.working_dir.clone();
        }
        if server_id == "local" {
            self.active_working_dir()
        } else {
            "~".to_string()
        }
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
            if sess.server_id == server_id {
                push_unique(sess.working_dir.clone());
            }
        }
        push_unique("~".to_string());
        dirs.truncate(6);
        dirs
    }

    pub(crate) fn browse_local_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        let input = self.ns_cwd_input.clone();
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
        let cwd = self.default_cwd_for_server(&server_id);
        self.ns_cwd_input
            .update(cx, |s, cx| s.set_value(cwd, window, cx));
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
                self.open_session_tab(sess.id.clone());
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

    /// Fast path for the center pane's `+` button: start a new Login Shell terminal on the
    /// same server as the currently active session (or the last-picked new-session server,
    /// falling back to `local`) without going through the full New Session modal.
    pub(crate) fn quick_new_terminal(&mut self, cx: &mut Context<Self>) {
        let server_id = self
            .active_session()
            .map(|s| s.server_id.clone())
            .unwrap_or_else(|| {
                if self.ns_server_id.is_empty() {
                    "local".to_string()
                } else {
                    self.ns_server_id.clone()
                }
            });
        let cwd = self.active_working_dir();

        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .create_session(
                    server_id,
                    cwd,
                    None,
                    None,
                    RuntimeKind::LoginShell,
                    false,
                    Vec::new(),
                    None,
                    Vec::new(),
                )
                .await
        });

        match res {
            Ok(sess) => {
                self.open_session_tab(sess.id.clone());
                self.banner_message = Some(format!("Started {} on {}", sess.title, sess.server_id));
                self.refresh_sync();
                self.refresh_workspace_inspector();
            }
            Err(e) => {
                self.banner_message = Some(format!("Failed to start terminal: {e}"));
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
        let target_cwd = self.default_cwd_for_server(&target_server);
        let client = Arc::clone(&self.client);

        let res = self.runtime.block_on(async move {
            let ws = client.scan_workspace("local".into(), dir, None).await?;
            let ws_name = ws.name.clone();
            let report = match mode {
                SwitchMode::Handoff => {
                    client
                        .handoff_workspace(ws.id, target_server.clone(), None)
                        .await?
                }
                SwitchMode::RemoteVerify => {
                    client
                        .remote_verify(
                            ws.id,
                            target_server.clone(),
                            if verify_cmd.is_empty() {
                                "cargo test".into()
                            } else {
                                verify_cmd
                            },
                        )
                        .await?
                }
            };
            // On Handoff, also spawn a linked session on the target server sharing the same
            // virtual workspace name so both servers appear grouped under Linked Workspaces.
            let linked_session = if mode == SwitchMode::Handoff {
                client
                    .create_session(
                        target_server,
                        target_cwd,
                        Some(ws_name.clone()),
                        Some(ws_name),
                        RuntimeKind::LoginShell,
                        false,
                        Vec::new(),
                        None,
                        Vec::new(),
                    )
                    .await
                    .ok()
            } else {
                None
            };
            Ok::<_, teammate_client::ClientError>((report, linked_session))
        });

        match res {
            Ok((report, linked_session)) => {
                if let Some(sess) = linked_session {
                    self.open_session_tab(sess.id);
                }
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
