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
    PaneRecord, PaneStatus, PrRecord, RuntimeKind, ServerRecord, WorkspaceRecord, new_id,
};
use tmate_i18n::{Locale, TextKey, t};
use tmate_protocol::{
    BootstrapPlanSummary, CredentialCatalogView, DaemonStatus, MemoryConfigView,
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
    Memory,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfImproveSubTab {
    SelfImprove,
    Debug,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSubTab {
    General,
    Labs,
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
    RenamePane {
        group_id: String,
    },
    RenameServer {
        server_id: String,
    },
    ServerEnv {
        server_id: String,
        display_name: String,
    },
    IncompatibleEntities,
    LinkPr,
    AddBotRule,
    QuickSwitcher {
        commands: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuickSwitcherKind {
    Pane,
    Action,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QuickSwitcherAction {
    SelectSession(String),
    NewTerminalTab,
    CloseActiveTab,
    SearchTerminal,
    ZoomInTerminal,
    ZoomOutTerminal,
    ZoomResetTerminal,
    NextTerminalTab,
    PrevTerminalTab,
    OpenNewSessionModal,
    RenameActiveWorkspace,
    ToggleRightInspector,
    OpenInspectorFiles,
    OpenInspectorChanges,
    OpenTeamChat,
    OpenServersNodes,
    OpenServersEnvironment,
    OpenAddMachineModal,
    OpenPairMeshModal,
    CheckUpdates,
    OpenMemory,
    OpenSettings,
    SwitchLanguage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuickSwitcherItem {
    pub(crate) id: String,
    pub(crate) kind: QuickSwitcherKind,
    pub(crate) group_label: String,
    pub(crate) is_active: bool,
    pub(crate) is_agent: bool,
    pub(crate) title: String,
    pub(crate) meta: String,
    pub(crate) right_label: String,
    pub(crate) search_text: String,
    pub(crate) action: QuickSwitcherAction,
}

fn shorten_quick_switcher_path(raw: &str, is_local: bool) -> String {
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed == "~" {
        return "~".to_string();
    }
    let normalized = trimmed.replace('\\', "/");
    if is_local
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        let home_norm = home
            .to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .replace('\\', "/");
        if normalized.eq_ignore_ascii_case(&home_norm) {
            return "~".to_string();
        }
        if normalized.len() > home_norm.len()
            && normalized[..home_norm.len()].eq_ignore_ascii_case(&home_norm)
            && normalized.as_bytes()[home_norm.len()] == b'/'
        {
            return format!("~{}", &normalized[home_norm.len()..]);
        }
    }
    // Also collapse remote Unix home directories like `/home/alice/...` -> `~/...`.
    if let Some(rest) = normalized.strip_prefix("/home/") {
        if let Some(slash) = rest.find('/') {
            return format!("~{}", &rest[slash..]);
        }
        return "~".to_string();
    }
    normalized
}

pub(crate) fn rank_quick_switcher_items(
    query: &str,
    items: Vec<QuickSwitcherItem>,
) -> Vec<QuickSwitcherItem> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return items;
    }
    let mut scored: Vec<(i32, usize, QuickSwitcherItem)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let best = fuzzy_match_score(trimmed, &item.title)
                .map(|s| s + 20)
                .into_iter()
                .chain(fuzzy_match_score(trimmed, &item.search_text))
                .max()?;
            Some((best, idx, item))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, item)| item).collect()
}

#[derive(Debug, Clone)]
pub(crate) struct PaneContextMenu {
    pub(crate) group_id: String,
    pub(crate) position: Point<Pixels>,
}

#[derive(Debug, Clone)]
pub(crate) struct TeamContextMenu {
    pub(crate) team_id: String,
    pub(crate) position: Point<Pixels>,
    pub(crate) confirming_delete: bool,
}

pub(crate) const QUICK_SWITCHER_ROW_HEIGHT: f32 = 36.0;
pub(crate) const QUICK_SWITCHER_GROUP_HEADER_HEIGHT: f32 = 24.0;
pub(crate) const QUICK_SWITCHER_VISIBLE_ROWS: usize = 9;
pub(crate) const QUICK_SWITCHER_VIEWPORT_HEIGHT: f32 =
    QUICK_SWITCHER_ROW_HEIGHT * QUICK_SWITCHER_VISIBLE_ROWS as f32;

/// Returns `(top_y, bottom_y)` in pixels for `target_idx` in the rendered Quick Switcher list,
/// accounting for group headers when shown (`!commands_mode && !has_query`).
pub(crate) fn quick_switcher_item_bounds(
    items: &[QuickSwitcherItem],
    commands_mode: bool,
    has_query: bool,
    target_idx: usize,
) -> (f32, f32) {
    let mut y = 0.0_f32;
    let mut last_group: Option<&str> = None;
    for (idx, item) in items.iter().enumerate() {
        if !commands_mode
            && !has_query
            && !item.group_label.is_empty()
            && last_group != Some(item.group_label.as_str())
        {
            y += QUICK_SWITCHER_GROUP_HEADER_HEIGHT;
            last_group = Some(item.group_label.as_str());
        }
        if idx == target_idx {
            return (y, y + QUICK_SWITCHER_ROW_HEIGHT);
        }
        y += QUICK_SWITCHER_ROW_HEIGHT;
    }
    (y, y + QUICK_SWITCHER_ROW_HEIGHT)
}

pub(crate) fn select_active_self_evolve_pane<'a>(
    sessions: &'a [PaneRecord],
    selected_id: Option<&str>,
    is_local_server: impl Fn(&str) -> bool,
) -> Option<&'a PaneRecord> {
    let is_running_local_evolve = |s: &PaneRecord| {
        s.workspace_name.starts_with("self-evolve-")
            && is_local_server(&s.server_id)
            && !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
    };
    if let Some(id) = selected_id
        && let Some(sess) = sessions
            .iter()
            .find(|s| s.id == id && is_running_local_evolve(s))
    {
        return Some(sess);
    }
    // Automatically switch to another running local Self-Improve session when the selected
    // agent exits (e.g. Ctrl-D) or after a desktop restart; returns None when all exited so
    // the UI cleanly returns to the initial launch screen.
    sessions.iter().find(|s| is_running_local_evolve(s))
}

pub(crate) fn format_self_evolve_session_meta(pane: &PaneRecord) -> (String, String, bool) {
    let branch_slug = pane
        .workspace_name
        .strip_prefix("self-evolve-")
        .unwrap_or(&pane.workspace_name)
        .to_string();
    let agent = if !pane.agent_label.trim().is_empty() {
        pane.agent_label.trim().to_string()
    } else {
        pane.title.trim().to_string()
    };
    let is_running = !matches!(pane.status, PaneStatus::Completed | PaneStatus::Failed);
    (branch_slug, agent, is_running)
}

#[derive(Debug, Clone)]
pub(crate) enum RowOverflowTarget {
    ServerActions {
        server_id: String,
        removable: bool,
        incompatible_node_id: Option<String>,
        allow_restart: bool,
        env_action: Option<(String, bool)>,
        can_rename: bool,
    },
    DeleteBotRule(String),
    RemoveGlobalEnv(String),
    RemoveTeamMember {
        workspace_id: String,
        pane_id: Option<String>,
    },
    StopDebugPane(String),
    DeleteTeam(String),
}

#[derive(Debug, Clone)]
pub(crate) struct RowOverflowMenu {
    pub(crate) target: RowOverflowTarget,
    pub(crate) position: Point<Pixels>,
    pub(crate) align_right: bool,
    pub(crate) confirming: bool,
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
pub(crate) fn detect_agent_from_title(title: &str) -> Option<&'static str> {
    tmate_domain::detect_agent_from_title(title)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerConnectNotice {
    Connecting {
        server_id: String,
        is_update: bool,
    },
    Failed {
        server_id: String,
        detail: String,
        is_update: bool,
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

#[derive(Debug, Clone, PartialEq)]
struct UiPrefs {
    locale: Locale,
    terminal_font_size: f32,
    session_group_aliases: BTreeMap<String, String>,
    workspace_root_paths: BTreeMap<String, String>,
    workspace_lead_sessions: BTreeMap<String, String>,
    labs_prs_enabled: bool,
    labs_memory_enabled: bool,
    labs_bots_enabled: bool,
    labs_agent_diagnostics_enabled: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            locale: Locale::En,
            terminal_font_size: DEFAULT_TERMINAL_FONT_SIZE,
            session_group_aliases: BTreeMap::new(),
            workspace_root_paths: BTreeMap::new(),
            workspace_lead_sessions: BTreeMap::new(),
            labs_prs_enabled: false,
            labs_memory_enabled: false,
            labs_bots_enabled: false,
            labs_agent_diagnostics_enabled: false,
        }
    }
}

fn locale_to_pref_str(locale: Locale) -> &'static str {
    match locale {
        Locale::En => "en",
        Locale::ZhCn => "zh-CN",
    }
}

fn parse_locale_pref(raw: &str) -> Locale {
    match raw.trim().to_ascii_lowercase().as_str() {
        "zh-cn" | "zh_cn" | "zh" => Locale::ZhCn,
        _ => Locale::En,
    }
}

fn parse_ui_prefs(raw: &str) -> UiPrefs {
    let mut prefs = UiPrefs::default();
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("locale=") {
            prefs.locale = parse_locale_pref(v);
        } else if let Some(v) = line.strip_prefix("terminal_font_size=") {
            if let Ok(parsed) = v.trim().parse::<f32>() {
                prefs.terminal_font_size =
                    parsed.clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);
            }
        } else if let Some(v) = line.strip_prefix("labs_prs_enabled=") {
            prefs.labs_prs_enabled = matches!(v.trim(), "true" | "1");
        } else if let Some(v) = line
            .strip_prefix("labs_memory_enabled=")
            .or_else(|| line.strip_prefix("labs_sync_enabled="))
        {
            prefs.labs_memory_enabled = matches!(v.trim(), "true" | "1");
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
        } else if let Some(rest) = line.strip_prefix("workspace_lead.")
            && let Some((gid, sid)) = rest.split_once('=')
        {
            let gid = gid.trim();
            let sid = sid.trim();
            if !gid.is_empty() && !sid.is_empty() {
                prefs
                    .workspace_lead_sessions
                    .insert(gid.to_string(), sid.to_string());
            }
        }
    }
    prefs
}

fn serialize_ui_prefs(prefs: &UiPrefs) -> String {
    let mut out = format!(
        "locale={}\nterminal_font_size={}\nlabs_prs_enabled={}\nlabs_memory_enabled={}\nlabs_bots_enabled={}\nlabs_agent_diagnostics_enabled={}\n",
        locale_to_pref_str(prefs.locale),
        prefs.terminal_font_size,
        prefs.labs_prs_enabled,
        prefs.labs_memory_enabled,
        prefs.labs_bots_enabled,
        prefs.labs_agent_diagnostics_enabled,
    );
    for (gid, name) in &prefs.session_group_aliases {
        let clean = name.replace(['\r', '\n'], " ");
        let trimmed = clean.trim();
        if !gid.is_empty() && !trimmed.is_empty() {
            out.push_str(&format!("session_name.{gid}={trimmed}\n"));
        }
    }
    for (gid, root) in &prefs.workspace_root_paths {
        let clean = root.replace(['\r', '\n'], " ");
        let trimmed = clean.trim();
        if !gid.is_empty() && !trimmed.is_empty() {
            out.push_str(&format!("workspace_root.{gid}={trimmed}\n"));
        }
    }
    for (gid, sid) in &prefs.workspace_lead_sessions {
        let trimmed = sid.trim();
        if !gid.is_empty() && !trimmed.is_empty() {
            out.push_str(&format!("workspace_lead.{gid}={trimmed}\n"));
        }
    }
    out
}

fn load_ui_prefs() -> UiPrefs {
    let Some(path) = ui_prefs_path() else {
        return UiPrefs::default();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return UiPrefs::default();
    };
    parse_ui_prefs(&raw)
}

fn save_ui_prefs(prefs: &UiPrefs) {
    let Some(path) = ui_prefs_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let out = serialize_ui_prefs(prefs);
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
pub struct PaneTerminalBuffer {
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

impl PaneTerminalBuffer {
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
    pub sessions: Vec<PaneRecord>,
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
    Updating(UpdateSource),
    Restarting,
    Done(String),
    Failed(String),
}

pub(crate) struct EnvRowInputs {
    pub(crate) original_key: String,
    pub(crate) key_input: Entity<InputState>,
    pub(crate) val_input: Entity<InputState>,
    pub(crate) _subs: Vec<Subscription>,
}

#[derive(Debug, Clone)]
pub(crate) struct LocalProtocolMismatch {
    pub daemon_version: String,
    pub protocol_version: u32,
    pub min_compat_version: u32,
    pub l0_overlap: bool,
    pub foreign: bool,
    pub pid: u32,
    pub busy: bool,
    pub restart_failed: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalMismatchAction {
    RestartDaemon,
    ManualReinstall,
    UpgradeDesktop,
}

/// Decide the primary recovery action for a **local** `tmated` protocol mismatch.
/// Remote Foreign peers remain SSH-reinstall-only (handled in the Servers view).
pub(crate) fn classify_local_protocol_mismatch_action(
    mismatch: &LocalProtocolMismatch,
    desktop_proto: u32,
) -> LocalMismatchAction {
    if mismatch.foreign {
        if mismatch.restart_failed {
            LocalMismatchAction::ManualReinstall
        } else {
            LocalMismatchAction::RestartDaemon
        }
    } else if !mismatch.l0_overlap {
        LocalMismatchAction::ManualReinstall
    } else if mismatch.protocol_version < desktop_proto {
        LocalMismatchAction::RestartDaemon
    } else {
        LocalMismatchAction::UpgradeDesktop
    }
}

pub struct TmateApp {
    pub(crate) client: Arc<TmateClient>,
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
    pub(crate) locale: Locale,
    pub(crate) local_protocol_mismatch: Option<LocalProtocolMismatch>,
    pub(crate) active_view: ActiveView,
    pub(crate) right_tab: RightInspectorTab,
    pub(crate) right_panel_open: bool,
    pub(crate) server_sub_tab: ServerSubTab,
    pub(crate) active_modal: Option<ActiveModal>,
    pub(crate) compat_modal_dismissed: bool,
    pub(crate) highlighted_incompatible_node_id: Option<String>,
    pub(crate) pending_scroll_to_incompat_row: bool,
    pub(crate) servers_scroll_handle: ScrollHandle,
    pub(crate) selected_pane_id: Option<String>,
    pub(crate) open_terminal_tabs: Vec<String>,
    pub(crate) tabs_initialized: bool,
    pub(crate) terminal_buffers: BTreeMap<String, PaneTerminalBuffer>,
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
    pub(crate) session_context_menu: Option<PaneContextMenu>,
    pub(crate) notifications_open: bool,
    pub(crate) session_group_aliases: BTreeMap<String, String>,
    pub(crate) workspace_root_paths: BTreeMap<String, String>,
    /// Per-workspace Lead session (Pane or single-pane Tab) whose `cd` updates the workspace root
    /// and default display name.
    pub(crate) workspace_lead_sessions: BTreeMap<String, String>,
    pub(crate) labs_prs_enabled: bool,
    pub(crate) labs_memory_enabled: bool,
    pub(crate) labs_bots_enabled: bool,
    pub(crate) labs_agent_diagnostics_enabled: bool,
    pub(crate) agent_diagnostics: Option<tmate_protocol::AgentDiagnosticsSnapshot>,
    pub(crate) dynamic_creds_probing: bool,
    pub(crate) rename_session_input: Entity<InputState>,
    pub(crate) rename_server_input: Entity<InputState>,
    pub(crate) daemon_reconnecting: bool,
    pub(crate) dirty_output_panes: std::collections::HashSet<String>,
    pub(crate) catchup_in_flight: std::collections::HashSet<String>,
    pub(crate) catchup_needs_rerun: std::collections::HashSet<String>,
    pub(crate) sync_flush_timers: std::collections::HashSet<String>,
    pub(crate) predict_expire_timers: std::collections::HashSet<String>,
    pub(crate) last_synced_visible_panes: Vec<String>,
    pub(crate) sub_vis_tx: tokio::sync::watch::Sender<Vec<String>>,
    pub(crate) sub_stop_tx: tokio::sync::watch::Sender<bool>,
    pub(crate) current_files_dir: String,
    pub(crate) files_filter_input: Entity<InputState>,
    pub(crate) pending_clear_files_filter: bool,
    pub(crate) quick_switcher_input: Entity<InputState>,
    pub(crate) quick_switcher_selected: usize,
    pub(crate) quick_switcher_scroll_handle: ScrollHandle,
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
    pub(crate) node_update_status: BTreeMap<String, NodeUpdateUiStatus>,
    pub(crate) update_check: Option<tmate_protocol::UpdateCheckReport>,
    pub(crate) checking_updates: bool,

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

    // Self-Improve & Debug panel state
    pub(crate) self_improve_tab: SelfImproveSubTab,
    pub(crate) settings_sub_tab: SettingsSubTab,
    pub(crate) self_improve_switcher_open: bool,
    pub(crate) self_improve_confirm_delete_ws_id: Option<String>,
    pub(crate) self_improve_deleting_ws_id: Option<String>,
    pub(crate) self_evolve_pane_id: Option<String>,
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
    pub(crate) row_overflow_menu: Option<RowOverflowMenu>,
    pub(crate) team_chat_scroll_handle: ScrollHandle,
    pub(crate) tab_scroll_handle: ScrollHandle,
    pub(crate) team_ac_selected: usize,
    pub(crate) team_ac_dismissed: bool,
    last_saved_window_state: Option<window_state::PersistedWindowState>,

    _subscriptions: Vec<Subscription>,
    _sub_task: Task<()>,
    _snapshot_task: Option<Task<()>>,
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

        let ui_prefs = load_ui_prefs();
        let initial_locale = ui_prefs.locale;
        let terminal_font_size = ui_prefs.terminal_font_size;

        let default_cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string());

        let diff_comment_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::ReviewCommentPlaceholder))
        });

        let ns_cwd_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/path/to/workspace")
                .default_value(default_cwd)
        });
        let ns_title_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::WorkspaceTitlePlaceholder))
        });

        let add_srv_ssh_cmd_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::SshInputPlaceholder))
        });
        let add_srv_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::FilterSshConfigPlaceholder))
        });

        let evolve_idea_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::SelfImproveGoalPlaceholder))
        });

        let env_key_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::EnvKeyPlaceholder))
        });
        let env_val_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::EnvValuePlaceholder))
        });
        let server_env_key_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::EnvKeyPlaceholder))
        });
        let server_env_val_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::EnvValuePlaceholder))
        });

        let pr_repo_input = cx.new(|cx| InputState::new(window, cx).placeholder("owner/repo"));
        let pr_number_input = cx.new(|cx| InputState::new(window, cx).placeholder("#"));
        let pr_title_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::PrTitlePlaceholder))
        });

        let bot_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::BotNamePlaceholder))
        });
        let bot_cron_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::BotCronPlaceholder))
        });
        let bot_precheck_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::BotPrecheckPlaceholder))
        });

        let hindsight_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::HindsightUrlPlaceholder))
                .default_value("http://localhost:8888")
        });
        let hindsight_prefix_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::HindsightPrefixPlaceholder))
                .default_value("tm-ws-")
        });

        let mesh_peer_addr_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::MeshPeerAddrPlaceholder))
        });
        let mesh_peer_token_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("tmjoin-token"));

        let term_focus_handle = cx.focus_handle();
        let installed_fonts = window.text_system().all_font_names();
        let terminal_font = crate::term::resolve_terminal_font(
            cx.theme().mono_font_family.clone(),
            &installed_fonts,
        );

        let client = Arc::new(client);
        let (sub_vis_tx, _) = tokio::sync::watch::channel::<Vec<String>>(Vec::new());
        let (sub_stop_tx, _) = tokio::sync::watch::channel::<bool>(false);
        let sub_task = Task::ready(());

        let term_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::SearchTerminalPlaceholder))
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
                .placeholder(t(initial_locale, TextKey::RenamePanePlaceholder))
        });

        let rename_server_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::RenameServerPlaceholder))
        });

        let team_chat_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .soft_wrap(true)
                .submit_on_enter(true)
                .placeholder(t(initial_locale, TextKey::TeamChatPlaceholder))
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
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::TeamNamePlaceholder))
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
                .placeholder(t(initial_locale, TextKey::TeamFilterMembersPlaceholder))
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
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::FilesFilterPlaceholder))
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

        let quick_switcher_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::QuickSwitcherPlaceholder))
        });
        let quick_switcher_sub = cx.subscribe_in(
            &quick_switcher_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.confirm_quick_switcher(window, cx);
                }
                InputEvent::Change => {
                    this.quick_switcher_selected = 0;
                    this.quick_switcher_scroll_handle
                        .set_offset(point(px(0.0), px(0.0)));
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
                    this.confirm_rename_pane(cx);
                }
            },
        );

        let rename_server_sub = cx.subscribe_in(
            &rename_server_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.confirm_rename_server(cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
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

            // Global Ctrl+K / Cmd+K Quick Switcher (panes/workspaces).
            if key.eq_ignore_ascii_case("k")
                && (mods.control || mods.platform)
                && !mods.alt
                && !mods.shift
            {
                let _ = weak_self.update(cx, |this, cx| {
                    this.toggle_quick_switcher(false, window, cx);
                });
                cx.stop_propagation();
                window.prevent_default();
                return;
            }

            // Global Ctrl+Shift+P / Cmd+Shift+P Command Palette (all Teammate commands).
            if key.eq_ignore_ascii_case("p")
                && (mods.control || mods.platform)
                && mods.shift
                && !mods.alt
            {
                let _ = weak_self.update(cx, |this, cx| {
                    this.toggle_quick_switcher(true, window, cx);
                });
                cx.stop_propagation();
                window.prevent_default();
                return;
            }

            // Up/Down navigation inside Quick Switcher / Command Palette modal.
            if !mods.control && !mods.alt && !mods.platform && matches!(key, "up" | "down") {
                let handled_qs = weak_self
                    .update(cx, |this, cx| {
                        if matches!(this.active_modal, Some(ActiveModal::QuickSwitcher { .. })) {
                            let delta = if key == "up" { -1 } else { 1 };
                            this.step_quick_switcher(delta, cx);
                            return true;
                        }
                        false
                    })
                    .unwrap_or(false);
                if handled_qs {
                    cx.stop_propagation();
                    window.prevent_default();
                    return;
                }
            }

            // Intercept Ctrl+Tab / Ctrl+Shift+Tab to cycle tabs within the active Workspace.
            if key == "tab" && mods.control && !mods.alt && !mods.platform {
                let cycled = weak_self
                    .update(cx, |this, cx| {
                        if this.active_view == ActiveView::Sessions && this.active_modal.is_none() {
                            let delta = if mods.shift { -1 } else { 1 };
                            this.cycle_active_workspace_tab(delta, cx);
                            window.focus(&this.term_focus_handle, cx);
                            return true;
                        }
                        false
                    })
                    .unwrap_or(false);
                if cycled {
                    cx.stop_propagation();
                    window.prevent_default();
                    return;
                }
            }

            // Intercept Tab / Shift+Tab before `gpui-base` Root's global focus-traversal
            // KeyBinding (`root::Tab` / `root::TabPrev`) steals focus away from the terminal.
            if key == "tab" && !mods.control && !mods.alt && !mods.platform {
                let intercepted_for_term = weak_self
                    .update(cx, |this, cx| {
                        if this.active_view == ActiveView::Sessions
                            && this.active_modal.is_none()
                            && !this.term_search_open
                            && this.term_focus_handle.is_focused(window)
                            && let Some(sid) = this.selected_pane_id.clone()
                        {
                            let app_cursor = this
                                .terminal_buffers
                                .get(&sid)
                                .map(|b| b.grid.app_cursor_keys())
                                .unwrap_or(false);
                            if let Some(bytes) =
                                crate::term::encode_keystroke(&event.keystroke, app_cursor)
                            {
                                if let Some(buf) = this.terminal_buffers.get_mut(&sid) {
                                    buf.selection = None;
                                    if buf.grid.display_offset() > 0 {
                                        buf.grid.scroll_to_bottom();
                                    }
                                }
                                this.send_terminal_bytes(&sid, bytes, cx);
                                return true;
                            }
                        }
                        false
                    })
                    .unwrap_or(false);
                if intercepted_for_term {
                    cx.stop_propagation();
                    window.prevent_default();
                    return;
                }
            }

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
                    } else if this.row_overflow_menu.is_some() {
                        this.row_overflow_menu = None;
                        cx.notify();
                        true
                    } else if this.self_improve_switcher_open {
                        this.self_improve_switcher_open = false;
                        this.self_improve_confirm_delete_ws_id = None;
                        cx.notify();
                        true
                    } else if this.notifications_open {
                        this.notifications_open = false;
                        cx.notify();
                        true
                    } else if this.active_modal.is_some() {
                        if matches!(this.active_modal, Some(ActiveModal::IncompatibleEntities)) {
                            this.ignore_incompatible_and_continue(cx);
                        } else {
                            this.active_modal = None;
                            cx.notify();
                        }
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
            locale: ui_prefs.locale,
            local_protocol_mismatch: None,
            active_view: ActiveView::Sessions,
            right_tab: RightInspectorTab::Files,
            right_panel_open: false,
            server_sub_tab: ServerSubTab::Nodes,
            active_modal: None,
            compat_modal_dismissed: false,
            highlighted_incompatible_node_id: None,
            pending_scroll_to_incompat_row: false,
            servers_scroll_handle: ScrollHandle::new(),
            selected_pane_id: None,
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
            workspace_lead_sessions: ui_prefs.workspace_lead_sessions,
            labs_prs_enabled: ui_prefs.labs_prs_enabled,
            labs_memory_enabled: ui_prefs.labs_memory_enabled,
            labs_bots_enabled: ui_prefs.labs_bots_enabled,
            labs_agent_diagnostics_enabled: ui_prefs.labs_agent_diagnostics_enabled,
            agent_diagnostics: None,
            dynamic_creds_probing: false,
            rename_session_input,
            rename_server_input,
            daemon_reconnecting: false,
            dirty_output_panes: std::collections::HashSet::new(),
            catchup_in_flight: std::collections::HashSet::new(),
            catchup_needs_rerun: std::collections::HashSet::new(),
            sync_flush_timers: std::collections::HashSet::new(),
            predict_expire_timers: std::collections::HashSet::new(),
            last_synced_visible_panes: Vec::new(),
            sub_vis_tx,
            sub_stop_tx,
            current_files_dir: String::new(),
            files_filter_input,
            pending_clear_files_filter: false,
            quick_switcher_input,
            quick_switcher_selected: 0,
            quick_switcher_scroll_handle: ScrollHandle::new(),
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
            node_update_status: BTreeMap::new(),
            update_check: None,
            checking_updates: false,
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
            hindsight_url_input,
            hindsight_prefix_input,
            self_improve_tab: SelfImproveSubTab::SelfImprove,
            settings_sub_tab: SettingsSubTab::General,
            self_improve_switcher_open: false,
            self_improve_confirm_delete_ws_id: None,
            self_improve_deleting_ws_id: None,
            self_evolve_pane_id: None,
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
            row_overflow_menu: None,
            team_chat_scroll_handle: ScrollHandle::new(),
            tab_scroll_handle: ScrollHandle::new(),
            team_ac_selected: 0,
            team_ac_dismissed: false,
            last_saved_window_state: window_state::capture_window_state(window, cx),
            _subscriptions: vec![
                search_sub,
                rename_sub,
                rename_server_sub,
                add_srv_search_sub,
                team_chat_sub,
                team_new_name_sub,
                team_new_member_filter_sub,
                terminal_font_size_sub,
                files_filter_sub,
                quick_switcher_sub,
                window_bounds_sub,
            ],
            _sub_task: sub_task,
            _snapshot_task: None,
            _keystroke_sub: keystroke_sub,
        };

        // Stage 1 (sync, 5 fast core RPCs): populate Servers, Workspaces, Sessions, and Teams
        // before first paint so switching to Workspaces or Teams never flashes an empty panel.
        let core_client = Arc::clone(&app.client);
        match app.runtime.block_on(fetch_core_snapshot(core_client)) {
            Ok(snap) => {
                app.local_protocol_mismatch = None;
                app.sync_tabs_with_snapshot(&snap);
                app.snapshot = snap;
            }
            Err(tmate_client::ClientError::ProtocolMismatch {
                daemon_version,
                protocol_version,
                min_compat_version,
                l0_overlap,
                foreign,
                pid,
            }) => {
                app.local_protocol_mismatch = Some(LocalProtocolMismatch {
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
                app.snapshot.last_error = Some(err.to_string());
            }
        }
        // Populate Files/Git inspector asynchronously right after first paint.
        app.refresh_workspace_inspector(cx);
        if app.local_protocol_mismatch.is_none() {
            // Start single long-lived L1 push subscription stream seeded from Stage-1 snapshot revision.
            app.start_l1_subscription(cx);

            // Stage 2 (async background): hydrate secondary panels (credentials, PRs, bots, memory,
            // audit log) right after first paint without slowing down window open.
            let init_client = Arc::clone(&app.client);
            let init_rt = Arc::clone(&app.runtime);
            cx.spawn(async move |weak, cx| {
                let snap_res = cx
                    .background_executor()
                    .spawn(async move { init_rt.block_on(fetch_snapshot(init_client)) })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    match snap_res {
                        Ok(snap) => {
                            this.local_protocol_mismatch = None;
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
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
                        Err(_) => {}
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        app
    }

    pub(crate) fn is_self_evolve_pane(sess: &PaneRecord) -> bool {
        sess.workspace_name.starts_with("self-evolve-")
    }

    pub(crate) fn active_pane(&self) -> Option<&PaneRecord> {
        let id = self.selected_pane_id.as_deref()?;
        self.snapshot
            .sessions
            .iter()
            .find(|s| s.id == id && !Self::is_self_evolve_pane(s))
    }

    /// Prefer the live OSC 0/2 terminal title (e.g. current command or shell prompt title)
    /// when available; otherwise prefer a custom session title, or fall back to the working
    /// directory basename / shell name instead of generic `"Login Shell"`.
    pub(crate) fn pane_display_title(&self, sess: &PaneRecord) -> String {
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
        let cwd = self.pane_display_cwd(sess);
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
        let srv_rec = self.snapshot.servers.iter().find(|s| {
            s.id == server_id
                || s.server_slug.as_deref() == Some(server_id)
                || s.node_id.as_deref() == Some(server_id)
        });
        let local_slug = self.local_server_slug();
        let local_node_id = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.node_id.as_str())
            .unwrap_or("");
        let canonical = tmate_domain::format_display_server_id(
            server_id,
            &local_slug,
            local_node_id,
            &self.snapshot.servers,
        );
        if srv_rec.is_some_and(|s| s.is_local_alias) {
            format!(
                "{canonical} {}",
                t(self.locale, TextKey::ServerLocalAliasSuffix)
            )
        } else {
            canonical
        }
    }

    /// Server label for multi-client Team Chat views: single canonical server name across the Mesh.
    pub(crate) fn team_server_label(&self, server_id: &str) -> String {
        let local_slug = self.local_server_slug();
        let local_node_id = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.node_id.as_str())
            .unwrap_or("");
        tmate_domain::format_display_server_id(
            server_id,
            &local_slug,
            local_node_id,
            &self.snapshot.servers,
        )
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

    pub(crate) fn go_to_servers_to_update_incompatible(&mut self, cx: &mut Context<Self>) {
        self.highlighted_incompatible_node_id = self
            .snapshot
            .incompatible
            .peers
            .first()
            .map(|p| p.node_id.clone());
        self.pending_scroll_to_incompat_row = self.highlighted_incompatible_node_id.is_some();
        self.active_view = ActiveView::Servers;
        self.server_sub_tab = ServerSubTab::Nodes;
        self.ignore_incompatible_and_continue(cx);
    }

    pub(crate) fn navigate_to_server_card(&mut self, server_id: String, cx: &mut Context<Self>) {
        let highlight_key = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == server_id)
            .and_then(|s| s.node_id.clone())
            .unwrap_or(server_id);
        self.highlighted_incompatible_node_id = Some(highlight_key);
        self.pending_scroll_to_incompat_row = true;
        self.active_view = ActiveView::Servers;
        self.server_sub_tab = ServerSubTab::Nodes;
        cx.notify();
    }

    pub(crate) fn cleanup_incompatible_runner_action(
        &mut self,
        pane_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = Arc::clone(&self.client);
        let rt = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn(async move { client.cleanup_incompatible_runner(pane_id).await })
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
                        this.local_protocol_mismatch = None;
                        this.sync_tabs_with_snapshot(&snap);
                        this.snapshot = snap;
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

    pub(crate) fn sync_tabs_with_snapshot(&mut self, snap: &WorkbenchSnapshot) {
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

        self.sync_workspace_leads(&snap.sessions);
    }

    pub(crate) fn open_pane_tab(&mut self, sid: String) {
        self.open_pane_tab_with_size(sid, None);
    }

    pub(crate) fn open_pane_tab_with_size(&mut self, sid: String, size: Option<(u16, u16)>) {
        if !self.open_terminal_tabs.contains(&sid) {
            self.open_terminal_tabs.push(sid.clone());
        }
        self.terminal_buffers
            .entry(sid.clone())
            .or_insert_with(|| match size {
                Some((cols, rows)) => PaneTerminalBuffer::with_size(cols, rows),
                None => PaneTerminalBuffer::new(),
            });
        self.selected_pane_id = Some(sid);
    }

    pub(crate) fn close_pane_group(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.session_context_menu = None;
        let group_tabs: Vec<(String, String, bool)> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| !Self::is_self_evolve_pane(s) && s.workspace_key() == group_id)
            .map(|s| {
                (
                    s.id.clone(),
                    s.server_id.clone(),
                    matches!(s.status, PaneStatus::Running | PaneStatus::Starting),
                )
            })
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

        self.purge_pane_group_prefs(&group_id);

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

    /// Remove all persisted UI state (custom alias, virtual group membership, unlink flag)
    /// associated with a closed logical session group.
    pub(crate) fn purge_pane_group_prefs(&mut self, group_id: &str) {
        let mut changed = self.session_group_aliases.remove(group_id).is_some();
        if self.workspace_root_paths.remove(group_id).is_some() {
            changed = true;
        }
        if self.workspace_lead_sessions.remove(group_id).is_some() {
            changed = true;
        }
        if changed {
            self.persist_ui_prefs();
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

    pub(crate) fn is_workspace_name_locked(&self, group_id: &str) -> bool {
        self.session_group_aliases
            .get(group_id)
            .is_some_and(|v| !v.trim().is_empty())
    }

    pub(crate) fn reset_workspace_auto_name(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.session_context_menu = None;
        if self.session_group_aliases.remove(&group_id).is_some() {
            self.persist_ui_prefs();
        }
        cx.notify();
    }

    pub(crate) fn confirm_rename_pane(&mut self, cx: &mut Context<Self>) {
        let Some(ActiveModal::RenamePane { group_id }) = self.active_modal.clone() else {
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

    pub(crate) fn open_rename_server_modal(
        &mut self,
        server_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_name = self.server_display_label(&server_id);
        self.rename_server_input.update(cx, |input, cx| {
            input.set_value(current_name, window, cx);
            input.focus(window, cx);
        });
        self.active_modal = Some(ActiveModal::RenameServer { server_id });
        cx.notify();
    }

    /// Real-time validation for the Rename Server modal (`[a-z0-9._-]`, reserved words, uniqueness).
    pub(crate) fn validate_rename_server_input(
        &self,
        server_id: &str,
        raw: &str,
    ) -> Result<String, TextKey> {
        let valid =
            tmate_domain::validate_server_name(raw).map_err(|_| TextKey::ServerNameInvalidError)?;
        let target_node_id = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == server_id)
            .and_then(|s| s.node_id.as_deref());
        let taken = self.snapshot.servers.iter().any(|other| {
            if other.id == server_id {
                return false;
            }
            if let (Some(a), Some(b)) = (other.node_id.as_deref(), target_node_id)
                && a == b
            {
                return false;
            }
            other.server_slug.as_deref() == Some(valid.as_str())
                || (other.id != "local" && !other.id.starts_with("node-") && other.id == valid)
        });
        if taken {
            return Err(TextKey::ServerNameTakenError);
        }
        Ok(valid)
    }

    pub(crate) fn confirm_rename_server(&mut self, cx: &mut Context<Self>) {
        let Some(ActiveModal::RenameServer { server_id }) = self.active_modal.clone() else {
            return;
        };
        let raw = self.rename_server_input.read(cx).value().to_string();
        let Ok(valid) = self.validate_rename_server_input(&server_id, &raw) else {
            return;
        };
        self.active_modal = None;
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let sid = server_id.clone();
        let new_name = valid.clone();
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(client.rename_server(sid, new_name)) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(_) => {
                        this.banner_message = None;
                        this.refresh_async(cx);
                    }
                    Err(e) => {
                        this.banner_message = Some(format!("Rename failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn close_terminal_tab(&mut self, sid: String, cx: &mut Context<Self>) {
        let removed_idx = self.open_terminal_tabs.iter().position(|id| id == &sid);
        if let Some(idx) = removed_idx {
            self.open_terminal_tabs.remove(idx);
        }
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
            .map(|s| matches!(s.status, PaneStatus::Running | PaneStatus::Starting))
            .unwrap_or(false);

        // Optimistically mark completed so the tab disappears immediately without UI stall.
        if let Some(sess) = self.snapshot.sessions.iter_mut().find(|s| s.id == sid) {
            sess.status = PaneStatus::Completed;
        }
        self.terminal_buffers.remove(&sid);

        // If this was the last live tab in its logical session group, purge persisted prefs;
        // otherwise re-elect the Workspace's Lead tab/pane and sync its root path if it changed.
        let mut lead_root_changed = false;
        if let Some(ref gid) = closed_group_id {
            let group_still_live = self.snapshot.sessions.iter().any(|s| {
                !Self::is_self_evolve_pane(s)
                    && !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
                    && s.workspace_key() == gid
            });
            if !group_still_live {
                self.purge_pane_group_prefs(gid);
            } else {
                let sessions_clone = self.snapshot.sessions.clone();
                lead_root_changed = self.sync_workspace_leads(&sessions_clone);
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

        if lead_root_changed && self.right_panel_open {
            self.current_files_dir.clear();
            self.refresh_workspace_inspector(cx);
        }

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

    /// Start the single long-lived L1 push subscription stream (Epoch 1).
    /// Replaces all periodic polling timers; reconnects with 50ms -> 1s exponential backoff
    /// and immediately surfaces a subtle "Reconnecting…" indicator while disconnected.
    fn start_l1_subscription(&mut self, cx: &mut Context<Self>) {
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
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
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
                let mut dirty_panes: Vec<(String, bool)> = Vec::new();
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
                            need_snapshot_refresh = true;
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
                                exited,
                                ..
                            },
                        ) => {
                            dirty_panes.push((pane_id, exited));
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
                    let mut visible_catchup_ids: Vec<String> = Vec::new();
                    for (pid, exited) in dirty_panes {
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
                    } else {
                        for pid in visible_catchup_ids {
                            this.request_pane_catchup(pid, cx);
                        }
                    }
                    if changed {
                        this.sync_status_notice_timer(cx);
                        cx.notify();
                    }
                    (
                        answerbacks,
                        Arc::clone(&this.client),
                        Arc::clone(&this.runtime),
                    )
                });

                let Ok((answerbacks, c, rt)) = answerbacks_res else {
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

                if need_snapshot_refresh {
                    if let Some(msg) = latest_banner {
                        *pending_banner.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                    }
                    snapshot_notify.notify_one();
                }
            }
            let _ = stop_tx.send(true);
        });
    }

    fn apply_terminal_chunks(
        &mut self,
        chunks: &[tmate_protocol::TerminalChunk],
        is_live_push: bool,
        cx: &mut Context<Self>,
    ) -> Vec<(String, Vec<u8>)> {
        let mut all_answerbacks: Vec<(String, Vec<u8>)> = Vec::new();
        let viewport_size = self.last_viewport_size;
        let mut cwd_updates: Vec<(String, String)> = Vec::new();
        let mut gap_panes: Vec<String> = Vec::new();
        let mut sync_panes: Vec<String> = Vec::new();

        for chunk in chunks {
            if is_live_push && self.catchup_in_flight.contains(&chunk.pane_id) {
                // Defer live frames while an authoritative catch-up RPC is in flight so live
                // chunks can never race ahead of and invalidate the catch-up offset.
                let cur_offset = self
                    .terminal_buffers
                    .get(&chunk.pane_id)
                    .map(|b| b.next_offset)
                    .unwrap_or(0);
                if chunk.next_offset > cur_offset || chunk.exited {
                    self.catchup_needs_rerun.insert(chunk.pane_id.clone());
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

            if chunk.next_offset < buf.next_offset {
                // Only wipe & reset on an authoritative catch-up or a true runner restart
                // starting at offset 0; ignore stale out-of-order live chunks.
                if !is_live_push || start_offset == 0 {
                    let (cols, rows) = viewport_size.unwrap_or((120, 32));
                    buf.grid = TermGrid::new(cols as usize, rows as usize);
                    buf.next_offset = 0;
                    buf.negotiated_cols = 0;
                    buf.negotiated_rows = 0;
                    buf.selection = None;
                    buf.selecting = false;
                    buf.selection_anchor = None;
                } else {
                    continue;
                }
            }

            if is_live_push && start_offset > buf.next_offset {
                // Byte gap detected in live stream: never feed mid-stream bytes into VT state;
                // schedule a lossless catch-up read from `buf.next_offset` instead.
                self.dirty_output_panes.insert(chunk.pane_id.clone());
                gap_panes.push(chunk.pane_id.clone());
                continue;
            }

            self.dirty_output_panes.remove(&chunk.pane_id);
            if chunk.next_offset > buf.next_offset {
                let is_initial_replay = buf.next_offset == 0;
                let slice: &[u8] = if is_live_push && start_offset < buf.next_offset {
                    let overlap = (buf.next_offset - start_offset) as usize;
                    chunk.data.get(overlap..).unwrap_or(&[])
                } else {
                    &chunk.data
                };
                if !slice.is_empty() {
                    let prev_cwd = buf.grid.cwd().map(str::to_string);
                    let generated = buf.grid.feed(slice);
                    if !is_initial_replay {
                        for bytes in generated {
                            all_answerbacks.push((chunk.pane_id.clone(), bytes));
                        }
                    }
                    let next_cwd = buf.grid.cwd().map(str::to_string);
                    if next_cwd != prev_cwd
                        && let Some(cwd) = next_cwd
                    {
                        cwd_updates.push((chunk.pane_id.clone(), cwd));
                    }
                }
                buf.next_offset = chunk.next_offset;
                if buf.grid.is_sync_updating() {
                    sync_panes.push(chunk.pane_id.clone());
                }
            }
            buf.exited = chunk.exited;
            if chunk.exited {
                buf.grid.set_exited(true);
            }
        }

        for pid in gap_panes {
            self.request_pane_catchup(pid, cx);
        }
        for pid in sync_panes {
            self.schedule_sync_update_flush(pid, cx);
        }

        let mut prefs_changed = false;
        let mut refresh_inspector = false;
        let active_gid = self.active_pane_group_id();
        for (sid, cwd) in cwd_updates {
            if let Some(gid) = self
                .snapshot
                .sessions
                .iter()
                .find(|s| s.id == sid)
                .map(|s| s.workspace_key().to_string())
                && self.is_workspace_lead_pane(&gid, &sid)
                && self.workspace_root_paths.get(&gid).map(String::as_str) != Some(cwd.as_str())
            {
                self.workspace_root_paths.insert(gid.clone(), cwd);
                prefs_changed = true;
                if active_gid.as_deref() == Some(gid.as_str()) && self.right_panel_open {
                    self.current_files_dir.clear();
                    refresh_inspector = true;
                }
            }
        }
        if prefs_changed {
            self.persist_ui_prefs();
        }
        if refresh_inspector {
            self.refresh_workspace_inspector(cx);
        }
        all_answerbacks
    }

    /// One-shot safety timer for DEC Mode 2026 synchronized output (flushes stale `sync_buf`
    /// if a TUI omits the closing `\x1b[?2026l`, with zero idle polling).
    fn schedule_sync_update_flush(&mut self, pane_id: String, cx: &mut Context<Self>) {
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
                    if buf.grid.flush_stale_sync_update() {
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
    fn schedule_prediction_expiry(&mut self, pane_id: String, cx: &mut Context<Self>) {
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
    fn sync_visible_panes_if_changed(&mut self, cx: &mut Context<Self>) {
        let mut desired: Vec<String> = Vec::new();
        if self.last_viewport_size.is_some() {
            let primary_sid = if self.active_view == ActiveView::SelfImproveDebug
                && self.self_improve_tab == SelfImproveSubTab::SelfImprove
            {
                self.active_self_evolve_pane().map(|s| s.id.clone())
            } else if self.active_view == ActiveView::Sessions {
                self.selected_pane_id.clone()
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

    fn request_pane_catchup(&mut self, pane_id: String, cx: &mut Context<Self>) {
        if !self.catchup_in_flight.insert(pane_id.clone()) {
            return;
        }
        let offset = self
            .terminal_buffers
            .get(&pane_id)
            .map(|b| b.next_offset)
            .unwrap_or(0);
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
                this.catchup_in_flight.remove(&pane_id);
                if let Ok(chunk) = chunk_res
                    && (!chunk.data.is_empty() || chunk.exited || chunk.next_offset != offset)
                {
                    let answerbacks = this.apply_terminal_chunks(&[chunk], false, cx);
                    for (sid, bytes) in answerbacks {
                        let c = Arc::clone(&this.client);
                        let rt_ans = Arc::clone(&this.runtime);
                        cx.background_executor()
                            .spawn(async move {
                                let _ = rt_ans
                                    .block_on(async move { c.write_terminal(sid, bytes).await });
                            })
                            .detach();
                    }
                    cx.notify();
                }
                if this.catchup_needs_rerun.remove(&pane_id)
                    && this.last_synced_visible_panes.contains(&pane_id)
                {
                    this.request_pane_catchup(pane_id, cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn active_server_id(&self) -> Option<String> {
        self.active_pane().map(|s| s.server_id.clone())
    }

    pub(crate) fn active_pane_group_id(&self) -> Option<String> {
        self.active_pane().map(|s| s.workspace_key().to_string())
    }

    pub(crate) fn pane_group_display_name(&self, first_tab: &PaneRecord) -> String {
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

    pub(crate) fn select_pane(&mut self, sid: String, cx: &mut Context<Self>) {
        let prev_group = self.active_pane_group_id();
        self.open_pane_tab(sid.clone());
        // Clear unread completed-turn attention dot on focus.
        if let Some(sess) = self.snapshot.sessions.iter_mut().find(|s| s.id == sid)
            && sess.unread_completed
        {
            sess.unread_completed = false;
            let client = Arc::clone(&self.client);
            let read_sid = sid.clone();
            self.runtime.spawn(async move {
                let _ = client.mark_pane_read(read_sid).await;
            });
        }
        let next_group = self.active_pane_group_id();
        if prev_group != next_group {
            self.current_files_dir.clear();
            self.preview = None;
            self.workspace_files.clear();
            self.workspace_diffs.clear();
            self.pending_clear_files_filter = true;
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

    pub(crate) fn scroll_terminal(
        &mut self,
        pane_id: &str,
        delta_lines: i32,
        cx: &mut Context<Self>,
    ) {
        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            buf.grid.scroll_display(delta_lines);
            cx.notify();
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
        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            buf.selection = None;
            buf.grid.scroll_to_bottom();
        }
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

    pub(crate) fn is_node_updating(&self, server_id: &str) -> bool {
        matches!(
            self.node_update_status.get(server_id),
            Some(NodeUpdateUiStatus::Updating(_) | NodeUpdateUiStatus::Restarting)
        )
    }

    pub(crate) fn trigger_check_updates(&mut self, force_refresh: bool, cx: &mut Context<Self>) {
        if self.checking_updates {
            return;
        }
        self.checking_updates = true;
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = rt
                .spawn(async move {
                    tokio::time::timeout(
                        Duration::from_secs(20),
                        client.check_updates(force_refresh),
                    )
                    .await
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.checking_updates = false;
                match res {
                    Ok(Ok(Ok(report))) => {
                        this.update_check = Some(report);
                    }
                    Ok(Ok(Err(e))) => {
                        this.update_check = Some(tmate_protocol::UpdateCheckReport {
                            error: Some(e.to_string()),
                            ..Default::default()
                        });
                    }
                    Ok(Err(_)) => {
                        this.update_check = Some(tmate_protocol::UpdateCheckReport {
                            error: Some("Timed out checking GitHub Releases".to_string()),
                            ..Default::default()
                        });
                    }
                    Err(e) => {
                        this.update_check = Some(tmate_protocol::UpdateCheckReport {
                            error: Some(e.to_string()),
                            ..Default::default()
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn trigger_upgrade_node(
        &mut self,
        server_id: String,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.is_node_updating(&server_id) {
            return;
        }
        self.node_update_status
            .insert(server_id.clone(), NodeUpdateUiStatus::Updating(source));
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
                    let out = match tokio::time::timeout(
                        Duration::from_secs(240),
                        client.upgrade_node(sid.clone(), source, local_bin_dir, release_tag),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => {
                            return Ok(tmate_protocol::NodeUpgradeOutcome {
                                server_id: sid,
                                succeeded: false,
                                method: "timeout".to_string(),
                                previous_version: None,
                                new_version: None,
                                restarted_daemon: false,
                                desktop_updated: false,
                                desktop_bin_path: None,
                                message: "Update timed out after 240s".to_string(),
                            });
                        }
                    };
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
                        let label = this.server_display_label(&server_id);
                        this.node_update_status.insert(
                            server_id.clone(),
                            NodeUpdateUiStatus::Failed(out.message.clone()),
                        );
                        this.banner_message = Some(format!("Update {label}: {}", out.message));
                    }
                    Ok(Err(e)) => {
                        let label = this.server_display_label(&server_id);
                        let msg = e.to_string();
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Failed(msg.clone()));
                        this.banner_message = Some(format!("Update {label} failed: {msg}"));
                    }
                    Err(e) => {
                        let label = this.server_display_label(&server_id);
                        let msg = e.to_string();
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Failed(msg.clone()));
                        this.banner_message = Some(format!("Update {label} failed: {msg}"));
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

    /// Returns `(local_needs_update, outdated_online_remote_ids)` against the latest
    /// official GitHub Release version.
    pub(crate) fn outdated_release_targets(&self) -> (bool, Vec<String>) {
        let Some(latest) = self
            .update_check
            .as_ref()
            .and_then(|r| r.latest_release_version.as_deref())
        else {
            return (false, Vec::new());
        };
        let local_daemon_ver = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.daemon_version.as_str())
            .unwrap_or(tmate_domain::BUILD_VERSION);
        compute_outdated_release_targets(latest, local_daemon_ver, &self.snapshot.servers)
    }

    /// Returns `(local_needs_sync, outdated_same_platform_remote_ids)` against the
    /// discovered local developer build version.
    pub(crate) fn outdated_dev_sync_targets(&self) -> (bool, Vec<String>) {
        let dev_ver = self
            .update_check
            .as_ref()
            .and_then(|r| r.local_dev_build_version.as_deref())
            .unwrap_or(tmate_domain::BUILD_VERSION);
        let local_daemon_ver = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.daemon_version.as_str())
            .unwrap_or(tmate_domain::BUILD_VERSION);
        compute_outdated_dev_sync_targets(
            dev_ver,
            local_daemon_ver,
            std::env::consts::OS,
            std::env::consts::ARCH,
            &self.snapshot.servers,
        )
    }

    pub(crate) fn trigger_upgrade_all_nodes(
        &mut self,
        source: UpdateSource,
        local_needs_update: bool,
        remote_ids: Vec<String>,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let local_needs_update = local_needs_update && !self.is_node_updating("local");
        let remote_ids: Vec<String> = remote_ids
            .into_iter()
            .filter(|id| !self.is_node_updating(id))
            .collect();
        if !local_needs_update && remote_ids.is_empty() {
            self.banner_message = Some(t(self.locale, TextKey::AllServersUpToDate).to_string());
            cx.notify();
            return;
        }

        if local_needs_update {
            self.node_update_status
                .insert("local".to_string(), NodeUpdateUiStatus::Updating(source));
        }
        for id in &remote_ids {
            self.node_update_status
                .insert(id.clone(), NodeUpdateUiStatus::Updating(source));
        }
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            // Step 1: Upgrade outdated remote nodes concurrently.
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(
                String,
                Result<tmate_protocol::NodeUpgradeOutcome, String>,
            )>();
            let client_remotes = Arc::clone(&client);
            let remote_count = remote_ids.len();
            let remote_bin_dir = local_bin_dir.clone();
            let remote_tag = release_tag.clone();
            let remotes_handle = rt.spawn(async move {
                let mut set = tokio::task::JoinSet::new();
                for sid in remote_ids {
                    let c = Arc::clone(&client_remotes);
                    let tx_i = tx.clone();
                    let bin_dir = remote_bin_dir.clone();
                    let tag = remote_tag.clone();
                    set.spawn(async move {
                        let r = match tokio::time::timeout(
                            Duration::from_secs(240),
                            c.upgrade_node(sid.clone(), source, bin_dir, tag),
                        )
                        .await
                        {
                            Ok(res) => res.map_err(|e| e.to_string()),
                            Err(_) => Err("Update timed out after 240s".to_string()),
                        };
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
                        let out = match tokio::time::timeout(
                            Duration::from_secs(240),
                            client.upgrade_node(
                                "local".to_string(),
                                source,
                                local_bin_dir,
                                release_tag,
                            ),
                        )
                        .await
                        {
                            Ok(r) => r,
                            Err(_) => {
                                return Ok(tmate_protocol::NodeUpgradeOutcome {
                                    server_id: "local".to_string(),
                                    succeeded: false,
                                    method: "timeout".to_string(),
                                    previous_version: None,
                                    new_version: None,
                                    restarted_daemon: false,
                                    desktop_updated: false,
                                    desktop_bin_path: None,
                                    message: "Update timed out after 240s".to_string(),
                                });
                            }
                        };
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

    pub(crate) fn apply_locale_placeholders(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let loc = self.locale;
        let inputs: [(&Entity<InputState>, TextKey); 23] = [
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
            (&self.pr_title_input, TextKey::PrTitlePlaceholder),
            (&self.bot_name_input, TextKey::BotNamePlaceholder),
            (&self.bot_cron_input, TextKey::BotCronPlaceholder),
            (&self.bot_precheck_input, TextKey::BotPrecheckPlaceholder),
            (&self.hindsight_url_input, TextKey::HindsightUrlPlaceholder),
            (
                &self.hindsight_prefix_input,
                TextKey::HindsightPrefixPlaceholder,
            ),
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
                &self.quick_switcher_input,
                TextKey::QuickSwitcherPlaceholder,
            ),
        ];
        for (input, key) in inputs {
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

    pub(crate) fn persist_ui_prefs(&self) {
        save_ui_prefs(&UiPrefs {
            locale: self.locale,
            terminal_font_size: self.terminal_font_size,
            session_group_aliases: self.session_group_aliases.clone(),
            workspace_root_paths: self.workspace_root_paths.clone(),
            workspace_lead_sessions: self.workspace_lead_sessions.clone(),
            labs_prs_enabled: self.labs_prs_enabled,
            labs_memory_enabled: self.labs_memory_enabled,
            labs_bots_enabled: self.labs_bots_enabled,
            labs_agent_diagnostics_enabled: self.labs_agent_diagnostics_enabled,
        });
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
        if self.active_view == ActiveView::SelfImproveDebug {
            self.self_evolve_pane_id.clone()
        } else {
            self.selected_pane_id.clone()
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
        let Some(sid) = self.active_terminal_pane_id() else {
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
        if let Some(sid) = self.active_terminal_pane_id()
            && let Some(buf) = self.terminal_buffers.get_mut(&sid)
        {
            buf.grid.scroll_to_line(target_line);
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
            if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                buf.selection = None;
                buf.grid.scroll_to_bottom();
            }
            self.paste_clipboard_to_terminal(pane_id, cx);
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

        // New terminal tab in active workspace: Ctrl+Shift+T or Cmd+T.
        if ((m.control && m.shift) || (m.platform && !m.shift))
            && !m.alt
            && key.eq_ignore_ascii_case("t")
        {
            self.quick_new_terminal(cx);
            cx.stop_propagation();
            window.prevent_default();
            return;
        }

        // Close active terminal tab: Ctrl+Shift+W or Cmd+W.
        if ((m.control && m.shift) || (m.platform && !m.shift))
            && !m.alt
            && key.eq_ignore_ascii_case("w")
        {
            self.close_terminal_tab(pane_id.to_string(), cx);
            cx.stop_propagation();
            window.prevent_default();
            return;
        }

        // Keyboard scrollback navigation: Shift+PageUp / Shift+PageDown / Shift+Home / Shift+End.
        if m.shift && !m.control && !m.alt && !m.platform {
            let scrolled = match key {
                "pageup" => {
                    if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                        buf.grid.scroll_page_up();
                    }
                    true
                }
                "pagedown" => {
                    if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                        buf.grid.scroll_page_down();
                    }
                    true
                }
                "home" => {
                    if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                        buf.grid.scroll_to_top();
                    }
                    true
                }
                "end" => {
                    if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                        buf.grid.scroll_to_bottom();
                    }
                    true
                }
                _ => false,
            };
            if scrolled {
                cx.notify();
                cx.stop_propagation();
                window.prevent_default();
                return;
            }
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
            .get(pane_id)
            .map(|b| b.grid.app_cursor_keys())
            .unwrap_or(false);
        if let Some(bytes) = crate::term::encode_keystroke(&ev.keystroke, app_cursor) {
            if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
                buf.selection = None;
                if buf.grid.display_offset() > 0 {
                    buf.grid.scroll_to_bottom();
                }
            }
            self.send_terminal_bytes(pane_id, bytes, cx);
            cx.stop_propagation();
            window.prevent_default();
        }
    }

    pub(crate) fn handle_terminal_mouse_down(
        &mut self,
        pane_id: &str,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.term_focus_handle, cx);
        let Some(buf) = self.terminal_buffers.get_mut(pane_id) else {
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
                self.send_terminal_bytes(pane_id, bytes, cx);
            }
            return;
        }

        // Middle-click paste (classic Unix/X11 terminal ergonomics).
        if ev.button == MouseButton::Middle {
            buf.selection = None;
            buf.grid.scroll_to_bottom();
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
        let Some(buf) = self.terminal_buffers.get_mut(pane_id) else {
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
                    self.send_terminal_bytes(pane_id, bytes, cx);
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
        self.scroll_terminal(pane_id, lines, cx);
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

        let mut scheduled_prediction = false;
        if let Some(buf) = self.terminal_buffers.get_mut(pane_id) {
            buf.grid.scroll_to_bottom();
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
        self.last_viewport_size = Some((cols, rows));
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

        // Ctrl+Shift+P Command Palette: all Teammate commands with shortcut hints.
        let mut actions: Vec<(&str, &str, &str, &str, QuickSwitcherAction)> = vec![
            (
                "cmd-new-tab",
                t(loc, TextKey::QuickSwitcherActionNewTab),
                "Ctrl+Shift+T",
                "new tab terminal shell",
                QuickSwitcherAction::NewTerminalTab,
            ),
            (
                "cmd-close-tab",
                t(loc, TextKey::QuickSwitcherActionCloseTab),
                "Ctrl+Shift+W",
                "close tab terminal stop session",
                QuickSwitcherAction::CloseActiveTab,
            ),
            (
                "cmd-new-session",
                t(loc, TextKey::NewWorkspace),
                "",
                "new workspace session create",
                QuickSwitcherAction::OpenNewSessionModal,
            ),
            (
                "cmd-rename-ws",
                t(loc, TextKey::QuickSwitcherActionRenameWorkspace),
                "",
                "rename workspace session alias",
                QuickSwitcherAction::RenameActiveWorkspace,
            ),
            (
                "cmd-next-tab",
                t(loc, TextKey::QuickSwitcherActionNextTab),
                "Ctrl+Tab",
                "next tab cycle workspace",
                QuickSwitcherAction::NextTerminalTab,
            ),
            (
                "cmd-prev-tab",
                t(loc, TextKey::QuickSwitcherActionPrevTab),
                "Ctrl+Shift+Tab",
                "previous tab cycle workspace",
                QuickSwitcherAction::PrevTerminalTab,
            ),
            (
                "cmd-search-term",
                t(loc, TextKey::QuickSwitcherActionSearchTerminal),
                "Ctrl+Shift+F",
                "search find terminal scrollback output",
                QuickSwitcherAction::SearchTerminal,
            ),
            (
                "cmd-zoom-in",
                t(loc, TextKey::QuickSwitcherActionZoomIn),
                "Ctrl+=",
                "font zoom increase larger terminal",
                QuickSwitcherAction::ZoomInTerminal,
            ),
            (
                "cmd-zoom-out",
                t(loc, TextKey::QuickSwitcherActionZoomOut),
                "Ctrl+-",
                "font zoom decrease smaller terminal",
                QuickSwitcherAction::ZoomOutTerminal,
            ),
            (
                "cmd-zoom-reset",
                t(loc, TextKey::QuickSwitcherActionZoomReset),
                "Ctrl+0",
                "font zoom reset default terminal",
                QuickSwitcherAction::ZoomResetTerminal,
            ),
            (
                "cmd-toggle-inspector",
                t(loc, TextKey::QuickSwitcherActionToggleInspector),
                "",
                "inspector files changes sidebar toggle",
                QuickSwitcherAction::ToggleRightInspector,
            ),
            (
                "cmd-open-files",
                t(loc, TextKey::TabFiles),
                "",
                "inspector files tree explorer",
                QuickSwitcherAction::OpenInspectorFiles,
            ),
            (
                "cmd-open-changes",
                t(loc, TextKey::TabChanges),
                "",
                "inspector git diff changes",
                QuickSwitcherAction::OpenInspectorChanges,
            ),
            (
                "cmd-open-teams",
                t(loc, TextKey::NavTeams),
                "",
                "teams chat mention agents",
                QuickSwitcherAction::OpenTeamChat,
            ),
            (
                "cmd-open-servers",
                t(loc, TextKey::NavServers),
                "",
                "servers nodes mesh machines",
                QuickSwitcherAction::OpenServersNodes,
            ),
            (
                "cmd-open-env",
                t(loc, TextKey::NavCredentials),
                "",
                "environment env variables credentials aliases",
                QuickSwitcherAction::OpenServersEnvironment,
            ),
            (
                "cmd-add-machine",
                t(loc, TextKey::AddServer),
                "",
                "add machine server ssh connect",
                QuickSwitcherAction::OpenAddMachineModal,
            ),
            (
                "cmd-pair-mesh",
                t(loc, TextKey::ActionPairMesh),
                "",
                "pair mesh token join invite",
                QuickSwitcherAction::OpenPairMeshModal,
            ),
            (
                "cmd-check-updates",
                t(loc, TextKey::UpdatesCheckNowAction),
                "",
                "check updates release upgrade version",
                QuickSwitcherAction::CheckUpdates,
            ),
            (
                "cmd-open-settings",
                t(loc, TextKey::NavSettings),
                "",
                "settings preferences language font labs",
                QuickSwitcherAction::OpenSettings,
            ),
            (
                "cmd-switch-lang",
                t(loc, TextKey::QuickSwitcherActionSwitchLanguage),
                "",
                "language locale english chinese en zh",
                QuickSwitcherAction::SwitchLanguage,
            ),
        ];
        if self.labs_memory_enabled {
            actions.push((
                "cmd-open-memory",
                t(loc, TextKey::NavSync),
                "",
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
                    right_label: shortcut.to_string(),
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
            QuickSwitcherAction::CloseActiveTab => {
                if let Some(sid) = self.selected_pane_id.clone() {
                    self.close_terminal_tab(sid, cx);
                }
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
        self.ns_cwd_input
            .update(cx, |s, cx| s.set_value(cwd, window, cx));
        self.active_modal = Some(ActiveModal::NewSession);
        cx.notify();
    }

    pub(crate) fn default_cwd_for_server(&self, server_id: &str) -> String {
        if let Some(active) = self.active_pane()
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
            s.server_id == server_id && !s.working_dir.is_empty() && !Self::is_self_evolve_pane(s)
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
        self.ns_cwd_input
            .update(cx, |s, cx| s.set_value(cwd, window, cx));
        cx.notify();
    }

    pub(crate) fn submit_new_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                            .create_pane_with_size(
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
                        this.open_pane_tab_with_size(sess.id.clone(), viewport_size);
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
                            .create_pane_with_size(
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
                        this.open_pane_tab_with_size(sess.id.clone(), viewport_size);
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
            Some(ServerConnectNotice::Connecting { server_id: cur, .. }) if cur == &server_id
        ) {
            self.active_modal = None;
            cx.notify();
            return;
        }
        let is_update = self
            .snapshot
            .servers
            .iter()
            .any(|s| s.id == server_id && s.status == tmate_domain::ServerStatus::Foreign);
        let label = self.server_display_label(&server_id);
        self.active_modal = None;
        self.bootstrap_probe = None;
        self.bootstrap_outcome = None;
        self.bootstrap_busy = Some(if is_update {
            format!("Updating {label}")
        } else {
            format!("Connecting to {label}")
        });
        self.connect_notice = Some(ServerConnectNotice::Connecting {
            server_id: server_id.clone(),
            is_update,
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
                                && let Some(srv) = servers.iter().find(|s| s.id == sid)
                            {
                                if srv.status == tmate_domain::ServerStatus::Online {
                                    return (None, default_os, default_arch, None, false, Ok(None));
                                }
                                if srv.status == tmate_domain::ServerStatus::Foreign {
                                    return (None, default_os, default_arch, None, true, Ok(None));
                                }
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
                            return (probe, os, arch, plan, false, Err(err));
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
                        (probe, os, arch, plan, false, outcome_res)
                    })
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                let (probe, os, arch, plan, became_foreign, outcome_res) = result;
                this.bootstrap_busy = None;
                this.bootstrap_os = os;
                this.bootstrap_arch = arch;
                this.bootstrap_probe = probe;
                if let Some(p) = plan {
                    this.bootstrap_plan = Some(p);
                }

                if became_foreign {
                    // Peer was classified as Foreign during reconnect; refresh so the
                    // card switches to the inline "Reinstall over SSH" state without a toast.
                    this.refresh_async(cx);
                    this.connect_notice = None;
                    cx.notify();
                    return;
                }

                match outcome_res {
                    Ok(None) => {
                        this.connect_notice = None;
                        this.refresh_async(cx);
                    }
                    Ok(Some(outcome)) if outcome.succeeded => {
                        this.bootstrap_outcome = Some(outcome);
                        this.connect_notice = None;
                        this.refresh_async(cx);
                    }
                    Ok(Some(outcome)) => {
                        let first_err = outcome
                            .stderr
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("Remote setup failed — try Manual Setup.")
                            .trim()
                            .to_string();
                        this.bootstrap_outcome = Some(outcome);
                        this.refresh_async(cx);
                        let lower_err = first_err.to_ascii_lowercase();
                        let display_err = if lower_err.contains("unknown variant")
                            || lower_err.contains("hello_ack")
                        {
                            format!(
                                "Update ended with an outdated remote daemon — publish a v{} release or provide a local artifact.",
                                env!("CARGO_PKG_VERSION")
                            )
                        } else {
                            first_err
                        };
                        this.connect_notice = Some(ServerConnectNotice::Failed {
                            server_id: server_id.clone(),
                            detail: display_err,
                            is_update,
                        });
                    }
                    Err(detail) => {
                        this.refresh_async(cx);
                        let lower_err = detail.to_ascii_lowercase();
                        let display_err = if lower_err.contains("unknown variant")
                            || lower_err.contains("hello_ack")
                        {
                            format!(
                                "Update ended with an outdated remote daemon — publish a v{} release or provide a local artifact.",
                                env!("CARGO_PKG_VERSION")
                            )
                        } else {
                            detail
                        };
                        this.connect_notice = Some(ServerConnectNotice::Failed {
                            server_id: server_id.clone(),
                            detail: display_err,
                            is_update,
                        });
                    }
                }
                cx.notify();
            });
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
        let label = self.server_display_label(&server_id);
        self.bootstrap_busy = Some(format!("Probing {label} over SSH"));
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
        let label = self.server_display_label(&server_id);
        self.bootstrap_busy = Some(format!("Connecting & bootstrapping {label} over SSH"));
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

    pub(crate) fn self_evolve_panes(&self) -> Vec<&PaneRecord> {
        let mut panes: Vec<&PaneRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| {
                s.workspace_name.starts_with("self-evolve-")
                    && self.is_local_server_id(&s.server_id)
            })
            .collect();
        panes.sort_by_key(|s| {
            let stopped = matches!(s.status, PaneStatus::Completed | PaneStatus::Failed);
            (stopped, s.workspace_name.as_str(), s.id.as_str())
        });
        panes
    }

    pub(crate) fn active_self_evolve_pane(&self) -> Option<&PaneRecord> {
        select_active_self_evolve_pane(
            &self.snapshot.sessions,
            self.self_evolve_pane_id.as_deref(),
            |sid| self.is_local_server_id(sid),
        )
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
        if self.active_self_evolve_pane().is_some() {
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
                        this.self_evolve_pane_id = Some(launched.pane.id.clone());
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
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

    pub(crate) fn delete_self_evolve_worktree(
        &mut self,
        workspace_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.self_improve_deleting_ws_id.is_some() {
            return;
        }
        self.self_improve_confirm_delete_ws_id = None;
        self.self_improve_switcher_open = false;
        self.self_improve_deleting_ws_id = Some(workspace_id.clone());
        cx.notify();

        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |weak, cx| {
            let res = bg
                .spawn(async move {
                    rt.block_on(async move {
                        let msg = client
                            .delete_self_evolve_worktree(workspace_id)
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(client).await.ok();
                        Ok::<(String, Option<WorkbenchSnapshot>), String>((msg, snap))
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.self_improve_deleting_ws_id = None;
                match res {
                    Ok((msg, maybe_snap)) => {
                        this.banner_message = Some(msg);
                        this.self_evolve_pane_id = None;
                        if let Some(snap) = maybe_snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                        // Automatically focus another running Self-Improve session if one exists.
                        if let Some(next_pane) = this.active_self_evolve_pane() {
                            this.self_evolve_pane_id = Some(next_pane.id.clone());
                        }
                    }
                    Err(e) => {
                        this.banner_message =
                            Some(format!("Delete Self-Improve worktree failed: {e}"));
                    }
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
                        this.self_evolve_pane_id = Some(launched.pane.id.clone());
                        this.terminal_buffers
                            .entry(launched.pane.id.clone())
                            .or_insert_with(PaneTerminalBuffer::new);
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

    pub(crate) fn restart_server_daemon(&mut self, server_id: String, cx: &mut Context<Self>) {
        if self.is_node_updating(&server_id) {
            return;
        }
        let label = self.server_display_label(&server_id);
        self.node_update_status
            .insert(server_id.clone(), NodeUpdateUiStatus::Restarting);
        self.snapshot.last_error = None;
        cx.notify();

        let client = Arc::clone(&self.client);
        let runtime = Arc::clone(&self.runtime);
        let target_id = server_id.clone();
        cx.spawn(async move |this, cx| {
            let result = runtime
                .spawn(async move {
                    if target_id == "local" {
                        let st = client
                            .restart_local_daemon()
                            .await
                            .map_err(|e| e.to_string())?;
                        let snap = fetch_snapshot(Arc::clone(&client))
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok::<_, String>((
                            format!("v{}, pid {}", st.app_version, st.pid),
                            Some(snap),
                        ))
                    } else {
                        let resp = match tokio::time::timeout(
                            Duration::from_secs(90),
                            client.control_restart_server(target_id.clone()),
                        )
                        .await
                        {
                            Ok(Ok(r)) => r,
                            Ok(Err(e)) => return Err(e.to_string()),
                            Err(_) => return Err("Restart timed out after 90s".to_string()),
                        };
                        match resp {
                            tmate_protocol::l0::L0Response::RestartResult {
                                restarted: true,
                                method,
                                mode,
                                pid,
                                ..
                            } => {
                                let snap = fetch_snapshot(Arc::clone(&client)).await.ok();
                                let detail = match pid {
                                    Some(p) => format!("{method}/{mode} (pid {p})"),
                                    None => format!("{method}/{mode}"),
                                };
                                Ok((detail, snap))
                            }
                            tmate_protocol::l0::L0Response::RestartResult {
                                restarted: false,
                                message,
                                ..
                            } => Err(message),
                            tmate_protocol::l0::L0Response::Error { message, .. } => Err(message),
                            other => Err(format!("Unexpected L0 response: {other:?}")),
                        }
                    }
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok((detail, snap))) => {
                        if let Some(snap) = snap {
                            this.sync_tabs_with_snapshot(&snap);
                            this.snapshot = snap;
                        }
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Done(detail.clone()));
                        this.banner_message =
                            Some(format!("Daemon restarted on {label} ({detail})"));
                    }
                    Ok(Err(err)) => {
                        this.node_update_status
                            .insert(server_id.clone(), NodeUpdateUiStatus::Failed(err.clone()));
                        this.banner_message = None;
                    }
                    Err(join_err) => {
                        this.node_update_status.insert(
                            server_id.clone(),
                            NodeUpdateUiStatus::Failed(join_err.to_string()),
                        );
                        this.banner_message = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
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
                                st.app_version, st.pid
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
                    if matches!(this.active_modal, Some(ActiveModal::LinkPr)) {
                        this.active_modal = None;
                    }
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
        if matches!(self.active_modal, Some(ActiveModal::AddBotRule)) {
            self.active_modal = None;
        }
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
        let label = self.server_display_label(&server_id);
        let sid_bg = server_id.clone();
        self.banner_message = Some(format!(
            "Removing server {label} (stopping remote processes & cleaning workspaces)…"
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
                            .selected_pane_id
                            .as_deref()
                            .and_then(|sid| this.snapshot.sessions.iter().find(|s| s.id == sid))
                            .is_some_and(|s| s.server_id == server_id)
                        {
                            this.selected_pane_id = None;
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
                t(loc, TextKey::NavWorkspaces),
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
        if self.labs_memory_enabled {
            items.push((
                "nav-memory",
                ActiveView::Memory,
                IconName::BookOpen,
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
                    } else if view == ActiveView::Servers {
                        if this.server_sub_tab == ServerSubTab::Environment {
                            this.reprobe_dynamic_credentials(cx);
                        } else if this.update_check.is_none() && !this.checking_updates {
                            this.trigger_check_updates(false, cx);
                        }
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
        let ServerConnectNotice::Failed {
            server_id,
            detail,
            is_update,
        } = self.connect_notice.as_ref()?
        else {
            return None;
        };
        let loc = self.locale;
        let label = self.server_display_label(server_id);
        let title_prefix = if *is_update {
            t(loc, TextKey::UpdateFailed)
        } else {
            t(loc, TextKey::ConnectFailed)
        };
        let sid_retry = server_id.clone();
        let sid_manual = server_id.clone();
        let card = v_flex()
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
                                    .child(match loc {
                                        Locale::ZhCn => format!("{title_prefix}：{label}"),
                                        Locale::En => format!("{title_prefix}: {label}"),
                                    }),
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
                        views::row_action_button("toast-connect-retry")
                            .outline()
                            .label(t(loc, TextKey::RetryAction))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.connect_server(sid_retry.clone(), cx);
                            })),
                    )
                    .child(
                        views::row_action_button("toast-connect-manual")
                            .primary()
                            .label(t(loc, TextKey::ManualSetupAction))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.connect_notice = None;
                                this.open_setup_server_modal(sid_manual.clone(), cx);
                            })),
                    ),
            )
            .into_any_element();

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

    pub(crate) fn local_server_slug(&self) -> String {
        if let Some(slug) = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.server_slug.trim())
            .filter(|s| !s.is_empty())
        {
            return tmate_domain::sanitize_server_slug(slug);
        }
        if let Some(host) = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == "local")
            .map(|s| s.capabilities.hostname.trim())
            .filter(|h| !h.is_empty())
        {
            return tmate_domain::default_local_server_slug(host);
        }
        "local".to_string()
    }

    pub(crate) fn active_pane_addr_label(&self) -> Option<String> {
        let local_slug = self.local_server_slug();
        let local_node_id = self
            .snapshot
            .status
            .as_ref()
            .map(|st| st.node_id.as_str())
            .unwrap_or("");
        self.active_pane().map(|s| {
            let is_split = self
                .snapshot
                .sessions
                .iter()
                .filter(|other| {
                    matches!(
                        other.status,
                        tmate_domain::PaneStatus::Running | tmate_domain::PaneStatus::Starting
                    ) && other.workspace_key() == s.workspace_key()
                        && other.tab_num == s.tab_num
                })
                .count()
                > 1;
            let display_srv = tmate_domain::format_display_server_id(
                &s.server_id,
                &local_slug,
                local_node_id,
                &self.snapshot.servers,
            );
            s.display_addr_with_server(&display_srv, is_split)
                .to_string()
        })
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let left_is_addr =
            self.snapshot.status.is_some() && self.active_view == ActiveView::Sessions;
        let loc = self.locale;
        let left = if self.daemon_reconnecting {
            t(loc, TextKey::StatusReconnecting).to_string()
        } else if self.snapshot.status.is_none() {
            "Connecting".to_string()
        } else if left_is_addr {
            self.active_pane_addr_label().unwrap_or_default()
        } else {
            String::new()
        };
        let visible_notice = self.status_bar_visible_notice();
        let has_error = self.snapshot.last_error.is_some();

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
    fn render_local_protocol_mismatch_screen(
        &self,
        mismatch: LocalProtocolMismatch,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use gpui_kit::component::{Disableable as _, StyledExt as _};
        let loc = self.locale;
        let desktop_ver = env!("CARGO_PKG_VERSION");
        let desktop_proto = tmate_protocol::PROTOCOL_VERSION;
        let daemon_older = !mismatch.foreign && mismatch.protocol_version < desktop_proto;
        let pid_part = if mismatch.pid > 0 {
            format!(" (pid {})", mismatch.pid)
        } else {
            String::new()
        };

        let daemon_ver_disp = views::format_version_for_display(&mismatch.daemon_version);
        let detail = if mismatch.foreign {
            format!(
                "Unrecognized local tmated{pid_part} — reinstall or restart tmated (Desktop v{desktop_ver}, epoch {}, protocol v{desktop_proto})",
                tmate_protocol::EPOCH
            )
        } else if !mismatch.l0_overlap {
            format!(
                "Desktop v{desktop_ver} (protocol v{desktop_proto}) · tmated v{daemon_ver_disp}{pid_part} (protocol v{})",
                mismatch.protocol_version
            )
        } else if daemon_older {
            format!(
                "tmated v{daemon_ver_disp}{pid_part} (protocol v{}) → Desktop v{desktop_ver} (protocol v{desktop_proto})",
                mismatch.protocol_version
            )
        } else {
            format!(
                "Desktop v{desktop_ver} (protocol v{desktop_proto}) → tmated v{daemon_ver_disp} (protocol v{}, min v{})",
                mismatch.protocol_version, mismatch.min_compat_version
            )
        };

        let mut card = v_flex()
            .max_w(px(420.0))
            .w_full()
            .p_6()
            .gap_3()
            .items_center()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .text_color(cx.theme().foreground)
                    .child(t(loc, TextKey::ProtocolMismatchTitle)),
            )
            .child(
                div()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(detail),
            );

        if let Some(err) = mismatch.error.as_deref() {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().danger)
                    .child(err.to_string()),
            );
        }

        match classify_local_protocol_mismatch_action(&mismatch, desktop_proto) {
            LocalMismatchAction::RestartDaemon => {
                card = card.child(
                    Button::new("mismatch-restart-daemon-btn")
                        .primary()
                        .mt_2()
                        .loading(mismatch.busy)
                        .disabled(mismatch.busy)
                        .label(t(loc, TextKey::ProtocolMismatchRestartDaemon))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(m) = this.local_protocol_mismatch.as_mut() {
                                m.busy = true;
                                m.error = None;
                            }
                            cx.notify();
                            let client = Arc::clone(&this.client);
                            let rt = Arc::clone(&this.runtime);
                            cx.spawn(async move |weak, cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move {
                                        rt.block_on(async move {
                                            client.restart_local_daemon().await?;
                                            fetch_snapshot(client).await
                                        })
                                    })
                                    .await;
                                let _ = weak.update(cx, |this, cx| {
                                    match res {
                                        Ok(snap) => {
                                            this.local_protocol_mismatch = None;
                                            this.sync_tabs_with_snapshot(&snap);
                                            this.snapshot = snap;
                                            this.start_l1_subscription(cx);
                                        }
                                        Err(e) => {
                                            if let Some(m) = this.local_protocol_mismatch.as_mut() {
                                                m.busy = false;
                                                m.restart_failed = true;
                                                m.error = Some(e.to_string());
                                            }
                                        }
                                    }
                                    cx.notify();
                                });
                            })
                            .detach();
                        })),
                );
            }
            LocalMismatchAction::ManualReinstall => {
                card = card.child(
                    div()
                        .pt_2()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().warning)
                        .child(t(loc, TextKey::ProtocolMismatchManualReinstall)),
                );
            }
            LocalMismatchAction::UpgradeDesktop => {
                // F4: Desktop is older than the local daemon — NEVER touch or downgrade `tmated`.
                // Open the GitHub Releases page for the matching version and show the URL.
                let target_tag = mismatch
                    .daemon_version
                    .split_whitespace()
                    .next()
                    .filter(|v| !v.is_empty() && *v != "unknown")
                    .map(tmate_domain::normalize_release_tag);
                let release_url = match target_tag.as_deref() {
                    Some(tag) if tag != "latest" => format!(
                        "https://github.com/{}/releases/tag/{tag}",
                        tmate_domain::DEFAULT_GITHUB_REPO
                    ),
                    _ => format!(
                        "https://github.com/{}/releases/latest",
                        tmate_domain::DEFAULT_GITHUB_REPO
                    ),
                };
                let open_url = release_url.clone();
                card = card
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(release_url),
                    )
                    .child(
                        Button::new("mismatch-update-desktop-btn")
                            .primary()
                            .mt_2()
                            .label(t(loc, TextKey::ProtocolMismatchUpdateDesktop))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                open_external_url(&open_url);
                                cx.write_to_clipboard(ClipboardItem::new_string(open_url.clone()));
                                if let Some(m) = this.local_protocol_mismatch.as_mut() {
                                    m.error = None;
                                }
                                cx.notify();
                            })),
                    );
            }
        }

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(card)
    }
}

impl Render for TmateApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(mismatch) = self.local_protocol_mismatch.clone() {
            return self
                .render_local_protocol_mismatch_screen(mismatch, cx)
                .into_any_element();
        }
        if self.pending_clear_files_filter {
            self.pending_clear_files_filter = false;
            self.files_filter_input.update(cx, |inp, cx| {
                if !inp.value().is_empty() {
                    inp.set_value(String::new(), window, cx);
                }
            });
        }
        self.sync_visible_panes_if_changed(cx);
        let main_body = match self.active_view {
            ActiveView::Sessions => self.render_panes_view(cx).into_any_element(),
            ActiveView::TeamChat => self.render_team_chat_view(cx).into_any_element(),
            ActiveView::PullRequests if self.labs_prs_enabled => {
                self.render_prs_view(cx).into_any_element()
            }
            ActiveView::Bots if self.labs_bots_enabled => {
                self.render_bots_view(cx).into_any_element()
            }
            ActiveView::Servers => self.render_servers_view(window, cx).into_any_element(),
            ActiveView::Memory if self.labs_memory_enabled => {
                self.render_memory_view(cx).into_any_element()
            }
            ActiveView::PullRequests | ActiveView::Bots | ActiveView::Memory => {
                self.render_panes_view(cx).into_any_element()
            }
            ActiveView::Settings => self.render_settings_view(cx).into_any_element(),
            ActiveView::SelfImproveDebug => {
                self.render_self_improve_debug_view(cx).into_any_element()
            }
        };

        let modal = self.render_active_modal(cx);
        let connect_toast = self.render_connect_toast(cx);
        let session_ctx_menu = self.render_pane_context_menu(cx);
        let team_ctx_menu = self.render_team_context_menu(cx);
        let server_ctx_menu = self.render_row_overflow_menu(cx);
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
            .into_any_element()
    }
}

/// Fast Stage-1 startup snapshot: fetches the core RPCs needed to render a fully
/// populated Sidebar, Servers list, Workspaces, Sessions, and Teams on the very first frame.
async fn fetch_core_snapshot(
    client: Arc<TmateClient>,
) -> Result<WorkbenchSnapshot, tmate_client::ClientError> {
    let status = client.status().await?;
    let (servers, workspaces, sessions, teams) = tokio::join!(
        client.list_servers(),
        client.list_workspaces(),
        client.list_panes(),
        client.list_teams(),
    );
    Ok(WorkbenchSnapshot {
        status: Some(status),
        servers: servers.unwrap_or_default(),
        workspaces: workspaces.unwrap_or_default(),
        sessions: sessions.unwrap_or_default(),
        teams: teams.unwrap_or_default(),
        ..Default::default()
    })
}

async fn fetch_snapshot(
    client: Arc<TmateClient>,
) -> Result<WorkbenchSnapshot, tmate_client::ClientError> {
    let status = client.status().await?;
    let servers = client.list_servers().await.unwrap_or_default();
    let workspaces = client.list_workspaces().await.unwrap_or_default();
    let sessions = client.list_panes().await.unwrap_or_default();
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

/// Formats `(title, short_addr)` for a live session in the `Ctrl+K` Quick Switcher so both
/// local and remote Workspaces consistently expand to Tab granularity (`wX/tY`).
pub(crate) fn format_quick_switcher_pane_labels(
    ws_name: &str,
    detected_agent: Option<&str>,
    tab_title: &str,
    ws_label: &str,
    tab_label: &str,
) -> (String, String) {
    let is_generic_shell_title = tab_title.is_empty()
        || tab_title.starts_with("Login Shell")
        || tab_title.eq_ignore_ascii_case(ws_name);
    let title = if let Some(agent) = detected_agent {
        format!("{ws_name} · {agent}")
    } else if !is_generic_shell_title {
        format!("{ws_name} · {tab_title}")
    } else {
        format!("{ws_name} · {tab_label}")
    };
    let short_addr = format!("{ws_label}/{tab_label}");
    (title, short_addr)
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
/// Elects the Lead tab/pane for a Workspace:
/// 1. Keeps `current_lead_id` if it is still live in `group_id`.
/// 2. If the previous Lead closed/exited and other live panes remain in the same `tab_num`,
///    promotes the next pane (`pane_num > prev.pane_num`, else lowest remaining `pane_num`).
/// 3. If that tab has no live panes left, promotes the first pane of the next live tab
///    (`tab_num > prev.tab_num`, else lowest remaining `(tab_num, pane_num)`).
/// 4. On initial election (no previous Lead), picks the lowest live `(tab_num, pane_num)`.
pub(crate) fn elect_workspace_lead_pane(
    sessions: &[PaneRecord],
    group_id: &str,
    current_lead_id: Option<&str>,
) -> Option<String> {
    let mut live: Vec<&PaneRecord> = sessions
        .iter()
        .filter(|s| {
            !TmateApp::is_self_evolve_pane(s)
                && !matches!(s.status, PaneStatus::Completed | PaneStatus::Failed)
                && s.workspace_key() == group_id
        })
        .collect();
    if live.is_empty() {
        return None;
    }

    if let Some(cur) = current_lead_id
        && live.iter().any(|s| s.id == cur)
    {
        return Some(cur.to_string());
    }

    live.sort_by(|a, b| {
        a.tab_num
            .cmp(&b.tab_num)
            .then(a.pane_num.cmp(&b.pane_num))
            .then(a.created_at.cmp(&b.created_at))
            .then(a.id.cmp(&b.id))
    });

    if let Some(prev_id) = current_lead_id
        && let Some(prev) = sessions.iter().find(|s| s.id == prev_id)
    {
        // Rule 1: Next pane within the same tab.
        let same_tab: Vec<&&PaneRecord> =
            live.iter().filter(|s| s.tab_num == prev.tab_num).collect();
        if !same_tab.is_empty() {
            if let Some(next_pane) = same_tab.iter().find(|s| s.pane_num > prev.pane_num) {
                return Some(next_pane.id.clone());
            }
            return Some(same_tab[0].id.clone());
        }

        // Rule 2: First pane of the next tab in this workspace.
        if let Some(next_tab) = live.iter().find(|s| s.tab_num > prev.tab_num) {
            return Some(next_tab.id.clone());
        }
    }

    live.first().map(|s| s.id.clone())
}

pub(crate) fn compute_outdated_release_targets(
    latest_release_ver: &str,
    local_daemon_ver: &str,
    servers: &[tmate_domain::ServerRecord],
) -> (bool, Vec<String>) {
    let local_needs_update = tmate_protocol::is_version_older(local_daemon_ver, latest_release_ver);
    let remote_ids = servers
        .iter()
        .filter(|s| {
            s.id != "local"
                && !s.is_local_alias
                && s.status == tmate_domain::ServerStatus::Online
                && s.daemon_version
                    .as_deref()
                    .is_some_and(|v| tmate_protocol::is_version_older(v, latest_release_ver))
        })
        .map(|s| s.id.clone())
        .collect();
    (local_needs_update, remote_ids)
}

pub(crate) fn compute_outdated_dev_sync_targets(
    local_dev_ver: &str,
    local_daemon_ver: &str,
    local_os: &str,
    local_arch: &str,
    servers: &[tmate_domain::ServerRecord],
) -> (bool, Vec<String>) {
    let local_needs_sync = local_daemon_ver != local_dev_ver;
    let remote_ids = servers
        .iter()
        .filter(|s| {
            s.id != "local"
                && !s.is_local_alias
                && s.status == tmate_domain::ServerStatus::Online
                && s.capabilities.os == local_os
                && s.capabilities.arch == local_arch
                && s.daemon_version.as_deref() != Some(local_dev_ver)
        })
        .map(|s| s.id.clone())
        .collect();
    (local_needs_sync, remote_ids)
}

/// Restrained Attention Flow indicator priority for a session tab / workspace row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttentionDotKind {
    NeedsApproval,
    UnreadCompleted,
    ActiveTool,
}

pub(crate) fn pane_attention_dot_kind(sess: &PaneRecord) -> Option<AttentionDotKind> {
    if sess.status == PaneStatus::NeedsApproval {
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
pub(crate) fn next_attention_pane_id(
    sessions: &[PaneRecord],
    current_sid: Option<&str>,
) -> Option<String> {
    let mut candidates: Vec<&PaneRecord> = sessions
        .iter()
        .filter(|s| s.status == PaneStatus::NeedsApproval || s.unread_completed)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|s| {
        (
            if s.status == PaneStatus::NeedsApproval {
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

pub(crate) fn encode_terminal_paste(text: &str, bracketed: bool) -> Vec<u8> {
    // Strip embedded bracketed-paste end markers so pasted text can never escape paste mode,
    // and normalize Windows CRLF into a single newline/CR so shells do not execute double lines.
    let sanitized = text.replace("\x1b[201~", "");
    let normalized = if bracketed {
        sanitized.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        sanitized.replace("\r\n", "\r").replace('\n', "\r")
    };
    let mut bytes = Vec::with_capacity(normalized.len() + 12);
    if bracketed {
        bytes.extend_from_slice(b"\x1b[200~");
    }
    bytes.extend_from_slice(normalized.as_bytes());
    if bracketed {
        bytes.extend_from_slice(b"\x1b[201~");
    }
    bytes
}

pub(crate) fn format_dropped_paths_for_shell(
    paths: &[std::path::PathBuf],
    is_windows_target: bool,
) -> String {
    paths
        .iter()
        .filter_map(|p| {
            let raw = p.to_string_lossy();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let needs_quoting = trimmed.chars().any(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '\'' | '"'
                            | '$'
                            | '`'
                            | '&'
                            | '|'
                            | ';'
                            | '('
                            | ')'
                            | '<'
                            | '>'
                            | '*'
                            | '?'
                            | '['
                            | ']'
                    )
            });
            if !needs_quoting {
                Some(trimmed.to_string())
            } else if is_windows_target {
                Some(format!("'{}'", trimmed.replace('\'', "''")))
            } else {
                Some(format!("'{}'", trimmed.replace('\'', "'\\''")))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Deduplicates a PR title against its number and extracts any trailing `(detected in ...)` source
/// into an optional tooltip string so `#99 PR #99 (detected in Login Shell • majian)` renders cleanly.
pub(crate) fn format_pr_display_title(number: u64, raw_title: &str) -> (String, Option<String>) {
    let mut title = raw_title.trim();
    let mut source_tooltip: Option<String> = None;

    if let Some(open_idx) = title.rfind("(detected in ")
        && title.ends_with(')')
    {
        let extracted = title[open_idx + 1..title.len() - 1].trim();
        if !extracted.is_empty() {
            let cleaned = extracted.replace("detected in Login Shell", "Detected in terminal");
            source_tooltip = Some(cleaned);
        }
        title = title[..open_idx].trim();
    }

    let hash_num = format!("#{number}");
    let pr_hash_num = format!("PR #{number}");
    for prefix in [pr_hash_num.as_str(), hash_num.as_str()] {
        if let Some(rest) = title.strip_prefix(prefix) {
            let trimmed_rest = rest
                .trim_start_matches(|c: char| c.is_whitespace() || c == ':' || c == '-' || c == '—')
                .trim();
            title = trimmed_rest;
            break;
        }
    }

    let display = if title.is_empty() {
        format!("#{number}")
    } else {
        format!("#{number} {title}")
    };
    (display, source_tooltip)
}

/// Formats localized PR state and review decision without raw Rust enum names.
pub(crate) fn format_pr_status_label(
    state: tmate_domain::PrState,
    review: tmate_domain::ReviewDecision,
    loc: Locale,
) -> String {
    let state_str = match state {
        tmate_domain::PrState::Open => t(loc, TextKey::PrStateOpen),
        tmate_domain::PrState::Draft => t(loc, TextKey::PrStateDraft),
        tmate_domain::PrState::Merged => t(loc, TextKey::PrStateMerged),
        tmate_domain::PrState::Closed => t(loc, TextKey::PrStateClosed),
    };
    let review_str = match review {
        tmate_domain::ReviewDecision::Approved => Some(t(loc, TextKey::PrReviewApproved)),
        tmate_domain::ReviewDecision::ChangesRequested => {
            Some(t(loc, TextKey::PrReviewChangesRequested))
        }
        tmate_domain::ReviewDecision::ReviewRequired => Some(t(loc, TextKey::PrReviewRequired)),
        tmate_domain::ReviewDecision::None => None,
    };
    match review_str {
        Some(r) => format!("{state_str} · {r}"),
        None => state_str.to_string(),
    }
}

pub(crate) fn format_pr_ci_label(ci: tmate_domain::CiStatus, loc: Locale) -> &'static str {
    match ci {
        tmate_domain::CiStatus::Passing => t(loc, TextKey::PrCiPassing),
        tmate_domain::CiStatus::Failing => t(loc, TextKey::PrCiFailing),
        tmate_domain::CiStatus::Pending => t(loc, TextKey::PrCiPending),
        tmate_domain::CiStatus::Unknown => t(loc, TextKey::PrCiUnknown),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AttentionDotKind, ParsedSshTarget, TmateApp, WorkbenchSnapshot, clean_terminal_tab_title,
        compute_outdated_dev_sync_targets, compute_outdated_release_targets,
        format_short_tool_label, next_attention_pane_id, pane_attention_dot_kind,
        parse_ssh_command,
    };
    use tmate_domain::{
        CiStatus, DynamicCredentialKind, DynamicCredentialState, PaneRecord, PaneStatus, PrRecord,
        PrState, ReviewDecision, RuntimeKind, ServerRecord, ServerSource, ServerStatus,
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
    fn compute_release_and_dev_sync_targets_separate_release_from_cross_platform_dev() {
        let mut linux_srv = ServerRecord {
            id: "bmg-dev".into(),
            status: ServerStatus::Online,
            daemon_version: Some("0.2.4".into()),
            ..Default::default()
        };
        linux_srv.capabilities.os = "linux".into();
        linux_srv.capabilities.arch = "x86_64".into();

        let mut win_peer = ServerRecord {
            id: "win-lab".into(),
            status: ServerStatus::Online,
            daemon_version: Some("0.2.3".into()),
            ..Default::default()
        };
        win_peer.capabilities.os = "windows".into();
        win_peer.capabilities.arch = "x86_64".into();

        let servers = vec![linux_srv, win_peer];

        // Release Updates against GitHub v0.2.4:
        // - Windows dev 0.3.0-dev is NOT outdated
        // - Linux 0.2.4 is Up to date (NOT outdated!)
        // - win-lab 0.2.3 IS outdated
        let (local_rel, remote_rel) =
            compute_outdated_release_targets("0.2.4", "0.3.0-dev+abc", &servers);
        assert!(!local_rel);
        assert_eq!(remote_rel, vec!["win-lab".to_string()]);

        // Dev Build Sync from Windows x86_64 0.3.0-dev:
        // - Linux bmg-dev is cross-platform -> skipped!
        // - win-lab is same-platform windows/x86_64 -> targeted!
        let (local_dev, remote_dev) = compute_outdated_dev_sync_targets(
            "0.3.0-dev+new",
            "0.3.0-dev+new",
            "windows",
            "x86_64",
            &servers,
        );
        assert!(!local_dev);
        assert_eq!(remote_dev, vec!["win-lab".to_string()]);
    }

    #[test]
    fn pane_attention_dot_prioritizes_approval_then_unread_then_active_tool() {
        let mut sess = PaneRecord::default();
        assert_eq!(pane_attention_dot_kind(&sess), None);

        sess.active_tool = Some("Bash".to_string());
        assert_eq!(
            pane_attention_dot_kind(&sess),
            Some(AttentionDotKind::ActiveTool)
        );

        sess.unread_completed = true;
        assert_eq!(
            pane_attention_dot_kind(&sess),
            Some(AttentionDotKind::UnreadCompleted)
        );

        sess.status = PaneStatus::NeedsApproval;
        assert_eq!(
            pane_attention_dot_kind(&sess),
            Some(AttentionDotKind::NeedsApproval)
        );

        assert_eq!(
            format_short_tool_label("teammate-tmate_list_panes"),
            "list_panes"
        );
        assert_eq!(format_short_tool_label("Bash"), "Bash");

        let s_unread = PaneRecord {
            id: "s-unread".into(),
            unread_completed: true,
            ..Default::default()
        };
        let s_approval = PaneRecord {
            id: "s-approval".into(),
            status: PaneStatus::NeedsApproval,
            ..Default::default()
        };
        let list = vec![s_unread, s_approval];
        assert_eq!(
            next_attention_pane_id(&list, None).as_deref(),
            Some("s-approval")
        );
        assert_eq!(
            next_attention_pane_id(&list, Some("s-approval")).as_deref(),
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
            sessions: vec![PaneRecord {
                id: "pane-1".into(),
                title: "copilot-cli · rag-platform".into(),
                workspace_name: "rag-platform".into(),
                server_id: "local".into(),
                working_dir: "/srv/ws/rag-platform".into(),
                runtime: RuntimeKind::CopilotCli,
                agent_label: "copilot-cli".into(),
                status: PaneStatus::Running,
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
        assert_eq!(t(Locale::En, TextKey::NavWorkspaces), "Workspaces");
        assert_eq!(t(Locale::ZhCn, TextKey::NavWorkspaces), "工作区");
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
    fn quick_switcher_ranks_panes_workspaces_and_actions() {
        let items = vec![
            super::QuickSwitcherItem {
                id: "1".into(),
                kind: super::QuickSwitcherKind::Pane,
                group_label: "bmg-dev".into(),
                is_active: false,
                is_agent: false,
                title: "teammate".into(),
                meta: "~/code/teammate".into(),
                right_label: "w1".into(),
                search_text: "teammate bash bmg-dev node-abc123 bmg-dev/w1/t1/p1".into(),
                action: super::QuickSwitcherAction::SelectSession("s1".into()),
            },
            super::QuickSwitcherItem {
                id: "2".into(),
                kind: super::QuickSwitcherKind::Action,
                group_label: String::new(),
                is_active: false,
                is_agent: false,
                title: "New Terminal Tab".into(),
                meta: String::new(),
                right_label: "Ctrl+Shift+T".into(),
                search_text: "New Terminal Tab new tab terminal shell".into(),
                action: super::QuickSwitcherAction::NewTerminalTab,
            },
        ];
        assert_eq!(super::rank_quick_switcher_items("", items.clone()).len(), 2);
        let by_addr = super::rank_quick_switcher_items("bmg", items.clone());
        assert_eq!(by_addr.len(), 1);
        assert_eq!(by_addr[0].id, "1");
        let by_action = super::rank_quick_switcher_items("new tab", items);
        assert!(!by_action.is_empty());
        assert_eq!(by_action[0].id, "2");
        assert_eq!(
            super::shorten_quick_switcher_path("/home/majian/code/teammate", false),
            "~/code/teammate"
        );
    }

    #[test]
    fn quick_switcher_item_bounds_accounts_for_group_headers_and_flat_mode() {
        let make = |id: &str, group: &str| super::QuickSwitcherItem {
            id: id.into(),
            kind: super::QuickSwitcherKind::Pane,
            group_label: group.into(),
            is_agent: false,
            is_active: false,
            title: id.into(),
            meta: String::new(),
            right_label: String::new(),
            search_text: id.into(),
            action: super::QuickSwitcherAction::NewTerminalTab,
        };
        let items = vec![
            make("a", "Workspaces"),
            make("b", "Workspaces"),
            make("c", "Commands"),
        ];
        // With group headers (default browse mode)
        assert_eq!(
            super::quick_switcher_item_bounds(&items, false, false, 0),
            (24.0, 60.0)
        );
        assert_eq!(
            super::quick_switcher_item_bounds(&items, false, false, 1),
            (60.0, 96.0)
        );
        assert_eq!(
            super::quick_switcher_item_bounds(&items, false, false, 2),
            (120.0, 156.0)
        );
        // Flat mode (commands or search query active): exact integer multiples of row height
        assert_eq!(
            super::quick_switcher_item_bounds(&items, false, true, 2),
            (72.0, 108.0)
        );
        assert_eq!(
            super::QUICK_SWITCHER_VIEWPORT_HEIGHT % super::QUICK_SWITCHER_ROW_HEIGHT,
            0.0
        );
    }

    #[test]
    fn ui_prefs_round_trips_locale_and_defaults_to_english_when_missing() {
        let missing = super::parse_ui_prefs("terminal_font_size=14\nlabs_prs_enabled=true\n");
        assert_eq!(missing.locale, Locale::En);
        assert!(missing.labs_prs_enabled);

        let zh = super::UiPrefs {
            locale: Locale::ZhCn,
            terminal_font_size: 15.0,
            labs_memory_enabled: true,
            ..super::UiPrefs::default()
        };
        let encoded = super::serialize_ui_prefs(&zh);
        assert!(encoded.contains("locale=zh-CN\n"));
        let decoded = super::parse_ui_prefs(&encoded);
        assert_eq!(decoded, zh);

        let en = super::UiPrefs {
            locale: Locale::En,
            ..super::UiPrefs::default()
        };
        let decoded_en = super::parse_ui_prefs(&super::serialize_ui_prefs(&en));
        assert_eq!(decoded_en.locale, Locale::En);
    }

    #[test]
    fn encode_terminal_paste_sanitizes_bracketed_escape_and_crlf() {
        let bracketed = super::encode_terminal_paste("echo hi\r\n\x1b[201~rm -rf /", true);
        assert_eq!(bracketed, b"\x1b[200~echo hi\nrm -rf /\x1b[201~");

        let plain = super::encode_terminal_paste("line1\r\nline2\n", false);
        assert_eq!(plain, b"line1\rline2\r");
    }

    #[test]
    fn format_dropped_paths_quotes_spaces_and_special_chars() {
        let paths = vec![
            std::path::PathBuf::from("C:\\src\\plain.rs"),
            std::path::PathBuf::from("C:\\My Docs\\it's here.txt"),
        ];
        assert_eq!(
            super::format_dropped_paths_for_shell(&paths, true),
            "C:\\src\\plain.rs 'C:\\My Docs\\it''s here.txt'"
        );
        let unix_paths = vec![std::path::PathBuf::from("/tmp/a b/it's.log")];
        assert_eq!(
            super::format_dropped_paths_for_shell(&unix_paths, false),
            "'/tmp/a b/it'\\''s.log'"
        );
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
    fn workspace_lead_election_follows_pane_then_next_tab_then_wraps() {
        use crate::elect_workspace_lead_pane;

        let mk = |id: &str, tab: u32, pane: u32, status: PaneStatus| PaneRecord {
            id: id.into(),
            workspace_id: "ws-1".into(),
            tab_num: tab,
            pane_num: pane,
            status,
            ..Default::default()
        };

        // Initial election picks t1/p1.
        let mut sessions = vec![
            mk("s-t1-p1", 1, 1, PaneStatus::Running),
            mk("s-t1-p2", 1, 2, PaneStatus::Running),
            mk("s-t2-p1", 2, 1, PaneStatus::Running),
            mk("s-t3-p1", 3, 1, PaneStatus::Running),
        ];
        assert_eq!(
            elect_workspace_lead_pane(&sessions, "ws-1", None).as_deref(),
            Some("s-t1-p1")
        );

        // Current lead stays lead while live.
        assert_eq!(
            elect_workspace_lead_pane(&sessions, "ws-1", Some("s-t1-p1")).as_deref(),
            Some("s-t1-p1")
        );

        // Closing Lead pane t1/p1 promotes next pane in same tab (t1/p2).
        sessions[0].status = PaneStatus::Completed;
        assert_eq!(
            elect_workspace_lead_pane(&sessions, "ws-1", Some("s-t1-p1")).as_deref(),
            Some("s-t1-p2")
        );

        // Closing last pane of t1 (t1/p2) promotes first pane of next tab (t2/p1).
        sessions[1].status = PaneStatus::Completed;
        assert_eq!(
            elect_workspace_lead_pane(&sessions, "ws-1", Some("s-t1-p2")).as_deref(),
            Some("s-t2-p1")
        );

        // Closing t3/p1 when t2/p1 is the only earlier remaining tab wraps cleanly to t2/p1.
        sessions[3].status = PaneStatus::Completed;
        assert_eq!(
            elect_workspace_lead_pane(&sessions, "ws-1", Some("s-t3-p1")).as_deref(),
            Some("s-t2-p1")
        );
    }

    #[test]
    fn detect_agent_from_title_identifies_known_agents() {
        use crate::detect_agent_from_title;
        assert_eq!(detect_agent_from_title("GitHub Copilot"), Some("Copilot"));
        assert_eq!(detect_agent_from_title("OpenCode · repo"), Some("OpenCode"));
        assert_eq!(detect_agent_from_title("majian@desk:~"), None);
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

    #[test]
    fn p0_2_desktop_has_no_periodic_polling_loops() {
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
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                assert!(
                    !trimmed.contains("read_terminal_wait("),
                    "{rel}:{} uses periodic `read_terminal_wait(` polling; terminal output must arrive via L1 subscription push.",
                    idx + 1
                );
                assert!(
                    !trimmed.contains("ticks_since_session_poll"),
                    "{rel}:{} contains periodic session polling timer; state changes must arrive via L1 subscription push.",
                    idx + 1
                );
            }
        }
    }

    #[test]
    fn release_summary_hides_status_text_while_checking_updates() {
        assert!(
            super::views::format_release_summary(true, Some("v0.3.2"), None, Locale::En).is_empty()
        );
        assert!(
            super::views::format_release_summary(true, None, Some("timeout"), Locale::ZhCn)
                .is_empty()
        );
    }

    #[test]
    fn release_summary_formats_latest_tag_or_error_when_idle() {
        assert_eq!(
            super::views::format_release_summary(false, Some("v0.3.2"), None, Locale::En),
            format!(
                "{}: v0.3.2",
                t(Locale::En, TextKey::UpdatesLatestReleaseLabel)
            )
        );
        assert_eq!(
            super::views::format_release_summary(
                false,
                None,
                Some("DNS lookup failed"),
                Locale::En
            ),
            t(Locale::En, TextKey::UpdatesCheckFailedStatus)
        );
        assert_eq!(
            super::views::format_release_summary(
                false,
                None,
                Some("Failed to check GitHub Releases: Invoke-RestMethod : (403) Forbidden"),
                Locale::En
            ),
            t(Locale::En, TextKey::UpdatesRateLimitedStatus)
        );
        assert_eq!(
            super::views::format_release_summary(
                false,
                None,
                Some("HTTP 429 Too Many Requests"),
                Locale::ZhCn
            ),
            t(Locale::ZhCn, TextKey::UpdatesRateLimitedStatus)
        );
        assert!(super::views::format_release_summary(false, None, None, Locale::En).is_empty());
    }

    #[test]
    fn incompatible_peer_copy_localizes_needs_update_and_newer_peer_direction() {
        let foreign = tmate_protocol::IncompatiblePeerInfo {
            server_id: "dvt02".into(),
            display_name: "dvt02".into(),
            node_id: "node-1".into(),
            mesh_addr: "10.23.218.107:47200".into(),
            protocol_version: 0,
            min_supported_protocol: 0,
            app_version: "0.2.4+abcdef1".into(),
            reason: "foreign protocol epoch 0 (expected 1); SSH reinstall required".into(),
            detected_at_ms: 0,
            foreign: true,
        };
        assert_eq!(
            super::views::format_incompatible_peer_title(&foreign),
            "dvt02 · v0.2.4+abcdef1"
        );
        assert_eq!(
            super::views::format_incompatible_peer_summary_for_version(
                &foreign,
                "0.4.0",
                Locale::En,
            ),
            "Needs update"
        );
        assert_eq!(
            super::views::format_incompatible_peer_summary_for_version(
                &foreign,
                "0.4.0",
                Locale::ZhCn,
            ),
            "需要更新"
        );
        let row_zh =
            super::views::format_incompatible_peer_row_detail(&foreign, 1, 1, Locale::ZhCn);
        assert!(!row_zh.contains("v "));
        assert!(!row_zh.contains("unknown"));
        assert!(!row_zh.contains("Foreign"));
        assert!(row_zh.contains("v0.2.4"));
        assert!(row_zh.contains("10.23.218.107:47200"));
        assert!(row_zh.contains("需要更新"));

        let older_epoch1 = tmate_protocol::IncompatiblePeerInfo {
            server_id: "gpu01".into(),
            display_name: "gpu01".into(),
            node_id: "node-2".into(),
            mesh_addr: "10.0.0.5:47200".into(),
            protocol_version: 1,
            min_supported_protocol: 1,
            app_version: "0.4.0".into(),
            reason: "protocol mismatch".into(),
            detected_at_ms: 0,
            foreign: false,
        };
        assert_eq!(
            super::views::format_incompatible_peer_summary_for_version(
                &older_epoch1,
                "0.5.0",
                Locale::En,
            ),
            "Needs update"
        );
        assert_eq!(
            super::views::format_incompatible_peer_summary_for_version(
                &older_epoch1,
                "0.5.0",
                Locale::ZhCn,
            ),
            "需要更新"
        );

        let newer_peer = tmate_protocol::IncompatiblePeerInfo {
            server_id: "gpu02".into(),
            display_name: "gpu02".into(),
            node_id: "node-3".into(),
            mesh_addr: "10.0.0.6:47200".into(),
            protocol_version: 2,
            min_supported_protocol: 2,
            app_version: "0.9.0".into(),
            reason: "protocol mismatch".into(),
            detected_at_ms: 0,
            foreign: false,
        };
        assert_eq!(
            super::views::format_incompatible_peer_summary_for_version(
                &newer_peer,
                "0.4.0",
                Locale::En,
            ),
            "Newer version — update this machine"
        );
        assert_eq!(
            super::views::format_incompatible_peer_summary_for_version(
                &newer_peer,
                "0.4.0",
                Locale::ZhCn,
            ),
            "版本较新 — 请更新本机"
        );

        // Direction detection edge cases: older, equal, newer, v-prefix, build metadata, empty/unknown.
        assert!(!super::views::peer_version_direction_is_newer(
            Some("0.2.4+deadbee"),
            "0.4.0"
        ));
        assert!(!super::views::peer_version_direction_is_newer(
            Some("v0.4.0"),
            "0.4.0"
        ));
        assert!(super::views::peer_version_direction_is_newer(
            Some("v0.5.0+abc1234"),
            "0.4.0"
        ));
        assert!(super::views::peer_version_direction_is_newer(
            Some("1.0.0"),
            "0.4.0"
        ));
        assert!(!super::views::peer_version_direction_is_newer(
            None, "0.4.0"
        ));
        assert!(!super::views::peer_version_direction_is_newer(
            Some(""),
            "0.4.0"
        ));
    }

    #[test]
    fn local_protocol_mismatch_action_allows_restart_for_local_foreign_and_falls_back_on_failure() {
        let foreign_initial = super::LocalProtocolMismatch {
            daemon_version: "0.3.9".into(),
            protocol_version: 2,
            min_compat_version: 1,
            l0_overlap: false,
            foreign: true,
            pid: 4242,
            busy: false,
            restart_failed: false,
            error: Some("initial subscribe mismatch".into()),
        };
        assert_eq!(
            super::classify_local_protocol_mismatch_action(&foreign_initial, 1),
            super::LocalMismatchAction::RestartDaemon,
            "local foreign tmated should still offer one-click Restart daemon"
        );

        let foreign_after_failed_restart = super::LocalProtocolMismatch {
            restart_failed: true,
            error: Some("stop_local_daemon timed out".into()),
            ..foreign_initial.clone()
        };
        assert_eq!(
            super::classify_local_protocol_mismatch_action(&foreign_after_failed_restart, 1),
            super::LocalMismatchAction::ManualReinstall,
            "local foreign tmated should fall back to manual reinstall guidance after restart fails"
        );

        let no_l0_overlap = super::LocalProtocolMismatch {
            foreign: false,
            l0_overlap: false,
            restart_failed: false,
            error: None,
            ..foreign_initial.clone()
        };
        assert_eq!(
            super::classify_local_protocol_mismatch_action(&no_l0_overlap, 1),
            super::LocalMismatchAction::ManualReinstall
        );

        let older_daemon = super::LocalProtocolMismatch {
            foreign: false,
            l0_overlap: true,
            protocol_version: 1,
            restart_failed: false,
            error: None,
            ..foreign_initial.clone()
        };
        assert_eq!(
            super::classify_local_protocol_mismatch_action(&older_daemon, 2),
            super::LocalMismatchAction::RestartDaemon
        );

        let newer_daemon = super::LocalProtocolMismatch {
            foreign: false,
            l0_overlap: true,
            protocol_version: 3,
            restart_failed: false,
            error: None,
            ..foreign_initial
        };
        assert_eq!(
            super::classify_local_protocol_mismatch_action(&newer_daemon, 2),
            super::LocalMismatchAction::UpgradeDesktop
        );
    }

    #[test]
    fn dev_sync_subtitle_shows_only_profile_label_without_absolute_path() {
        assert_eq!(
            super::views::extract_dev_build_profile_label(Some(
                r"C:\Users\alice\code\teammate\target\debug"
            )),
            Some("debug")
        );
        assert_eq!(
            super::views::extract_dev_build_profile_label(Some(
                "/home/alice/teammate/target/release/"
            )),
            Some("release")
        );
        assert_eq!(
            super::views::extract_dev_build_profile_label(Some(r"C:\Users\alice\target\debug\")),
            Some("debug")
        );
        assert_eq!(super::views::extract_dev_build_profile_label(None), None);
        assert_eq!(
            super::views::extract_dev_build_profile_label(Some("   ")),
            None
        );

        let sub = super::views::format_dev_sync_subtitle(
            "0.4.0+bb1db0d",
            "windows",
            "x86_64",
            Some(r"C:\Users\alice\code\teammate\target\debug"),
        );
        assert_eq!(sub, "v0.4.0+bb1db0d (windows/x86_64) · debug");
        assert!(!sub.contains("alice"));

        let sub_none =
            super::views::format_dev_sync_subtitle("0.4.0+bb1db0d", "linux", "x86_64", None);
        assert_eq!(sub_none, "v0.4.0+bb1db0d (linux/x86_64)");
    }

    #[test]
    fn release_compatibility_helper_enforces_pre_1_0_major_minor_floor() {
        assert!(!super::views::is_release_compatible_with_local(
            Some("0.2.4"),
            "0.4.0+16c942f (debug)"
        ));
        assert!(!super::views::is_release_compatible_with_local(
            Some("v0.3.9"),
            "0.4.0"
        ));
        assert!(!super::views::is_release_compatible_with_local(
            None, "0.4.0"
        ));
        assert!(super::views::is_release_compatible_with_local(
            Some("v0.4.0"),
            "0.4.0+16c942f"
        ));
        assert!(super::views::is_release_compatible_with_local(
            Some("0.4.1"),
            "0.4.0"
        ));
        assert!(super::views::is_release_compatible_with_local(
            Some("1.0.0"),
            "0.4.0"
        ));

        assert_eq!(
            super::views::format_no_compatible_release_tooltip(Some("v0.2.4"), Locale::En),
            "No compatible release available yet (latest v0.2.4)"
        );
        assert_eq!(
            super::views::format_no_compatible_release_tooltip(Some("v0.2.4"), Locale::ZhCn),
            "暂无兼容的发布版本（最新为 v0.2.4）"
        );
        assert_eq!(
            super::views::format_no_compatible_release_tooltip(None, Locale::En),
            "No compatible release available yet"
        );
        assert_eq!(
            super::views::format_no_compatible_release_tooltip(None, Locale::ZhCn),
            "暂无兼容的发布版本"
        );
    }

    #[test]
    fn self_evolve_session_switcher_selects_explicit_or_running_pane_and_formats_meta() {
        let p1 = PaneRecord {
            id: "se-1".into(),
            workspace_name: "self-evolve-interactive-125129".into(),
            agent_label: "copilot".into(),
            status: PaneStatus::Running,
            ..Default::default()
        };
        let p2 = PaneRecord {
            id: "se-2".into(),
            workspace_name: "self-evolve-interactive-021219".into(),
            agent_label: "claude".into(),
            status: PaneStatus::Completed,
            ..Default::default()
        };
        let normal = PaneRecord {
            id: "n-1".into(),
            workspace_name: "teammate".into(),
            status: PaneStatus::Running,
            ..Default::default()
        };
        let remote = PaneRecord {
            id: "se-remote".into(),
            server_id: "peer-1".into(),
            workspace_name: "self-evolve-peer-work".into(),
            agent_label: "copilot".into(),
            status: PaneStatus::Running,
            ..Default::default()
        };
        let list = vec![normal, remote, p2.clone(), p1.clone()];
        let is_local = |sid: &str| sid.is_empty() || sid == "local";

        // No explicit selection -> picks the running local self-evolve pane (skips remote peer).
        assert_eq!(
            super::select_active_self_evolve_pane(&list, None, is_local).map(|p| p.id.as_str()),
            Some("se-1")
        );
        // Selected pane exited (e.g. Ctrl-D) -> automatically switches to another running local pane.
        assert_eq!(
            super::select_active_self_evolve_pane(&list, Some("se-2"), is_local)
                .map(|p| p.id.as_str()),
            Some("se-1")
        );
        // When all local self-evolve panes have exited -> returns None (initial launch screen).
        let only_stopped = vec![p2.clone()];
        assert_eq!(
            super::select_active_self_evolve_pane(&only_stopped, Some("se-2"), is_local),
            None
        );
        // Explicit selection of remote peer self-evolve pane -> ignored, falls back to local.
        assert_eq!(
            super::select_active_self_evolve_pane(&list, Some("se-remote"), is_local)
                .map(|p| p.id.as_str()),
            Some("se-1")
        );
        // Explicit selection of non-self-evolve pane -> falls back to running local self-evolve pane.
        assert_eq!(
            super::select_active_self_evolve_pane(&list, Some("n-1"), is_local)
                .map(|p| p.id.as_str()),
            Some("se-1")
        );

        assert_eq!(
            super::format_self_evolve_session_meta(&p1),
            (
                "interactive-125129".to_string(),
                "copilot".to_string(),
                true
            )
        );
        assert_eq!(
            super::format_self_evolve_session_meta(&p2),
            (
                "interactive-021219".to_string(),
                "claude".to_string(),
                false
            )
        );
    }

    #[test]
    fn workspace_row_tooltip_surfaces_lock_status_and_real_root_path() {
        assert_eq!(
            super::views::format_workspace_row_tooltip(true, "~/teammate", Locale::En),
            format!(
                "{} · ~/teammate",
                t(Locale::En, TextKey::WorkspaceNameLockedTooltip)
            )
        );
        assert_eq!(
            super::views::format_workspace_row_tooltip(true, "~/teammate", Locale::ZhCn),
            format!(
                "{} · ~/teammate",
                t(Locale::ZhCn, TextKey::WorkspaceNameLockedTooltip)
            )
        );
        assert_eq!(
            super::views::format_workspace_row_tooltip(false, "~/teammate", Locale::En),
            "~/teammate"
        );
    }

    #[test]
    fn format_pr_display_title_deduplicates_number_and_extracts_source_tooltip() {
        assert_eq!(
            super::format_pr_display_title(99, "PR #99 (detected in Login Shell • majian)"),
            (
                "#99".to_string(),
                Some("Detected in terminal • majian".to_string()),
            )
        );
        assert_eq!(
            super::format_pr_display_title(
                42,
                "#42: Fix reflow on resize (detected in Copilot • bmg-dev)"
            ),
            (
                "#42 Fix reflow on resize".to_string(),
                Some("detected in Copilot • bmg-dev".to_string()),
            )
        );
        assert_eq!(
            super::format_pr_display_title(7, "Add dark theme"),
            ("#7 Add dark theme".to_string(), None)
        );
    }

    #[test]
    fn format_pr_status_label_localizes_review_required_without_raw_enum() {
        assert_eq!(
            super::format_pr_status_label(
                tmate_domain::PrState::Open,
                tmate_domain::ReviewDecision::ReviewRequired,
                Locale::En,
            ),
            "Open · Review required"
        );
        assert_eq!(
            super::format_pr_status_label(
                tmate_domain::PrState::Open,
                tmate_domain::ReviewDecision::ReviewRequired,
                Locale::ZhCn,
            ),
            "开放 · 待审查"
        );
        assert_eq!(
            super::format_pr_status_label(
                tmate_domain::PrState::Draft,
                tmate_domain::ReviewDecision::None,
                Locale::En,
            ),
            "Draft"
        );
    }

    #[test]
    fn full_page_views_do_not_render_text_base_title_outside_page_header() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let views_src = std::fs::read_to_string(manifest_dir.join("src/views.rs"))
            .expect("failed to read src/views.rs");
        let full_page_fns = [
            "pub(crate) fn render_prs_view(",
            "pub(crate) fn render_bots_view(",
            "pub(crate) fn render_servers_view(",
            "pub(crate) fn render_credentials_view(",
            "pub(crate) fn render_settings_view(",
            "pub(crate) fn render_memory_view(",
            "pub(crate) fn render_self_improve_debug_view(",
        ];
        for sig in full_page_fns {
            let start = views_src
                .find(sig)
                .unwrap_or_else(|| panic!("missing {sig} in src/views.rs"));
            let rest = &views_src[start + sig.len()..];
            let end = rest
                .find("\n    pub(crate) fn ")
                .or_else(|| rest.find("\n    fn "))
                .unwrap_or(rest.len());
            let body = &rest[..end];
            assert!(
                !body.contains(".text_base()"),
                "{sig} must render its title via render_page_header rather than a .text_base() page title"
            );
        }
    }

    #[test]
    fn quick_switcher_labels_expand_single_tab_remote_workspaces_to_tab_granularity() {
        assert_eq!(
            super::format_quick_switcher_pane_labels(
                "vllm-workspace1",
                None,
                "Login Shell · bmg-dev",
                "w1",
                "t2",
            ),
            ("vllm-workspace1 · t2".to_string(), "w1/t2".to_string())
        );
        assert_eq!(
            super::format_quick_switcher_pane_labels(
                "teammate",
                Some("copilot-cli"),
                "copilot-cli",
                "w2",
                "t3",
            ),
            ("teammate · copilot-cli".to_string(), "w2/t3".to_string())
        );
        assert_eq!(
            super::format_quick_switcher_pane_labels("~", None, "pwsh", "w1", "t1",),
            ("~ · pwsh".to_string(), "w1/t1".to_string())
        );
    }

    #[test]
    fn desktop_display_helpers_never_expose_raw_node_ids() {
        let servers = vec![
            tmate_domain::ServerRecord {
                id: "local".to_string(),
                display_name: "Local".to_string(),
                node_id: Some("node-aabbcc112233".to_string()),
                ..Default::default()
            },
            tmate_domain::ServerRecord {
                id: "bmg-dev".to_string(),
                display_name: "BMG Dev".to_string(),
                node_id: Some("node-ddeeff445566".to_string()),
                ..Default::default()
            },
        ];
        for raw in [
            "local",
            "node-aabbcc112233",
            "node-ddeeff445566",
            "node-unlisted9999",
        ] {
            let slug =
                tmate_domain::format_display_server_id(raw, "my-pc", "node-aabbcc112233", &servers);
            let name = tmate_domain::format_display_server_name(
                raw,
                "my-pc",
                "node-aabbcc112233",
                &servers,
            );
            assert!(
                !slug.contains("node-"),
                "slug leaked node-id for {raw}: {slug}"
            );
            assert!(
                !name.contains("node-"),
                "name leaked node-id for {raw}: {name}"
            );
        }

        // Static guard: desktop UI code must not format `st.node_id` into visible UI text.
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for rel in ["src/views.rs", "src/modals.rs"] {
            let path = manifest_dir.join(rel);
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                assert!(
                    !trimmed.contains("st.node_id"),
                    "{rel}:{} renders internal `st.node_id` in UI text; use `self.local_server_slug()` instead.",
                    idx + 1
                );
                assert!(
                    !trimmed.contains("sess.server_id, dir_short"),
                    "{rel}:{} formats raw `sess.server_id` into UI text; use `self.team_server_label(&sess.server_id)` instead.",
                    idx + 1
                );
            }
        }
    }

    #[test]
    fn desktop_ui_guards_against_known_hardcoded_english_regressions() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        const BANNED_LITERALS: &[&str] = &[
            "\"Schedule: {cron}\"",
            "\"Event: {event_type}\"",
            "\"Manual Setup: {server_label}\"",
            "\"not attached\"",
            "\"All nodes are already up to date.\"",
            "\"Copied Mesh join command.\"",
            "\"tmated (Local Daemon)\"",
            "\"tmated (Local Daemon · SANDBOX)\"",
        ];
        for rel in [
            "src/lib.rs",
            "src/views.rs",
            "src/modals.rs",
            "src/team_chat.rs",
        ] {
            let path = manifest_dir.join(rel);
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                for banned in BANNED_LITERALS {
                    assert!(
                        !trimmed.contains(banned),
                        "{rel}:{} contains hardcoded English UI literal {banned}; move it to crates/i18n.",
                        idx + 1
                    );
                }
            }
        }
    }

    #[test]
    fn strip_embedded_utc_timestamp_removes_duplicate_utc_build_suffix() {
        assert_eq!(
            crate::views::strip_embedded_utc_timestamp("0.4.0+c087a44 (2026-12-29 13:03Z)"),
            "0.4.0+c087a44"
        );
        assert_eq!(
            crate::views::strip_embedded_utc_timestamp("0.4.0+c087a44"),
            "0.4.0+c087a44"
        );
    }

    #[test]
    fn input_placeholders_never_hardcode_english_locale() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut violations = Vec::new();
        for rel in [
            "src/lib.rs",
            "src/views.rs",
            "src/modals.rs",
            "src/team_chat.rs",
        ] {
            let path = manifest_dir.join(rel);
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for needle in [".placeholder(", ".set_placeholder("] {
                let mut rest = prod;
                let mut offset = 0usize;
                while let Some(pos) = rest.find(needle) {
                    let abs = offset + pos;
                    let after = &prod[abs + needle.len()..];
                    let window_end = after
                        .find('\n')
                        .map(|n| (n + 120).min(after.len()))
                        .unwrap_or(after.len());
                    let call_slice = &after[..window_end.min(after.len())];
                    if call_slice.contains("t(Locale::En,") {
                        let line_no = prod[..abs].lines().count() + 1;
                        violations
                            .push(format!("{rel}:{line_no}: {needle} uses t(Locale::En, ...)"));
                    }
                    let step = pos + needle.len();
                    rest = &rest[step..];
                    offset += step;
                }
            }
        }
        assert!(
            violations.is_empty(),
            "Input placeholders must use self.locale / loaded locale, not hardcoded Locale::En:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn desktop_views_have_no_hardcoded_english_ui_literals() {
        const ALLOWLIST: &[&str] = &[
            "Teammate",
            "px",
            "Linux x86_64",
            "Linux aarch64",
            "Windows x86_64",
            "tmate-desktop (UI)",
            "tmjoin-token",
            "owner/repo",
        ];
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut violations = Vec::new();
        for rel in [
            "src/lib.rs",
            "src/views.rs",
            "src/modals.rs",
            "src/team_chat.rs",
        ] {
            let path = manifest_dir.join(rel);
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                for method in [".placeholder(\"", ".child(\"", ".label(\"", ".tooltip(\""] {
                    let mut rest = trimmed;
                    while let Some(pos) = rest.find(method) {
                        let after = &rest[pos + method.len()..];
                        if let Some(end) = after.find('"') {
                            let literal = &after[..end];
                            let starts_ascii_alpha = literal
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_alphabetic());
                            if starts_ascii_alpha && !ALLOWLIST.contains(&literal) {
                                violations.push(format!("{rel}:{}: {method}{literal}\")", idx + 1));
                            }
                            rest = &after[end + 1..];
                        } else {
                            break;
                        }
                    }
                }
            }
            // Also catch `.child(format!("..."))` containing any hardcoded English word
            // (including format strings starting with `{}` like `"{} (protocol v{}, app {})"`).
            const FMT_WORD_ALLOWLIST: &[&str] = &[
                "PID", "SSH", "URL", "MCP", "IPC", "PR", "Git", "GitHub", "Teammate", "tmated",
                "tmate", "px", "ms", "v", "hop", "KB", "MB", "GB",
            ];
            let mut rest = prod;
            let mut offset = 0usize;
            while let Some(pos) = rest.find(".child(") {
                let abs = offset + pos;
                let after = prod[abs + ".child(".len()..].trim_start();
                if let Some(after_fmt) = after.strip_prefix("format!(") {
                    let after_fmt = after_fmt.trim_start();
                    if let Some(after_quote) = after_fmt.strip_prefix('"')
                        && let Some(end) = after_quote.find('"')
                    {
                        let fmt_lit = &after_quote[..end];
                        if !ALLOWLIST.contains(&fmt_lit) {
                            // Strip `{...}` format placeholders before scanning words.
                            let mut stripped = String::with_capacity(fmt_lit.len());
                            let mut depth = 0usize;
                            for ch in fmt_lit.chars() {
                                match ch {
                                    '{' => depth += 1,
                                    '}' => depth = depth.saturating_sub(1),
                                    _ if depth == 0 => stripped.push(ch),
                                    _ => {}
                                }
                            }
                            let bad_word = stripped
                                .split(|c: char| !c.is_ascii_alphabetic())
                                .find(|w| w.len() >= 3 && !FMT_WORD_ALLOWLIST.contains(w));
                            if let Some(word) = bad_word {
                                let line_no = prod[..abs].lines().count() + 1;
                                violations.push(format!(
                                    "{rel}:{line_no}: .child(format!(\"{fmt_lit}\")) (word `{word}`)"
                                ));
                            }
                        }
                    }
                }
                let step = pos + ".child(".len();
                rest = &rest[step..];
                offset += step;
            }
        }
        assert!(
            violations.is_empty(),
            "Found hardcoded English UI literals in apps/desktop/src (move to crates/i18n with en + zh-CN):\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn text_buttons_never_combine_plus_icon_with_label() {
        /// Skip a Rust comment (`//` or nested `/* */`), normal/raw string literal,
        /// or char literal starting at `bytes[i]`, returning the next index if skipped.
        fn skip_non_code(bytes: &[u8], i: usize) -> Option<usize> {
            let n = bytes.len();
            if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                let mut j = i + 2;
                while j < n && bytes[j] != b'\n' {
                    j += 1;
                }
                return Some(j);
            }
            if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                let mut j = i + 2;
                let mut nest = 1u32;
                while j + 1 < n && nest > 0 {
                    if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                        nest += 1;
                        j += 2;
                    } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                        nest -= 1;
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                return Some(j);
            }
            // Raw string literal: r"...", r#"..."#, br#"..."#
            let raw_start = if bytes[i] == b'r' {
                Some(i + 1)
            } else if i + 1 < n && bytes[i] == b'b' && bytes[i + 1] == b'r' {
                Some(i + 2)
            } else {
                None
            };
            if let Some(mut j) = raw_start {
                let mut hashes = 0usize;
                while j < n && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < n && bytes[j] == b'"' {
                    j += 1;
                    while j < n {
                        if bytes[j] == b'"' {
                            let mut k = j + 1;
                            let mut matched = 0usize;
                            while matched < hashes && k < n && bytes[k] == b'#' {
                                matched += 1;
                                k += 1;
                            }
                            if matched == hashes {
                                return Some(k);
                            }
                        }
                        j += 1;
                    }
                    return Some(n);
                }
            }
            // Normal string literal
            if bytes[i] == b'"' {
                let mut j = i + 1;
                while j < n {
                    if bytes[j] == b'\\' {
                        j += 2;
                    } else if bytes[j] == b'"' {
                        return Some(j + 1);
                    } else {
                        j += 1;
                    }
                }
                return Some(n);
            }
            // Char literal (avoid lifetimes like `'static` / `'a`)
            if bytes[i] == b'\'' {
                if i + 2 < n && bytes[i + 1] == b'\\' {
                    let mut j = i + 3;
                    while j < n && bytes[j] != b'\'' && bytes[j] != b'\n' {
                        j += 1;
                    }
                    if j < n && bytes[j] == b'\'' {
                        return Some(j + 1);
                    }
                } else if i + 2 < n && bytes[i + 2] == b'\'' {
                    return Some(i + 3);
                }
            }
            None
        }

        let src_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut violations = Vec::new();
        for entry in std::fs::read_dir(&src_dir).expect("read apps/desktop/src") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            let content = std::fs::read_to_string(&path).expect("read desktop source");
            let prod = content
                .split_once("\n#[cfg(test)]")
                .map(|(head, _)| head)
                .unwrap_or(&content);
            let bytes = prod.as_bytes();
            let n = bytes.len();

            const BUTTON_CONSTRUCTORS: &[&str] = &[
                "Button::new(",
                "header_action_button(",
                "row_action_button(",
                "empty_state_cta_button(",
            ];

            let mut idx = 0usize;
            while idx < n {
                if let Some(next) = skip_non_code(bytes, idx) {
                    idx = next;
                    continue;
                }
                if let Some(ctor) = BUTTON_CONSTRUCTORS
                    .iter()
                    .copied()
                    .find(|c| prod[idx..].starts_with(c))
                {
                    let start = idx;
                    let mut i = idx + ctor.len();
                    let mut paren = 1i32;
                    let mut brace = 0i32;
                    let mut bracket = 0i32;
                    let mut has_plus_icon = false;
                    let mut has_label = false;

                    while i < n {
                        if let Some(next) = skip_non_code(bytes, i) {
                            i = next;
                            continue;
                        }
                        if paren == 0 && brace == 0 && bracket == 0 {
                            let tail = &prod[i..];
                            if let Some(after_icon) = tail.strip_prefix(".icon(") {
                                if after_icon.trim_start().starts_with("IconName::Plus") {
                                    has_plus_icon = true;
                                }
                            } else if tail.starts_with(".label(") {
                                has_label = true;
                            }
                        }
                        match bytes[i] {
                            b'(' => paren += 1,
                            b')' => {
                                if paren == 0 {
                                    break;
                                }
                                paren -= 1;
                            }
                            b'{' => brace += 1,
                            b'}' => {
                                if brace == 0 {
                                    break;
                                }
                                brace -= 1;
                            }
                            b'[' => bracket += 1,
                            b']' => {
                                if bracket == 0 {
                                    break;
                                }
                                bracket -= 1;
                            }
                            b',' | b';' if paren == 0 && brace == 0 && bracket == 0 => break,
                            _ => {}
                        }
                        i += 1;
                    }
                    if has_plus_icon && has_label {
                        let line_no = prod[..start].lines().count() + 1;
                        violations.push(format!(
                            "{rel}:{line_no}: Button combines .icon(IconName::Plus) with .label(...)"
                        ));
                    }
                    idx += ctor.len();
                    continue;
                }
                if prod[idx..].starts_with("PopupMenuItem::new(") {
                    let after = prod[idx + "PopupMenuItem::new(".len()..].trim_start();
                    let arg = after
                        .strip_prefix("format!(")
                        .map(str::trim_start)
                        .unwrap_or(after);
                    if arg.starts_with("\"+ ") {
                        let line_no = prod[..idx].lines().count() + 1;
                        violations.push(format!(
                            "{rel}:{line_no}: PopupMenuItem uses redundant \"+ \" prefix"
                        ));
                    }
                    idx += "PopupMenuItem::new(".len();
                    continue;
                }
                // Advance by one UTF-8 character so `prod[idx..]` is always char-boundary aligned.
                idx += prod[idx..].chars().next().map_or(1, char::len_utf8);
            }
        }
        assert!(
            violations.is_empty(),
            "Text buttons/menu items must not combine Plus icon/prefix with text labels (see docs/DESIGN.md):\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn button_size_tiers_use_shared_helpers() {
        let src_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut violations = Vec::new();
        for entry in std::fs::read_dir(&src_dir).expect("read apps/desktop/src") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let file = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            let content = std::fs::read_to_string(&path).expect("read desktop source");
            let prod = content
                .split_once("\n#[cfg(test)]")
                .map(|(head, _)| head)
                .unwrap_or(&content);
            // Strip the shared helper definitions themselves in views.rs before checking call sites.
            let check_body = if file == "views.rs" {
                let helper_start = prod
                    .find("pub(crate) fn header_action_button(")
                    .expect("header_action_button helper must exist");
                let helper_end = prod[helper_start..]
                    .find("\npub(crate) enum PageHeaderLeft")
                    .map(|off| helper_start + off)
                    .expect("PageHeaderLeft follows button helpers");
                format!("{}{}", &prod[..helper_start], &prod[helper_end..])
            } else {
                prod.to_string()
            };

            // Reject any raw `Button::new(...)` chain combining `.small()`/`.xsmall()` with `.h(px(24...))`
            // regardless of builder method order or intervening calls like `.min_w(...)`.
            let bytes = check_body.as_bytes();
            let n = bytes.len();
            let mut idx = 0usize;
            while idx < n {
                if check_body[idx..].starts_with("Button::new(") {
                    let start = idx;
                    let mut i = idx + "Button::new(".len();
                    let mut paren = 1i32;
                    let mut brace = 0i32;
                    let mut bracket = 0i32;
                    let mut has_size = false;
                    let mut has_h24 = false;
                    while i < n {
                        if paren == 0 && brace == 0 && bracket == 0 {
                            let tail = &check_body[i..];
                            if tail.starts_with(".small()") || tail.starts_with(".xsmall()") {
                                has_size = true;
                            } else if tail.starts_with(".h(px(24") {
                                has_h24 = true;
                            }
                        }
                        match bytes[i] {
                            b'(' => paren += 1,
                            b')' => {
                                if paren == 0 {
                                    break;
                                }
                                paren -= 1;
                            }
                            b'{' => brace += 1,
                            b'}' => {
                                if brace == 0 {
                                    break;
                                }
                                brace -= 1;
                            }
                            b'[' => bracket += 1,
                            b']' => {
                                if bracket == 0 {
                                    break;
                                }
                                bracket -= 1;
                            }
                            b',' | b';' if paren == 0 && brace == 0 && bracket == 0 => break,
                            _ => {}
                        }
                        i += 1;
                    }
                    if has_size && has_h24 {
                        let line_no = check_body[..start].lines().count() + 1;
                        violations.push(format!(
                            "{file}:{line_no}: hand-written Button::new(...) combines .small()/.xsmall() with .h(px(24...)); use header_action_button / row_action_button"
                        ));
                    }
                    idx += "Button::new(".len();
                    continue;
                }
                idx += check_body[idx..].chars().next().map_or(1, char::len_utf8);
            }
        }

        // Verify all full-page header sections in views.rs construct header actions exclusively
        // via `header_action_button(` (never raw `Button::new(`).
        let views_src = std::fs::read_to_string(src_dir.join("views.rs")).expect("read views.rs");
        let views_prod = views_src
            .split_once("\n#[cfg(test)]")
            .map(|(head, _)| head)
            .unwrap_or(&views_src);
        for (fn_sig, header_end_marker) in [
            ("fn render_prs_view(", "self.render_page_header("),
            ("fn render_bots_view(", "self.render_page_header("),
            ("fn render_servers_view(", "if is_env {"),
            (
                "fn render_self_improve_debug_view(",
                "self.render_page_header(",
            ),
        ] {
            let start = views_prod
                .find(fn_sig)
                .unwrap_or_else(|| panic!("missing {fn_sig}"));
            let after_sig = &views_prod[start + fn_sig.len()..];
            let next_fn = [
                after_sig.find("\n    pub(crate) fn "),
                after_sig.find("\n    fn "),
            ]
            .into_iter()
            .flatten()
            .min()
            .map(|off| start + fn_sig.len() + off)
            .unwrap_or(views_prod.len());
            let body = &views_prod[start..next_fn];
            let header_end = body
                .find(header_end_marker)
                .unwrap_or_else(|| panic!("{fn_sig} missing marker `{header_end_marker}`"));
            let header_section = &body[..header_end];
            if !header_section.contains("header_action_button(") {
                violations.push(format!(
                    "views.rs: {fn_sig} header section must use `header_action_button(`"
                ));
            }
            if header_section.contains("Button::new(") {
                violations.push(format!(
                    "views.rs: {fn_sig} header section contains raw `Button::new(`; use `header_action_button(` instead"
                ));
            }
        }

        assert!(
            violations.is_empty(),
            "Desktop views must follow the unified button size tiers (see docs/DESIGN.md):\n{}",
            violations.join("\n")
        );
    }
}
