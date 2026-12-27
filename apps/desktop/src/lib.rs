//! Dark-first GPUI + `gpui-kit` desktop workbench UI for Teammate.
//!
//! Strictly follows `gpui-kit-design-guides`:
//! - All colors, borders, and radii read from `cx.theme()` (zero raw hex/RGB literals).
//! - Single session list ownership in the left sidebar (no duplicate top session tab bar).
//! - Native Markdown / HTML / Diff / Code preview via `gpui-kit` (zero WebView/Chromium).
//! - Communicates exclusively through `tmate-client` (zero dependency on `server-core`/`storage`).

extern crate gpui_kit as gpui;

pub mod ansi;
mod modals;
mod team_chat;
pub mod term;
pub mod theme;
mod views;
pub mod window_state;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputEvent, InputState, TextareaState},
    spinner::Spinner,
    theme::{Theme, ThemeMode},
    v_flex,
};
use gpui_kit::*;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use term::{
    GridPoint, HoveredLink, MouseButtonCode, SearchMatch, SelectionRange, TermGrid, TerminalLayout,
    encode_mouse_event,
};
use tmate_client::TmateClient;
use tmate_domain::{
    ApprovalItem, AuditEntry, BotRule, BotRun, BotTrigger, DynamicCredentialKind, MemoryEntry,
    PrRecord, RuntimeKind, ServerRecord, SessionRecord, SessionStatus, WorkspaceRecord, new_id,
};
use tmate_i18n::{Locale, TextKey, t};
use tmate_protocol::{
    BootstrapPlanSummary, CredentialCatalogView, DaemonStatus, HandoffReport, MemoryConfigView,
    RemoteBootstrapOutcome, RemoteSshProbeResult, RepoDiffFile, SelfEvolvePlanView, UpdateSource,
    WorkspaceFileEntry,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Sessions,
    TeamChat,
    PullRequests,
    Bots,
    Servers,
    Sync,
    Settings,
    SelfImproveDebug,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightInspectorTab {
    Files,
    Changes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerSubTab {
    Nodes,
    Environment,
    Updates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncSubTab {
    Memory,
    Sync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchMode {
    Handoff,
    RemoteVerify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfImproveSubTab {
    SelfImprove,
    Debug,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairMeshTab {
    Invite,
    Join,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveModal {
    NewSession,
    CreateTeam,
    AddTeamMember,
    AddServer,
    SetupServer {
        server_id: String,
    },
    PairMesh,
    SwitchServer {
        mode: SwitchMode,
    },
    RenameSession {
        group_id: String,
    },
    ServerEnv {
        server_id: String,
        display_name: String,
    },
    IncompatibleEntities,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionContextMenu {
    pub(crate) group_id: String,
    pub(crate) target_sid: String,
    pub(crate) position: Point<Pixels>,
}

#[derive(Debug, Clone)]
pub(crate) struct TeamContextMenu {
    pub(crate) team_id: String,
    pub(crate) position: Point<Pixels>,
    pub(crate) confirming_delete: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ServerContextMenu {
    pub(crate) server_id: String,
    pub(crate) position: Point<Pixels>,
    pub(crate) confirming_remove: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveServerSwitch {
    pub(crate) source_group_id: Option<String>,
    pub(crate) target_server: String,
    pub(crate) mode: SwitchMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TabCwdWarning {
    pub(crate) expected_cwd: String,
    pub(crate) actual_cwd: String,
}

#[derive(Debug, Clone)]
pub(crate) struct TabWarmingState {
    /// If the source tab was running an agent (e.g. "Copilot"), keep the tab spinner running
    /// until that agent is actually detected (or fallback timeout / process exit).
    pub(crate) expected_agent: Option<String>,
    pub(crate) started_at: std::time::Instant,
}

/// Case-insensitive multi-token fuzzy matcher (prefix > substring > ordered subsequence).
/// Returns `Some(score)` where higher scores indicate closer matches, or `None` if any
/// whitespace-separated token fails to match `haystack`.
pub(crate) fn fuzzy_match_score(query: &str, haystack: &str) -> Option<i32> {
    let q_trim = query.trim();
    if q_trim.is_empty() {
        return Some(0);
    }
    let hay_lc: Vec<char> = haystack.to_lowercase().chars().collect();
    let hay_str: String = hay_lc.iter().collect();
    let mut total_score = 0i32;

    for token in q_trim.split_whitespace() {
        let tok_lc = token.to_lowercase();
        if hay_str.starts_with(&tok_lc) {
            total_score += 200;
            continue;
        }
        if let Some(pos) = hay_str.find(&tok_lc) {
            let boundary_bonus = if pos == 0
                || hay_str[..pos]
                    .chars()
                    .last()
                    .is_some_and(|c| matches!(c, ' ' | '-' | '_' | '.' | '@' | '/'))
            {
                30
            } else {
                0
            };
            total_score += 120 + boundary_bonus - (pos.min(60) as i32);
            continue;
        }
        // Ordered subsequence match with bonuses for consecutive runs & word boundaries.
        let tok_chars: Vec<char> = tok_lc.chars().collect();
        let mut h_idx = 0usize;
        let mut prev_match: Option<usize> = None;
        let mut sub_score = 40i32;
        for tc in tok_chars {
            let mut found = None;
            while h_idx < hay_lc.len() {
                if hay_lc[h_idx] == tc {
                    found = Some(h_idx);
                    h_idx += 1;
                    break;
                }
                h_idx += 1;
            }
            let m = found?;
            if let Some(pm) = prev_match {
                if m == pm + 1 {
                    sub_score += 12;
                } else {
                    sub_score -= ((m - pm - 1).min(8)) as i32;
                }
            }
            if m == 0 || matches!(hay_lc[m - 1], ' ' | '-' | '_' | '.' | '@' | '/') {
                sub_score += 10;
            }
            prev_match = Some(m);
        }
        total_score += sub_score;
    }

    Some(total_score)
}

/// Convert a path inside `home_dir` (e.g. `/home/majian/teammate`) into a portable
/// home-relative path (`~/teammate`). Returns `None` for paths outside `$HOME`.
pub(crate) fn to_home_relative_path(path: &str, home_dir: Option<&str>) -> Option<String> {
    let norm_path = path.trim().trim_end_matches(['/', '\\']);
    if norm_path.is_empty() {
        return None;
    }
    if norm_path == "~" || norm_path.starts_with("~/") || norm_path.starts_with("~\\") {
        return Some(norm_path.replace('\\', "/"));
    }
    let home = home_dir?.trim().trim_end_matches(['/', '\\']);
    if home.is_empty() || home == "~" {
        return None;
    }
    if norm_path == home {
        return Some("~".to_string());
    }
    norm_path
        .strip_prefix(home)
        .and_then(|rest| rest.strip_prefix('/').or_else(|| rest.strip_prefix('\\')))
        .map(|rest| format!("~/{}", rest.replace('\\', "/")))
}

/// Compute candidate target CWD for a switched tab.
///
/// Maps paths inside `source_root` onto `handoff_target_root`, preserving relative subdirectories.
/// Paths outside `source_root` are kept as-is for existence probing on the target server.
pub(crate) fn map_tab_cwd_for_target(
    tab_cwd: &str,
    source_root: &str,
    handoff_target_root: &str,
) -> String {
    let norm_tab = tab_cwd.trim().trim_end_matches(['/', '\\']);
    let norm_src = source_root.trim().trim_end_matches(['/', '\\']);
    let norm_dst = handoff_target_root.trim().trim_end_matches(['/', '\\']);
    if !norm_src.is_empty() && !norm_dst.is_empty() {
        if norm_tab == norm_src {
            return norm_dst.to_string();
        }
        if let Some(rest) = norm_tab
            .strip_prefix(norm_src)
            .and_then(|r| r.strip_prefix('/').or_else(|| r.strip_prefix('\\')))
        {
            return format!("{norm_dst}/{rest}");
        }
    }
    tab_cwd.trim().to_string()
}

/// Map a detected coding agent label to its CLI launch command on the target server.
pub(crate) fn agent_launch_command(agent: &str) -> Option<&'static str> {
    match agent {
        "Copilot" => Some("copilot"),
        "OpenCode" => Some("opencode"),
        "Claude" => Some("claude"),
        "Codex" => Some("codex"),
        "Gemini" => Some("gemini"),
        "Aider" => Some("aider"),
        "Goose" => Some("goose"),
        "Amp" => Some("amp"),
        _ => None,
    }
}

/// Detect a coding agent from a live terminal OSC title (used as a zero-latency fallback
/// for remote Mesh sessions where local process-tree inspection is not available).
pub(crate) fn detect_agent_from_title(title: &str) -> Option<&'static str> {
    tmate_domain::detect_agent_from_title(title)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerConnectNotice {
    Connecting {
        server_id: String,
    },
    Connected {
        server_id: String,
    },
    Failed {
        server_id: String,
        detail: String,
    },
    Switched {
        server_id: String,
        detail: String,
    },
    SwitchFailed {
        server_id: String,
        mode: SwitchMode,
        detail: String,
    },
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
        return Some(std::path::PathBuf::from(xdg).join("tmate/ui-prefs.conf"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Some(std::path::PathBuf::from(home).join(".config/tmate/ui-prefs.conf"));
    }
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.is_empty()
    {
        return Some(std::path::PathBuf::from(appdata).join("tmate/ui-prefs.conf"));
    }
    None
}

struct UiPrefs {
    terminal_font_size: f32,
    session_group_aliases: BTreeMap<String, String>,
    workspace_root_paths: BTreeMap<String, String>,
    locked_workspace_paths: std::collections::BTreeSet<String>,
    labs_prs_enabled: bool,
    labs_sync_enabled: bool,
    labs_bots_enabled: bool,
    labs_agent_diagnostics_enabled: bool,
}

fn load_ui_prefs() -> UiPrefs {
    let mut prefs = UiPrefs {
        terminal_font_size: DEFAULT_TERMINAL_FONT_SIZE,
        session_group_aliases: BTreeMap::new(),
        workspace_root_paths: BTreeMap::new(),
        locked_workspace_paths: std::collections::BTreeSet::new(),
        labs_prs_enabled: false,
        labs_sync_enabled: false,
        labs_bots_enabled: false,
        labs_agent_diagnostics_enabled: false,
    };
    let Some(path) = ui_prefs_path() else {
        return prefs;
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return prefs;
    };
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("terminal_font_size=") {
            if let Ok(parsed) = v.trim().parse::<f32>() {
                prefs.terminal_font_size =
                    parsed.clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);
            }
        } else if let Some(v) = line.strip_prefix("labs_prs_enabled=") {
            prefs.labs_prs_enabled = matches!(v.trim(), "true" | "1");
        } else if let Some(v) = line.strip_prefix("labs_sync_enabled=") {
            prefs.labs_sync_enabled = matches!(v.trim(), "true" | "1");
        } else if let Some(v) = line.strip_prefix("labs_bots_enabled=") {
            prefs.labs_bots_enabled = matches!(v.trim(), "true" | "1");
        } else if let Some(v) = line.strip_prefix("labs_agent_diagnostics_enabled=") {
            prefs.labs_agent_diagnostics_enabled = matches!(v.trim(), "true" | "1");
        } else if let Some(rest) = line.strip_prefix("session_name.")
            && let Some((gid, name)) = rest.split_once('=')
        {
            let gid = gid.trim();
            let name = name.trim();
            if !gid.is_empty() && !name.is_empty() {
                prefs
                    .session_group_aliases
                    .insert(gid.to_string(), name.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("workspace_root.")
            && let Some((gid, root)) = rest.split_once('=')
        {
            let gid = gid.trim();
            let root = root.trim();
            if !gid.is_empty() && !root.is_empty() {
                prefs
                    .workspace_root_paths
                    .insert(gid.to_string(), root.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("workspace_locked=") {
            let gid = rest.trim();
            if !gid.is_empty() {
                prefs.locked_workspace_paths.insert(gid.to_string());
            }
        }
    }
    prefs
}

#[allow(clippy::too_many_arguments)]
fn save_ui_prefs(
    font_size: f32,
    aliases: &BTreeMap<String, String>,
    workspace_root_paths: &BTreeMap<String, String>,
    locked_workspace_paths: &std::collections::BTreeSet<String>,
    labs_prs_enabled: bool,
    labs_sync_enabled: bool,
    labs_bots_enabled: bool,
    labs_agent_diagnostics_enabled: bool,
) {
    let Some(path) = ui_prefs_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut out = format!(
        "terminal_font_size={font_size}\nlabs_prs_enabled={labs_prs_enabled}\nlabs_sync_enabled={labs_sync_enabled}\nlabs_bots_enabled={labs_bots_enabled}\nlabs_agent_diagnostics_enabled={labs_agent_diagnostics_enabled}\n"
    );
    for (gid, name) in aliases {
        let clean = name.replace(['\r', '\n'], " ");
        let trimmed = clean.trim();
        if !gid.is_empty() && !trimmed.is_empty() {
            out.push_str(&format!("session_name.{gid}={trimmed}\n"));
        }
    }
    for (gid, root) in workspace_root_paths {
        let clean = root.replace(['\r', '\n'], " ");
        let trimmed = clean.trim();
        if !gid.is_empty() && !trimmed.is_empty() {
            out.push_str(&format!("workspace_root.{gid}={trimmed}\n"));
        }
    }
    for gid in locked_workspace_paths {
        let trimmed = gid.trim();
        if !trimmed.is_empty() {
            out.push_str(&format!("workspace_locked={trimmed}\n"));
        }
    }
    let _ = std::fs::write(path, out);
}

pub(crate) fn open_external_url(url: &str) {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return;
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(trimmed).spawn();
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(trimmed).spawn();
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
    pub layout: Rc<Cell<TerminalLayout>>,
    pub selection: Option<SelectionRange>,
    pub selecting: bool,
    pub selection_anchor: Option<GridPoint>,
    pub hovered_link: Option<HoveredLink>,
}

impl SessionTerminalBuffer {
    fn new() -> Self {
        const DEFAULT_COLS: usize = 120;
        const DEFAULT_ROWS: usize = 32;
        Self {
            next_offset: 0,
            exited: false,
            grid: TermGrid::new(DEFAULT_COLS, DEFAULT_ROWS),
            negotiated_cols: 0,
            negotiated_rows: 0,
            layout: Rc::new(Cell::new(TerminalLayout::default())),
            selection: None,
            selecting: false,
            selection_anchor: None,
            hovered_link: None,
        }
    }

    fn with_size(cols: u16, rows: u16) -> Self {
        let cols = cols.max(20);
        let rows = rows.max(8);
        Self {
            next_offset: 0,
            exited: false,
            grid: TermGrid::new(cols as usize, rows as usize),
            negotiated_cols: cols,
            negotiated_rows: rows,
            layout: Rc::new(Cell::new(TerminalLayout::default())),
            selection: None,
            selecting: false,
            selection_anchor: None,
            hovered_link: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkbenchSnapshot {
    pub status: Option<DaemonStatus>,
    pub servers: Vec<ServerRecord>,
    pub workspaces: Vec<WorkspaceRecord>,
    pub sessions: Vec<SessionRecord>,
    pub teams: Vec<tmate_domain::Team>,
    pub prs: Vec<PrRecord>,
    pub credentials: Option<CredentialCatalogView>,
    pub dotenv_config: tmate_domain::DotenvConfig,
    pub bot_rules: Vec<BotRule>,
    pub bot_runs: Vec<BotRun>,
    pub approvals: Vec<ApprovalItem>,
    pub audit_log: Vec<AuditEntry>,
    pub memory_config: Option<MemoryConfigView>,
    pub recent_memories: Vec<MemoryEntry>,
    pub incompatible: tmate_protocol::IncompatibleEntitiesReport,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum NodeUpdateUiStatus {
    Updating,
    Done(String),
    Failed(String),
}

pub(crate) struct EnvRowInputs {
    pub(crate) original_key: String,
    pub(crate) key_input: Entity<InputState>,
    pub(crate) val_input: Entity<InputState>,
    pub(crate) _subs: Vec<Subscription>,
}

pub struct TmateApp {
    pub(crate) client: Arc<TmateClient>,
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
    pub(crate) locale: Locale,
    pub(crate) active_view: ActiveView,
    pub(crate) right_tab: RightInspectorTab,
    pub(crate) right_panel_open: bool,
    pub(crate) server_sub_tab: ServerSubTab,
    pub(crate) sync_sub_tab: SyncSubTab,
    pub(crate) active_modal: Option<ActiveModal>,
    pub(crate) compat_modal_dismissed: bool,
    pub(crate) selected_session_id: Option<String>,
    pub(crate) open_terminal_tabs: Vec<String>,
    pub(crate) tabs_initialized: bool,
    pub(crate) terminal_buffers: BTreeMap<String, SessionTerminalBuffer>,
    /// Per-session ordered FIFO input queues so rapid keystrokes never race out-of-order
    /// across concurrent Mesh RPCs and back-to-back bytes automatically coalesce.
    pub(crate) input_txs: BTreeMap<String, tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    pub(crate) last_viewport_size: Option<(u16, u16)>,
    /// Shared keyboard focus target for the center-pane terminal canvas element (there's only
    /// ever one visible at a time, so a single handle is enough — click-to-focus via
    /// `on_mouse_down`, real-time key capture via `on_key_down`).
    pub(crate) term_focus_handle: FocusHandle,
    pub(crate) terminal_font: Font,
    pub(crate) terminal_font_size: f32,
    pub(crate) terminal_font_size_input: Entity<InputState>,
    pub(crate) term_search_open: bool,
    pub(crate) term_search_input: Entity<InputState>,
    pub(crate) term_search_matches: Vec<SearchMatch>,
    pub(crate) term_search_active_idx: usize,
    pub(crate) session_context_menu: Option<SessionContextMenu>,
    pub(crate) notifications_open: bool,
    pub(crate) session_group_aliases: BTreeMap<String, String>,
    pub(crate) workspace_root_paths: BTreeMap<String, String>,
    pub(crate) locked_workspace_paths: std::collections::BTreeSet<String>,
    pub(crate) labs_prs_enabled: bool,
    pub(crate) labs_sync_enabled: bool,
    pub(crate) labs_bots_enabled: bool,
    pub(crate) labs_agent_diagnostics_enabled: bool,
    pub(crate) agent_diagnostics: Option<tmate_protocol::AgentDiagnosticsSnapshot>,
    pub(crate) dynamic_creds_probing: bool,
    pub(crate) rename_session_input: Entity<InputState>,
    pub(crate) poll_boost: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) current_files_dir: String,
    pub(crate) files_filter_input: Entity<InputState>,
    pub(crate) workspace_files: Vec<WorkspaceFileEntry>,
    pub(crate) workspace_diffs: Vec<RepoDiffFile>,
    pub(crate) preview: Option<PreviewContent>,
    pub(crate) snapshot: WorkbenchSnapshot,
    pub(crate) banner_message: Option<String>,
    /// Persistent notification messages retained in the notification popover until the user
    /// explicitly deletes them (`(id, text)`, newest first).
    pub(crate) notification_history: Vec<(u64, String)>,
    pub(crate) next_notification_id: u64,
    /// Tracks the last message observed in the bottom-right status bar and when it appeared so
    /// the bottom-right bar auto-hides it after 30 seconds while keeping it in the popover.
    pub(crate) status_notice_last: Option<String>,
    pub(crate) status_notice_shown_at: Option<std::time::Instant>,
    pub(crate) last_recorded_banner: Option<String>,
    pub(crate) update_source: UpdateSource,
    pub(crate) node_update_status: BTreeMap<String, NodeUpdateUiStatus>,

    // Interactive inputs
    pub(crate) diff_comment_input: Entity<InputState>,

    // New Session modal state
    pub(crate) ns_server_id: String,
    pub(crate) ns_cwd_input: Entity<InputState>,
    pub(crate) ns_title_input: Entity<InputState>,
    pub(crate) ns_runtime: RuntimeKind,
    pub(crate) ns_use_devcontainer: bool,
    pub(crate) ns_selected_aliases: Vec<String>,
    pub(crate) ns_advanced_expanded: bool,

    // Add Custom Server modal state
    // Add machine modal input (accepts full `ssh ...` command or `user@host`)
    pub(crate) add_srv_ssh_cmd_input: Entity<InputState>,
    pub(crate) add_srv_search_input: Entity<InputState>,
    pub(crate) add_srv_scroll_handle: ScrollHandle,

    // Setup Server (GitHub Releases + manual fallback) modal state
    pub(crate) bootstrap_os: String,
    pub(crate) bootstrap_arch: String,
    pub(crate) bootstrap_plan: Option<BootstrapPlanSummary>,
    pub(crate) bootstrap_probe: Option<RemoteSshProbeResult>,
    pub(crate) bootstrap_outcome: Option<RemoteBootstrapOutcome>,
    pub(crate) bootstrap_busy: Option<String>,
    pub(crate) bootstrap_commands_expanded: bool,
    pub(crate) connect_notice: Option<ServerConnectNotice>,

    // Switch Server / Remote Verify modal state
    pub(crate) switch_target_server: String,
    pub(crate) pending_switch_after_connect: Option<(String, SwitchMode)>,
    pub(crate) switching_server: Option<ActiveServerSwitch>,
    pub(crate) tab_cwd_warnings: BTreeMap<String, TabCwdWarning>,
    /// Tabs recently created by Switch Server that are still completing their switch work
    /// (waiting for shell prompt or expected coding agent launch). Rendered with a per-tab
    /// spinner and polled concurrently until finished.
    pub(crate) warming_tabs: BTreeMap<String, TabWarmingState>,
    pub(crate) verify_cmd_input: Entity<InputState>,
    pub(crate) last_handoff_report: Option<HandoffReport>,

    // Self-Improve & Debug panel state
    pub(crate) self_improve_tab: SelfImproveSubTab,
    pub(crate) self_evolve_session_id: Option<String>,
    pub(crate) self_evolve_agent_id: String,
    pub(crate) self_evolve_launching: bool,
    #[allow(dead_code)]
    pub(crate) evolve_idea_input: Entity<InputState>,
    pub(crate) last_evolve_plan: Option<SelfEvolvePlanView>,

    // Environment -> Global & per-server env inputs
    pub(crate) env_key_input: Entity<InputState>,
    pub(crate) env_val_input: Entity<InputState>,
    pub(crate) env_row_inputs: Vec<EnvRowInputs>,
    pub(crate) env_rows_synced_raw: Option<String>,
    pub(crate) server_env_key_input: Entity<InputState>,
    pub(crate) server_env_val_input: Entity<InputState>,

    // PRs -> Quick link & filter state
    pub(crate) pr_repo_input: Entity<InputState>,
    pub(crate) pr_number_input: Entity<InputState>,
    pub(crate) pr_title_input: Entity<InputState>,
    pub(crate) hide_draft_prs: bool,

    // Bots -> Quick add rule form state
    pub(crate) bot_name_input: Entity<InputState>,
    pub(crate) bot_cron_input: Entity<InputState>,
    // Agent Memory & Hindsight inputs
    pub(crate) hindsight_url_input: Entity<InputState>,
    pub(crate) hindsight_prefix_input: Entity<InputState>,

    pub(crate) bot_precheck_input: Entity<InputState>,

    // Pair / Join Mesh modal state
    pub(crate) pair_mesh_tab: PairMeshTab,
    pub(crate) mesh_generated_token: Option<(String, String)>,
    pub(crate) mesh_peer_addr_input: Entity<InputState>,
    pub(crate) mesh_peer_token_input: Entity<InputState>,

    // Teams & Team Chat state
    pub(crate) active_team_id: Option<String>,
    pub(crate) team_messages: Vec<tmate_domain::TeamMessage>,
    pub(crate) team_chat_input: Entity<TextareaState>,
    pub(crate) team_new_name_input: Entity<InputState>,
    pub(crate) team_new_member_filter_input: Entity<InputState>,
    pub(crate) team_new_selected_sessions: Vec<String>,
    pub(crate) expanded_dispatch_ids: std::collections::BTreeSet<String>,
    pub(crate) team_add_member_picker_open: bool,
    pub(crate) team_context_menu: Option<TeamContextMenu>,
    pub(crate) server_context_menu: Option<ServerContextMenu>,
    pub(crate) confirm_remove_server_id: Option<String>,
    pub(crate) team_chat_scroll_handle: ScrollHandle,
    pub(crate) tab_scroll_handle: ScrollHandle,
    pub(crate) team_ac_selected: usize,
    pub(crate) team_ac_dismissed: bool,
    last_saved_window_state: Option<window_state::PersistedWindowState>,

    _subscriptions: Vec<Subscription>,
    _poll_task: Task<()>,
    _event_task: Task<()>,
    _keystroke_sub: Subscription,
}

impl TmateApp {
    pub fn new(client: TmateClient, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime for tmate-client"),
        );

        // Enforce dark-first developer theme on launch.
        Theme::change(ThemeMode::Dark, Some(window), cx);

        let default_cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string());

        let diff_comment_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Add inline review comment for the agent")
        });

        let ns_cwd_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/path/to/workspace")
                .default_value(default_cwd)
        });
        let ns_title_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Optional workspace title (auto-generated if empty)")
        });

        let add_srv_ssh_cmd_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("ssh -p 2222 user@10.0.0.24  or  user@gpu-lab")
        });
        let add_srv_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(Locale::En, TextKey::FilterSshConfigPlaceholder))
        });

        let verify_cmd_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("e.g. cargo test")
                .default_value("cargo test")
        });
        let evolve_idea_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("e.g. Add a filter in the PR panel to hide Draft PRs")
        });

        let env_key_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("KEY (e.g. HTTP_PROXY)"));
        let env_val_input = cx.new(|cx| InputState::new(window, cx).placeholder("VALUE"));
        let server_env_key_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("KEY (e.g. HTTP_PROXY)"));
        let server_env_val_input = cx.new(|cx| InputState::new(window, cx).placeholder("VALUE"));

        let pr_repo_input = cx.new(|cx| InputState::new(window, cx).placeholder("owner/repo"));
        let pr_number_input = cx.new(|cx| InputState::new(window, cx).placeholder("#"));
        let pr_title_input = cx.new(|cx| InputState::new(window, cx).placeholder("PR title"));

        let bot_name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Bot rule name"));
        let bot_cron_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Optional cron (e.g. */5 * * * *)"));
        let bot_precheck_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Optional Precheck command (exit 0 to run)")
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
            cx.new(|cx| InputState::new(window, cx).placeholder("tmjoin-token"));

        let term_focus_handle = cx.focus_handle();
        let installed_fonts = window.text_system().all_font_names();
        let terminal_font = crate::term::resolve_terminal_font(
            cx.theme().mono_font_family.clone(),
            &installed_fonts,
        );
        let ui_prefs = load_ui_prefs();
        let terminal_font_size = ui_prefs.terminal_font_size;

        let client = Arc::new(client);
        let poll_boost = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let poll_boost_bg = Arc::clone(&poll_boost);

        let poll_task = cx.spawn(async move |weak, cx| {
            let mut active_ticks: u8 = 20;
            let mut poll_tick: u64 = 0;
            let mut bg_cursor: usize = 0;
            let mut last_was_long_poll = false;
            let mut last_had_data = false;
            loop {
                poll_tick = poll_tick.wrapping_add(1);
                if poll_boost_bg.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    active_ticks = 20;
                }
                let delay = if last_had_data {
                    Duration::from_millis(2)
                } else if last_was_long_poll {
                    Duration::from_millis(6)
                } else if active_ticks > 0 {
                    active_ticks -= 1;
                    Duration::from_millis(12)
                } else {
                    Duration::from_millis(100)
                };
                last_was_long_poll = false;
                last_had_data = false;
                cx.background_executor().timer(delay).await;

                let maybe_reqs = weak
                    .read_with(cx, |this, _| {
                        // Wait until the terminal canvas has been measured at least once so
                        // initial ring-buffer replay feeds into the real viewport `(cols, rows)`
                        // instead of an 80x24 default grid that mangles full-screen TUIs.
                        let has_viewport = this.last_viewport_size.is_some();
                        let is_session_local = |sid: &str| {
                            this.snapshot
                                .sessions
                                .iter()
                                .find(|s| s.id == sid)
                                .map(|s| this.is_local_server_id(&s.server_id))
                                .unwrap_or(true)
                        };
                        let mut targets: Vec<(String, u64, bool)> = Vec::new();
                        let primary_sid = if this.active_view == ActiveView::SelfImproveDebug
                            && this.self_improve_tab == SelfImproveSubTab::SelfImprove
                        {
                            this.active_self_evolve_session().map(|s| s.id.clone())
                        } else {
                            this.selected_session_id.clone()
                        };
                        if let Some(sid) = primary_sid {
                            let offset = this
                                .terminal_buffers
                                .get(&sid)
                                .map(|b| b.next_offset)
                                .unwrap_or(0);
                            if offset > 0 || has_viewport {
                                let local = is_session_local(&sid);
                                targets.push((sid, offset, local));
                            }
                        }
                        // Concurrently pre-warm any newly switched tabs so secondary tabs display
                        // their shell/agent prompts immediately without waiting for round-robin ticks.
                        if has_viewport && !this.warming_tabs.is_empty() {
                            for warm_sid in this.warming_tabs.keys() {
                                if targets.iter().any(|(id, _, _)| id == warm_sid) {
                                    continue;
                                }
                                let offset = this
                                    .terminal_buffers
                                    .get(warm_sid)
                                    .map(|b| b.next_offset)
                                    .unwrap_or(0);
                                let local = is_session_local(warm_sid);
                                targets.push((warm_sid.clone(), offset, local));
                            }
                        }
                        // Also round-robin poll one background open tab every 8 ticks so its
                        // dynamic OSC title/cwd stays fresh even when unfocused.
                        if poll_tick.is_multiple_of(8) {
                            let bg_tabs: Vec<&String> = this
                                .open_terminal_tabs
                                .iter()
                                .filter(|id| !targets.iter().any(|(t, _, _)| t == *id))
                                .collect();
                            if !bg_tabs.is_empty() {
                                let bg_sid = bg_tabs[bg_cursor % bg_tabs.len()].clone();
                                let bg_offset = this
                                    .terminal_buffers
                                    .get(&bg_sid)
                                    .map(|b| b.next_offset)
                                    .unwrap_or(0);
                                if bg_offset > 0 || has_viewport {
                                    let local = is_session_local(&bg_sid);
                                    targets.push((bg_sid, bg_offset, local));
                                }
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

                let use_long_poll = targets.len() == 1;
                last_was_long_poll = use_long_poll;
                let chunks = cx
                    .background_executor()
                    .spawn(async move {
                        rt.block_on(async move {
                            let mut join_set = tokio::task::JoinSet::new();
                            for (sid, offset, is_local) in targets {
                                let client = Arc::clone(&client);
                                join_set.spawn(async move {
                                    // For the focused tab, use server-side long-poll (up to 180ms
                                    // on remote Mesh sessions, 60ms on local) so PTY bytes return
                                    // immediately like a push stream with zero idle polling waste.
                                    let wait_ms = if use_long_poll {
                                        Some(if is_local { 60 } else { 180 })
                                    } else {
                                        None
                                    };
                                    let Ok(mut chunk) = client
                                        .read_terminal_wait(sid.clone(), offset, wait_ms)
                                        .await
                                    else {
                                        return None;
                                    };
                                    if chunk.data.is_empty() && !chunk.exited {
                                        return None;
                                    }
                                    // Burst-coalesce multi-write shell redraws (e.g. zsh-autocomplete
                                    // clear + command output + prompt redraw) over a brief 4ms window
                                    // for LOCAL sessions only. Remote Mesh sessions skip extra polls
                                    // so every keystroke paints in a single network round-trip.
                                    if is_local && !chunk.exited {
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
                                    Some(chunk)
                                });
                            }
                            let mut out = Vec::new();
                            while let Some(res) = join_set.join_next().await {
                                if let Ok(Some(chunk)) = res {
                                    out.push(chunk);
                                }
                            }
                            out
                        })
                    })
                    .await;

                if !chunks.is_empty() {
                    active_ticks = 20;
                    last_had_data = true;
                    let answerbacks = weak.update(cx, |this, cx| {
                        let mut all_answerbacks: Vec<(String, Vec<u8>)> = Vec::new();
                        let viewport_size = this.last_viewport_size;
                        let mut cwd_updates: Vec<(String, String)> = Vec::new();
                        for chunk in &chunks {
                            let buf = this
                                .terminal_buffers
                                .entry(chunk.session_id.clone())
                                .or_insert_with(SessionTerminalBuffer::new);
                            // Ensure background tabs also replay into the real viewport size
                            // before feeding any buffered output.
                            if buf.negotiated_cols == 0
                                && let Some((cols, rows)) = viewport_size
                            {
                                buf.grid.resize(cols as usize, rows as usize);
                            }
                            if chunk.next_offset < buf.next_offset {
                                // Runner was restored/restarted (e.g. after server reboot or crash):
                                // reset local VT grid & re-negotiate viewport size so the new stream
                                // replays cleanly without leaving stale pre-reboot output.
                                let (cols, rows) = viewport_size.unwrap_or((120, 32));
                                buf.grid = TermGrid::new(cols as usize, rows as usize);
                                buf.next_offset = 0;
                                buf.negotiated_cols = 0;
                                buf.negotiated_rows = 0;
                                buf.selection = None;
                                buf.selecting = false;
                                buf.selection_anchor = None;
                            }
                            if chunk.next_offset > buf.next_offset {
                                let is_initial_replay = buf.next_offset == 0;
                                let prev_cwd = buf.grid.cwd().map(str::to_string);
                                let generated = buf.grid.feed(&chunk.data);
                                // Never echo historical terminal query answerbacks (e.g. DSR/OSC)
                                // back into a live PTY during initial ring-buffer replay.
                                if !is_initial_replay {
                                    for bytes in generated {
                                        all_answerbacks.push((chunk.session_id.clone(), bytes));
                                    }
                                }
                                let next_cwd = buf.grid.cwd().map(str::to_string);
                                if next_cwd != prev_cwd
                                    && let Some(cwd) = next_cwd
                                {
                                    cwd_updates.push((chunk.session_id.clone(), cwd));
                                }
                                buf.next_offset = chunk.next_offset;
                            }
                            buf.exited = chunk.exited;
                            if chunk.exited {
                                buf.grid.set_exited(true);
                            }
                            // Clear per-tab switch spinner only once ALL switch work for this tab
                            // is finished:
                            // - Agent tabs: once the expected coding agent is actually detected
                            //   (or process exited / 20s safety timeout).
                            // - Plain shell tabs: once initial prompt output arrives (or exited).
                            if let Some(warm) = this.warming_tabs.get(&chunk.session_id) {
                                let done = if buf.exited
                                    || warm.started_at.elapsed() >= Duration::from_secs(20)
                                {
                                    true
                                } else if warm.expected_agent.is_some() {
                                    buf.grid
                                        .title()
                                        .as_deref()
                                        .and_then(detect_agent_from_title)
                                        .is_some()
                                        || String::from_utf8_lossy(&chunk.data)
                                            .contains("not installed on this server")
                                } else {
                                    buf.next_offset > 0
                                };
                                if done {
                                    this.warming_tabs.remove(&chunk.session_id);
                                }
                            }
                        }
                        // Single-tab follow: while a workspace has <= 1 active tab and is not
                        // locked, let `cd` (OSC 7) naturally update the workspace's root_path.
                        let mut prefs_changed = false;
                        let mut refresh_inspector = false;
                        let active_gid = this.active_session_group_id();
                        for (sid, cwd) in cwd_updates {
                            if let Some(gid) = this
                                .snapshot
                                .sessions
                                .iter()
                                .find(|s| s.id == sid)
                                .map(|s| s.workspace_key().to_string())
                                && !this.locked_workspace_paths.contains(&gid)
                                && this.workspace_tab_count(&gid) <= 1
                                && this.workspace_root_paths.get(&gid).map(String::as_str)
                                    != Some(cwd.as_str())
                            {
                                this.workspace_root_paths.insert(gid.clone(), cwd);
                                prefs_changed = true;
                                if active_gid.as_deref() == Some(gid.as_str())
                                    && this.right_panel_open
                                {
                                    this.current_files_dir.clear();
                                    refresh_inspector = true;
                                }
                            }
                        }
                        if prefs_changed {
                            this.persist_ui_prefs();
                        }
                        if refresh_inspector {
                            this.refresh_workspace_inspector(cx);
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
                } else {
                    let _ = weak.update(cx, |this, cx| {
                        let mut changed = false;
                        if let Some(sid) = this.selected_session_id.clone()
                            && let Some(buf) = this.terminal_buffers.get_mut(&sid)
                        {
                            if buf.grid.flush_stale_sync_update() {
                                changed = true;
                            }
                            if buf.grid.expire_stale_predictions() {
                                changed = true;
                            }
                        }
                        if poll_tick.is_multiple_of(10) {
                            let before = this.warming_tabs.len();
                            this.warming_tabs
                                .retain(|_, w| w.started_at.elapsed() < Duration::from_secs(20));
                            if this.warming_tabs.len() != before {
                                changed = true;
                            }
                        }
                        if changed {
                            cx.notify();
                        }
                    });
                }
            }
        });

        // Live Mesh & daemon event stream (auto-reconnects cleanly across online `tmated`
        // upgrades and refreshes the workbench snapshot off the UI thread).
        let (ev_tx, ev_rx) = std::sync::mpsc::channel::<tmate_protocol::DaemonEvent>();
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
            let mut ticks_since_session_poll: u8 = 0;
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

                let _ = weak.update(cx, |this, cx| {
                    this.sync_status_notice_timer(cx);
                });

                if !got_events {
                    ticks_since_session_poll = ticks_since_session_poll.saturating_add(1);
                    // Lightweight ~2s poll for live `detected_agent` and `working_dir` changes
                    // inside already-running PTY tabs (no daemon event is emitted when a user
                    // runs `copilot` or `cd` inside a shell).
                    if ticks_since_session_poll < 6 {
                        continue;
                    }
                    ticks_since_session_poll = 0;

                    let maybe_ctx = weak
                        .read_with(cx, |this, _| {
                            (Arc::clone(&this.client), Arc::clone(&this.runtime))
                        })
                        .ok();
                    let Some((c, rt)) = maybe_ctx else {
                        break;
                    };

                    let sessions_res = cx
                        .background_executor()
                        .spawn(async move { rt.block_on(c.list_sessions()) })
                        .await;

                    if let Ok(fresh_sessions) = sessions_res {
                        let _ = weak.update(cx, |this, cx| {
                            let changed = this.snapshot.sessions.len() != fresh_sessions.len()
                                || this
                                    .snapshot
                                    .sessions
                                    .iter()
                                    .zip(fresh_sessions.iter())
                                    .any(|(old, new)| {
                                        old.id != new.id
                                            || old.status != new.status
                                            || old.detected_agent != new.detected_agent
                                            || old.working_dir != new.working_dir
                                    });
                            if changed {
                                this.snapshot.sessions = fresh_sessions;
                                let snap_clone = this.snapshot.clone();
                                this.sync_tabs_with_snapshot(&snap_clone);
                                cx.notify();
                            }
                        });
                    }
                    continue;
                }

                ticks_since_session_poll = 0;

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
                        if this.active_view == ActiveView::TeamChat {
                            this.refresh_active_team_messages(cx);
                        }
                        if let Some(msg) = latest_banner {
                            this.banner_message = Some(msg);
                        }
                        cx.notify();
                    });
                }
            }
        });

        let term_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(Locale::En, TextKey::SearchTerminalPlaceholder))
        });

        let search_sub = cx.subscribe_in(
            &term_search_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => this.refresh_terminal_search(cx),
                InputEvent::PressEnter { secondary, shift } => {
                    this.step_terminal_search(if *shift || *secondary { -1 } else { 1 }, cx);
                }
                _ => {}
            },
        );

        let rename_session_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(Locale::En, TextKey::RenameSessionPlaceholder))
        });

        let team_chat_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .soft_wrap(true)
                .submit_on_enter(true)
                .placeholder(t(Locale::En, TextKey::TeamChatPlaceholder))
        });
        let team_chat_sub = cx.subscribe_in(
            &team_chat_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { shift: false, .. } => {
                    if this.active_view == ActiveView::TeamChat
                        && this.accept_selected_team_mention(window, cx)
                    {
                        return;
                    }
                    this.send_team_chat_message(window, cx);
                }
                InputEvent::Change => {
                    this.team_ac_dismissed = false;
                    this.team_ac_selected = 0;
                    cx.notify();
                }
                _ => {}
            },
        );
        let team_new_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(Locale::En, TextKey::TeamNamePlaceholder))
        });
        let team_new_name_sub = cx.subscribe_in(
            &team_new_name_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_team_from_modal(window, cx);
                }
            },
        );
        let team_new_member_filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(Locale::En, TextKey::TeamFilterMembersPlaceholder))
        });
        let team_new_member_filter_sub = cx.subscribe_in(
            &team_new_member_filter_input,
            window,
            |_this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );

        let terminal_font_size_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(format!("{terminal_font_size:.0}"))
        });
        let terminal_font_size_sub = cx.subscribe_in(
            &terminal_font_size_input,
            window,
            |this, entity, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let raw = entity.read(cx).value().to_string();
                    if let Ok(parsed) = raw.trim().parse::<f32>() {
                        this.set_terminal_font_size(parsed, cx);
                    }
                    let formatted = format!("{:.0}", this.terminal_font_size);
                    if raw != formatted {
                        entity.update(cx, |st, cx| {
                            st.set_value(formatted, window, cx);
                        });
                    }
                }
            },
        );

        let files_filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(Locale::En, TextKey::FilesFilterPlaceholder))
        });
        let files_filter_sub = cx.subscribe_in(
            &files_filter_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.confirm_files_filter(window, cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
            },
        );

        let rename_sub = cx.subscribe_in(
            &rename_session_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_rename_session(cx);
                }
            },
        );

        let add_srv_search_sub = cx.subscribe_in(
            &add_srv_search_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.add_srv_scroll_handle
                        .set_offset(point(px(0.0), px(0.0)));
                    cx.notify();
                }
            },
        );

        let weak_self = cx.entity().downgrade();
        let keystroke_sub = cx.intercept_keystrokes(move |event, window, cx| {
            let key = event.keystroke.key.as_str();
            let mods = &event.keystroke.modifiers;
            if !mods.control
                && !mods.alt
                && !mods.platform
                && matches!(key, "up" | "down" | "tab" | "escape" | "backspace")
            {
                let handled = weak_self
                    .update(cx, |this, cx| {
                        if this.active_view == ActiveView::TeamChat && this.active_modal.is_none() {
                            if key == "backspace" && !mods.shift {
                                return this.try_atomic_mention_backspace(window, cx);
                            }
                            if !this.active_team_mention_suggestions(cx).is_empty() {
                                match key {
                                    "up" => {
                                        this.step_team_mention_selection(-1, cx);
                                        return true;
                                    }
                                    "down" => {
                                        this.step_team_mention_selection(1, cx);
                                        return true;
                                    }
                                    "tab" => {
                                        let delta = if mods.shift { -1 } else { 1 };
                                        this.step_team_mention_selection(delta, cx);
                                        return true;
                                    }
                                    "escape" => {
                                        this.team_ac_dismissed = true;
                                        cx.notify();
                                        return true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        false
                    })
                    .unwrap_or(false);
                if handled {
                    cx.stop_propagation();
                    return;
                }
            }
            if key != "escape" {
                return;
            }
            let closed = weak_self
                .update(cx, |this, cx| {
                    if this.session_context_menu.is_some() {
                        this.session_context_menu = None;
                        cx.notify();
                        true
                    } else if this.team_context_menu.is_some() {
                        this.team_context_menu = None;
                        cx.notify();
                        true
                    } else if this.server_context_menu.is_some()
                        || this.confirm_remove_server_id.is_some()
                    {
                        this.server_context_menu = None;
                        this.confirm_remove_server_id = None;
                        cx.notify();
                        true
                    } else if this.notifications_open {
                        this.notifications_open = false;
                        cx.notify();
                        true
                    } else if this.active_modal.is_some() {
                        if matches!(this.active_modal, Some(ActiveModal::IncompatibleEntities)) {
                            this.compat_modal_dismissed = true;
                        }
                        this.active_modal = None;
                        cx.notify();
                        true
                    } else if this.term_search_open {
                        this.close_terminal_search(window, cx);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if closed {
                cx.stop_propagation();
            }
        });

        let window_bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
            let Some(st) = window_state::capture_window_state(window, cx) else {
                return;
            };
            if this.last_saved_window_state.as_ref() == Some(&st) {
                return;
            }
            this.last_saved_window_state = Some(st.clone());
            cx.background_executor()
                .spawn(async move {
                    window_state::save_window_state(&st);
                })
                .detach();
        });

        let mut app = Self {
            client,
            runtime,
            locale: Locale::En,
            active_view: ActiveView::Sessions,
            right_tab: RightInspectorTab::Files,
            right_panel_open: false,
            server_sub_tab: ServerSubTab::Nodes,
            sync_sub_tab: SyncSubTab::Memory,
            active_modal: None,
            compat_modal_dismissed: false,
            selected_session_id: None,
            open_terminal_tabs: Vec::new(),
            tabs_initialized: false,
            terminal_buffers: BTreeMap::new(),
            input_txs: BTreeMap::new(),
            last_viewport_size: None,
            term_focus_handle,
            terminal_font,
            terminal_font_size,
            terminal_font_size_input,
            term_search_open: false,
            term_search_input,
            term_search_matches: Vec::new(),
            term_search_active_idx: 0,
            session_context_menu: None,
            notifications_open: false,
            session_group_aliases: ui_prefs.session_group_aliases,
            workspace_root_paths: ui_prefs.workspace_root_paths,
            locked_workspace_paths: ui_prefs.locked_workspace_paths,
            labs_prs_enabled: ui_prefs.labs_prs_enabled,
            labs_sync_enabled: ui_prefs.labs_sync_enabled,
            labs_bots_enabled: ui_prefs.labs_bots_enabled,
            labs_agent_diagnostics_enabled: ui_prefs.labs_agent_diagnostics_enabled,
            agent_diagnostics: None,
            dynamic_creds_probing: false,
            rename_session_input,
            poll_boost,
            current_files_dir: String::new(),
            files_filter_input,
            workspace_files: Vec::new(),
            workspace_diffs: Vec::new(),
            preview: None,
            snapshot: WorkbenchSnapshot::default(),
            banner_message: None,
            notification_history: Vec::new(),
            next_notification_id: 1,
            status_notice_last: None,
            status_notice_shown_at: None,
            last_recorded_banner: None,
            update_source: UpdateSource::Auto,
            node_update_status: BTreeMap::new(),
            diff_comment_input,
            ns_server_id: "local".to_string(),
            ns_cwd_input,
            ns_title_input,
            ns_runtime: RuntimeKind::LoginShell,
            ns_use_devcontainer: false,
            ns_selected_aliases: Vec::new(),
            ns_advanced_expanded: false,
            add_srv_ssh_cmd_input,
            add_srv_search_input,
            add_srv_scroll_handle: ScrollHandle::new(),
            bootstrap_os: "linux".to_string(),
            bootstrap_arch: "x86_64".to_string(),
            bootstrap_plan: None,
            bootstrap_probe: None,
            bootstrap_outcome: None,
            bootstrap_busy: None,
            bootstrap_commands_expanded: false,
            connect_notice: None,
            switch_target_server: "local".to_string(),
            pending_switch_after_connect: None,
            switching_server: None,
            tab_cwd_warnings: BTreeMap::new(),
            warming_tabs: BTreeMap::new(),
            verify_cmd_input,
            hindsight_url_input,
            hindsight_prefix_input,
            last_handoff_report: None,
            self_improve_tab: SelfImproveSubTab::SelfImprove,
            self_evolve_session_id: None,
            self_evolve_agent_id: "copilot".to_string(),
            self_evolve_launching: false,
            evolve_idea_input,
            last_evolve_plan: None,
            env_key_input,
            env_val_input,
            env_row_inputs: Vec::new(),
            env_rows_synced_raw: None,
            server_env_key_input,
            server_env_val_input,
            pr_repo_input,
            pr_number_input,
            pr_title_input,
            hide_draft_prs: false,
            bot_name_input,
            bot_cron_input,
            bot_precheck_input,
            pair_mesh_tab: PairMeshTab::Invite,
            mesh_generated_token: None,
            mesh_peer_addr_input,
            mesh_peer_token_input,
            active_team_id: None,
            team_messages: Vec::new(),
            team_chat_input,
            team_new_name_input,
            team_new_member_filter_input,
            team_new_selected_sessions: Vec::new(),
            expanded_dispatch_ids: std::collections::BTreeSet::new(),
            team_add_member_picker_open: false,
            team_context_menu: None,
            server_context_menu: None,
            confirm_remove_server_id: None,
            team_chat_scroll_handle: ScrollHandle::new(),
            tab_scroll_handle: ScrollHandle::new(),
            team_ac_selected: 0,
            team_ac_dismissed: false,
            last_saved_window_state: window_state::capture_window_state(window, cx),
            _subscriptions: vec![
                search_sub,
                rename_sub,
                add_srv_search_sub,
                team_chat_sub,
                team_new_name_sub,
                team_new_member_filter_sub,
                terminal_font_size_sub,
                files_filter_sub,
                window_bounds_sub,
            ],
            _poll_task: poll_task,
            _event_task: event_task,
            _keystroke_sub: keystroke_sub,
        };

        // Stage 1 (sync, 4 fast core RPCs): populate Servers, Workspaces, and Sessions before
        // first paint so the UI opens immediately populated with zero empty-panel flash.
        let core_client = Arc::clone(&app.client);
        match app.runtime.block_on(fetch_core_snapshot(core_client)) {
            Ok(snap) => {
                app.sync_tabs_with_snapshot(&snap);
                app.snapshot = snap;
            }
            Err(err) => {
                app.snapshot.last_error = Some(err.to_string());
            }
        }
        // Populate Files/Git inspector asynchronously right after first paint.
        app.refresh_workspace_inspector(cx);

        // Stage 2 (async background): hydrate secondary panels (credentials, PRs, bots, memory,
        // audit log, teams) right after first paint without slowing down window open.
        let init_client = Arc::clone(&app.client);
        let init_rt = Arc::clone(&app.runtime);
        cx.spawn(async move |weak, cx| {
            let snap_res = cx
                .background_executor()
                .spawn(async move { init_rt.block_on(fetch_snapshot(init_client)) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Ok(snap) = snap_res {
                    this.sync_tabs_with_snapshot(&snap);
                    this.snapshot = snap;
                }
                cx.notify();
            });
        })
        .detach();
        app
    }

    pub(crate) fn is_self_evolve_session(sess: &SessionRecord) -> bool {
        sess.workspace_name.starts_with("self-evolve-")
    }

    pub(crate) fn active_session(&self) -> Option<&SessionRecord> {
        let id = self.selected_session_id.as_deref()?;
        self.snapshot
            .sessions
            .iter()
            .find(|s| s.id == id && !Self::is_self_evolve_session(s))
    }

    /// Prefer the live OSC 0/2 terminal title (e.g. current command or shell prompt title)
    /// when available; otherwise prefer a custom session title, or fall back to the working
    /// directory basename / shell name instead of generic `"Login Shell"`.
    pub(crate) fn session_display_title(&self, sess: &SessionRecord) -> String {
        if let Some(title) = self
            .terminal_buffers
            .get(&sess.id)
            .and_then(|b| b.grid.title())
        {
            return clean_terminal_tab_title(&title);
        }
        let raw = sess.title.trim();
        let is_generic_shell = raw.is_empty()
            || raw.eq_ignore_ascii_case("login shell")
            || raw.starts_with("Login Shell");
        if !is_generic_shell {
            return clean_terminal_tab_title(raw);
        }
        let cwd = self.session_display_cwd(sess);
        let trimmed_cwd = cwd.trim().trim_end_matches(['/', '\\']);
        if let Some(name) = trimmed_cwd
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
        self.snapshot
            .servers
            .iter()
            .find(|s| s.id == sess.server_id)
            .and_then(|s| s.capabilities.default_shell.rsplit(['/', '\\']).next())
            .filter(|s| !s.is_empty())
            .unwrap_or("shell")
            .to_string()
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

    /// Resolve the human-friendly display label for a server ID (preserving SSH config aliases
    /// such as `dvt02` instead of exposing raw Mesh peer IDs like `jf-aifw2`).
    pub(crate) fn is_local_server_id(&self, server_id: &str) -> bool {
        let trimmed = server_id.trim();
        if trimmed.is_empty() || trimmed == "local" {
            return true;
        }
        if self
            .snapshot
            .status
            .as_ref()
            .is_some_and(|st| st.node_id == trimmed)
        {
            return true;
        }
        self.snapshot
            .servers
            .iter()
            .find(|s| s.id == trimmed || s.node_id.as_deref() == Some(trimmed))
            .is_some_and(|s| s.id == "local" || s.is_local_alias)
    }

    pub(crate) fn server_display_label(&self, server_id: &str) -> String {
        let srv_rec = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == server_id || s.node_id.as_deref() == Some(server_id));
        if let Some(custom) = srv_rec
            .and_then(|s| s.custom_display_name.as_ref())
            .filter(|s| !s.trim().is_empty())
        {
            return custom.clone();
        }
        let is_local = server_id == "local"
            || self
                .snapshot
                .status
                .as_ref()
                .map(|st| st.node_id.as_str() == server_id)
                .unwrap_or(false)
            || srv_rec
                .map(|s| s.id == "local" || s.is_local_alias)
                .unwrap_or(false);
        if is_local {
            if srv_rec.map(|s| s.is_local_alias).unwrap_or(false) {
                format!(
                    "{server_id} {}",
                    t(self.locale, TextKey::ServerLocalAliasSuffix)
                )
            } else {
                "Local".to_string()
            }
        } else {
            srv_rec
                .map(|s| s.display_name.clone())
                .unwrap_or_else(|| server_id.to_string())
        }
    }

    /// Server label for multi-client Team Chat views: avoid ambiguous `"Local"` by preferring
    /// the machine's actual hostname so multiple connected clients can distinguish hosts.
    pub(crate) fn team_server_label(&self, server_id: &str) -> String {
        let srv_rec = self.snapshot.servers.iter().find(|s| s.id == server_id);
        let is_local = self.is_local_server_id(server_id)
            || srv_rec
                .map(|s| s.id == "local" || s.is_local_alias)
                .unwrap_or(false);
        if is_local {
            if let Some(host) = srv_rec
                .map(|s| s.capabilities.hostname.as_str())
                .filter(|h| !h.trim().is_empty())
            {
                return host.to_string();
            }
            if let Some(host) = self
                .snapshot
                .servers
                .iter()
                .find(|s| s.id == "local")
                .map(|s| s.capabilities.hostname.as_str())
                .filter(|h| !h.trim().is_empty())
            {
                return host.to_string();
            }
            "Local".to_string()
        } else {
            srv_rec
                .map(|s| s.display_name.clone())
                .unwrap_or_else(|| server_id.to_string())
        }
    }

    /// Return the live coding agent running in this tab, falling back to live OSC title
    /// detection for remote sessions where local process-tree inspection is unavailable.
    pub(crate) fn session_detected_agent(&self, sess: &SessionRecord) -> Option<String> {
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

    pub(crate) fn workspace_tab_count(&self, group_id: &str) -> usize {
        self.snapshot
            .sessions
            .iter()
            .filter(|s| {
                s.workspace_key() == group_id
                    && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && !Self::is_self_evolve_session(s)
            })
            .count()
    }

    /// Resolve a Workspace's canonical root directory: prefers the Workspace's own stored
    /// `root_path` (updated while single-tab, locked when multi-tab or explicitly bound),
    /// falling back to the session's live/initial working directory.
    pub(crate) fn workspace_root_dir(
        &self,
        group_id: &str,
        fallback_sess: &SessionRecord,
    ) -> String {
        if let Some(root) = self.workspace_root_paths.get(group_id)
            && !root.trim().is_empty()
        {
            return root.clone();
        }
        self.session_display_cwd(fallback_sess)
    }

    pub(crate) fn active_working_dir(&self) -> String {
        if let Some(sess) = self.active_session() {
            return self.workspace_root_dir(sess.workspace_key(), sess);
        }
        std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string())
    }

    pub(crate) fn ignore_incompatible_and_continue(&mut self, cx: &mut Context<Self>) {
        self.compat_modal_dismissed = true;
        self.active_modal = None;
        let client = Arc::clone(&self.client);
        let rt = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let _ = rt
                .spawn(async move { client.set_incompatible_policy(true).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_async(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn cleanup_incompatible_runner_action(
        &mut self,
        session_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { client.cleanup_incompatible_runner(session_id).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_async(cx);
                match res {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => this.snapshot.last_error = Some(format!("Cleanup failed: {e}")),
                    Err(e) => this.snapshot.last_error = Some(format!("Cleanup failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn forget_incompatible_peer_action(
        &mut self,
        node_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { client.forget_incompatible_peer(node_id).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_async(cx);
                match res {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        this.snapshot.last_error = Some(format!("Forget peer failed: {e}"))
                    }
                    Err(e) => this.snapshot.last_error = Some(format!("Forget peer failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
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
                        this.sync_tabs_with_snapshot(&snap);
                        this.snapshot = snap;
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

    pub(crate) fn sync_tabs_with_snapshot(&mut self, snap: &WorkbenchSnapshot) {
        if snap.incompatible.total_count() > 0
            && !snap.incompatible.ignore_incompatible
            && !self.compat_modal_dismissed
            && self.active_modal.is_none()
        {
            self.active_modal = Some(ActiveModal::IncompatibleEntities);
        }

        self.open_terminal_tabs.retain(|id| {
            snap.sessions.iter().any(|s| {
                &s.id == id
                    && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && !Self::is_self_evolve_session(s)
            })
        });

        if !self.tabs_initialized && !snap.sessions.is_empty() {
            self.tabs_initialized = true;
            let mut active_rows: Vec<&SessionRecord> = snap
                .sessions
                .iter()
                .filter(|s| {
                    !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                        && !Self::is_self_evolve_session(s)
                })
                .collect();
            // Sort ascending by creation time so tab order matches creation order across restarts
            // (`tmated` returns sessions ordered by `created_at DESC`).
            active_rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
            let active: Vec<String> = active_rows.into_iter().map(|s| s.id.clone()).collect();
            if !active.is_empty() {
                self.open_terminal_tabs = active;
                self.selected_session_id = self.open_terminal_tabs.first().cloned();
            }
        }

        if let Some(sid) = self.selected_session_id.clone() {
            let is_active = snap.sessions.iter().any(|s| {
                s.id == sid
                    && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && !Self::is_self_evolve_session(s)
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
        self.open_session_tab_with_size(sid, None);
    }

    pub(crate) fn open_session_tab_with_size(&mut self, sid: String, size: Option<(u16, u16)>) {
        if !self.open_terminal_tabs.contains(&sid) {
            self.open_terminal_tabs.push(sid.clone());
        }
        self.terminal_buffers
            .entry(sid.clone())
            .or_insert_with(|| match size {
                Some((cols, rows)) => SessionTerminalBuffer::with_size(cols, rows),
                None => SessionTerminalBuffer::new(),
            });
        self.selected_session_id = Some(sid);
    }

    pub(crate) fn close_session_group(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.session_context_menu = None;
        let group_tabs: Vec<(String, String, bool)> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| !Self::is_self_evolve_session(s) && s.workspace_key() == group_id)
            .map(|s| {
                (
                    s.id.clone(),
                    s.server_id.clone(),
                    matches!(s.status, SessionStatus::Running | SessionStatus::Starting),
                )
            })
            .collect();

        let closed_server_id = group_tabs.first().map(|(_, srv, _)| srv.clone());
        let mut closed_selected = false;
        let mut ids_to_stop: Vec<String> = Vec::new();

        for (sid, _, is_running) in group_tabs {
            if self.selected_session_id.as_deref() == Some(sid.as_str()) {
                closed_selected = true;
            }
            self.open_terminal_tabs.retain(|id| id != &sid);
            self.terminal_buffers.remove(&sid);
            self.input_txs.remove(&sid);
            self.tab_cwd_warnings.remove(&sid);
            self.warming_tabs.remove(&sid);
            // Optimistically mark completed so the sidebar & tabs update immediately without
            // waiting on remote Mesh/SSH stop round-trips.
            if let Some(sess) = self.snapshot.sessions.iter_mut().find(|s| s.id == sid) {
                sess.status = SessionStatus::Completed;
            }
            if is_running {
                ids_to_stop.push(sid);
            }
        }

        self.purge_session_group_prefs(&group_id);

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
            self.selected_session_id =
                same_server_next.or_else(|| self.open_terminal_tabs.first().cloned());
        }

        self.poll_boost
            .store(true, std::sync::atomic::Ordering::Relaxed);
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
                                if let Err(e) = client.stop_session(stop_id).await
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
                    this.poll_boost
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Remove all persisted UI state (custom alias, virtual group membership, unlink flag)
    /// associated with a closed logical session group.
    pub(crate) fn purge_session_group_prefs(&mut self, group_id: &str) {
        let mut changed = self.session_group_aliases.remove(group_id).is_some();
        if self.workspace_root_paths.remove(group_id).is_some() {
            changed = true;
        }
        if self.locked_workspace_paths.remove(group_id) {
            changed = true;
        }
        if changed {
            self.persist_ui_prefs();
        }
    }

    pub(crate) fn open_rename_session_modal(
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
            .find(|s| !Self::is_self_evolve_session(s) && s.workspace_key() == group_id)
            .map(|s| self.session_group_display_name(s))
            .unwrap_or_default();
        self.rename_session_input.update(cx, |input, cx| {
            input.set_value(current_name, window, cx);
            input.focus(window, cx);
        });
        self.active_modal = Some(ActiveModal::RenameSession { group_id });
        cx.notify();
    }

    pub(crate) fn confirm_rename_session(&mut self, cx: &mut Context<Self>) {
        let Some(ActiveModal::RenameSession { group_id }) = self.active_modal.clone() else {
            return;
        };
        let next_name = self.rename_session_input.read(cx).value().to_string();
        let trimmed = next_name.trim();
        if trimmed.is_empty() {
            self.session_group_aliases.remove(&group_id);
        } else {
            self.session_group_aliases
                .insert(group_id, trimmed.to_string());
        }
        self.persist_ui_prefs();
        self.active_modal = None;
        cx.notify();
    }

    pub(crate) fn close_terminal_tab(&mut self, sid: String, cx: &mut Context<Self>) {
        let removed_idx = self.open_terminal_tabs.iter().position(|id| id == &sid);
        if let Some(idx) = removed_idx {
            self.open_terminal_tabs.remove(idx);
        }
        self.tab_cwd_warnings.remove(&sid);
        self.warming_tabs.remove(&sid);
        self.input_txs.remove(&sid);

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
            .map(|s| matches!(s.status, SessionStatus::Running | SessionStatus::Starting))
            .unwrap_or(false);

        // Optimistically mark completed so the tab disappears immediately without UI stall.
        if let Some(sess) = self.snapshot.sessions.iter_mut().find(|s| s.id == sid) {
            sess.status = SessionStatus::Completed;
        }
        self.terminal_buffers.remove(&sid);

        // If this was the last live tab in its logical session group, purge persisted switch/alias prefs.
        if let Some(ref gid) = closed_group_id {
            let group_still_live = self.snapshot.sessions.iter().any(|s| {
                !Self::is_self_evolve_session(s)
                    && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && s.workspace_key() == gid
            });
            if !group_still_live {
                self.purge_session_group_prefs(gid);
            }
        }

        if self.selected_session_id.as_deref() == Some(sid.as_str()) {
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
            self.selected_session_id = next_sid;
        }

        self.poll_boost
            .store(true, std::sync::atomic::Ordering::Relaxed);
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
                            client
                                .stop_session(stop_id)
                                .await
                                .err()
                                .map(|e| e.to_string())
                        })
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if let Some(e) = err_msg {
                        this.banner_message = Some(format!("Close terminal error: {e}"));
                    }
                    this.poll_boost
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    pub(crate) fn active_server_id(&self) -> Option<String> {
        self.active_session().map(|s| s.server_id.clone())
    }

    pub(crate) fn active_session_group_id(&self) -> Option<String> {
        self.active_session().map(|s| s.workspace_key().to_string())
    }

    pub(crate) fn session_group_display_name(&self, first_tab: &SessionRecord) -> String {
        if let Some(custom) = self.session_group_aliases.get(first_tab.workspace_key())
            && !custom.trim().is_empty()
        {
            return custom.clone();
        }
        let cwd = self.workspace_root_dir(first_tab.workspace_key(), first_tab);
        let trimmed = cwd.trim().trim_end_matches(['/', '\\']);
        if trimmed.is_empty() || trimmed == "~" {
            return "~".to_string();
        }
        if self.is_local_server_id(&first_tab.server_id)
            && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
        {
            let home_norm = home
                .to_string_lossy()
                .trim_end_matches(['/', '\\'])
                .replace('\\', "/");
            let cwd_norm = trimmed.replace('\\', "/");
            if if cfg!(windows) {
                cwd_norm.eq_ignore_ascii_case(&home_norm)
            } else {
                cwd_norm == home_norm
            } {
                return "~".to_string();
            }
        }
        std::path::Path::new(trimmed)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| trimmed.to_string())
    }

    pub(crate) fn set_workspace_root_from_tab(
        &mut self,
        group_id: String,
        target_sid: String,
        cx: &mut Context<Self>,
    ) {
        self.session_context_menu = None;
        let cwd = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == target_sid)
            .or_else(|| {
                self.snapshot
                    .sessions
                    .iter()
                    .find(|s| s.workspace_key() == group_id)
            })
            .map(|s| self.session_display_cwd(s));
        if let Some(dir) = cwd
            && !dir.trim().is_empty()
        {
            self.workspace_root_paths.insert(group_id.clone(), dir);
            self.locked_workspace_paths.insert(group_id.clone());
            self.persist_ui_prefs();
            if self.active_session_group_id().as_deref() == Some(group_id.as_str()) {
                self.current_files_dir.clear();
                if self.right_panel_open {
                    self.refresh_workspace_inspector(cx);
                }
            }
        }
        cx.notify();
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
                    {
                        this.workspace_diffs = diffs;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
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

    pub(crate) fn select_session(&mut self, sid: String, cx: &mut Context<Self>) {
        let prev_group = self.active_session_group_id();
        self.open_session_tab(sid.clone());
        // Clear unread completed-turn attention dot on focus.
        if let Some(sess) = self.snapshot.sessions.iter_mut().find(|s| s.id == sid)
            && sess.unread_completed
        {
            sess.unread_completed = false;
            let client = Arc::clone(&self.client);
            let read_sid = sid.clone();
            self.runtime.spawn(async move {
                let _ = client.mark_session_read(read_sid).await;
            });
        }
        let next_group = self.active_session_group_id();
        self.poll_boost
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if prev_group != next_group {
            self.current_files_dir.clear();
            self.preview = None;
        }
        if self.right_panel_open {
            self.refresh_workspace_inspector(cx);
        }
        cx.notify();
    }

    pub(crate) fn cycle_terminal_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let active_group = self.active_session_group_id();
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
            .selected_session_id
            .as_deref()
            .and_then(|sid| visible_tabs.iter().position(|id| id == sid))
            .unwrap_or(0);
        let len = visible_tabs.len() as isize;
        let next = ((current as isize + delta).rem_euclid(len)) as usize;
        if let Some(sid) = visible_tabs.get(next).cloned() {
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
        self.persist_ui_prefs();
        cx.notify();
    }

    pub(crate) fn is_node_updating(&self, server_id: &str) -> bool {
        matches!(
            self.node_update_status.get(server_id),
            Some(NodeUpdateUiStatus::Updating)
        )
    }

    pub(crate) fn trigger_upgrade_node(&mut self, server_id: String, cx: &mut Context<Self>) {
        if self.is_node_updating(&server_id) {
            return;
        }
        let source = self.update_source;
        self.node_update_status
            .insert(server_id.clone(), NodeUpdateUiStatus::Updating);
        self.banner_message = Some(format!("Updating {server_id}…"));
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let sid = server_id.clone();
            let res = rt
                .spawn(async move {
                    let prev_pid = if sid == "local" {
                        client.status().await.ok().map(|s| s.pid)
                    } else {
                        None
                    };
                    let out = client.upgrade_node(sid.clone(), source, None, None).await;
                    if let Ok(ref o) = out
                        && sid == "local"
                        && o.restarted_daemon
                    {
                        wait_for_local_daemon_ready(&client, prev_pid).await;
                    }
                    out
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                let mut restart_desktop: Option<String> = None;
                match res {
                    Ok(Ok(out)) if out.succeeded => {
                        let summary = match &out.new_version {
                            Some(v) => format!("{} ({v})", out.method),
                            None => out.method.clone(),
                        };
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Done(summary));
                        this.banner_message = Some(out.message.clone());
                        if out.desktop_updated {
                            restart_desktop = out.desktop_bin_path.clone();
                        }
                    }
                    Ok(Ok(out)) => {
                        this.node_update_status.insert(
                            server_id.clone(),
                            NodeUpdateUiStatus::Failed(out.message.clone()),
                        );
                        this.banner_message = Some(format!("Update {server_id}: {}", out.message));
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Failed(msg.clone()));
                        this.banner_message = Some(format!("Update {server_id} failed: {msg}"));
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Failed(msg.clone()));
                        this.banner_message = Some(format!("Update {server_id} failed: {msg}"));
                    }
                }
                if let Some(bin_path) = restart_desktop {
                    this.banner_message =
                        Some(t(this.locale, TextKey::RestartingDesktopNotice).to_string());
                    cx.notify();
                    if spawn_detached_desktop_restart(&bin_path) {
                        cx.quit();
                        return;
                    }
                }
                this.refresh_async(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Returns `(local_needs_update, outdated_online_remote_ids)` matching the
    /// per-node `Up to date` badges in the Updates view so `Update All` skips
    /// nodes that are already up to date.
    pub(crate) fn outdated_update_targets(&self) -> (bool, Vec<String>) {
        let desktop_ver = tmate_domain::BUILD_VERSION.to_string();
        let local_daemon_ver = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.daemon_version.clone())
            .unwrap_or_else(|| desktop_ver.clone());
        compute_outdated_update_targets(&desktop_ver, &local_daemon_ver, &self.snapshot.servers)
    }

    pub(crate) fn trigger_upgrade_all(&mut self, cx: &mut Context<Self>) {
        let source = self.update_source;
        let (local_needs_update, remote_ids) = self.outdated_update_targets();
        let local_needs_update = local_needs_update && !self.is_node_updating("local");
        let remote_ids: Vec<String> = remote_ids
            .into_iter()
            .filter(|id| !self.is_node_updating(id))
            .collect();
        if !local_needs_update && remote_ids.is_empty() {
            self.banner_message = Some("All nodes are already up to date.".to_string());
            cx.notify();
            return;
        }

        if local_needs_update {
            self.node_update_status
                .insert("local".to_string(), NodeUpdateUiStatus::Updating);
        }
        for id in &remote_ids {
            self.node_update_status
                .insert(id.clone(), NodeUpdateUiStatus::Updating);
        }
        self.banner_message = Some(match (remote_ids.len(), local_needs_update) {
            (0, true) => "Updating local node…".to_string(),
            (n, false) => format!("Updating {n} remote node(s)…"),
            (n, true) => format!("Updating {n} remote node(s) + local…"),
        });
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            // Step 1: Upgrade outdated remote nodes concurrently over Mesh mTLS (or Release/SSH fallback).
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(
                String,
                Result<tmate_protocol::NodeUpgradeOutcome, String>,
            )>();
            let client_remotes = Arc::clone(&client);
            let remote_count = remote_ids.len();
            let remotes_handle = rt.spawn(async move {
                let mut set = tokio::task::JoinSet::new();
                for sid in remote_ids {
                    let c = Arc::clone(&client_remotes);
                    let tx_i = tx.clone();
                    set.spawn(async move {
                        let r = c
                            .upgrade_node(sid.clone(), source, None, None)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx_i.send((sid, r));
                    });
                }
                while set.join_next().await.is_some() {}
            });

            let mut ok_count = 0usize;
            let mut fail_count = 0usize;
            for _ in 0..remote_count {
                if let Some((sid, outcome)) = rx.recv().await {
                    let _ = weak.update(cx, |this, cx| {
                        match outcome {
                            Ok(o) if o.succeeded => {
                                ok_count += 1;
                                let label = match &o.new_version {
                                    Some(v) => format!("{} ({v})", o.method),
                                    None => o.method.clone(),
                                };
                                this.node_update_status
                                    .insert(sid, NodeUpdateUiStatus::Done(label));
                            }
                            Ok(o) => {
                                fail_count += 1;
                                this.node_update_status
                                    .insert(sid, NodeUpdateUiStatus::Failed(o.message));
                            }
                            Err(e) => {
                                fail_count += 1;
                                this.node_update_status
                                    .insert(sid, NodeUpdateUiStatus::Failed(e));
                            }
                        }
                        cx.notify();
                    });
                }
            }
            let _ = remotes_handle.await;

            // Step 2: Upgrade local only when local itself is outdated.
            let local_res = if local_needs_update {
                Some(
                    rt.spawn(async move {
                        let prev_pid = client.status().await.ok().map(|s| s.pid);
                        let out = client
                            .upgrade_node("local".to_string(), source, None, None)
                            .await;
                        if let Ok(ref o) = out
                            && o.restarted_daemon
                        {
                            wait_for_local_daemon_ready(&client, prev_pid).await;
                        }
                        out
                    })
                    .await,
                )
            } else {
                None
            };

            let _ = weak.update(cx, |this, cx| {
                let mut restart_desktop: Option<String> = None;
                if let Some(local_res) = local_res {
                    match local_res {
                        Ok(Ok(out)) if out.succeeded => {
                            ok_count += 1;
                            let label = match &out.new_version {
                                Some(v) => format!("{} ({v})", out.method),
                                None => out.method.clone(),
                            };
                            this.node_update_status
                                .insert("local".to_string(), NodeUpdateUiStatus::Done(label));
                            if out.desktop_updated {
                                restart_desktop = out.desktop_bin_path.clone();
                            }
                        }
                        Ok(Ok(out)) => {
                            fail_count += 1;
                            this.node_update_status.insert(
                                "local".to_string(),
                                NodeUpdateUiStatus::Failed(out.message),
                            );
                        }
                        Ok(Err(e)) => {
                            fail_count += 1;
                            this.node_update_status.insert(
                                "local".to_string(),
                                NodeUpdateUiStatus::Failed(e.to_string()),
                            );
                        }
                        Err(e) => {
                            fail_count += 1;
                            this.node_update_status.insert(
                                "local".to_string(),
                                NodeUpdateUiStatus::Failed(e.to_string()),
                            );
                        }
                    }
                }
                this.banner_message = Some(format!(
                    "Update All finished: {ok_count} succeeded, {fail_count} failed."
                ));
                if let Some(bin_path) = restart_desktop {
                    this.banner_message =
                        Some(t(this.locale, TextKey::RestartingDesktopNotice).to_string());
                    cx.notify();
                    if spawn_detached_desktop_restart(&bin_path) {
                        cx.quit();
                        return;
                    }
                }
                this.refresh_async(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn persist_ui_prefs(&self) {
        save_ui_prefs(
            self.terminal_font_size,
            &self.session_group_aliases,
            &self.workspace_root_paths,
            &self.locked_workspace_paths,
            self.labs_prs_enabled,
            self.labs_sync_enabled,
            self.labs_bots_enabled,
            self.labs_agent_diagnostics_enabled,
        );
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

    pub(crate) fn copy_terminal_selection(
        &mut self,
        session_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(buf) = self.terminal_buffers.get(session_id) else {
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

    pub(crate) fn active_terminal_session_id(&self) -> Option<String> {
        if self.active_view == ActiveView::SelfImproveDebug {
            self.self_evolve_session_id.clone()
        } else {
            self.selected_session_id.clone()
        }
    }

    pub(crate) fn open_terminal_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.term_search_open = true;
        self.term_search_input
            .update(cx, |state, cx| state.focus(window, cx));
        self.refresh_terminal_search(cx);
        cx.notify();
    }

    pub(crate) fn close_terminal_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.term_search_open = false;
        self.term_search_matches.clear();
        self.term_search_active_idx = 0;
        window.focus(&self.term_focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn refresh_terminal_search(&mut self, cx: &mut Context<Self>) {
        let query = self.term_search_input.read(cx).value().to_string();
        let Some(sid) = self.active_terminal_session_id() else {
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
        if self.term_search_matches.is_empty() {
            self.term_search_active_idx = 0;
        } else {
            // Default to the newest (bottom-most) match, matching Ghostty/Alacritty UX.
            self.term_search_active_idx = self.term_search_matches.len() - 1;
            let target_line = self.term_search_matches[self.term_search_active_idx].line;
            buf.grid.scroll_to_line(target_line);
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
        if let Some(sid) = self.active_terminal_session_id()
            && let Some(buf) = self.terminal_buffers.get_mut(&sid)
        {
            buf.grid.scroll_to_line(target_line);
        }
        cx.notify();
    }

    pub(crate) fn handle_terminal_key_down(
        &mut self,
        session_id: &str,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let m = &ev.keystroke.modifiers;
        let key = ev.keystroke.key.as_str();

        // Copy: Ctrl+Shift+C (Linux/Win) or Cmd+C (macOS when selection exists).
        if ((m.control && m.shift) || m.platform) && key.eq_ignore_ascii_case("c") {
            if self.copy_terminal_selection(session_id, cx) {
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
            if let Some(buf) = self.terminal_buffers.get_mut(session_id) {
                buf.selection = None;
                buf.grid.scroll_to_bottom();
            }
            self.paste_clipboard_to_terminal(session_id, cx);
            cx.stop_propagation();
            window.prevent_default();
            return;
        }

        // Terminal search: Ctrl+Shift+F or Cmd+F.
        if ((m.control && m.shift) || m.platform) && key.eq_ignore_ascii_case("f") {
            self.open_terminal_search(window, cx);
            cx.stop_propagation();
            window.prevent_default();
            return;
        }

        // Font zoom: Ctrl+= / Ctrl++ / Ctrl+- / Ctrl+0 (or Cmd on macOS).
        if (m.control || m.platform) && !m.alt {
            if key == "=" || key == "+" {
                self.set_terminal_font_size(self.terminal_font_size + 1.0, cx);
                cx.stop_propagation();
                window.prevent_default();
                return;
            }
            if key == "-" && !m.shift {
                self.set_terminal_font_size(self.terminal_font_size - 1.0, cx);
                cx.stop_propagation();
                window.prevent_default();
                return;
            }
            if key == "0" && !m.shift {
                self.set_terminal_font_size(DEFAULT_TERMINAL_FONT_SIZE, cx);
                cx.stop_propagation();
                window.prevent_default();
                return;
            }
        }

        let app_cursor = self
            .terminal_buffers
            .get(session_id)
            .map(|b| b.grid.app_cursor_keys())
            .unwrap_or(false);
        if let Some(bytes) = crate::term::encode_keystroke(&ev.keystroke, app_cursor) {
            if let Some(buf) = self.terminal_buffers.get_mut(session_id) {
                buf.selection = None;
                if buf.grid.display_offset() > 0 {
                    buf.grid.scroll_to_bottom();
                }
            }
            self.send_terminal_bytes(session_id, bytes, cx);
            cx.stop_propagation();
            window.prevent_default();
        }
    }

    pub(crate) fn handle_terminal_mouse_down(
        &mut self,
        session_id: &str,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.term_focus_handle, cx);
        let Some(buf) = self.terminal_buffers.get_mut(session_id) else {
            return;
        };
        let layout = buf.layout.get();
        let Some((row, col)) = layout.point_to_cell(ev.position) else {
            return;
        };

        let mouse_mode = buf.grid.mouse_mode();
        if mouse_mode.is_active() && !ev.modifiers.shift {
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
                self.send_terminal_bytes(session_id, bytes, cx);
            }
            return;
        }

        // Middle-click paste (classic Unix/X11 terminal ergonomics).
        if ev.button == MouseButton::Middle {
            buf.selection = None;
            buf.grid.scroll_to_bottom();
            self.paste_clipboard_to_terminal(session_id, cx);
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
        session_id: &str,
        ev: &MouseUpEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(buf) = self.terminal_buffers.get_mut(session_id) else {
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
                    self.send_terminal_bytes(session_id, bytes, cx);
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
        session_id: &str,
        ev: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(buf) = self.terminal_buffers.get_mut(session_id) else {
            return;
        };
        let layout = buf.layout.get();
        let Some((row, col)) = layout.point_to_cell(ev.position) else {
            return;
        };

        let mouse_mode = buf.grid.mouse_mode();
        if mouse_mode.is_active() && !ev.modifiers.shift {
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
                    self.send_terminal_bytes(session_id, bytes, cx);
                }
            }
            return;
        }

        let mut changed = false;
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
        session_id: &str,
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
        let mouse_send = self.terminal_buffers.get(session_id).and_then(|buf| {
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
            self.send_terminal_bytes(session_id, bytes, cx);
            return;
        }
        self.scroll_terminal(session_id, lines, cx);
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

    pub(crate) fn send_text_to_active_session(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(sid) = self.selected_session_id.clone() else {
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
        session_id: &str,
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
            .find(|s| s.id == session_id)
            .is_some_and(|s| !self.is_local_server_id(&s.server_id));

        if let Some(buf) = self.terminal_buffers.get_mut(session_id) {
            buf.grid.scroll_to_bottom();
            // Mosh-style speculative local echo on remote sessions (safe: primary screen only,
            // auto-reconciles on PTY echo and auto-clears on mismatch/password/alt-screen).
            if is_remote {
                buf.grid.predict_local_input(&bytes);
                cx.notify();
            }
        }
        self.poll_boost
            .store(true, std::sync::atomic::Ordering::Relaxed);

        // Route through a per-session ordered FIFO sender that coalesces any back-to-back
        // queued bytes into a single RPC and guarantees strict keystroke ordering.
        if let Some(tx) = self.input_txs.get(session_id)
            && tx.send(bytes.clone()).is_ok()
        {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let _ = tx.send(bytes);
        self.input_txs.insert(session_id.to_string(), tx);
        let client = Arc::clone(&self.client);
        let sid = session_id.to_string();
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
        session_id: &str,
        cols: usize,
        rows: usize,
        cx: &mut Context<Self>,
    ) {
        let cols = cols.clamp(1, u16::MAX as usize) as u16;
        let rows = rows.clamp(1, u16::MAX as usize) as u16;
        self.last_viewport_size = Some((cols, rows));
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

    #[allow(dead_code)]
    pub(crate) fn open_new_session_modal(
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
        if let Some(sess) = self.snapshot.sessions.iter().find(|s| {
            s.server_id == server_id
                && !s.working_dir.is_empty()
                && !Self::is_self_evolve_session(s)
        }) {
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
            if sess.server_id == server_id && !Self::is_self_evolve_session(sess) {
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
                            .create_session_with_size(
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
                        this.open_session_tab_with_size(sess.id.clone(), viewport_size);
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                        this.refresh_workspace_inspector(cx);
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
        let active_info = self.active_session().map(|s| {
            let gid = s.workspace_key().to_string();
            let root = self.workspace_root_dir(&gid, s);
            (s.server_id.clone(), gid, root)
        });
        let (server_id, workspace_id, working_dir) = match active_info {
            Some((srv, gid, root)) => {
                // Graduating to a multi-tab workspace: lock root_path onto the Workspace itself
                // so closing Tab 1 or `cd`ing in any tab never hijacks the workspace identity.
                self.workspace_root_paths.insert(gid.clone(), root.clone());
                self.locked_workspace_paths.insert(gid.clone());
                self.persist_ui_prefs();
                (srv, Some(gid), root)
            }
            None => ("local".to_string(), None, "~".to_string()),
        };
        self.spawn_shell_tab(server_id, workspace_id, working_dir, cx);
    }

    pub(crate) fn create_new_session_on_server(
        &mut self,
        server_id: String,
        cx: &mut Context<Self>,
    ) {
        self.spawn_shell_tab(server_id, None, "~".to_string(), cx);
    }

    fn spawn_shell_tab(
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
                        let sess = client
                            .create_session_with_size(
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
                        this.open_session_tab_with_size(sess.id.clone(), viewport_size);
                        this.banner_message = None;
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                        this.refresh_workspace_inspector(cx);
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

    pub(crate) fn open_add_machine_modal(&mut self, cx: &mut Context<Self>) {
        // Trigger a fresh `ListServers` call asynchronously so `tmated` rescans `~/.ssh/config` live
        // without blocking modal open.
        self.add_srv_scroll_handle
            .set_offset(point(px(0.0), px(0.0)));
        self.active_modal = Some(ActiveModal::AddServer);
        self.refresh_async(cx);
        cx.notify();
    }

    pub(crate) fn submit_add_custom_server(
        &mut self,
        open_setup: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self.add_srv_ssh_cmd_input.read(cx).value().to_string();
        let Some(parsed) = parse_ssh_command(&raw) else {
            self.banner_message =
                Some("Enter a valid SSH command or host (e.g. ssh -p 2222 user@host).".into());
            cx.notify();
            return;
        };
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        let id = parsed.id.clone();
        let display_name = parsed.id.clone();
        let host = parsed.hostname.clone();
        let user = parsed.user.clone();
        let port = parsed.port;
        let identity = parsed.identity_file.clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let srv = client
                            .add_custom_server(id, display_name, host, user, port, identity, None)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((srv, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                match res {
                    Ok((srv, maybe_snap)) => {
                        this.add_srv_ssh_cmd_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                        if open_setup {
                            this.connect_server(srv.id, cx);
                            return;
                        }
                        this.active_modal = None;
                        this.banner_message =
                            Some(format!("Saved '{}' to Teammate servers.toml", srv.id));
                    }
                    Err(e) => this.banner_message = Some(format!("Add server failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Direct one-click server connection: closes any open modal, shows a non-blocking
    /// animated connecting toast, probes remote OS/arch over SSH, and bootstraps/connects
    /// in the background. On failure, surfaces a notification with Retry & Manual Setup actions.
    pub(crate) fn connect_server(&mut self, server_id: String, cx: &mut Context<Self>) {
        if matches!(
            &self.connect_notice,
            Some(ServerConnectNotice::Connecting { server_id: cur }) if cur == &server_id
        ) {
            self.active_modal = None;
            cx.notify();
            return;
        }
        self.active_modal = None;
        self.bootstrap_probe = None;
        self.bootstrap_outcome = None;
        self.bootstrap_busy = Some(format!("Connecting to {server_id}"));
        self.connect_notice = Some(ServerConnectNotice::Connecting {
            server_id: server_id.clone(),
        });
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = server_id.clone();
        let default_os = self.bootstrap_os.clone();
        let default_arch = self.bootstrap_arch.clone();
        let try_mesh_reconnect_first = self.snapshot.servers.iter().any(|s| {
            s.id == server_id
                && s.status == tmate_domain::ServerStatus::Offline
                && s.mesh_addr.is_some()
        });

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        // Fast path for offline paired Mesh peers: bypass offline backoff
                        // and attempt direct mTLS reconnect before falling back to SSH.
                        if try_mesh_reconnect_first {
                            let _ = client.sync_mesh_now().await;
                            if let Ok(servers) = client.list_servers().await
                                && servers.iter().any(|s| {
                                    s.id == sid && s.status == tmate_domain::ServerStatus::Online
                                })
                            {
                                return (None, default_os, default_arch, None, Ok(None));
                            }
                        }

                        let probe = client.probe_remote_ssh(sid.clone()).await.ok();
                        let os = probe
                            .as_ref()
                            .and_then(|p| p.detected_os.clone())
                            .unwrap_or(default_os);
                        let arch = probe
                            .as_ref()
                            .and_then(|p| p.detected_arch.clone())
                            .unwrap_or(default_arch);

                        if let Some(ref p) = probe
                            && !p.reachable
                        {
                            let err = p.detail.clone();
                            let plan = client
                                .build_bootstrap_plan(sid.clone(), os.clone(), arch.clone(), None)
                                .await
                                .ok();
                            return (probe, os, arch, plan, Err(err));
                        }

                        let outcome_res = client
                            .execute_remote_bootstrap(sid.clone(), os.clone(), arch.clone(), None)
                            .await
                            .map(Some)
                            .map_err(|e| e.to_string());
                        let plan = match &outcome_res {
                            Ok(Some(o)) => Some(o.plan.clone()),
                            _ => client
                                .build_bootstrap_plan(sid, os.clone(), arch.clone(), None)
                                .await
                                .ok(),
                        };
                        (probe, os, arch, plan, outcome_res)
                    })
                })
                .await;

            let mut succeeded_sid: Option<String> = None;
            let _ = weak.update(cx, |this, cx| {
                let (probe, os, arch, plan, outcome_res) = result;
                this.bootstrap_busy = None;
                this.bootstrap_os = os;
                this.bootstrap_arch = arch;
                this.bootstrap_probe = probe;
                if let Some(p) = plan {
                    this.bootstrap_plan = Some(p);
                }

                match outcome_res {
                    Ok(None) => {
                        this.refresh_async(cx);
                        let chained_switch = match this.pending_switch_after_connect.take() {
                            Some((pending_sid, pending_mode)) if pending_sid == server_id => {
                                Some(pending_mode)
                            }
                            other => {
                                this.pending_switch_after_connect = other;
                                None
                            }
                        };
                        if let Some(pending_mode) = chained_switch {
                            this.connect_notice = None;
                            this.switch_to_server(server_id.clone(), pending_mode, cx);
                        } else {
                            this.connect_notice = Some(ServerConnectNotice::Connected {
                                server_id: server_id.clone(),
                            });
                            succeeded_sid = Some(server_id.clone());
                        }
                    }
                    Ok(Some(outcome)) if outcome.succeeded => {
                        this.bootstrap_outcome = Some(outcome);
                        this.refresh_async(cx);
                        let chained_switch = match this.pending_switch_after_connect.take() {
                            Some((pending_sid, pending_mode)) if pending_sid == server_id => {
                                Some(pending_mode)
                            }
                            other => {
                                this.pending_switch_after_connect = other;
                                None
                            }
                        };
                        if let Some(pending_mode) = chained_switch {
                            this.connect_notice = None;
                            this.switch_to_server(server_id.clone(), pending_mode, cx);
                        } else {
                            this.connect_notice = Some(ServerConnectNotice::Connected {
                                server_id: server_id.clone(),
                            });
                            succeeded_sid = Some(server_id.clone());
                        }
                    }
                    Ok(Some(outcome)) => {
                        if this
                            .pending_switch_after_connect
                            .as_ref()
                            .is_some_and(|(sid, _)| sid == &server_id)
                        {
                            this.pending_switch_after_connect = None;
                        }
                        let first_err = outcome
                            .stderr
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("Remote setup failed — try Manual Setup.")
                            .trim()
                            .to_string();
                        this.bootstrap_outcome = Some(outcome);
                        this.connect_notice = Some(ServerConnectNotice::Failed {
                            server_id: server_id.clone(),
                            detail: first_err,
                        });
                    }
                    Err(detail) => {
                        if this
                            .pending_switch_after_connect
                            .as_ref()
                            .is_some_and(|(sid, _)| sid == &server_id)
                        {
                            this.pending_switch_after_connect = None;
                        }
                        this.connect_notice = Some(ServerConnectNotice::Failed {
                            server_id: server_id.clone(),
                            detail,
                        });
                    }
                }
                cx.notify();
            });

            if let Some(done_sid) = succeeded_sid {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let _ = weak.update(cx, |this, cx| {
                    if matches!(
                        &this.connect_notice,
                        Some(ServerConnectNotice::Connected { server_id }) if server_id == &done_sid
                    ) {
                        this.connect_notice = None;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn open_setup_server_modal(&mut self, server_id: String, cx: &mut Context<Self>) {
        if self.bootstrap_plan.as_ref().map(|p| p.server_id.as_str()) != Some(server_id.as_str()) {
            self.bootstrap_probe = None;
            self.bootstrap_outcome = None;
            self.refresh_bootstrap_plan(&server_id, cx);
        }
        self.bootstrap_busy = None;
        self.bootstrap_commands_expanded = true;
        self.active_modal = Some(ActiveModal::SetupServer { server_id });
        cx.notify();
    }

    pub(crate) fn refresh_bootstrap_plan(&mut self, server_id: &str, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = server_id.to_string();
        let os = self.bootstrap_os.clone();
        let arch = self.bootstrap_arch.clone();
        cx.spawn(async move |weak, cx| {
            let plan = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(
                        async move { client.build_bootstrap_plan(sid, os, arch, None).await },
                    )
                    .ok()
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.bootstrap_plan = plan;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn run_remote_ssh_probe(&mut self, server_id: String, cx: &mut Context<Self>) {
        if self.bootstrap_busy.is_some() {
            return;
        }
        self.bootstrap_busy = Some(format!("Probing {server_id} over SSH"));
        self.bootstrap_probe = None;
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = server_id.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(
                    async move { rt.block_on(async move { client.probe_remote_ssh(sid).await }) },
                )
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.bootstrap_busy = None;
                match res {
                    Ok(probe) => {
                        if let Some(os) = &probe.detected_os {
                            this.bootstrap_os = os.clone();
                        }
                        if let Some(arch) = &probe.detected_arch {
                            this.bootstrap_arch = arch.clone();
                        }
                        this.banner_message = Some(probe.detail.clone());
                        this.bootstrap_probe = Some(probe);
                        this.refresh_bootstrap_plan(&server_id, cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("SSH probe error: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn run_remote_github_bootstrap(
        &mut self,
        server_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.bootstrap_busy.is_some() {
            return;
        }
        self.bootstrap_busy = Some(format!("Connecting & bootstrapping {server_id} over SSH"));
        self.bootstrap_outcome = None;
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let os = self.bootstrap_os.clone();
        let arch = self.bootstrap_arch.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .execute_remote_bootstrap(server_id, os, arch, None)
                            .await
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.bootstrap_busy = None;
                match res {
                    Ok(outcome) => {
                        this.bootstrap_plan = Some(outcome.plan.clone());
                        this.banner_message = Some(if outcome.succeeded {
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
                        this.bootstrap_outcome = Some(outcome);
                        this.refresh_async(cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Bootstrap error: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_switch_server_modal(&mut self, mode: SwitchMode, cx: &mut Context<Self>) {
        self.last_handoff_report = None;
        self.add_srv_scroll_handle
            .set_offset(point(px(0.0), px(0.0)));
        if let Some(other) = self.snapshot.servers.iter().find(|s| s.id != "local") {
            self.switch_target_server = other.id.clone();
        }
        self.active_modal = Some(ActiveModal::SwitchServer { mode });
        cx.notify();
    }

    pub(crate) fn switch_to_server(
        &mut self,
        server_id: String,
        mode: SwitchMode,
        cx: &mut Context<Self>,
    ) {
        self.switch_target_server = server_id;
        self.execute_server_switch(mode, cx);
    }

    pub(crate) fn connect_and_switch_server(
        &mut self,
        server_id: String,
        mode: SwitchMode,
        cx: &mut Context<Self>,
    ) {
        self.pending_switch_after_connect = Some((server_id.clone(), mode));
        self.connect_server(server_id, cx);
    }

    pub(crate) fn submit_switch_custom_server(
        &mut self,
        mode: SwitchMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self.add_srv_ssh_cmd_input.read(cx).value().to_string();
        if let Some(parsed) = parse_ssh_command(&raw) {
            if let Some(existing) = self.snapshot.servers.iter().find(|s| {
                s.status == tmate_domain::ServerStatus::Online
                    && (s.id == parsed.id
                        || s.display_name == parsed.id
                        || s.ssh
                            .as_ref()
                            .is_some_and(|ssh| ssh.hostname == parsed.hostname))
            }) {
                let sid = existing.id.clone();
                self.add_srv_ssh_cmd_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.switch_to_server(sid, mode, cx);
                return;
            }
            self.pending_switch_after_connect = Some((parsed.id, mode));
        }
        self.submit_add_custom_server(true, window, cx);
    }

    /// Return a CWD mismatch tooltip if this tab fell back during a server switch
    /// and its live working directory still differs from the expected directory.
    pub(crate) fn tab_cwd_warning_tooltip(&self, sess: &SessionRecord) -> Option<String> {
        let warn = self.tab_cwd_warnings.get(&sess.id)?;
        let live = self.session_display_cwd(sess);
        let norm_live = live.trim().trim_end_matches(['/', '\\']);
        let norm_expected = warn.expected_cwd.trim().trim_end_matches(['/', '\\']);
        if !norm_expected.is_empty() && norm_live == norm_expected {
            return None;
        }
        Some(format!(
            "{}: {} → {}",
            t(self.locale, TextKey::TabCwdMismatchTooltip),
            shorten_path_display(&warn.expected_cwd),
            shorten_path_display(&warn.actual_cwd)
        ))
    }

    /// Find an existing Team that already contains the source pane (or its workspace) and is
    /// compatible with `switch_kind`. Used so repeated `Switch Server` hops append the new
    /// server's pane into the same Team instead of creating duplicate Teams.
    pub(crate) fn find_switch_target_team<'a>(
        teams: &'a [tmate_domain::Team],
        source_session_id: &str,
        source_workspace_id: &str,
        switch_kind: tmate_domain::TeamKind,
    ) -> Option<&'a tmate_domain::Team> {
        // 1. Exact pane match first
        if let Some(team) = teams.iter().find(|tm| {
            (tm.kind.is_none() || tm.kind == Some(switch_kind))
                && tm
                    .members
                    .iter()
                    .any(|m| m.session_id.as_deref() == Some(source_session_id))
        }) {
            return Some(team);
        }
        // 2. Fallback: workspace match in a compatible Team
        if !source_workspace_id.is_empty() {
            return teams.iter().find(|tm| {
                (tm.kind.is_none() || tm.kind == Some(switch_kind))
                    && tm
                        .members
                        .iter()
                        .any(|m| m.workspace_id == source_workspace_id)
            });
        }
        None
    }

    /// Build a `TeamMember` for a switched pane with a unique `@server/workspace` alias.
    fn build_switch_team_member(
        &self,
        sess: &SessionRecord,
        used_aliases: &mut std::collections::BTreeSet<String>,
    ) -> tmate_domain::TeamMember {
        let srv_label = self
            .team_server_label(&sess.server_id)
            .replace([' ', '\t'], "-");
        let ws_label = self
            .session_group_display_name(sess)
            .replace([' ', '\t'], "-");
        let base_alias = format!("{srv_label}/{ws_label}");
        let mut alias = base_alias.clone();
        if used_aliases.contains(&alias) {
            alias = format!("{base_alias}/{}", sess.tab_label());
        }
        let mut suffix = 2usize;
        while used_aliases.contains(&alias) {
            alias = format!("{base_alias}-{suffix}");
            suffix += 1;
        }
        used_aliases.insert(alias.clone());
        tmate_domain::TeamMember {
            id: tmate_domain::new_id("tm"),
            workspace_id: sess.workspace_id.clone(),
            server_id: sess.server_id.clone(),
            session_id: Some(sess.id.clone()),
            alias,
            role_label: String::new(),
            synced_generation: 0,
            local_dirty: false,
        }
    }

    /// Unify `Switch Server` with `Team`:
    /// - If the source pane already belongs to a compatible Team, append the target pane to it.
    /// - Otherwise, create a new 2-member Team (`[source, target]`) typed as `Agent Team` or
    ///   `Shell Team`.
    pub(crate) fn link_switch_into_team(
        &mut self,
        team_name: String,
        source_sess: SessionRecord,
        target_sess: SessionRecord,
        switch_kind: tmate_domain::TeamKind,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);

        if let Some(existing_team) = Self::find_switch_target_team(
            &self.snapshot.teams,
            &source_sess.id,
            &source_sess.workspace_id,
            switch_kind,
        )
        .cloned()
        {
            let already_present = existing_team.members.iter().any(|m| {
                m.session_id.as_deref() == Some(target_sess.id.as_str())
                    || (m.server_id == target_sess.server_id
                        && m.workspace_id == target_sess.workspace_id)
            });
            self.active_team_id = Some(existing_team.id.clone());
            if already_present {
                cx.notify();
                return;
            }
            let mut used_aliases: std::collections::BTreeSet<String> = existing_team
                .members
                .iter()
                .map(|m| m.alias.clone())
                .collect();
            let member = self.build_switch_team_member(&target_sess, &mut used_aliases);
            let tid = existing_team.id.clone();
            cx.spawn(async move |weak, cx| {
                let res = cx
                    .background_executor()
                    .spawn(async move { rt.block_on(client.add_team_member(tid, member)) })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if let Ok(updated) = res {
                        if let Some(slot) = this
                            .snapshot
                            .teams
                            .iter_mut()
                            .find(|tm| tm.id == updated.id)
                        {
                            *slot = updated;
                        }
                        this.refresh_async(cx);
                        cx.notify();
                    }
                });
            })
            .detach();
            return;
        }

        let mut used_aliases = std::collections::BTreeSet::new();
        let src_member = self.build_switch_team_member(&source_sess, &mut used_aliases);
        let tgt_member = self.build_switch_team_member(&target_sess, &mut used_aliases);
        let final_name = if team_name.trim().is_empty() {
            "team".to_string()
        } else {
            team_name.trim().to_string()
        };
        let members = vec![src_member, tgt_member];

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(client.create_team(final_name, String::new(), members))
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Ok(created) = res {
                    let cid = created.id.clone();
                    if !this.snapshot.teams.iter().any(|tm| tm.id == cid) {
                        this.snapshot.teams.push(created);
                    }
                    this.active_team_id = Some(cid);
                    this.refresh_async(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Return an existing live `workspace_id` on `target_server` that should be reused during
    /// Switch Server (Handoff) instead of creating a duplicate Workspace:
    /// 1. Same Team member on `target_server`.
    /// 2. Live Workspace on `target_server` with the same project directory (non-bare `$HOME`).
    pub(crate) fn reusable_team_member_on_server(
        &self,
        source_session_id: Option<&str>,
        source_group_id: &str,
        target_server: &str,
    ) -> Option<String> {
        // 1. Check explicit Team membership first.
        for team in &self.snapshot.teams {
            let contains_source = team.members.iter().any(|m| {
                source_session_id.is_some_and(|sid| m.session_id.as_deref() == Some(sid))
                    || m.workspace_id == source_group_id
            });
            if !contains_source {
                continue;
            }
            for m in &team.members {
                if m.workspace_id == source_group_id {
                    continue;
                }
                if let Some(sess) = self.snapshot.sessions.iter().find(|s| {
                    !Self::is_self_evolve_session(s)
                        && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                        && s.server_id == target_server
                        && (m.session_id.as_deref() == Some(s.id.as_str())
                            || s.workspace_id == m.workspace_id)
                }) {
                    return Some(sess.workspace_key().to_string());
                }
            }
        }

        // 2. Fallback: reuse an existing live Workspace on `target_server` at the same concrete
        //    project directory (skip bare `$HOME` / `/` so users can still open multiple shell
        //    workspaces in `~`).
        let source_sess = self.snapshot.sessions.iter().find(|s| {
            !Self::is_self_evolve_session(s)
                && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                && s.workspace_key() == source_group_id
        })?;
        let norm_project_key = |cwd: &str, home: Option<&str>| -> Option<String> {
            let trimmed = cwd.trim().trim_end_matches(['/', '\\']);
            if trimmed.is_empty() || trimmed == "/" || trimmed == "~" {
                return None;
            }
            if let Some(h) = home {
                let nh = h.trim().trim_end_matches(['/', '\\']);
                if !nh.is_empty() {
                    if trimmed == nh {
                        return None;
                    }
                    if let Some(rel) = trimmed
                        .strip_prefix(nh)
                        .and_then(|r| r.strip_prefix('/').or_else(|| r.strip_prefix('\\')))
                        && !rel.is_empty()
                    {
                        return Some(format!("~/{rel}"));
                    }
                }
            }
            Some(trimmed.to_string())
        };
        let server_home = |sid: &str| -> Option<String> {
            if sid == "local" {
                std::env::var("HOME")
                    .ok()
                    .or_else(|| std::env::var("USERPROFILE").ok())
            } else {
                let def = self.default_cwd_for_server(sid);
                (!def.is_empty() && def != "~").then_some(def)
            }
        };
        let src_home = server_home(&source_sess.server_id);
        let src_cwd = self.session_display_cwd(source_sess);
        let src_key = norm_project_key(&src_cwd, src_home.as_deref())?;
        let tgt_home = server_home(target_server);

        self.snapshot
            .sessions
            .iter()
            .find(|s| {
                !Self::is_self_evolve_session(s)
                    && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && s.server_id == target_server
                    && s.workspace_key() != source_group_id
                    && norm_project_key(&self.session_display_cwd(s), tgt_home.as_deref())
                        .as_deref()
                        == Some(src_key.as_str())
            })
            .map(|s| s.workspace_key().to_string())
    }

    /// Return the first live session ID belonging to `group_id`.
    pub(crate) fn first_live_session_in_group(&self, group_id: &str) -> Option<String> {
        let mut rows: Vec<&SessionRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| {
                !Self::is_self_evolve_session(s)
                    && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && s.workspace_key() == group_id
            })
            .collect();
        rows.sort_by_key(|s| s.created_at);
        rows.first().map(|s| s.id.clone())
    }

    pub(crate) fn execute_server_switch(&mut self, mode: SwitchMode, cx: &mut Context<Self>) {
        let target_server = self.switch_target_server.clone();
        self.execute_server_switch_from(None, target_server, mode, cx);
    }

    pub(crate) fn execute_server_switch_from(
        &mut self,
        source_group_id_override: Option<String>,
        target_server: String,
        mode: SwitchMode,
        cx: &mut Context<Self>,
    ) {
        if self
            .switching_server
            .as_ref()
            .is_some_and(|s| s.target_server == target_server)
        {
            return;
        }

        let source_group_id = source_group_id_override.or_else(|| self.active_session_group_id());
        let source_group_first_sess = source_group_id.as_deref().and_then(|gid| {
            self.snapshot.sessions.iter().find(|s| {
                !Self::is_self_evolve_session(s)
                    && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && s.workspace_key() == gid
            })
        });
        let source_root = source_group_first_sess
            .map(|s| self.session_display_cwd(s))
            .unwrap_or_else(|| self.active_working_dir());
        let source_server = source_group_first_sess
            .map(|s| s.server_id.clone())
            .or_else(|| self.active_server_id())
            .unwrap_or_else(|| "local".to_string());
        let selected_sid = self.selected_session_id.clone();
        let source_active_sess: Option<SessionRecord> = selected_sid
            .as_deref()
            .and_then(|sid| self.snapshot.sessions.iter().find(|s| s.id == sid))
            .filter(|s| source_group_id.as_deref() == Some(s.workspace_key()))
            .or(source_group_first_sess)
            .cloned();
        let source_is_agent = source_active_sess
            .as_ref()
            .and_then(|s| self.session_detected_agent(s))
            .is_some();

        // Check whether the target server already has a live member in the same Team
        // (e.g. multi-hop `A -> B -> C -> A`). If so, sync the latest delta and reuse it!
        let reusable_target_gid = if mode == SwitchMode::Handoff {
            source_group_id.as_deref().and_then(|gid| {
                self.reusable_team_member_on_server(
                    source_active_sess.as_ref().map(|s| s.id.as_str()),
                    gid,
                    &target_server,
                )
            })
        } else {
            None
        };

        // Snapshot every tab in the active logical Session so Switch operates at Session granularity.
        #[derive(Clone)]
        struct SwitchTabSpec {
            title: String,
            cwd: String,
            detected_agent: Option<String>,
            is_active: bool,
        }

        let mut source_tabs: Vec<SwitchTabSpec> = if let Some(ref gid) = source_group_id {
            let mut rows: Vec<&SessionRecord> = self
                .snapshot
                .sessions
                .iter()
                .filter(|s| {
                    !Self::is_self_evolve_session(s)
                        && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                        && s.workspace_key() == gid
                })
                .collect();
            rows.sort_by_key(|s| s.created_at);
            rows.into_iter()
                .map(|s| SwitchTabSpec {
                    title: self.session_display_title(s),
                    cwd: self.session_display_cwd(s),
                    detected_agent: self.session_detected_agent(s),
                    is_active: selected_sid.as_deref() == Some(s.id.as_str()),
                })
                .collect()
        } else {
            Vec::new()
        };
        if source_tabs.is_empty() {
            source_tabs.push(SwitchTabSpec {
                title: String::new(),
                cwd: source_root.clone(),
                detected_agent: None,
                is_active: true,
            });
        }
        let source_alias = source_group_id
            .as_deref()
            .and_then(|gid| self.session_group_aliases.get(gid).cloned());
        let source_display_name = source_group_id
            .as_deref()
            .and_then(|gid| {
                self.snapshot
                    .sessions
                    .iter()
                    .find(|s| s.workspace_key() == gid)
                    .map(|s| self.session_group_display_name(s))
            })
            .unwrap_or_default();

        let verify_cmd = self.verify_cmd_input.read(cx).value().trim().to_string();
        let viewport_size = self.last_viewport_size;
        let (init_cols, init_rows) = match viewport_size {
            Some((c, r)) => (Some(c), Some(r)),
            None => (None, None),
        };
        let fallback_cwd = self.default_cwd_for_server(&target_server);
        let client = Arc::clone(&self.client);
        let runtime = Arc::clone(&self.runtime);

        self.switching_server = Some(ActiveServerSwitch {
            source_group_id: source_group_id.clone(),
            target_server: target_server.clone(),
            mode,
        });
        self.active_modal = None;
        self.connect_notice = None;
        cx.notify();

        let target_bg = target_server.clone();
        let source_server_bg = source_server.clone();
        let source_root_bg = source_root.clone();
        let source_home_bg = if source_server == "local" {
            std::env::var("HOME")
                .ok()
                .or_else(|| std::env::var("USERPROFILE").ok())
        } else {
            let def = self.default_cwd_for_server(&source_server);
            (!def.is_empty() && def != "~").then_some(def)
        };
        let desired_target_root_bg =
            to_home_relative_path(&source_root_bg, source_home_bg.as_deref());
        let reusable_target_bg = reusable_target_gid.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    runtime.block_on(async move {
                        let ws = client
                            .scan_workspace(source_server_bg, source_root_bg.clone(), None)
                            .await?;
                        let ws_name = ws.name.clone();
                        let report = match mode {
                            SwitchMode::Handoff => {
                                client
                                    .handoff_workspace(
                                        ws.id,
                                        target_bg.clone(),
                                        desired_target_root_bg.clone(),
                                    )
                                    .await?
                            }
                            SwitchMode::RemoteVerify => {
                                client
                                    .remote_verify(
                                        ws.id,
                                        target_bg.clone(),
                                        if verify_cmd.is_empty() {
                                            "cargo test".into()
                                        } else {
                                            verify_cmd
                                        },
                                    )
                                    .await?
                            }
                        };

                        struct CreatedSwitchTab {
                            tab_idx: usize,
                            sess: SessionRecord,
                            is_active: bool,
                            cwd_warning: Option<TabCwdWarning>,
                            expected_agent: Option<String>,
                        }

                        // On Handoff, recreate every tab of the logical Session inside one shared
                        // target `session_group_id` unless we are reusing an existing live member
                        // on `target_bg` from a prior hop in the same Virtual Group.
                        let mut created_tabs: Vec<CreatedSwitchTab> = Vec::new();
                        if mode == SwitchMode::Handoff && reusable_target_bg.is_none() {
                            let handoff_fell_back_isolated = desired_target_root_bg.is_some()
                                && (report.target_path.contains("/tmate/workspaces/")
                                    || report.target_path.contains("\\tmate\\workspaces\\")
                                    || report.target_path.contains("/handoff-targets/")
                                    || report.target_path.contains("\\handoff-targets\\"));

                            let default_fallback = if !report.target_path.is_empty() {
                                report.target_path.clone()
                            } else {
                                fallback_cwd.clone()
                            };

                            // Create the first tab on `target_bg` so the target daemon allocates
                            // its authoritative `WorkspaceRecord` (`wX` + `workspace_id`), then
                            // spawn remaining tabs concurrently inside that exact `workspace_id`
                            // so every tab lands in the same Workspace (`t1..tN`).
                            let spawn_tab = |tab_idx: usize,
                                             tab: SwitchTabSpec,
                                             ws_id_opt: Option<String>| {
                                let client = Arc::clone(&client);
                                let target_bg = target_bg.clone();
                                let ws_name = ws_name.clone();
                                let source_root_bg = source_root_bg.clone();
                                let source_home_bg = source_home_bg.clone();
                                let report_target_path = report.target_path.clone();
                                let default_fallback = default_fallback.clone();
                                let fallback_cwd = fallback_cwd.clone();
                                async move {
                                    // CWD resolution rules:
                                    // 1. If inside `$HOME` (portable `~/...`) and handoff did not
                                    //    fall back to isolated, pass `~/...` directly — target
                                    //    `handle_create_session` expands `~/` and auto-creates it
                                    //    without needing an extra probe round-trip!
                                    // 2. Otherwise probe exact original CWD on target.
                                    // 3. If outside `$HOME` and missing on target, never create it —
                                    //    fall back and attach a yellow CWD warning icon.
                                    let exact_cwd = tab.cwd.trim().to_string();
                                    let home_rel = to_home_relative_path(
                                        &exact_cwd,
                                        source_home_bg.as_deref(),
                                    );

                                    let (actual_cwd, mut cwd_warning) =
                                        if let Some(ref rel) = home_rel
                                            && !handoff_fell_back_isolated
                                        {
                                            (rel.clone(), None)
                                        } else {
                                            let exact_exists = !exact_cwd.is_empty()
                                                && !handoff_fell_back_isolated
                                                && client
                                                    .list_workspace_files(
                                                        exact_cwd.clone(),
                                                        Some(target_bg.clone()),
                                                        Some(".".into()),
                                                        Some(1),
                                                    )
                                                    .await
                                                    .is_ok();
                                            if exact_exists {
                                                (exact_cwd, None)
                                            } else {
                                                let mapped_cwd = map_tab_cwd_for_target(
                                                    &tab.cwd,
                                                    &source_root_bg,
                                                    &report_target_path,
                                                );
                                                let mapped_exists = !mapped_cwd.is_empty()
                                                    && mapped_cwd != exact_cwd
                                                    && client
                                                        .list_workspace_files(
                                                            mapped_cwd.clone(),
                                                            Some(target_bg.clone()),
                                                            Some(".".into()),
                                                            Some(1),
                                                        )
                                                        .await
                                                        .is_ok();
                                                let chosen = if mapped_exists {
                                                    mapped_cwd
                                                } else {
                                                    default_fallback
                                                };
                                                (
                                                    chosen.clone(),
                                                    Some(TabCwdWarning {
                                                        expected_cwd: tab.cwd.clone(),
                                                        actual_cwd: chosen,
                                                    }),
                                                )
                                            }
                                        };

                                    let title_arg = if tab.title.trim().is_empty() {
                                        Some(ws_name.clone())
                                    } else {
                                        Some(tab.title.clone())
                                    };

                                    let created = client
                                        .create_session_with_size(
                                            target_bg.clone(),
                                            actual_cwd,
                                            Some(ws_name.clone()),
                                            title_arg.clone(),
                                            RuntimeKind::LoginShell,
                                            false,
                                            Vec::new(),
                                            None,
                                            Vec::new(),
                                            ws_id_opt.clone(),
                                            None,
                                            init_cols,
                                            init_rows,
                                        )
                                        .await;

                                    let sess = match created {
                                        Ok(s) => s,
                                        Err(_) => {
                                            cwd_warning = Some(TabCwdWarning {
                                                expected_cwd: tab.cwd.clone(),
                                                actual_cwd: fallback_cwd.clone(),
                                            });
                                            client
                                                .create_session_with_size(
                                                    target_bg,
                                                    fallback_cwd,
                                                    Some(ws_name),
                                                    title_arg,
                                                    RuntimeKind::LoginShell,
                                                    false,
                                                    Vec::new(),
                                                    None,
                                                    Vec::new(),
                                                    ws_id_opt,
                                                    None,
                                                    init_cols,
                                                    init_rows,
                                                )
                                                .await?
                                        }
                                    };

                                    // Restore what this tab was doing if a coding agent was running.
                                    if let Some(agent) = tab.detected_agent.as_deref()
                                        && let Some(cmd) = agent_launch_command(agent)
                                    {
                                        let launch = format!(
                                            "command -v {cmd} >/dev/null 2>&1 && {cmd} || echo '[teammate] {agent} ({cmd}) not installed on this server'\n"
                                        );
                                        let _ = client
                                            .write_terminal(sess.id.clone(), launch.into_bytes())
                                            .await;
                                    }

                                    Ok::<_, tmate_client::ClientError>(CreatedSwitchTab {
                                        tab_idx,
                                        sess,
                                        is_active: tab.is_active,
                                        cwd_warning,
                                        expected_agent: tab.detected_agent,
                                    })
                                }
                            };

                            let mut tabs_iter = source_tabs.into_iter().enumerate();
                            let mut shared_workspace_id: Option<String> = None;
                            if let Some((first_idx, first_tab)) = tabs_iter.next() {
                                let first = spawn_tab(first_idx, first_tab, None).await?;
                                if !first.sess.workspace_id.is_empty() {
                                    shared_workspace_id = Some(first.sess.workspace_id.clone());
                                }
                                created_tabs.push(first);
                            }

                            let mut join_set = tokio::task::JoinSet::new();
                            for (tab_idx, tab) in tabs_iter {
                                join_set.spawn(spawn_tab(
                                    tab_idx,
                                    tab,
                                    shared_workspace_id.clone(),
                                ));
                            }

                            while let Some(joined) = join_set.join_next().await {
                                if let Ok(res) = joined {
                                    created_tabs.push(res?);
                                }
                            }
                            created_tabs.sort_by_key(|t| t.tab_idx);
                        }

                        Ok::<_, tmate_client::ClientError>((ws_name, report, created_tabs))
                    })
                })
                .await;

            let mut switched_sid: Option<String> = None;
            let _ = weak.update(cx, |this, cx| {
                this.switching_server = None;
                match res {
                    Ok((ws_name, report, created_tabs)) => {
                        let mut active_new_sid: Option<String> = None;
                        let mut active_new_sess: Option<SessionRecord> = None;
                        let mut target_gid: Option<String> = reusable_target_gid.clone();
                        let mut cwd_warn_count: usize = 0;
                        let tab_count = created_tabs.len();
                        let reused_existing = reusable_target_gid.is_some();

                        if let Some(ref reused_gid) = reusable_target_gid {
                            active_new_sid = this.first_live_session_in_group(reused_gid);
                            active_new_sess = active_new_sid.as_deref().and_then(|sid| {
                                this.snapshot.sessions.iter().find(|s| s.id == sid).cloned()
                            });
                        }

                        for tab in created_tabs {
                            let sess = tab.sess;
                            if target_gid.is_none() {
                                target_gid = Some(sess.workspace_key().to_string());
                            }
                            if let Some(warn) = tab.cwd_warning {
                                cwd_warn_count += 1;
                                this.tab_cwd_warnings.insert(sess.id.clone(), warn);
                            }
                            if !this.open_terminal_tabs.contains(&sess.id) {
                                this.open_terminal_tabs.push(sess.id.clone());
                            }
                            this.warming_tabs.insert(
                                sess.id.clone(),
                                TabWarmingState {
                                    expected_agent: tab.expected_agent,
                                    started_at: std::time::Instant::now(),
                                },
                            );
                            if tab.is_active || active_new_sid.is_none() {
                                active_new_sid = Some(sess.id.clone());
                                active_new_sess = Some(sess);
                            }
                        }
                        if tab_count > 0 {
                            this.poll_boost
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                        }

                        if let Some(new_gid) = target_gid
                            && !reused_existing
                            && let Some(alias) = source_alias.clone()
                        {
                            this.session_group_aliases.insert(new_gid, alias);
                            this.persist_ui_prefs();
                        }

                        if let (Some(src_sess), Some(tgt_sess)) =
                            (source_active_sess.clone(), active_new_sess)
                        {
                            let team_name = if !source_display_name.trim().is_empty() {
                                source_display_name.clone()
                            } else {
                                ws_name.clone()
                            };
                            let switch_kind = if source_is_agent {
                                tmate_domain::TeamKind::Agent
                            } else {
                                tmate_domain::TeamKind::Shell
                            };
                            this.link_switch_into_team(
                                team_name,
                                src_sess,
                                tgt_sess,
                                switch_kind,
                                cx,
                            );
                        }

                        if let Some(sid) = active_new_sid {
                            this.open_session_tab_with_size(sid, viewport_size);
                            this.active_view = ActiveView::Sessions;
                        }

                        let mut detail = if reused_existing {
                            format!(
                                "{} · {} patch(es), {} bytes",
                                t(this.locale, TextKey::ReusedSessionDetail),
                                report.patches_packaged,
                                report.delta_bytes
                            )
                        } else if tab_count > 1 {
                            format!(
                                "{tab_count} tabs · {} patch(es), {} bytes",
                                report.patches_packaged, report.delta_bytes
                            )
                        } else {
                            format!(
                                "{} patch(es), {} bytes",
                                report.patches_packaged, report.delta_bytes
                            )
                        };
                        if cwd_warn_count > 0 {
                            detail.push_str(&format!(" · {cwd_warn_count} CWD warning"));
                        }
                        let srv_id = report.to_server_id.clone();
                        let srv_display = this.server_display_label(&srv_id);
                        this.snapshot.last_error = None;
                        this.banner_message = Some(format!(
                            "{} {srv_display} ({detail})",
                            t(this.locale, TextKey::SwitchedToServer)
                        ));
                        this.connect_notice = Some(ServerConnectNotice::Switched {
                            server_id: srv_display.clone(),
                            detail,
                        });
                        this.last_handoff_report = Some(report);
                        this.refresh_async(cx);
                        switched_sid = Some(srv_display);
                    }
                    Err(e) => {
                        let detail = e.to_string();
                        let msg =
                            format!("{}: {detail}", t(this.locale, TextKey::SwitchServerFailed));
                        this.snapshot.last_error = Some(msg.clone());
                        this.banner_message = Some(msg);
                        this.connect_notice = Some(ServerConnectNotice::SwitchFailed {
                            server_id: target_server.clone(),
                            mode,
                            detail,
                        });
                    }
                }
                cx.notify();
            });

            if let Some(done_sid) = switched_sid {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let _ = weak.update(cx, |this, cx| {
                    if matches!(
                        &this.connect_notice,
                        Some(ServerConnectNotice::Switched { server_id, .. })
                            if server_id == &done_sid
                    ) {
                        this.connect_notice = None;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn active_self_evolve_session(&self) -> Option<&SessionRecord> {
        if let Some(id) = self.self_evolve_session_id.as_deref()
            && let Some(sess) = self.snapshot.sessions.iter().find(|s| {
                s.id == id && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
            })
        {
            return Some(sess);
        }
        // Re-attach to any already-running Self-Improve session after a desktop restart.
        self.snapshot.sessions.iter().find(|s| {
            s.workspace_name.starts_with("self-evolve-")
                && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
        })
    }

    /// Return the well-known coding agents currently detected as installed on `local`.
    pub(crate) fn detected_local_self_improve_agents(&self) -> Vec<(&'static str, &'static str)> {
        const KNOWN: &[(&str, &str)] = &[
            ("copilot", "GitHub Copilot"),
            ("claude", "Claude Code"),
            ("codex", "Codex CLI"),
            ("opencode", "OpenCode"),
            ("gemini", "Gemini CLI"),
            ("aider", "Aider"),
        ];

        let Some(local) = self.snapshot.servers.iter().find(|s| s.id == "local") else {
            return Vec::new();
        };
        let caps = &local.capabilities;
        if !caps.detected_agents.is_empty() {
            return KNOWN
                .iter()
                .copied()
                .filter(|(id, _)| caps.detected_agents.iter().any(|d| d == id))
                .collect();
        }
        let mut fallback = Vec::new();
        if caps.copilot_cli.installed {
            fallback.push(("copilot", "GitHub Copilot"));
        }
        if caps.opencode.installed {
            fallback.push(("opencode", "OpenCode"));
        }
        fallback
    }

    /// Enter the Self-Improve tab without side effects:
    /// - If a live `tmate-runner` Self-Improve session already exists, resume & focus it.
    /// - Otherwise, show the empty-state chooser card and wait for explicit user click
    ///   before creating any git worktree or spawning an agent process.
    pub(crate) fn maybe_auto_launch_self_evolve(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.self_evolve_launching {
            return;
        }
        if self.active_self_evolve_session().is_some() {
            window.focus(&self.term_focus_handle, cx);
        }
        self.refresh_async(cx);
    }

    pub(crate) fn launch_interactive_self_evolve_with_agent(
        &mut self,
        agent_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.self_evolve_agent_id = agent_id;
        self.launch_interactive_self_evolve(window, cx);
    }

    pub(crate) fn launch_interactive_self_evolve(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.self_evolve_launching {
            return;
        }
        self.self_evolve_launching = true;
        self.self_improve_tab = SelfImproveSubTab::SelfImprove;
        self.active_view = ActiveView::SelfImproveDebug;
        cx.notify();

        let profile_id = self.self_evolve_agent_id.clone();
        let fallback_runtime = match profile_id.as_str() {
            "copilot" => RuntimeKind::CopilotCli,
            "opencode" => RuntimeKind::OpenCode,
            "claude" => RuntimeKind::ClaudeCode,
            "codex" => RuntimeKind::CodexCli,
            "gemini" => RuntimeKind::GeminiCli,
            _ => RuntimeKind::LoginShell,
        };
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let launched = client
                            .launch_self_evolve_with_profile(
                                String::new(),
                                fallback_runtime,
                                "local".into(),
                                Some(profile_id),
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((launched, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.self_evolve_launching = false;
                match res {
                    Ok((launched, maybe_snap)) => {
                        this.banner_message = Some(format!(
                            "Self-Improve worktree ready ({}) — agent started!",
                            launched.plan.branch
                        ));
                        this.last_evolve_plan = Some(launched.plan);
                        this.self_evolve_session_id = Some(launched.session.id.clone());
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                        this.poll_boost
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        if this.active_view == ActiveView::SelfImproveDebug
                            && this.self_improve_tab == SelfImproveSubTab::SelfImprove
                        {
                            this.term_focus_handle.focus(window, cx);
                        }
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Self-Improve launch failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn stop_self_evolve_session(&mut self, cx: &mut Context<Self>) {
        let Some(sid) = self.active_self_evolve_session().map(|s| s.id.clone()) else {
            return;
        };
        self.terminal_buffers.remove(&sid);
        if self.self_evolve_session_id.as_deref() == Some(sid.as_str()) {
            self.self_evolve_session_id = None;
        }
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let stop_id = sid;
        cx.spawn(async move |weak, cx| {
            let maybe_snap = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let _ = client.stop_session(stop_id).await;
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

    #[allow(dead_code)]
    pub(crate) fn submit_self_evolve_plan(&mut self, cx: &mut Context<Self>) {
        let idea = self.evolve_idea_input.read(cx).value().trim().to_string();
        if idea.is_empty() {
            self.banner_message = Some("Please describe an improvement idea first.".into());
            cx.notify();
            return;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .plan_self_evolve(idea, RuntimeKind::CopilotCli, "local".into())
                            .await
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(plan) => {
                        this.banner_message = Some(format!(
                            "Self-Evolve planned: {} ({})",
                            plan.branch, plan.trial_mode
                        ));
                        this.last_evolve_plan = Some(plan);
                    }
                    Err(e) => this.banner_message = Some(format!("Self-Evolve error: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[allow(dead_code)]
    pub(crate) fn submit_launch_self_evolve(&mut self, cx: &mut Context<Self>) {
        let idea = self.evolve_idea_input.read(cx).value().trim().to_string();
        if idea.is_empty() {
            self.banner_message = Some("Please describe an improvement idea first.".into());
            cx.notify();
            return;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let launched = client
                            .launch_self_evolve(idea, RuntimeKind::CopilotCli, "local".into())
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((launched, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((launched, maybe_snap)) => {
                        this.banner_message = Some(format!(
                            "Self-Evolve worktree ready ({}) — workspace launched!",
                            launched.plan.branch
                        ));
                        this.last_evolve_plan = Some(launched.plan);
                        this.self_evolve_session_id = Some(launched.session.id.clone());
                        this.terminal_buffers
                            .entry(launched.session.id.clone())
                            .or_insert_with(SessionTerminalBuffer::new);
                        this.active_view = ActiveView::SelfImproveDebug;
                        this.self_improve_tab = SelfImproveSubTab::SelfImprove;
                        this.active_modal = None;
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Self-Evolve launch failed: {e}"));
                    }
                }
                cx.notify();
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
                    .placeholder("KEY")
                    .default_value(key.clone())
            });
            let val_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("value")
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

    pub(crate) fn restart_local_daemon(&mut self, cx: &mut Context<Self>) {
        self.banner_message = Some("Restarting local tmated".to_string());
        self.snapshot.last_error = None;
        cx.notify();

        let client = Arc::clone(&self.client);
        let runtime = Arc::clone(&self.runtime);
        cx.spawn(async move |this, cx| {
            let result = runtime
                .spawn(async move {
                    let st = client.restart_local_daemon().await?;
                    let snap = fetch_snapshot(Arc::clone(&client)).await?;
                    Ok::<_, tmate_client::ClientError>((st, snap))
                })
                .await;

            cx.update(|cx| {
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(Ok((st, snap))) => {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                            this.banner_message = Some(format!(
                                "Local tmated restarted (v{}, pid {})",
                                st.daemon_version, st.pid
                            ));
                        }
                        Ok(Err(err)) => {
                            this.banner_message = None;
                            this.snapshot.last_error = Some(err.to_string());
                        }
                        Err(join_err) => {
                            this.banner_message = None;
                            this.snapshot.last_error = Some(join_err.to_string());
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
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
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let pr = client
                            .link_pr(repo, number, title, "main".into(), None, None)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((pr, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if let Ok((_, maybe_snap)) = res {
                    this.pr_number_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    this.pr_title_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    if let Some(snap) = maybe_snap {
                        this.sync_tabs_with_snapshot(&snap);
                        this.snapshot = snap;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn sync_github_prs(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let report = client.sync_prs(None).await.map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((report, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((report, maybe_snap)) => {
                        if let Some(warn) = report.warning {
                            this.banner_message = Some(format!(
                                "PR sync: {} updated across {} repo(s) ({warn})",
                                report.prs_updated,
                                report.repos_synced.len()
                            ));
                        } else {
                            this.banner_message = Some(format!(
                                "Synced {} PRs across {} GitHub repo(s).",
                                report.prs_updated,
                                report.repos_synced.len()
                            ));
                        }
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("PR sync failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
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
        self.bot_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.bot_cron_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.bot_precheck_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let maybe_snap = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let _ = client.upsert_bot_rule(rule).await;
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

    pub(crate) fn toggle_bot_rule_enabled(
        &mut self,
        mut rule: BotRule,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        rule.enabled = enabled;
        let name = rule.name.clone();
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .upsert_bot_rule(rule)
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
                            "Bot '{name}' {}",
                            if enabled { "enabled" } else { "paused" }
                        ));
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Bot update failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_bot_rule_by_id(&mut self, rule_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let maybe_snap = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let _ = client.delete_bot_rule(rule_id).await;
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

    pub(crate) fn trigger_bot_rule_now(&mut self, rule_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let run = client
                            .trigger_bot_now(rule_id)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((run, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if let Ok((run, maybe_snap)) = res {
                    this.banner_message =
                        Some(format!("Bot run {:?}: {}", run.status, run.summary));
                    if let Some(snap) = maybe_snap {
                        this.sync_tabs_with_snapshot(&snap);
                        this.snapshot = snap;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn resolve_approval_item(
        &mut self,
        id: String,
        approved: bool,
        expected_version: u64,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        client
                            .resolve_approval(id, approved, expected_version)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok::<_, String>(fetch_snapshot(client).await.ok())
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(maybe_snap) => {
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Approval conflict: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_workspace_auto_checkpoint(
        &mut self,
        workspace_id: String,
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
                        let _ = client
                            .set_workspace_auto_checkpoint(workspace_id, enabled)
                            .await;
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

    pub(crate) fn sync_mesh_now(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        let rep = client.sync_mesh_now().await.map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((rep, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((rep, maybe_snap)) => {
                        this.banner_message = Some(format!(
                            "Mesh sync complete: {}/{} peers online (pulled {}, pushed {})",
                            rep.peers_online,
                            rep.peers_checked,
                            rep.events_pulled,
                            rep.events_pushed
                        ));
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Mesh sync failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn remove_server(&mut self, server_id: String, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let runtime = Arc::clone(&self.runtime);
        let sid_bg = server_id.clone();
        self.banner_message = Some(format!(
            "Removing server {server_id} (stopping remote processes & cleaning workspaces)…"
        ));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { runtime.block_on(client.remove_server(sid_bg)) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(msg) => {
                        if this
                            .selected_session_id
                            .as_deref()
                            .and_then(|sid| this.snapshot.sessions.iter().find(|s| s.id == sid))
                            .is_some_and(|s| s.server_id == server_id)
                        {
                            this.selected_session_id = None;
                        }
                        this.banner_message = Some(msg);
                        this.refresh_async(cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Remove server failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn generate_mesh_join_token(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(async move { client.create_join_token().await }) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok((token, mesh_addr)) => {
                        this.mesh_generated_token = Some((token, mesh_addr));
                        this.banner_message =
                            Some("Generated one-time mTLS Mesh pairing token.".to_string());
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Join token generation failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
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
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let msg = client
                            .join_peer(peer_addr, token)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<_, String>((msg, snap))
                    })
                })
                .await;
            let _ = weak.update_in(cx, |this, window, cx| {
                match res {
                    Ok((msg, maybe_snap)) => {
                        this.mesh_peer_addr_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.mesh_peer_token_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.banner_message = Some(msg);
                        this.active_modal = None;
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                    }
                    Err(e) => this.banner_message = Some(format!("Mesh join failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_activity_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        // Core navigation order is always fixed; optional Labs views append in a
        // fixed canonical order below so toggling them never shifts core icons.
        let mut items = vec![
            (
                "nav-sessions",
                ActiveView::Sessions,
                IconName::SquareTerminal,
                t(loc, TextKey::NavSessions),
            ),
            (
                "nav-teams",
                ActiveView::TeamChat,
                IconName::LayoutDashboard,
                t(loc, TextKey::NavTeams),
            ),
        ];
        if self.labs_prs_enabled {
            items.push((
                "nav-prs",
                ActiveView::PullRequests,
                IconName::Github,
                t(loc, TextKey::NavPullRequests),
            ));
        }
        items.push((
            "nav-servers",
            ActiveView::Servers,
            IconName::Network,
            t(loc, TextKey::NavServers),
        ));
        if self.labs_bots_enabled {
            items.push((
                "nav-bots",
                ActiveView::Bots,
                IconName::Bot,
                t(loc, TextKey::NavBots),
            ));
        }
        if self.labs_sync_enabled {
            items.push((
                "nav-sync",
                ActiveView::Sync,
                IconName::RefreshCw,
                t(loc, TextKey::NavSync),
            ));
        }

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

        for (id, view, icon, label) in items {
            let active = self.active_view == view;
            let btn = Button::new(id)
                .ghost()
                .w_8()
                .h_8()
                .flex_shrink_0()
                .icon(Icon::new(icon).small())
                .tooltip(label)
                .selected(active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.active_view = view;
                    if view == ActiveView::TeamChat {
                        this.ensure_active_team_selected(cx);
                    } else if view == ActiveView::Servers
                        && this.server_sub_tab == ServerSubTab::Environment
                    {
                        this.reprobe_dynamic_credentials(cx);
                    }
                    cx.notify();
                }));
            bar = bar.child(btn);
        }

        // Pin Self-Improve & Debug and Settings at the bottom of the Activity Bar.
        let debug_active = self.active_view == ActiveView::SelfImproveDebug;
        let settings_active = self.active_view == ActiveView::Settings;
        bar = bar
            .child(div().flex_1())
            .child(
                Button::new("nav-self-improve-debug")
                    .ghost()
                    .w_8()
                    .h_8()
                    .flex_shrink_0()
                    .icon(Icon::new(gpui_kit::assets::IconName::Cpu).small())
                    .tooltip(t(loc, TextKey::NavSelfImproveDebug))
                    .selected(debug_active)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.active_view = ActiveView::SelfImproveDebug;
                        if this.self_improve_tab == SelfImproveSubTab::SelfImprove {
                            this.maybe_auto_launch_self_evolve(window, cx);
                        } else {
                            this.refresh_async(cx);
                            this.refresh_agent_diagnostics(cx);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("nav-settings")
                    .ghost()
                    .w_8()
                    .h_8()
                    .flex_shrink_0()
                    .icon(Icon::new(IconName::Settings).small())
                    .tooltip(t(loc, TextKey::NavSettings))
                    .selected(settings_active)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_view = ActiveView::Settings;
                        cx.notify();
                    })),
            );

        bar
    }

    fn render_connect_toast(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notice = self.connect_notice.as_ref()?;
        let loc = self.locale;

        let card = match notice {
            ServerConnectNotice::Connecting { server_id } => h_flex()
                .items_center()
                .gap_2p5()
                .px_3()
                .py_2p5()
                .w(px(320.0))
                .bg(cx.theme().popover)
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius_lg)
                .shadow_md()
                .child(Spinner::new().small().color(cx.theme().primary))
                .child(
                    v_flex().flex_1().min_w_0().child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().foreground)
                            .truncate()
                            .child(format!(
                                "{} {server_id}",
                                t(loc, TextKey::ConnectingToServer)
                            )),
                    ),
                )
                .into_any_element(),
            ServerConnectNotice::Connected { server_id } => h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_3()
                .py_2p5()
                .w(px(320.0))
                .bg(cx.theme().popover)
                .border_1()
                .border_color(cx.theme().green)
                .rounded(cx.theme().radius_lg)
                .shadow_md()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::CircleCheck)
                                .small()
                                .text_color(cx.theme().green),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(cx.theme().foreground)
                                .truncate()
                                .child(format!(
                                    "{} {server_id}",
                                    t(loc, TextKey::ConnectedToServer)
                                )),
                        ),
                )
                .child(
                    Button::new("toast-connect-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.connect_notice = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
            ServerConnectNotice::Failed { server_id, detail } => {
                let sid_retry = server_id.clone();
                let sid_manual = server_id.clone();
                v_flex()
                    .gap_2()
                    .px_3()
                    .py_2p5()
                    .w(px(360.0))
                    .bg(cx.theme().popover)
                    .border_1()
                    .border_color(cx.theme().red)
                    .rounded(cx.theme().radius_lg)
                    .shadow_md()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::TriangleAlert)
                                            .small()
                                            .text_color(cx.theme().red),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(cx.theme().foreground)
                                            .truncate()
                                            .child(format!(
                                                "{}: {server_id}",
                                                t(loc, TextKey::ConnectFailed)
                                            )),
                                    ),
                            )
                            .child(
                                Button::new("toast-connect-err-dismiss")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.connect_notice = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(detail.clone()),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_1p5()
                            .child(
                                Button::new("toast-connect-retry")
                                    .outline()
                                    .xsmall()
                                    .label(t(loc, TextKey::RetryAction))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.connect_server(sid_retry.clone(), cx);
                                    })),
                            )
                            .child(
                                Button::new("toast-connect-manual")
                                    .primary()
                                    .xsmall()
                                    .label(t(loc, TextKey::ManualSetupAction))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.connect_notice = None;
                                        this.open_setup_server_modal(sid_manual.clone(), cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            ServerConnectNotice::Switched { server_id, detail } => h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_3()
                .py_2p5()
                .w(px(340.0))
                .bg(cx.theme().popover)
                .border_1()
                .border_color(cx.theme().green)
                .rounded(cx.theme().radius_lg)
                .shadow_md()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::CircleCheck)
                                .small()
                                .text_color(cx.theme().green),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(cx.theme().foreground)
                                        .truncate()
                                        .child(format!(
                                            "{} {server_id}",
                                            t(loc, TextKey::SwitchedToServer)
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .truncate()
                                        .child(detail.clone()),
                                ),
                        ),
                )
                .child(
                    Button::new("toast-switch-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.connect_notice = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
            ServerConnectNotice::SwitchFailed {
                server_id,
                mode,
                detail,
            } => {
                let sid_retry = server_id.clone();
                let retry_mode = *mode;
                v_flex()
                    .gap_2()
                    .px_3()
                    .py_2p5()
                    .w(px(360.0))
                    .bg(cx.theme().popover)
                    .border_1()
                    .border_color(cx.theme().red)
                    .rounded(cx.theme().radius_lg)
                    .shadow_md()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::TriangleAlert)
                                            .small()
                                            .text_color(cx.theme().red),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(cx.theme().foreground)
                                            .truncate()
                                            .child(format!(
                                                "{}: {server_id}",
                                                t(loc, TextKey::SwitchServerFailed)
                                            )),
                                    ),
                            )
                            .child(
                                Button::new("toast-switch-err-dismiss")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.connect_notice = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(detail.clone()),
                    )
                    .child(
                        h_flex().justify_end().gap_1p5().child(
                            Button::new("toast-switch-retry")
                                .primary()
                                .xsmall()
                                .label(t(loc, TextKey::RetryAction))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.connect_notice = None;
                                    this.switch_to_server(sid_retry.clone(), retry_mode, cx);
                                })),
                        ),
                    )
                    .into_any_element()
            }
        };

        Some(
            div()
                .absolute()
                .right_4()
                .bottom_10()
                .child(card)
                .into_any_element(),
        )
    }

    pub(crate) fn sync_status_notice_timer(&mut self, cx: &mut Context<Self>) {
        // Record any newly set `banner_message` into persistent `notification_history` so it
        // remains in the notification popover until the user explicitly deletes it.
        if self.banner_message != self.last_recorded_banner {
            self.last_recorded_banner = self.banner_message.clone();
            if let Some(msg) = self.banner_message.clone()
                && !msg.trim().is_empty()
                && self
                    .notification_history
                    .first()
                    .map(|(_, prev)| prev != &msg)
                    .unwrap_or(true)
            {
                let id = self.next_notification_id;
                self.next_notification_id = self.next_notification_id.wrapping_add(1);
                self.notification_history.insert(0, (id, msg));
                if self.notification_history.len() > 50 {
                    self.notification_history.truncate(50);
                }
            }
        }

        let current_notice = self
            .snapshot
            .last_error
            .clone()
            .or_else(|| self.banner_message.clone());

        if current_notice != self.status_notice_last {
            self.status_notice_last = current_notice.clone();
            self.status_notice_shown_at =
                current_notice.as_ref().map(|_| std::time::Instant::now());
            return;
        }

        if let Some(shown_at) = self.status_notice_shown_at
            && shown_at.elapsed() >= Duration::from_secs(30)
        {
            self.status_notice_shown_at = None;
            cx.notify();
        }
    }

    pub(crate) fn status_bar_visible_notice(&self) -> Option<(&str, bool)> {
        let is_error = self.snapshot.last_error.is_some();
        let notice = self
            .snapshot
            .last_error
            .as_deref()
            .or(self.banner_message.as_deref())?;
        // Show immediately if it's a brand-new message not yet stamped by the 350ms tick,
        // otherwise keep visible for 30 seconds before auto-hiding from the bottom-right bar.
        let is_new = self.status_notice_last.as_deref() != Some(notice);
        let within_window = self
            .status_notice_shown_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(30));
        if is_new || within_window {
            Some((notice, is_error))
        } else {
            None
        }
    }

    pub(crate) fn active_session_addr_label(&self) -> Option<String> {
        self.active_session().map(|s| {
            let is_split = self
                .snapshot
                .sessions
                .iter()
                .filter(|other| {
                    other.workspace_key() == s.workspace_key() && other.tab_num == s.tab_num
                })
                .count()
                > 1;
            let raw_addr = s.display_addr(is_split).to_string();
            if self.is_local_server_id(&s.server_id)
                && let Some(rest) = raw_addr.strip_prefix(&format!("{}/", s.server_id))
            {
                format!("local/{rest}")
            } else {
                raw_addr
            }
        })
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let left_is_addr =
            self.snapshot.status.is_some() && self.active_view == ActiveView::Sessions;
        let left = if self.snapshot.status.is_none() {
            "Connecting".to_string()
        } else if left_is_addr {
            self.active_session_addr_label().unwrap_or_default()
        } else {
            String::new()
        };
        let visible_notice = self.status_bar_visible_notice();
        let has_error = self.snapshot.last_error.is_some();

        let loc = self.locale;
        let pending_approvals = self
            .snapshot
            .approvals
            .iter()
            .filter(|a| a.status == tmate_domain::ApprovalStatus::Pending)
            .count();
        let unrecorded_banner = usize::from(
            self.banner_message.is_some() && self.banner_message != self.last_recorded_banner,
        );
        let notif_count = pending_approvals
            + usize::from(has_error)
            + self.notification_history.len()
            + unrecorded_banner;

        let mut right = h_flex().items_center().gap_2();
        if let Some((msg, is_error)) = visible_notice {
            right = right.child(
                div()
                    .id("status-bar-notice")
                    .text_xs()
                    .truncate()
                    .text_color(if is_error {
                        cx.theme().red
                    } else {
                        cx.theme().muted_foreground
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.notifications_open = true;
                            cx.notify();
                        }),
                    )
                    .child(msg.to_string()),
            );
        }
        let bell_color = if has_error {
            cx.theme().red
        } else if pending_approvals > 0 || !self.notification_history.is_empty() {
            cx.theme().primary
        } else {
            cx.theme().muted_foreground
        };
        let mut bell_content = h_flex()
            .items_center()
            .gap_1()
            .child(Icon::new(IconName::Bell).xsmall().text_color(bell_color));
        if notif_count > 0 {
            bell_content = bell_content.child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(bell_color)
                    .child(format!("{notif_count}")),
            );
        }

        right = right
            .child(
                Button::new("btn-notifications")
                    .ghost()
                    .xsmall()
                    .selected(self.notifications_open)
                    .tooltip(t(loc, TextKey::NavNeedsYou))
                    .child(bell_content)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notifications_open = !this.notifications_open;
                        cx.notify();
                    })),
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
            );

        let mut left_el = div()
            .text_xs()
            .truncate()
            .text_color(cx.theme().muted_foreground)
            .child(left);
        if left_is_addr {
            left_el = left_el.font_family(cx.theme().mono_font_family.clone());
        }

        h_flex()
            .h_7()
            .flex_shrink_0()
            .pl_3()
            .pr_1()
            .items_center()
            .justify_between()
            .gap_3()
            .bg(cx.theme().sidebar)
            .border_t_1()
            .border_color(cx.theme().border)
            .child(left_el)
            .child(right)
    }
}

impl Render for TmateApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let main_body = match self.active_view {
            ActiveView::Sessions => self.render_sessions_view(cx).into_any_element(),
            ActiveView::TeamChat => self.render_team_chat_view(cx).into_any_element(),
            ActiveView::PullRequests if self.labs_prs_enabled => {
                self.render_prs_view(cx).into_any_element()
            }
            ActiveView::Bots if self.labs_bots_enabled => {
                self.render_bots_view(cx).into_any_element()
            }
            ActiveView::Servers => self.render_servers_view(window, cx).into_any_element(),
            ActiveView::Sync if self.labs_sync_enabled => {
                self.render_sync_view(cx).into_any_element()
            }
            ActiveView::PullRequests | ActiveView::Bots | ActiveView::Sync => {
                self.render_sessions_view(cx).into_any_element()
            }
            ActiveView::Settings => self.render_settings_view(cx).into_any_element(),
            ActiveView::SelfImproveDebug => {
                self.render_self_improve_debug_view(cx).into_any_element()
            }
        };

        let modal = self.render_active_modal(cx);
        let connect_toast = self.render_connect_toast(cx);
        let session_ctx_menu = self.render_session_context_menu(cx);
        let team_ctx_menu = self.render_team_context_menu(cx);
        let server_ctx_menu = self.render_server_context_menu(cx);
        let notifications_popover = self.render_notifications_popover(cx);

        div()
            .relative()
            .size_full()
            .child(
                v_flex()
                    .size_full()
                    .overflow_hidden()
                    .bg(cx.theme().background)
                    .text_color(cx.theme().foreground)
                    .child(self.render_title_bar(window, cx))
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
            .children(connect_toast)
            .children(notifications_popover)
            .children(session_ctx_menu)
            .children(team_ctx_menu)
            .children(server_ctx_menu)
            .children(modal)
    }
}

/// Fast Stage-1 startup snapshot: fetches only the 4 core RPCs needed to render a fully
/// populated Sidebar, Servers list, Workspaces, and Sessions on the very first frame.
async fn fetch_core_snapshot(
    client: Arc<TmateClient>,
) -> Result<WorkbenchSnapshot, tmate_client::ClientError> {
    let status = client.status().await?;
    let servers = client.list_servers().await.unwrap_or_default();
    let workspaces = client.list_workspaces().await.unwrap_or_default();
    let sessions = client.list_sessions().await.unwrap_or_default();
    Ok(WorkbenchSnapshot {
        status: Some(status),
        servers,
        workspaces,
        sessions,
        ..Default::default()
    })
}

async fn fetch_snapshot(
    client: Arc<TmateClient>,
) -> Result<WorkbenchSnapshot, tmate_client::ClientError> {
    let status = client.status().await?;
    let servers = client.list_servers().await.unwrap_or_default();
    let workspaces = client.list_workspaces().await.unwrap_or_default();
    let sessions = client.list_sessions().await.unwrap_or_default();
    let teams = client.list_teams().await.unwrap_or_default();
    let prs = client.list_prs().await.unwrap_or_default();
    let credentials = client.list_credentials().await.ok();
    let dotenv_config = client.get_dotenv_config().await.unwrap_or_default();
    let (bot_rules, bot_runs) = client.list_bots().await.unwrap_or_default();
    let approvals = client.list_approvals().await.unwrap_or_default();
    let audit_log = client.list_audit_log(60).await.unwrap_or_default();
    let memory_config = client.get_memory_config().await.ok();
    let recent_memories = client
        .recall_memory(None, String::new(), Some(12))
        .await
        .unwrap_or_default();
    let incompatible = client
        .list_incompatible_entities()
        .await
        .unwrap_or_default();
    Ok(WorkbenchSnapshot {
        status: Some(status),
        servers,
        workspaces,
        sessions,
        teams,
        prs,
        credentials,
        dotenv_config,
        bot_rules,
        bot_runs,
        approvals,
        audit_log,
        memory_config,
        recent_memories,
        incompatible,
        last_error: None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedSshTarget {
    pub id: String,
    pub hostname: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
}

/// Parses a direct SSH command or target string into a `ParsedSshTarget`.
/// Supports forms like:
/// - `ssh -p 2222 -i ~/.ssh/id_ed25519 user@10.0.0.24`
/// - `ssh -l alice gpu-lab.internal`
/// - `user@host:2222`
/// - `gpu-01`
pub(crate) fn parse_ssh_command(raw: &str) -> Option<ParsedSshTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut idx = 0;
    if tokens
        .first()
        .is_some_and(|t| t.eq_ignore_ascii_case("ssh"))
    {
        idx = 1;
    }

    let mut user: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut identity_file: Option<String> = None;
    let mut destination: Option<String> = None;

    // Flags in OpenSSH that consume a separate argument token.
    const VALUE_FLAGS: &[char] = &[
        'B', 'b', 'c', 'D', 'E', 'e', 'F', 'I', 'i', 'J', 'L', 'l', 'm', 'O', 'o', 'p', 'Q', 'R',
        'S', 'W', 'w',
    ];

    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok == "--" {
            idx += 1;
            if idx < tokens.len() && destination.is_none() {
                destination = Some(tokens[idx].to_string());
            }
            break;
        }
        if tok.starts_with('-') && tok.len() >= 2 {
            let flag = tok.chars().nth(1).unwrap();
            let attached = if tok.len() > 2 { Some(&tok[2..]) } else { None };
            match flag {
                'p' => {
                    let val = attached.or_else(|| {
                        idx += 1;
                        tokens.get(idx).copied()
                    });
                    if let Some(p) = val.and_then(|v| v.parse::<u16>().ok()) {
                        port = Some(p);
                    }
                }
                'i' => {
                    let val = attached.or_else(|| {
                        idx += 1;
                        tokens.get(idx).copied()
                    });
                    if let Some(v) = val.filter(|s| !s.is_empty()) {
                        identity_file = Some(v.to_string());
                    }
                }
                'l' => {
                    let val = attached.or_else(|| {
                        idx += 1;
                        tokens.get(idx).copied()
                    });
                    if let Some(v) = val.filter(|s| !s.is_empty()) {
                        user = Some(v.to_string());
                    }
                }
                c if VALUE_FLAGS.contains(&c) && attached.is_none() => {
                    idx += 1;
                }
                _ => {}
            }
            idx += 1;
            continue;
        }

        if destination.is_none() {
            destination = Some(tok.to_string());
            break;
        }
        idx += 1;
    }

    let mut dest = destination?;
    if let Some(stripped) = dest.strip_prefix("ssh://") {
        dest = stripped.to_string();
    }
    if let Some((u, rest)) = dest.rsplit_once('@') {
        if !u.is_empty() {
            user = Some(u.to_string());
        }
        dest = rest.to_string();
    }
    if let Some((h, p_str)) = dest.rsplit_once(':')
        && !h.contains(':')
        && let Ok(p) = p_str.parse::<u16>()
    {
        port = Some(p);
        dest = h.to_string();
    }

    let hostname = dest.trim_matches(|c| c == '[' || c == ']').to_string();
    if hostname.is_empty() || hostname.eq_ignore_ascii_case("local") {
        return None;
    }

    let id: String = hostname
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();

    Some(ParsedSshTarget {
        id,
        hostname,
        user,
        port,
        identity_file,
    })
}

async fn wait_for_local_daemon_ready(client: &TmateClient, prev_pid: Option<u32>) {
    tokio::time::sleep(Duration::from_millis(600)).await;
    for _ in 0..25 {
        if let Ok(st) = client.status().await
            && prev_pid.is_none_or(|old| st.pid != old)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

fn spawn_detached_desktop_restart(bin_path: &str) -> bool {
    let orig_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        let old_pid = std::process::id();
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!(
                "i=0; while kill -0 {old_pid} 2>/dev/null && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; exec \"$0\" \"$@\""
            ))
            .arg(bin_path);
        for a in &orig_args {
            cmd.arg(a);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn().is_ok()
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let old_pid = std::process::id();
        let ps_bin = bin_path.replace('\'', "''");
        let ps_args = if orig_args.is_empty() {
            String::new()
        } else {
            let list = orig_args
                .iter()
                .map(|a| format!("'{}'", a.to_string_lossy().replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            format!(" -ArgumentList @({list})")
        };
        let script = format!(
            "Wait-Process -Id {old_pid} -ErrorAction SilentlyContinue; \
             Start-Sleep -Milliseconds 150; \
             Start-Process -FilePath '{ps_bin}'{ps_args}"
        );
        let mut cmd = std::process::Command::new("powershell");
        cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn().is_ok()
    }
}

fn clean_terminal_tab_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let looks_like_windows_path = trimmed.len() >= 3
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && matches!(trimmed.as_bytes()[2], b'\\' | b'/');
    let looks_like_unix_path = trimmed.starts_with('/') && trimmed.len() > 1;
    if looks_like_windows_path || looks_like_unix_path {
        let stripped = trimmed.trim_end_matches(['\\', '/']);
        if let Some(last) = stripped
            .rsplit(['\\', '/'])
            .next()
            .filter(|s| !s.is_empty())
        {
            let without_exe = last
                .strip_suffix(".exe")
                .or_else(|| last.strip_suffix(".EXE"))
                .unwrap_or(last);
            return without_exe.to_string();
        }
    }
    trimmed.to_string()
}

/// Computes `(local_needs_update, outdated_online_remote_ids)` matching the
/// per-node `Up to date` badges in `render_servers_updates_tab`.
pub(crate) fn compute_outdated_update_targets(
    desktop_ver: &str,
    local_daemon_ver: &str,
    servers: &[tmate_domain::ServerRecord],
) -> (bool, Vec<String>) {
    let local_needs_update = local_daemon_ver != desktop_ver;
    let remote_ids = servers
        .iter()
        .filter(|s| {
            s.id != "local"
                && !s.is_local_alias
                && s.status == tmate_domain::ServerStatus::Online
                && (s.mesh_addr.is_some()
                    || s.daemon_version.is_some()
                    || s.status != tmate_domain::ServerStatus::NotInitialized)
                && s.daemon_version.as_deref() != Some(local_daemon_ver)
        })
        .map(|s| s.id.clone())
        .collect();
    (local_needs_update, remote_ids)
}

/// Restrained Attention Flow indicator priority for a session tab / workspace row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttentionDotKind {
    NeedsApproval,
    UnreadCompleted,
    ActiveTool,
}

pub(crate) fn session_attention_dot_kind(sess: &SessionRecord) -> Option<AttentionDotKind> {
    if sess.status == SessionStatus::NeedsApproval {
        Some(AttentionDotKind::NeedsApproval)
    } else if sess.unread_completed {
        Some(AttentionDotKind::UnreadCompleted)
    } else if sess
        .active_tool
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty())
    {
        Some(AttentionDotKind::ActiveTool)
    } else {
        None
    }
}

/// Shorten a raw tool name (e.g. `teammate-tmate_list_panes` -> `list_panes`) for compact Sidebar rows.
pub(crate) fn format_short_tool_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("teammate-tmate_")
        .or_else(|| trimmed.strip_prefix("teammate-"))
        .or_else(|| trimmed.strip_prefix("github-mcp-server-"))
        .unwrap_or(trimmed);
    let mut out: String = stripped.chars().take(14).collect();
    if stripped.chars().count() > 14 {
        out.push('…');
    }
    out
}

/// Return the next session needing user attention, prioritizing `NeedsApproval` over `unread_completed`.
pub(crate) fn next_attention_session_id(
    sessions: &[SessionRecord],
    current_sid: Option<&str>,
) -> Option<String> {
    let mut candidates: Vec<&SessionRecord> = sessions
        .iter()
        .filter(|s| s.status == SessionStatus::NeedsApproval || s.unread_completed)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|s| {
        (
            if s.status == SessionStatus::NeedsApproval {
                0u8
            } else {
                1u8
            },
            s.server_id.as_str(),
            s.workspace_num,
            s.tab_num,
            s.pane_num,
        )
    });
    if let Some(cur) = current_sid
        && let Some(pos) = candidates.iter().position(|s| s.id == cur)
    {
        return Some(candidates[(pos + 1) % candidates.len()].id.clone());
    }
    Some(candidates[0].id.clone())
}

#[cfg(test)]
mod tests {
    use super::{
        AttentionDotKind, ParsedSshTarget, TmateApp, WorkbenchSnapshot, clean_terminal_tab_title,
        compute_outdated_update_targets, format_short_tool_label, next_attention_session_id,
        parse_ssh_command, session_attention_dot_kind,
    };
    use tmate_domain::{
        CiStatus, DynamicCredentialKind, DynamicCredentialState, PrRecord, PrState, ReviewDecision,
        RuntimeKind, ServerRecord, ServerSource, ServerStatus, SessionRecord, SessionStatus,
    };
    use tmate_i18n::{Locale, TextKey, t};
    use tmate_protocol::CredentialCatalogView;

    #[test]
    fn fuzzy_file_score_ranks_exact_prefix_substring_and_subsequence() {
        let exact = TmateApp::fuzzy_file_score("Cargo.toml", "Cargo.toml").unwrap();
        let prefix = TmateApp::fuzzy_file_score("cargo", "Cargo.toml").unwrap();
        let substr = TmateApp::fuzzy_file_score("chat", "team_chat.rs").unwrap();
        let subseq = TmateApp::fuzzy_file_score("tcr", "team_chat.rs").unwrap();
        assert!(exact < prefix);
        assert!(prefix < substr);
        assert!(substr < subseq);
        assert_eq!(TmateApp::fuzzy_file_score("xyz", "team_chat.rs"), None);
        assert_eq!(TmateApp::fuzzy_file_score("", "anything.rs"), Some(0));
    }

    #[test]
    fn clean_terminal_tab_title_strips_full_paths_and_exe_suffix() {
        assert_eq!(
            clean_terminal_tab_title(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            "pwsh"
        );
        assert_eq!(
            clean_terminal_tab_title(r"C:\Users\majian\code\teammate\"),
            "teammate"
        );
        assert_eq!(clean_terminal_tab_title("/usr/bin/zsh"), "zsh");
        assert_eq!(
            clean_terminal_tab_title("copilot-cli · repo"),
            "copilot-cli · repo"
        );
    }

    #[test]
    fn compute_outdated_update_targets_skips_up_to_date_local_and_remotes() {
        let servers = vec![
            ServerRecord {
                id: "local".into(),
                status: ServerStatus::Online,
                daemon_version: Some("0.2.5+aaa".into()),
                ..Default::default()
            },
            ServerRecord {
                id: "bmg-dev".into(),
                status: ServerStatus::Online,
                daemon_version: Some("0.2.5+old".into()),
                ..Default::default()
            },
            ServerRecord {
                id: "dvt02".into(),
                status: ServerStatus::Online,
                daemon_version: Some("0.2.5+aaa".into()),
                ..Default::default()
            },
            ServerRecord {
                id: "offline-box".into(),
                status: ServerStatus::Offline,
                daemon_version: Some("0.2.5+old".into()),
                ..Default::default()
            },
        ];

        // Local is already up to date -> only outdated online remote `bmg-dev` is targeted.
        let (local_outdated, remotes) =
            compute_outdated_update_targets("0.2.5+aaa", "0.2.5+aaa", &servers);
        assert!(!local_outdated);
        assert_eq!(remotes, vec!["bmg-dev".to_string()]);

        // All online nodes up to date -> nothing to update.
        let (local_outdated, remotes) =
            compute_outdated_update_targets("0.2.5+aaa", "0.2.5+aaa", &servers[2..]);
        assert!(!local_outdated);
        assert!(remotes.is_empty());

        // Local daemon lags behind desktop -> local is targeted alongside outdated remotes.
        let (local_outdated, remotes) =
            compute_outdated_update_targets("0.2.5+new", "0.2.5+aaa", &servers);
        assert!(local_outdated);
        assert_eq!(remotes, vec!["bmg-dev".to_string()]);
    }

    #[test]
    fn session_attention_dot_prioritizes_approval_then_unread_then_active_tool() {
        let mut sess = SessionRecord::default();
        assert_eq!(session_attention_dot_kind(&sess), None);

        sess.active_tool = Some("Bash".to_string());
        assert_eq!(
            session_attention_dot_kind(&sess),
            Some(AttentionDotKind::ActiveTool)
        );

        sess.unread_completed = true;
        assert_eq!(
            session_attention_dot_kind(&sess),
            Some(AttentionDotKind::UnreadCompleted)
        );

        sess.status = SessionStatus::NeedsApproval;
        assert_eq!(
            session_attention_dot_kind(&sess),
            Some(AttentionDotKind::NeedsApproval)
        );

        assert_eq!(
            format_short_tool_label("teammate-tmate_list_panes"),
            "list_panes"
        );
        assert_eq!(format_short_tool_label("Bash"), "Bash");

        let s_unread = SessionRecord {
            id: "s-unread".into(),
            unread_completed: true,
            ..Default::default()
        };
        let s_approval = SessionRecord {
            id: "s-approval".into(),
            status: SessionStatus::NeedsApproval,
            ..Default::default()
        };
        let list = vec![s_unread, s_approval];
        assert_eq!(
            next_attention_session_id(&list, None).as_deref(),
            Some("s-approval")
        );
        assert_eq!(
            next_attention_session_id(&list, Some("s-approval")).as_deref(),
            Some("s-unread")
        );
    }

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
            teams: Vec::new(),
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
            dotenv_config: Default::default(),
            credentials: Some(CredentialCatalogView {
                dynamic: vec![DynamicCredentialState {
                    id: "dyn-ssh-agent".into(),
                    kind: DynamicCredentialKind::SshAgent,
                    display_name: "Local SSH Agent".into(),
                    enabled: true,
                    detected_locally: true,
                    provider_clients: vec!["local".into()],
                }],
            }),
            bot_rules: Vec::new(),
            bot_runs: Vec::new(),
            approvals: Vec::new(),
            audit_log: Vec::new(),
            memory_config: None,
            recent_memories: Vec::new(),
            incompatible: Default::default(),
            last_error: None,
        };

        assert_eq!(snap.servers.len(), 2);
        assert_eq!(snap.prs[0].repo, "majian4work/teammate");
        assert_eq!(snap.credentials.as_ref().unwrap().dynamic.len(), 1);
        assert_eq!(t(Locale::En, TextKey::NavSessions), "Workspaces");
        assert_eq!(t(Locale::ZhCn, TextKey::NavSessions), "工作区");
    }

    #[test]
    fn fuzzy_match_score_ranks_prefix_substring_and_subsequence() {
        let prefix = super::fuzzy_match_score("dvt", "dvt02 10.23.218.107 majian").unwrap();
        let substr = super::fuzzy_match_score("107", "dvt02 10.23.218.107 majian").unwrap();
        let subseq = super::fuzzy_match_score("d2", "dvt02 10.23.218.107 majian").unwrap();
        assert!(prefix > substr);
        assert!(substr > subseq);
        assert!(super::fuzzy_match_score("bmg 107", "bmg-dev 10.23.218.107").is_some());
        assert!(super::fuzzy_match_score("zzz", "dvt02 10.23.218.107").is_none());
    }

    #[test]
    fn parse_ssh_command_extracts_user_host_port_and_identity() {
        assert_eq!(
            parse_ssh_command("ssh -p 2222 -i ~/.ssh/id_ed25519 mlops@10.0.0.24"),
            Some(ParsedSshTarget {
                id: "10.0.0.24".into(),
                hostname: "10.0.0.24".into(),
                user: Some("mlops".into()),
                port: Some(2222),
                identity_file: Some("~/.ssh/id_ed25519".into()),
            })
        );
        assert_eq!(
            parse_ssh_command("ssh -A -J bastion -p2200 -l alice gpu-lab.lan"),
            Some(ParsedSshTarget {
                id: "gpu-lab.lan".into(),
                hostname: "gpu-lab.lan".into(),
                user: Some("alice".into()),
                port: Some(2200),
                identity_file: None,
            })
        );
        assert_eq!(
            parse_ssh_command("root@devbox:2222"),
            Some(ParsedSshTarget {
                id: "devbox".into(),
                hostname: "devbox".into(),
                user: Some("root".into()),
                port: Some(2222),
                identity_file: None,
            })
        );
        assert_eq!(parse_ssh_command("   "), None);
        assert_eq!(parse_ssh_command("ssh"), None);
    }

    #[test]
    fn map_tab_cwd_for_target_maps_workspace_subpaths_and_preserves_external_paths() {
        use crate::{agent_launch_command, detect_agent_from_title, map_tab_cwd_for_target};
        assert_eq!(
            map_tab_cwd_for_target(
                "/home/alice/teammate",
                "/home/alice/teammate",
                "/srv/handoff/teammate"
            ),
            "/srv/handoff/teammate"
        );
        assert_eq!(
            map_tab_cwd_for_target(
                "/home/alice/teammate/crates/ui",
                "/home/alice/teammate/",
                "/srv/handoff/teammate/"
            ),
            "/srv/handoff/teammate/crates/ui"
        );
        assert_eq!(
            map_tab_cwd_for_target(
                "/data/models/llama",
                "/home/alice/teammate",
                "/srv/handoff/teammate"
            ),
            "/data/models/llama"
        );
        assert_eq!(agent_launch_command("Copilot"), Some("copilot"));
        assert_eq!(agent_launch_command("OpenCode"), Some("opencode"));
        assert_eq!(agent_launch_command("Unknown"), None);
        assert_eq!(detect_agent_from_title("GitHub Copilot"), Some("Copilot"));
        assert_eq!(detect_agent_from_title("OpenCode · repo"), Some("OpenCode"));
        assert_eq!(detect_agent_from_title("majian@desk:~"), None);

        use crate::to_home_relative_path;
        assert_eq!(
            to_home_relative_path("/home/majian/teammate", Some("/home/majian")),
            Some("~/teammate".into())
        );
        assert_eq!(
            to_home_relative_path("/home/majian", Some("/home/majian/")),
            Some("~".into())
        );
        assert_eq!(
            to_home_relative_path("/opt/shared/data", Some("/home/majian")),
            None
        );
        assert_eq!(
            to_home_relative_path("~/work/sub", None),
            Some("~/work/sub".into())
        );
    }

    #[test]
    fn switch_server_team_lookup_creates_then_appends_and_respects_kind() {
        use tmate_domain::{Team, TeamKind, TeamMember};

        let shell_team = Team {
            id: "team-shell".into(),
            name: "shell-ops".into(),
            description: String::new(),
            kind: Some(TeamKind::Shell),
            members: vec![TeamMember {
                id: "tm-shell-1".into(),
                workspace_id: "ws-local".into(),
                server_id: "local".into(),
                session_id: Some("sess-shell-1".into()),
                alias: "local/app".into(),
                role_label: String::new(),
                ..Default::default()
            }],
            handoff_generation: 0,
            active_group_id: None,
            require_chain_approval: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let agent_team = Team {
            id: "team-agent".into(),
            name: "teammate".into(),
            description: String::new(),
            kind: Some(TeamKind::Agent),
            members: vec![
                TeamMember {
                    id: "tm-agent-1".into(),
                    workspace_id: "ws-local".into(),
                    server_id: "local".into(),
                    session_id: Some("sess-agent-1".into()),
                    alias: "local/teammate".into(),
                    role_label: String::new(),
                    ..Default::default()
                },
                TeamMember {
                    id: "tm-agent-2".into(),
                    workspace_id: "ws-bmg".into(),
                    server_id: "bmg-dev".into(),
                    session_id: Some("sess-agent-2".into()),
                    alias: "bmg-dev/teammate".into(),
                    role_label: String::new(),
                    ..Default::default()
                },
            ],
            handoff_generation: 0,
            active_group_id: None,
            require_chain_approval: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        };

        // First switch from an ungrouped pane returns None -> creates a new 2-member Team.
        assert!(
            crate::TmateApp::find_switch_target_team(
                &[],
                "sess-agent-1",
                "ws-local",
                TeamKind::Agent,
            )
            .is_none()
        );

        // Subsequent switch from either member of agent_team finds agent_team (not shell_team)
        // so the 3rd server's pane is appended to it.
        let teams = vec![shell_team, agent_team];
        let found = crate::TmateApp::find_switch_target_team(
            &teams,
            "sess-agent-2",
            "ws-bmg",
            TeamKind::Agent,
        );
        assert_eq!(found.map(|t| t.id.as_str()), Some("team-agent"));

        // Opposite kind never collides even on the same workspace.
        let found_shell = crate::TmateApp::find_switch_target_team(
            &teams,
            "sess-shell-1",
            "ws-local",
            TeamKind::Shell,
        );
        assert_eq!(found_shell.map(|t| t.id.as_str()), Some("team-shell"));
    }

    #[test]
    fn format_version_for_display_converts_utc_timestamp_to_local_and_preserves_legacy() {
        use crate::views::format_version_for_display;
        let expected_local =
            chrono::NaiveDateTime::parse_from_str("2026-12-24 07:24", "%Y-%m-%d %H:%M")
                .unwrap()
                .and_utc()
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string();

        assert_eq!(
            format_version_for_display("0.1.1+d4d8f42 (2026-12-24 07:24Z)"),
            format!("0.1.1+d4d8f42 ({expected_local})")
        );
        assert_eq!(
            format_version_for_display("0.1.1+d4d8f42 (release, 2026-12-24 07:24Z)"),
            format!("0.1.1+d4d8f42 (release, {expected_local})")
        );
        assert_eq!(
            format_version_for_display("0.1.1+57cb0ee-dirty"),
            "0.1.1+57cb0ee-dirty"
        );
    }

    #[test]
    fn ui_thread_never_calls_blocking_runtime_block_on_or_refresh_sync() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for rel in [
            "src/lib.rs",
            "src/views.rs",
            "src/modals.rs",
            "src/team_chat.rs",
        ] {
            let path = manifest_dir.join(rel);
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            // Only inspect production code (before `#[cfg(test)]`).
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                assert!(
                    !trimmed.contains("self.runtime.block_on("),
                    "{rel}:{} calls `self.runtime.block_on(` on the UI thread; use `cx.spawn` + `cx.background_executor()` instead.",
                    idx + 1
                );
                assert!(
                    !trimmed.contains("refresh_sync("),
                    "{rel}:{} calls synchronous `refresh_sync(`; use `refresh_async(cx)` instead.",
                    idx + 1
                );
            }
        }
    }
}
