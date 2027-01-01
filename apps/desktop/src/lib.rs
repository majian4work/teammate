//! Dark-first GPUI + `gpui-kit` desktop workbench UI for Teammate.
//!
//! Strictly follows `gpui-kit-design-guides`:
//! - All colors, borders, and radii read from `cx.theme()` (zero raw hex/RGB literals).
//! - Single session list ownership in the left sidebar (no duplicate top session tab bar).
//! - Native Markdown / HTML / Diff / Code preview via `gpui-kit` (zero WebView/Chromium).
//! - Communicates exclusively through `tmate-client` (zero dependency on `server-core`/`storage`).

extern crate gpui_kit as gpui;

mod agent_icons;
pub mod ansi;
mod app;
pub use app::flush_ui_prefs;
pub(crate) mod keymap;
mod modals;
mod team_chat;
pub mod theme;
mod views;
pub mod window_state;

pub(crate) use agent_icons::agent_icon;
pub use agent_icons::{AGENT_ICON_PATHS, load_agent_icon_asset};

pub(crate) use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputEvent, InputState, TextareaState},
    theme::{Theme, ThemeMode},
    v_flex,
};
pub(crate) use gpui_kit::*;
pub(crate) use std::cell::Cell;
pub(crate) use std::collections::BTreeMap;
pub(crate) use std::rc::Rc;
pub(crate) use std::sync::Arc;
pub(crate) use std::time::Duration;
pub(crate) use tmate_client::TmateClient;
pub(crate) use tmate_domain::{
    ApprovalItem, AuditEntry, BotRule, BotRun, BotTrigger, DynamicCredentialKind, PaneRecord,
    PaneStatus, RuntimeKind, ServerRecord, WorkspaceRecord, new_id,
};
pub(crate) use tmate_i18n::{Locale, TextKey, t};
pub(crate) use tmate_protocol::{
    BootstrapPlanSummary, CredentialCatalogView, DaemonStatus, RemoteBootstrapOutcome,
    RemoteSshProbeResult, RepoDiffFile, SelfEvolvePlanView, UpdateSource, WorkspaceFileEntry,
};
pub(crate) use tmate_term::{
    GridPoint, HoveredLink, MouseButtonCode, SearchMatch, SelectionRange, TermGrid, TerminalLayout,
    encode_mouse_event,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Sessions,
    TeamChat,
    Bots,
    Servers,
    Settings,
    SelfImproveDebug,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveFileWatch {
    pub workspace_id: String,
    pub working_dir: String,
    pub server_id: Option<String>,
    pub rel_dir: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightInspectorTab {
    Files,
    Changes,
    Todo,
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
    Shortcuts,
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
    RenameTeamMemberAlias {
        team_id: String,
        workspace_id: String,
        pane_id: Option<String>,
        server_id: String,
    },
    RenameServer {
        server_id: String,
    },
    ServerEnv {
        server_id: String,
        display_name: String,
    },
    IncompatibleEntities,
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
    SplitPaneRight,
    SplitPaneDown,
    FocusNextPane,
    TogglePaneZoom,
    CloseActivePane,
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
    OpenInspectorTodo,
    OpenTeamChat,
    OpenServersNodes,
    OpenServersEnvironment,
    OpenAddMachineModal,
    OpenPairMeshModal,
    CheckUpdates,
    OpenSettings,
    SwitchLanguage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuickSwitcherItem {
    pub(crate) id: String,
    pub(crate) kind: QuickSwitcherKind,
    pub(crate) group_label: String,
    pub(crate) is_active: bool,
    pub(crate) agent_name: Option<String>,
    pub(crate) title: String,
    pub(crate) meta: String,
    pub(crate) right_label: String,
    pub(crate) search_text: String,
    /// Structured addresses (e.g. `server/wN/tY/pZ`, `wN/tY`) that an exact, case-insensitive
    /// query hit ranks above every fuzzy match.
    pub(crate) exact_keys: Vec<String>,
    pub(crate) action: QuickSwitcherAction,
}

pub(crate) fn shorten_quick_switcher_path(raw: &str, is_local: bool) -> String {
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
    // `(exact address hit, fuzzy score)`: an exact address always outranks a closer-looking
    // subsequence (e.g. `worker/w9/t1/p1` vs `worker/w19/t1/p1`).
    let mut scored: Vec<((bool, i32), usize, QuickSwitcherItem)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let exact = item
                .exact_keys
                .iter()
                .any(|k| k.eq_ignore_ascii_case(trimmed));
            let best = fuzzy_match_score(trimmed, &item.title)
                .map(|s| s + 20)
                .into_iter()
                .chain(fuzzy_match_score(trimmed, &item.search_text))
                .max();
            let best = if exact { best.unwrap_or(0) } else { best? };
            Some(((exact, best), idx, item))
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
pub(crate) struct TerminalPaneContextMenu {
    pub(crate) pane_id: String,
    pub(crate) position: Point<Pixels>,
}

#[derive(Debug, Clone)]
pub(crate) struct SplitDragState {
    pub(crate) workspace_id: String,
    pub(crate) tab_num: u32,
    pub(crate) path: Vec<bool>,
    pub(crate) direction: tmate_domain::SplitDirection,
    pub(crate) start_pos: Point<Pixels>,
    pub(crate) start_ratio_milli: u16,
    pub(crate) current_ratio_milli: u16,
    pub(crate) container_extent_px: f32,
    pub(crate) base_root: tmate_domain::LayoutNode,
    pub(crate) expected_revision: Option<u64>,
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
        raw_detail: String,
        details_expanded: bool,
        copied: bool,
        is_update: bool,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum AddServerVerifyState {
    #[default]
    Idle,
    Verifying,
    Failed {
        friendly_error: String,
        raw_detail: String,
        details_expanded: bool,
        copied: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingConnectState {
    Connecting,
    Failed {
        friendly_error: String,
        raw_detail: String,
        details_expanded: bool,
        copied: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingConnectCard {
    pub(crate) server_id: String,
    pub(crate) display_label: String,
    pub(crate) ssh_summary: Option<String>,
    pub(crate) is_update: bool,
    /// Server status observed when a failure was recorded so snapshot reconciliation
    /// can drop stale failure cards once the server recovers or transitions state.
    pub(crate) recorded_status: Option<tmate_domain::ServerStatus>,
    pub(crate) state: PendingConnectState,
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

pub(crate) fn ui_prefs_path() -> Option<std::path::PathBuf> {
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
pub(crate) struct UiPrefs {
    locale: Locale,
    terminal_font_size: f32,
    session_group_aliases: BTreeMap<String, String>,
    labs_bots_enabled: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            locale: Locale::En,
            terminal_font_size: DEFAULT_TERMINAL_FONT_SIZE,
            session_group_aliases: BTreeMap::new(),
            labs_bots_enabled: false,
        }
    }
}

pub(crate) fn locale_to_pref_str(locale: Locale) -> &'static str {
    match locale {
        Locale::En => "en",
        Locale::ZhCn => "zh-CN",
    }
}

pub(crate) fn parse_locale_pref(raw: &str) -> Locale {
    match raw.trim().to_ascii_lowercase().as_str() {
        "zh-cn" | "zh_cn" | "zh" => Locale::ZhCn,
        _ => Locale::En,
    }
}

pub(crate) fn parse_ui_prefs(raw: &str) -> UiPrefs {
    let mut prefs = UiPrefs::default();
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("locale=") {
            prefs.locale = parse_locale_pref(v);
        } else if let Some(v) = line.strip_prefix("terminal_font_size=") {
            if let Ok(parsed) = v.trim().parse::<f32>() {
                prefs.terminal_font_size =
                    parsed.clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);
            }
        } else if let Some(v) = line.strip_prefix("labs_bots_enabled=") {
            prefs.labs_bots_enabled = matches!(v.trim(), "true" | "1");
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
        }
    }
    prefs
}

pub(crate) fn serialize_ui_prefs(prefs: &UiPrefs) -> String {
    let mut out = format!(
        "locale={}\nterminal_font_size={}\nlabs_bots_enabled={}\n",
        locale_to_pref_str(prefs.locale),
        prefs.terminal_font_size,
        prefs.labs_bots_enabled,
    );
    for (gid, name) in &prefs.session_group_aliases {
        let clean = name.replace(['\r', '\n'], " ");
        let trimmed = clean.trim();
        if !gid.is_empty() && !trimmed.is_empty() {
            out.push_str(&format!("session_name.{gid}={trimmed}\n"));
        }
    }
    out
}

pub(crate) fn load_ui_prefs() -> UiPrefs {
    let Some(path) = ui_prefs_path() else {
        return UiPrefs::default();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return UiPrefs::default();
    };
    parse_ui_prefs(&raw)
}

pub(crate) fn save_ui_prefs(prefs: &UiPrefs) {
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

pub(crate) const MAX_CACHED_HISTORY_PAGES: usize = 3;
pub(crate) const HISTORY_PAGE_SIZE: u32 = 500;
/// Hard cap on cached history `RenderRow`s across all pages.
pub(crate) const MAX_CACHED_HISTORY_ROWS: usize =
    MAX_CACHED_HISTORY_PAGES * HISTORY_PAGE_SIZE as usize;
pub(crate) const PREFETCH_THRESHOLD_LOCAL_LINES: usize = 250;
pub(crate) const PREFETCH_THRESHOLD_REMOTE_LINES: usize = 500;
pub(crate) const SCROLLBAR_DRAG_FETCH_DEBOUNCE_MS: u64 = 80;

/// Output-stream anchor of the open search (pane + query + generation): re-bases the current
/// matches on every output batch, and holds same-generation runner hits that raced ahead of the
/// output stream (`seq >= end`) until the stream catches up with them.
#[derive(Debug, Clone)]
pub(crate) struct AheadSearchHits {
    pub(crate) pane_id: String,
    pub(crate) query: String,
    pub(crate) generation: u64,
    /// Stream end `seq` the current search matches' `line`s are relative to.
    pub(crate) base_end_seq: u64,
    /// `(seq, start_col, end_col)`.
    pub(crate) hits: Vec<(u64, usize, usize)>,
}

/// Whether the open search must run again now. A new generation (which already dropped the old
/// matches) owes a re-search; while a catch-up read is in flight it waits for that read, so the
/// search never runs over bytes from before the history clear.
pub(crate) fn search_refresh_due(owed: &mut bool, regenerated: bool, catching_up: bool) -> bool {
    *owed |= regenerated;
    if !*owed || catching_up {
        return false;
    }
    *owed = false;
    true
}

impl AheadSearchHits {
    /// Re-base `matches` on the new stream end, then merge the held hits the stream now covers,
    /// keeping the active match. Hits the runner evicted meanwhile are dropped; hits still ahead
    /// stay pending. A new history generation (ED3 clear, scrollback trim) invalidates every
    /// coordinate: held hits and current matches are dropped and the anchor moves to the new
    /// generation, so the caller must search again. Returns whether `matches` changed.
    pub(crate) fn merge_caught_up(
        &mut self,
        buf: &PaneTerminalBuffer,
        matches: &mut Vec<SearchMatch>,
        active_idx: &mut usize,
    ) -> bool {
        if self.generation != buf.history_generation {
            self.hits.clear();
            self.generation = buf.history_generation;
            self.base_end_seq = buf.stream_history_end_seq();
            let changed = !matches.is_empty();
            matches.clear();
            *active_idx = 0;
            return changed;
        }
        let end = buf.stream_history_end_seq();
        let delta = i32::try_from(end.saturating_sub(self.base_end_seq)).unwrap_or(i32::MAX);
        let any_ready = self.hits.iter().any(|&(seq, _, _)| seq < end);
        // Lowest line still in the runner's window once re-based on `end`.
        let floor =
            i32::try_from(buf.runner_history_oldest_seq as i64 - end as i64).unwrap_or(i32::MIN);
        let any_evicted = matches
            .iter()
            .any(|m| (m.line as i64 - delta as i64) < floor as i64);
        if delta == 0 && !any_ready && !any_evicted {
            return false;
        }
        self.base_end_seq = self.base_end_seq.max(end);
        let active = matches.get(*active_idx).map(|a| SearchMatch {
            line: a.line.saturating_sub(delta),
            ..*a
        });
        for m in matches.iter_mut() {
            m.line = m.line.saturating_sub(delta);
        }
        // Matches the runner evicted meanwhile would clamp Next/Prev onto the wrong row.
        matches.retain(|m| m.line >= floor);
        let (ready, ahead): (Vec<_>, Vec<_>) =
            self.hits.drain(..).partition(|&(seq, _, _)| seq < end);
        self.hits = ahead;
        matches.extend(ready.into_iter().filter_map(|(seq, start_col, end_col)| {
            Some(SearchMatch {
                line: buf.runner_search_hit_line(seq)?,
                start_col,
                end_col,
            })
        }));
        matches.sort_by_key(|m| (m.line, m.start_col, m.end_col));
        matches.dedup();
        // Keep the active match; if it was evicted, move to the nearest surviving one.
        *active_idx = active
            .and_then(|a| {
                matches.iter().position(|m| *m == a).or_else(|| {
                    matches
                        .iter()
                        .position(|m| (m.line, m.start_col) >= (a.line, a.start_col))
                })
            })
            .unwrap_or_else(|| matches.len().saturating_sub(1));
        true
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CachedHistoryPage {
    pub(crate) start_seq: u64,
    pub(crate) end_seq: u64,
    pub(crate) rows: Vec<tmate_term::RenderRow>,
    pub(crate) last_used_tick: u64,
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
    /// IME composition text shown at the cursor; only committed text reaches the PTY.
    pub ime: tmate_term::SharedImeState,
    pub selection: Option<SelectionRange>,
    pub selecting: bool,
    pub selection_anchor: Option<GridPoint>,
    pub hovered_link: Option<HoveredLink>,
    pub scrollbar: tmate_term::ScrollbarState,
    /// Output-stream history metadata: written only by `apply_history_metadata` (the
    /// `TerminalChunk` delta stream) and the base for anchoring, first-row and local/page seam
    /// math. History-page and search replies are snapshots of other instants and must never
    /// write these.
    /// Runner-authoritative total scrollback lines.
    pub runner_total_history_lines: u64,
    /// Runner-authoritative absolute `seq` of the oldest retained scrollback line (`evicted_lines`).
    pub runner_history_oldest_seq: u64,
    /// Runner-authoritative generation; any bump invalidates `history_pages`.
    pub history_generation: u64,
    /// Virtual scroll offset (`0` = live bottom, up to `effective_total_history_lines()`).
    pub virtual_display_offset: usize,
    /// Strictly bounded 3-page LRU cache of parsed runner history rows.
    pub(crate) history_pages: Vec<CachedHistoryPage>,
    pub(crate) history_lru_tick: u64,
    /// Flipped to `false` silently when talking to an older runner/daemon without `scrollback_paging`.
    pub history_paging_supported: bool,
    pub history_fetch_in_flight: bool,
    pub history_pending_before_seq: Option<u64>,
    pub history_drag_debounce_gen: u64,
    /// Lines the most recent `feed_output` shifted `virtual_display_offset` by to keep a
    /// scrolled-back view anchored; lets `apply_history_metadata` add only the remainder.
    pub(crate) last_feed_anchor_shift: usize,
}

impl PaneTerminalBuffer {
    pub(crate) fn new() -> Self {
        const DEFAULT_COLS: usize = 120;
        const DEFAULT_ROWS: usize = 32;
        Self {
            next_offset: 0,
            exited: false,
            grid: TermGrid::new(DEFAULT_COLS, DEFAULT_ROWS),
            negotiated_cols: 0,
            negotiated_rows: 0,
            layout: Rc::new(Cell::new(TerminalLayout::default())),
            ime: tmate_term::ImeState::shared(),
            selection: None,
            selecting: false,
            selection_anchor: None,
            hovered_link: None,
            scrollbar: tmate_term::ScrollbarState::new(),
            runner_total_history_lines: 0,
            runner_history_oldest_seq: 0,
            history_generation: 0,
            virtual_display_offset: 0,
            history_pages: Vec::new(),
            history_lru_tick: 0,
            history_paging_supported: true,
            history_fetch_in_flight: false,
            history_pending_before_seq: None,
            history_drag_debounce_gen: 0,
            last_feed_anchor_shift: 0,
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
            ime: tmate_term::ImeState::shared(),
            selection: None,
            selecting: false,
            selection_anchor: None,
            hovered_link: None,
            scrollbar: tmate_term::ScrollbarState::new(),
            runner_total_history_lines: 0,
            runner_history_oldest_seq: 0,
            history_generation: 0,
            virtual_display_offset: 0,
            history_pages: Vec::new(),
            history_lru_tick: 0,
            history_paging_supported: true,
            history_fetch_in_flight: false,
            history_pending_before_seq: None,
            history_drag_debounce_gen: 0,
            last_feed_anchor_shift: 0,
        }
    }

    /// Total scrollback history lines addressable by the scrollbar and virtual viewport.
    pub(crate) fn effective_total_history_lines(&self) -> usize {
        if self.grid.is_alt_screen() {
            return 0;
        }
        let local = self.grid.history_size();
        if self.history_paging_supported {
            (self.runner_total_history_lines as usize).max(local)
        } else {
            local
        }
    }

    pub(crate) fn effective_display_offset(&self) -> usize {
        if self.grid.is_alt_screen() {
            return 0;
        }
        self.virtual_display_offset
            .min(self.effective_total_history_lines())
    }

    pub(crate) fn set_virtual_display_offset(&mut self, offset: usize) {
        let clamped = offset.min(self.effective_total_history_lines());
        self.virtual_display_offset = clamped;
        let local_hist = self.grid.history_size();
        self.grid.set_display_offset(clamped.min(local_hist));
    }

    pub(crate) fn scroll_virtual_display(&mut self, delta_lines: i32) {
        let cur = self.effective_display_offset() as i64;
        let max_off = self.effective_total_history_lines() as i64;
        let next = (cur + delta_lines as i64).clamp(0, max_off) as usize;
        self.set_virtual_display_offset(next);
    }

    pub(crate) fn scroll_virtual_to_bottom(&mut self) {
        self.set_virtual_display_offset(0);
    }

    pub(crate) fn scroll_virtual_to_line(&mut self, grid_line: i32) {
        let rows = self.grid.rows() as i32;
        if grid_line >= 0 && grid_line < rows {
            self.set_virtual_display_offset(0);
            return;
        }
        let half = rows / 2;
        let desired = (half - grid_line).max(0) as usize;
        self.set_virtual_display_offset(desired);
    }

    /// Reset local VT state and runner history metadata when a pane's runner restarts
    /// (e.g. `restore_orphaned_pane` after a runner crash).
    pub(crate) fn reset_for_runner_restart(&mut self, cols: usize, rows: usize) {
        self.grid = TermGrid::new(cols, rows);
        self.next_offset = 0;
        self.negotiated_cols = 0;
        self.negotiated_rows = 0;
        self.selection = None;
        self.selecting = false;
        self.selection_anchor = None;
        self.runner_total_history_lines = 0;
        self.runner_history_oldest_seq = 0;
        self.history_generation = 0;
        self.virtual_display_offset = 0;
        self.last_feed_anchor_shift = 0;
        self.history_pages.clear();
        self.history_pending_before_seq = None;
    }

    /// Feed PTY output while keeping a scrolled-back view anchored on the same content.
    ///
    /// `alacritty_terminal` already bumps the grid's own `display_offset` by every line pushed
    /// into scrollback while the view is scrolled; mirror that into `virtual_display_offset`
    /// so the next wheel step / render does not snap the view back toward the live bottom.
    pub(crate) fn feed_output(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.anchor_view_across(|grid| grid.feed(bytes))
    }

    /// Flush a stale DEC 2026 synchronized update with the same view anchoring as `feed_output`.
    pub(crate) fn flush_stale_sync_update(&mut self) -> bool {
        self.anchor_view_across(TermGrid::flush_stale_sync_update)
    }

    fn anchor_view_across<R>(&mut self, apply: impl FnOnce(&mut TermGrid) -> R) -> R {
        self.retain_visible_seam_rows();
        self.last_feed_anchor_shift = 0;
        let v0 = self.virtual_display_offset;
        let was_alt = self.grid.is_alt_screen();
        let g0 = self.grid.display_offset();
        let out = apply(&mut self.grid);
        if v0 > 0 && !was_alt && !self.grid.is_alt_screen() {
            let g1 = self.grid.display_offset();
            if g1 > g0 {
                let shift = g1 - g0;
                self.virtual_display_offset = v0.saturating_add(shift);
                self.last_feed_anchor_shift = shift;
            }
        }
        out
    }

    /// New output evicts the oldest local scrollback rows, turning them into paged rows. If the
    /// view shows rows within one screen of the local/page seam, copy them into the cache first
    /// (pages of at most `HISTORY_PAGE_SIZE` rows), so already-received rows never fall back to
    /// placeholders. Rows pushed out by a larger burst are re-read by the post-output prefetch.
    fn retain_visible_seam_rows(&mut self) {
        if !self.history_paging_supported
            || self.grid.is_alt_screen()
            || self.virtual_display_offset == 0
        {
            return;
        }
        let local_hist = self.grid.history_size();
        if local_hist == 0 || local_hist < self.grid.scrollback_limit() {
            return;
        }
        let end_seq = self.stream_history_end_seq();
        let local_start = end_seq.saturating_sub(local_hist as u64);
        let visible_rows = self.grid.rows() as u64;
        let top_seq = end_seq.saturating_sub(self.effective_display_offset() as u64);
        let first = top_seq.max(local_start);
        let last = top_seq
            .saturating_add(visible_rows)
            .min(local_start.saturating_add(visible_rows))
            .min(end_seq);
        if first >= last {
            return;
        }
        self.history_lru_tick = self.history_lru_tick.saturating_add(1);
        let tick = self.history_lru_tick;
        let cap = HISTORY_PAGE_SIZE as usize;
        let grid = &self.grid;
        let row = |seq: u64| grid.snapshot_grid_line((seq as i64 - end_seq as i64) as i32);
        // Fill pages up to the fixed page capacity: continued scrolling along the seam starts a
        // new page instead of growing one page without bound.
        let mut from = first;
        while from < last {
            if let Some(page) = self
                .history_pages
                .iter_mut()
                .find(|p| p.start_seq <= from && from < p.end_seq)
            {
                page.last_used_tick = tick;
                from = page.end_seq;
                continue;
            }
            if let Some(page) = self
                .history_pages
                .iter_mut()
                .find(|p| p.end_seq == from && p.rows.len() < cap)
            {
                let n = (last - from).min((cap - page.rows.len()) as u64);
                page.rows.extend((from..from + n).map(row));
                page.end_seq = from + n;
                page.last_used_tick = tick;
                from += n;
            } else {
                let n = (last - from).min(cap as u64);
                self.history_pages.push(CachedHistoryPage {
                    start_seq: from,
                    end_seq: from + n,
                    rows: (from..from + n).map(row).collect(),
                    last_used_tick: tick,
                });
                from += n;
            }
        }
        self.evict_lru_history_pages();
    }

    /// Viewport line of a runner search hit, or `None` when the hit lies outside the output
    /// stream's history `[oldest, end)`: a reply that raced ahead of its output bytes must not
    /// paint a not-yet-received row as a live line.
    pub(crate) fn runner_search_hit_line(&self, seq: u64) -> Option<i32> {
        let end_seq = self.stream_history_end_seq();
        (seq >= self.runner_history_oldest_seq && seq < end_seq)
            .then(|| (seq as i64 - end_seq as i64) as i32)
    }

    /// Returns whether the runner's history (generation, size or oldest row) changed, so a view
    /// scrolled into the paged region must re-read its rows even when no output bytes arrived.
    pub(crate) fn apply_history_metadata(
        &mut self,
        total: Option<u64>,
        oldest_seq: Option<u64>,
        generation: Option<u64>,
    ) -> bool {
        let before = self.history_metadata_key();
        let local_shift = std::mem::take(&mut self.last_feed_anchor_shift);
        let prev_end_seq =
            (self.runner_total_history_lines > 0).then(|| self.stream_history_end_seq());
        let same_generation = generation.is_none_or(|g| g == self.history_generation);
        if let Some(gen_id) = generation {
            if gen_id < self.history_generation {
                return false;
            }
            self.advance_history_generation(gen_id);
        }
        if let Some(tot) = total {
            self.runner_total_history_lines = tot;
        }
        if let Some(oldest) = oldest_seq {
            self.runner_history_oldest_seq = self.runner_history_oldest_seq.max(oldest);
            self.prune_history_pages_below_oldest();
        }
        // Once the local grid's offset is pinned at its scrollback limit it can no longer count
        // pushed lines, so anchor a scrolled-back view on the runner's absolute end instead.
        let end_seq = self.stream_history_end_seq();
        if let Some(prev_end_seq) = prev_end_seq.filter(|_| same_generation)
            && self.virtual_display_offset > 0
            && !self.grid.is_alt_screen()
            && self.grid.display_offset() >= self.grid.scrollback_limit()
        {
            let pushed = end_seq.saturating_sub(prev_end_seq) as usize;
            if pushed > local_shift {
                self.virtual_display_offset = self
                    .virtual_display_offset
                    .saturating_add(pushed - local_shift);
            }
        }
        let clamped = self.effective_display_offset();
        self.virtual_display_offset = clamped;
        let local_hist = self.grid.history_size();
        self.grid.set_display_offset(clamped.min(local_hist));
        self.history_metadata_key() != before
    }

    /// Whether a frame reports history metadata other than what the buffer holds, so a reply
    /// with no new bytes (same offset) must still be applied: a resize reflow or ED3 clear
    /// changes the paged rows without moving the byte stream.
    pub(crate) fn history_metadata_differs(&self, chunk: &tmate_protocol::TerminalChunk) -> bool {
        chunk
            .history_generation
            .is_some_and(|g| g > self.history_generation)
            || chunk
                .total_history_lines
                .is_some_and(|t| t != self.runner_total_history_lines)
            || chunk
                .history_oldest_seq
                .is_some_and(|o| o > self.runner_history_oldest_seq)
    }

    fn history_metadata_key(&self) -> (u64, u64, u64) {
        (
            self.history_generation,
            self.runner_total_history_lines,
            self.runner_history_oldest_seq,
        )
    }

    /// Move to a newer history generation (ED3 clear, reflow): every cached page and row seq of
    /// the old one is void. Returns whether the generation advanced.
    fn advance_history_generation(&mut self, gen_id: u64) -> bool {
        if gen_id <= self.history_generation {
            return false;
        }
        self.history_generation = gen_id;
        self.runner_history_oldest_seq = 0;
        self.history_pages.clear();
        self.history_pending_before_seq = None;
        true
    }

    /// A live frame deferred behind an in-flight catch-up read still reports the runner's history
    /// generation, which the catch-up reply (bytes only) may not repeat. Take the generation
    /// alone: the frame's sizes belong to bytes not yet received, and the stream offset is left
    /// to the catch-up read. Returns whether the generation advanced.
    pub(crate) fn absorb_deferred_history_generation(&mut self, generation: Option<u64>) -> bool {
        generation.is_some_and(|g| self.advance_history_generation(g))
    }

    /// Cache a history page. Page replies never touch the output-stream metadata: a page from
    /// another generation (stale, or ahead of the stream) is dropped and re-requested by prefetch
    /// once the stream reports that generation.
    pub(crate) fn insert_history_page(
        &mut self,
        lines: &[tmate_protocol::TerminalHistoryLine],
        generation: u64,
    ) {
        if generation != self.history_generation {
            return;
        }
        // Rows the runner already evicted are never cached.
        let lines = &lines[lines.partition_point(|l| l.seq < self.runner_history_oldest_seq)..];
        if lines.is_empty() {
            return;
        }
        let start_seq = lines[0].seq;
        let end_seq = lines[lines.len() - 1].seq.saturating_add(1);
        let ansi_refs: Vec<&str> = lines.iter().map(|l| l.ansi.as_str()).collect();
        let rows = tmate_term::parse_ansi_lines_to_render_rows(&ansi_refs, self.grid.cols());
        self.history_pages
            .retain(|p| !(p.start_seq == start_seq && p.end_seq == end_seq));
        self.history_lru_tick = self.history_lru_tick.saturating_add(1);
        self.history_pages.push(CachedHistoryPage {
            start_seq,
            end_seq,
            rows,
            last_used_tick: self.history_lru_tick,
        });
        self.evict_lru_history_pages();
    }

    /// Drop cached rows the runner has evicted: whole pages below `oldest`, and the evicted
    /// prefix of a page that straddles it.
    fn prune_history_pages_below_oldest(&mut self) {
        let oldest = self.runner_history_oldest_seq;
        self.history_pages.retain(|p| p.end_seq > oldest);
        for page in &mut self.history_pages {
            if page.start_seq < oldest {
                let cut = ((oldest - page.start_seq) as usize).min(page.rows.len());
                page.rows.drain(..cut);
                page.start_seq = oldest;
            }
        }
    }

    fn cached_history_rows(&self) -> usize {
        self.history_pages.iter().map(|p| p.rows.len()).sum()
    }

    /// Absolute `seq` range `[top, bottom)` of history rows the view currently shows.
    fn visible_history_seq_range(&self) -> std::ops::Range<u64> {
        let end_seq = self.stream_history_end_seq();
        if self.grid.is_alt_screen() || self.virtual_display_offset == 0 {
            return end_seq..end_seq;
        }
        let top = end_seq.saturating_sub(self.effective_display_offset() as u64);
        top..top.saturating_add(self.grid.rows() as u64).min(end_seq)
    }

    /// Over the page / row cap, evict the page farthest from the view (least recently used on a
    /// tie). A page overlapping the view is never evicted while another page can go: rendering
    /// does not touch `last_used_tick`, so pure LRU could drop the seam page on screen.
    fn evict_lru_history_pages(&mut self) {
        let view = self.visible_history_seq_range();
        let distance = |p: &CachedHistoryPage| -> Option<u64> {
            if p.end_seq <= view.start {
                Some(view.start - p.end_seq + 1)
            } else if p.start_seq >= view.end {
                Some(p.start_seq - view.end + 1)
            } else {
                None
            }
        };
        while self.history_pages.len() > MAX_CACHED_HISTORY_PAGES
            || (self.history_pages.len() > 1
                && self.cached_history_rows() > MAX_CACHED_HISTORY_ROWS)
        {
            let victim = self
                .history_pages
                .iter()
                .enumerate()
                .filter_map(|(i, p)| distance(p).map(|d| (i, d, p.last_used_tick)))
                .max_by_key(|&(_, d, tick)| (d, std::cmp::Reverse(tick)))
                .map(|(i, _, _)| i);
            if let Some(idx) = victim {
                self.history_pages.remove(idx);
                continue;
            }
            // Only pages overlapping the view are left: shrink without losing a visible row.
            if self.compact_view_pages(&view) {
                continue;
            }
            let Some(idx) = self
                .history_pages
                .iter()
                .enumerate()
                .min_by_key(|(_, p)| p.last_used_tick)
                .map(|(i, _)| i)
            else {
                break;
            };
            self.history_pages.remove(idx);
        }
    }

    /// One lossless step toward the cache cap when every page overlaps the view: drop a page
    /// whose visible rows other pages also cover, else merge two overlapping or adjacent pages,
    /// else trim off-screen rows from a page. Returns `false` when no such step exists.
    fn compact_view_pages(&mut self, view: &std::ops::Range<u64>) -> bool {
        let pages = &self.history_pages;
        let covered_elsewhere = |i: usize| {
            let p = &pages[i];
            (p.start_seq.max(view.start)..p.end_seq.min(view.end)).all(|seq| {
                pages
                    .iter()
                    .enumerate()
                    .any(|(j, q)| j != i && q.start_seq <= seq && seq < q.end_seq)
            })
        };
        if let Some(idx) = (0..pages.len())
            .filter(|&i| covered_elsewhere(i))
            .min_by_key(|&i| pages[i].last_used_tick)
        {
            self.history_pages.remove(idx);
            return true;
        }
        let mut order: Vec<usize> = (0..pages.len()).collect();
        order.sort_by_key(|&i| pages[i].start_seq);
        if let Some(w) = order
            .windows(2)
            .find(|w| pages[w[0]].end_seq >= pages[w[1]].start_seq)
        {
            let (a, b) = (w[0], w[1]);
            let later = self.history_pages.remove(b);
            let into = &mut self.history_pages[if b < a { a - 1 } else { a }];
            if later.end_seq > into.end_seq {
                let skip = (into.end_seq - later.start_seq) as usize;
                into.rows.extend(later.rows.into_iter().skip(skip));
                into.end_seq = later.end_seq;
            }
            into.last_used_tick = into.last_used_tick.max(later.last_used_tick);
            return true;
        }
        if self.cached_history_rows() <= MAX_CACHED_HISTORY_ROWS {
            return false;
        }
        let Some(page) = self
            .history_pages
            .iter_mut()
            .filter(|p| p.start_seq < view.start || p.end_seq > view.end)
            .min_by_key(|p| p.last_used_tick)
        else {
            return false;
        };
        let keep_start = page.start_seq.max(view.start);
        let keep_end = page.end_seq.min(view.end);
        page.rows.truncate((keep_end - page.start_seq) as usize);
        page.rows.drain(..(keep_start - page.start_seq) as usize);
        page.start_seq = keep_start;
        page.end_seq = keep_end;
        true
    }

    /// Absolute end `seq` (exclusive) of runner history per the output stream.
    pub(crate) fn stream_history_end_seq(&self) -> u64 {
        self.runner_history_oldest_seq
            .saturating_add(self.runner_total_history_lines)
    }

    pub(crate) fn lookup_cached_history_row(&self, seq: u64) -> Option<&tmate_term::RenderRow> {
        for page in &self.history_pages {
            if seq >= page.start_seq && seq < page.end_seq {
                return page.rows.get((seq - page.start_seq) as usize);
            }
        }
        None
    }

    pub(crate) fn desired_prefetch_before_seq(&self, is_remote: bool) -> Option<u64> {
        if !self.history_paging_supported || self.grid.is_alt_screen() {
            return None;
        }
        let total = self.runner_total_history_lines;
        let local_hist = self.grid.history_size() as u64;
        if total <= local_hist {
            return None;
        }
        let oldest = self.runner_history_oldest_seq;
        let end_seq = oldest.saturating_add(total);
        let local_start = end_seq.saturating_sub(local_hist);
        let v = self.effective_display_offset() as u64;
        let visible_rows = self.grid.rows() as u64;
        let threshold = if is_remote {
            PREFETCH_THRESHOLD_REMOTE_LINES as u64
        } else {
            PREFETCH_THRESHOLD_LOCAL_LINES as u64
        };
        let top_seq = end_seq.saturating_sub(v);

        if v > local_hist {
            // Check visible rows above the local window for any cache miss first.
            let vis_end = top_seq.saturating_add(visible_rows).min(local_start);
            for seq in top_seq..vis_end {
                if self.lookup_cached_history_row(seq).is_none() {
                    let half = (HISTORY_PAGE_SIZE as u64) / 2;
                    let target_before = seq.saturating_add(half).min(local_start).max(seq + 1);
                    return Some(target_before);
                }
            }
            // All visible rows are cached: prefetch one page ahead when approaching older boundary.
            if top_seq > oldest {
                let lookahead_seq = top_seq.saturating_sub(threshold).max(oldest);
                if self.lookup_cached_history_row(lookahead_seq).is_none() {
                    return Some(top_seq);
                }
            }
            None
        } else if v.saturating_add(threshold) >= local_hist && local_start > oldest {
            // Approaching top of local 2,000-line window: warm the page just above `local_start`.
            let probe_seq = local_start.saturating_sub(1);
            if self.lookup_cached_history_row(probe_seq).is_none() {
                return Some(local_start);
            }
            None
        } else {
            None
        }
    }

    pub(crate) fn compose_paginated_rows(&self) -> Option<(Vec<tmate_term::RenderRow>, usize)> {
        if self.grid.is_alt_screen() {
            return None;
        }
        let v = self.effective_display_offset();
        let local_hist = self.grid.history_size();
        if v <= local_hist {
            return None;
        }
        let total = self.effective_total_history_lines() as u64;
        let oldest = self.runner_history_oldest_seq;
        let end_seq = oldest.saturating_add(total);
        let local_start = end_seq.saturating_sub(local_hist as u64);
        let visible_rows = self.grid.rows();
        let top_seq = end_seq.saturating_sub(v as u64);
        let mut rows = Vec::with_capacity(visible_rows);
        for r in 0..visible_rows {
            let seq = top_seq.saturating_add(r as u64);
            if seq < local_start {
                if let Some(cached) = self.lookup_cached_history_row(seq) {
                    rows.push(cached.clone());
                } else {
                    rows.push(tmate_term::placeholder_render_row(r));
                }
            } else {
                let grid_line = (seq as i64 - end_seq as i64) as i32;
                rows.push(self.grid.snapshot_grid_line(grid_line));
            }
        }
        Some((rows, v))
    }

    /// Compute overlay scrollbar thumb geometry for the current layout and scrollback state.
    pub(crate) fn scrollbar_metrics(&self) -> Option<tmate_term::ScrollbarMetrics> {
        let layout = self.layout.get();
        let track_height =
            (f32::from(layout.bounds_height) - tmate_term::SCROLLBAR_MARGIN_Y * 2.0).max(0.0);
        let visible_rows = layout.rows.max(self.grid.rows());
        tmate_term::ScrollbarMetrics::compute(
            visible_rows,
            self.effective_total_history_lines(),
            self.effective_display_offset(),
            self.grid.is_alt_screen(),
            track_height,
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkbenchSnapshot {
    pub status: Option<DaemonStatus>,
    pub servers: Vec<ServerRecord>,
    pub workspaces: Vec<WorkspaceRecord>,
    pub sessions: Vec<PaneRecord>,
    pub teams: Vec<tmate_domain::Team>,
    pub credentials: Option<CredentialCatalogView>,
    pub dotenv_config: tmate_domain::DotenvConfig,
    pub shared_user_settings: Option<tmate_domain::SharedUserSettingsView>,
    pub bot_rules: Vec<BotRule>,
    pub bot_runs: Vec<BotRun>,
    pub approvals: Vec<ApprovalItem>,
    /// When `approvals` was fetched (`0` = never); guards against out-of-order replies.
    pub approvals_gen: u64,
    pub audit_log: Vec<AuditEntry>,
    pub incompatible: tmate_protocol::IncompatibleEntitiesReport,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum NodeUpdateUiStatus {
    Updating(UpdateSource),
    Restarting,
    Done(String),
    SkippedReadOnly(String),
    Failed {
        raw_error: String,
        details_expanded: bool,
        copied: bool,
    },
}

impl NodeUpdateUiStatus {
    pub(crate) fn failed(raw_error: impl Into<String>) -> Self {
        Self::Failed {
            raw_error: raw_error.into(),
            details_expanded: false,
            copied: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BootstrapProgressUi {
    pub(crate) stage: String,
    pub(crate) peer: Option<String>,
    pub(crate) fetched_bytes: Option<u64>,
    pub(crate) total_bytes: Option<u64>,
}

pub(crate) fn format_bootstrap_progress(loc: Locale, p: &BootstrapProgressUi) -> String {
    match p.stage.as_str() {
        "delegating" => match p.peer.as_deref() {
            Some(peer) if !peer.is_empty() => {
                format!("{} {peer}…", t(loc, TextKey::BootstrapStageDelegating))
            }
            _ => t(loc, TextKey::UpdateStatusUpdating).to_string(),
        },
        "fetching" => {
            let tpl = t(loc, TextKey::BootstrapStageFetching);
            let target = p.peer.as_deref().unwrap_or("").trim();
            let prefix = if target.is_empty() {
                String::new()
            } else {
                tpl.replace("{server}", target)
            };
            match (p.fetched_bytes, p.total_bytes) {
                (Some(fetched), Some(total)) if total > 0 => {
                    let f_mib = fetched as f64 / (1024.0 * 1024.0);
                    let t_mib = total as f64 / (1024.0 * 1024.0);
                    let pct = ((fetched as f64 / total as f64) * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as u64;
                    if prefix.is_empty() {
                        format!("{f_mib:.1}/{t_mib:.1} MiB ({pct}%)")
                    } else {
                        format!("{prefix} {f_mib:.1}/{t_mib:.1} MiB ({pct}%)")
                    }
                }
                _ if !prefix.is_empty() => format!("{prefix}…"),
                _ => t(loc, TextKey::UpdateStatusUpdating).to_string(),
            }
        }
        "installing" => t(loc, TextKey::BootstrapStageInstalling).to_string(),
        "starting" => t(loc, TextKey::BootstrapStageStarting).to_string(),
        _ => t(loc, TextKey::UpdateStatusUpdating).to_string(),
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpgradeRollbackNotice {
    pub(crate) previous_version: Option<String>,
    pub(crate) target_version: Option<String>,
    pub(crate) message: String,
    pub(crate) completed_at: Option<String>,
}

pub struct TmateApp {
    pub(crate) client: Arc<TmateClient>,
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
    pub(crate) locale: Locale,
    pub(crate) local_protocol_mismatch: Option<LocalProtocolMismatch>,
    pub(crate) active_view: ActiveView,
    pub(crate) right_tab: RightInspectorTab,
    pub(crate) right_panel_open: bool,
    /// Drawer tool shown on the last frame; a change is the only trigger for an on-demand fetch.
    pub(crate) right_drawer_shown: Option<RightInspectorTab>,
    pub(crate) todo_panel: crate::views::todo_panel::TodoPanelState,
    pub(crate) todo_input: Entity<InputState>,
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
    pub(crate) terminal_scrollback_lines: u32,
    pub(crate) terminal_scrollback_lines_input: Entity<InputState>,
    /// Pane the terminal search bar is bound to; it is shown only while this pane is active.
    pub(crate) term_search_pane_id: Option<String>,
    /// Search session generation: bumped on every request and on close/rebind so stale async
    /// replies (same pane + same query after close/reopen) can never land.
    pub(crate) term_search_gen: u64,
    pub(crate) term_search_input: Entity<InputState>,
    pub(crate) term_search_matches: Vec<SearchMatch>,
    pub(crate) term_search_active_idx: usize,
    pub(crate) term_search_ahead: Option<AheadSearchHits>,
    /// A new history generation arrived while a catch-up read was in flight: the open search
    /// runs again once that read has landed instead of searching the pre-clear screen.
    pub(crate) term_search_refresh_owed: bool,
    pub(crate) session_context_menu: Option<PaneContextMenu>,
    pub(crate) terminal_pane_context_menu: Option<TerminalPaneContextMenu>,
    /// Client-local desktop keyboard shortcuts registry (persisted to `keymap.toml`).
    pub(crate) keymap: crate::keymap::Keymap,
    pub(crate) keymap_saver: std::sync::Arc<crate::keymap::KeymapSaver>,
    pub(crate) shortcuts_search_input: Entity<InputState>,
    pub(crate) recording_shortcut_action: Option<crate::keymap::ActionId>,
    pub(crate) pending_shortcut_conflict: Option<(
        crate::keymap::ActionId,
        crate::keymap::KeyChord,
        crate::keymap::ActionId,
    )>,
    pub(crate) confirming_reset_all_shortcuts: bool,
    /// Client-local pane zoom (never synced across Mesh).
    pub(crate) zoomed_pane_id: Option<String>,
    /// Active divider drag state for the current Tab's split layout.
    pub(crate) active_split_drag: Option<SplitDragState>,
    /// Optimistic local split layout preview during drag or in-flight commit.
    pub(crate) pending_split_root: Option<(String, u32, tmate_domain::LayoutNode)>,
    /// When `pending_split_root` was set optimistically by `split_selected_pane`, holds the
    /// newly created pane ID so `sync_tabs_with_snapshot` clears it once the authoritative
    /// workspace layout containing that pane arrives.
    pub(crate) pending_split_wait_pane_id: Option<String>,
    pub(crate) notifications_open: bool,
    /// Legacy client-local workspace aliases loaded from `ui-prefs.conf` strictly for one-time
    /// migration to owner-authoritative `WorkspaceRecord.name` + `name_pinned`.
    pub(crate) session_group_aliases: BTreeMap<String, String>,
    pub(crate) alias_migration_in_flight: std::collections::HashSet<String>,
    pub(crate) alias_migration_retry_after: std::collections::HashMap<String, std::time::Instant>,
    /// Owners known to reject `ClientRequest::RenameWorkspace` at a specific `daemon_version`
    /// signature (N-1 peers). Cleared/retried automatically once the owner's version changes.
    pub(crate) rename_workspace_unsupported_owners: std::collections::HashMap<String, String>,
    pub(crate) team_chat_error: Option<String>,
    pub(crate) labs_bots_enabled: bool,
    pub(crate) agent_diagnostics: Option<tmate_protocol::AgentDiagnosticsSnapshot>,
    pub(crate) dynamic_creds_probing: bool,
    pub(crate) rename_session_input: Entity<InputState>,
    pub(crate) rename_server_input: Entity<InputState>,
    pub(crate) rename_team_member_alias_input: Entity<InputState>,
    pub(crate) daemon_reconnecting: bool,
    pub(crate) dirty_output_panes: std::collections::HashSet<String>,
    /// Per-pane authoritative catch-up reads: generation, in-flight, rerun and retry backoff.
    pub(crate) catchup: app::catchup::CatchupTracker,
    pub(crate) sync_flush_timers: std::collections::HashSet<String>,
    pub(crate) predict_expire_timers: std::collections::HashSet<String>,
    pub(crate) last_synced_visible_panes: Vec<String>,
    pub(crate) sub_vis_tx: tokio::sync::watch::Sender<Vec<String>>,
    pub(crate) sub_stop_tx: tokio::sync::watch::Sender<bool>,
    pub(crate) file_watch_viewer_id: String,
    pub(crate) active_file_watch: Option<ActiveFileWatch>,
    pub(crate) _file_watch_lease_task: Option<Task<()>>,
    pub(crate) current_files_dir: String,
    pub(crate) files_filter_input: Entity<InputState>,
    pub(crate) pending_clear_files_filter: bool,
    pub(crate) quick_switcher_input: Entity<InputState>,
    pub(crate) quick_switcher_selected: usize,
    pub(crate) quick_switcher_scroll_handle: ScrollHandle,
    pub(crate) workspace_files: Vec<WorkspaceFileEntry>,
    pub(crate) workspace_diffs: Vec<RepoDiffFile>,
    pub(crate) preview: Option<PreviewContent>,
    /// Bumped by every file-preview request and every discard; a late `read_workspace_file` reply
    /// from an older generation is dropped (`file_preview_reply_is_current`).
    pub(crate) preview_gen: u64,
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
    /// In-pane Agent Needs You card state (expanded / in-flight / local errors / decided floor).
    pub(crate) pane_needs_you: views::pane_needs_you::PaneNeedsYouState,
    pub(crate) node_update_status: BTreeMap<String, NodeUpdateUiStatus>,
    pub(crate) bootstrap_progress: BTreeMap<String, BootstrapProgressUi>,
    pub(crate) update_check: Option<tmate_protocol::UpdateCheckReport>,
    pub(crate) upgrade_rollback_notice: Option<UpgradeRollbackNotice>,
    pub(crate) upgrade_rollback_dismissed: bool,
    pub(crate) checking_updates: bool,
    pub(crate) last_update_check_failure_kind: Option<views::servers::UpdateCheckFailureKind>,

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
    pub(crate) add_srv_verify_state: AddServerVerifyState,
    pub(crate) add_srv_verify_gen: u64,

    // Setup Server (GitHub Releases + manual fallback) modal state
    pub(crate) bootstrap_os: String,
    pub(crate) bootstrap_arch: String,
    pub(crate) bootstrap_plan: Option<BootstrapPlanSummary>,
    pub(crate) bootstrap_probe: Option<RemoteSshProbeResult>,
    pub(crate) bootstrap_outcome: Option<RemoteBootstrapOutcome>,
    pub(crate) bootstrap_busy: Option<String>,
    pub(crate) bootstrap_commands_expanded: bool,
    pub(crate) connect_notice: Option<ServerConnectNotice>,
    pub(crate) pending_connect_servers: BTreeMap<String, PendingConnectCard>,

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

    // Bots -> Quick add rule form state
    pub(crate) bot_name_input: Entity<InputState>,
    pub(crate) bot_cron_input: Entity<InputState>,
    pub(crate) bot_precheck_input: Entity<InputState>,

    // Pair / Join Mesh modal state
    pub(crate) pair_mesh_tab: PairMeshTab,
    pub(crate) mesh_generated_token: Option<(String, String)>,
    pub(crate) mesh_peer_addr_input: Entity<InputState>,
    pub(crate) mesh_peer_token_input: Entity<InputState>,

    // Teams & Team Chat state
    pub(crate) active_team_id: Option<String>,
    pub(crate) team_messages: Vec<tmate_domain::TeamMessage>,
    pub(crate) dispatches: Vec<tmate_domain::Dispatch>,
    pub(crate) dispatch_acked_flash: std::collections::HashMap<String, std::time::Instant>,
    pub(crate) dispatch_anim_running: bool,
    pub(crate) reduced_motion: bool,
    pub(crate) team_chat_input: Entity<TextareaState>,
    pub(crate) team_new_name_input: Entity<InputState>,
    pub(crate) team_new_member_filter_input: Entity<InputState>,
    pub(crate) team_new_selected_sessions: Vec<String>,
    pub(crate) expanded_dispatch_ids: std::collections::BTreeSet<String>,
    pub(crate) team_add_member_picker_open: bool,
    pub(crate) team_context_menu: Option<TeamContextMenu>,
    pub(crate) row_overflow_menu: Option<RowOverflowMenu>,
    pub(crate) team_chat_scroll_handle: ScrollHandle,
    pub(crate) team_chat_history: team_chat::TeamChatHistory,
    pub(crate) team_chat_older_retry_task: Option<Task<()>>,
    /// Message ids of the stream as last rendered (the layout `ScrollHandle` indexes).
    pub(crate) team_chat_rendered_ids: std::cell::RefCell<Vec<String>>,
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
        let ns_cwd_sub = cx.subscribe_in(
            &ns_cwd_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| {
                if this.active_modal != Some(ActiveModal::NewSession) {
                    return;
                }
                match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.submit_new_pane(window, cx),
                    _ => {}
                }
            },
        );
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

        let mesh_peer_addr_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::MeshPeerAddrPlaceholder))
        });
        let mesh_peer_token_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("tmjoin-token"));

        let term_focus_handle = cx.focus_handle();
        let installed_fonts = window.text_system().all_font_names();
        let terminal_font = tmate_term::resolve_terminal_font(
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

        let rename_team_member_alias_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::TeamRenameMemberAliasPlaceholder))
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
                    this.team_chat_error = None;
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

        let terminal_scrollback_lines = tmate_protocol::DEFAULT_SCROLLBACK_LINES;
        let terminal_scrollback_lines_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(terminal_scrollback_lines.to_string())
        });
        let terminal_scrollback_lines_sub = cx.subscribe_in(
            &terminal_scrollback_lines_input,
            window,
            |this, entity, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let raw = entity.read(cx).value().to_string();
                    if let Ok(parsed) = raw.trim().replace([',', '_', ' '], "").parse::<u32>() {
                        this.set_terminal_scrollback_lines(parsed, cx);
                    }
                    let formatted = this.terminal_scrollback_lines.to_string();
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

        let todo_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(initial_locale, TextKey::TodoAddPlaceholder))
        });
        let todo_input_sub = cx.subscribe_in(
            &todo_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.submit_todo_input(window, cx),
                InputEvent::Change => cx.notify(),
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

        let rename_team_member_alias_sub = cx.subscribe_in(
            &rename_team_member_alias_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.confirm_rename_team_member_alias(cx);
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

        let shortcuts_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(initial_locale, TextKey::ShortcutsSearchPlaceholder))
        });
        let shortcuts_search_sub = cx.subscribe_in(
            &shortcuts_search_input,
            window,
            |_this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );

        let weak_self = cx.entity().downgrade();
        let keystroke_sub = cx.intercept_keystrokes(move |event, window, cx| {
            let key = event.keystroke.key.as_str();
            let mods = &event.keystroke.modifiers;

            // Highest priority: capture keystrokes while recording a shortcut in
            // Settings -> Keyboard Shortcuts. Esc cancels recording only (never closes modals).
            let captured_recording = weak_self
                .update(cx, |this, cx| {
                    if this.active_view != ActiveView::Settings
                        || this.settings_sub_tab != SettingsSubTab::Shortcuts
                    {
                        if this.recording_shortcut_action.is_some() {
                            this.recording_shortcut_action = None;
                            this.pending_shortcut_conflict = None;
                        }
                        return false;
                    }
                    let Some(action) = this.recording_shortcut_action else {
                        return false;
                    };
                    if key == "escape"
                        && !mods.control
                        && !mods.alt
                        && !mods.platform
                        && !mods.shift
                    {
                        this.recording_shortcut_action = None;
                        this.pending_shortcut_conflict = None;
                        cx.notify();
                        return true;
                    }
                    if matches!(key, "backspace" | "delete")
                        && !mods.control
                        && !mods.alt
                        && !mods.platform
                        && !mods.shift
                    {
                        this.keymap.set_binding(action, None);
                        this.recording_shortcut_action = None;
                        this.pending_shortcut_conflict = None;
                        this.confirming_reset_all_shortcuts = false;
                        this.persist_keymap_async(cx);
                        cx.notify();
                        return true;
                    }
                    if let Some(chord) =
                        crate::keymap::KeyChord::from_gpui_keystroke(&event.keystroke)
                    {
                        this.recording_shortcut_action = None;
                        this.confirming_reset_all_shortcuts = false;
                        if let Some(conflict) = this.keymap.find_conflict(action, &chord) {
                            this.pending_shortcut_conflict = Some((action, chord, conflict));
                        } else {
                            this.pending_shortcut_conflict = None;
                            this.keymap.set_binding(action, Some(chord));
                            this.persist_keymap_async(cx);
                        }
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(false);
            if captured_recording {
                cx.stop_propagation();
                window.prevent_default();
                return;
            }

            // Global registered shortcuts (Quick Switcher, Command Palette).
            let handled_global = weak_self
                .update(cx, |this, cx| {
                    match this
                        .keymap
                        .match_scope(crate::keymap::ActionScope::Global, key, mods)
                    {
                        Some(crate::keymap::ActionId::QuickSwitcherOpen) => {
                            this.toggle_quick_switcher(false, window, cx);
                            true
                        }
                        Some(crate::keymap::ActionId::PaletteOpen) => {
                            this.toggle_quick_switcher(true, window, cx);
                            true
                        }
                        _ => false,
                    }
                })
                .unwrap_or(false);
            if handled_global {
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

            // Sessions-scoped registered shortcuts (Tab cycling, Split Pane, Focus Neighbor, Zoom).
            let handled_sessions = weak_self
                .update(cx, |this, cx| {
                    if this.active_view != ActiveView::Sessions || this.active_modal.is_some() {
                        return false;
                    }
                    let term_focused = this.term_focus_handle.is_focused(window);
                    let Some(action) = this
                        .keymap
                        .match_scope(crate::keymap::ActionScope::Sessions, key, mods)
                        .filter(|a| {
                            crate::keymap::should_dispatch_sessions_action(*a, term_focused)
                        })
                    else {
                        return false;
                    };
                    match action {
                        crate::keymap::ActionId::TabNext => {
                            this.cycle_active_workspace_tab(1, cx);
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        crate::keymap::ActionId::TabPrev => {
                            this.cycle_active_workspace_tab(-1, cx);
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        crate::keymap::ActionId::PaneSplitRight => {
                            this.split_selected_pane(tmate_domain::SplitDirection::Row, cx);
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        crate::keymap::ActionId::PaneSplitDown => {
                            this.split_selected_pane(tmate_domain::SplitDirection::Column, cx);
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        crate::keymap::ActionId::PaneFocusLeft
                            if this
                                .focus_neighbor_pane(tmate_domain::PaneNavDirection::Left, cx) =>
                        {
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        crate::keymap::ActionId::PaneFocusRight
                            if this
                                .focus_neighbor_pane(tmate_domain::PaneNavDirection::Right, cx) =>
                        {
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        crate::keymap::ActionId::PaneFocusUp
                            if this.focus_neighbor_pane(tmate_domain::PaneNavDirection::Up, cx) =>
                        {
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        crate::keymap::ActionId::PaneFocusDown
                            if this
                                .focus_neighbor_pane(tmate_domain::PaneNavDirection::Down, cx) =>
                        {
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        crate::keymap::ActionId::PaneZoom if this.toggle_zoom_selected_pane(cx) => {
                            window.focus(&this.term_focus_handle, cx);
                            true
                        }
                        _ => false,
                    }
                })
                .unwrap_or(false);
            if handled_sessions {
                cx.stop_propagation();
                window.prevent_default();
                return;
            }

            // Intercept Tab / Shift+Tab before `gpui-base` Root's global focus-traversal
            // KeyBinding (`root::Tab` / `root::TabPrev`) steals focus away from the terminal.
            if key == "tab" && !mods.control && !mods.alt && !mods.platform {
                let intercepted_for_term = weak_self
                    .update(cx, |this, cx| {
                        if this.active_view == ActiveView::Sessions
                            && this.active_modal.is_none()
                            && this.terminal_search_pane().is_none()
                            && this.term_focus_handle.is_focused(window)
                            && let Some(sid) = this.selected_pane_id.clone()
                        {
                            let app_cursor = this
                                .terminal_buffers
                                .get(&sid)
                                .map(|b| b.grid.app_cursor_keys())
                                .unwrap_or(false);
                            if let Some(bytes) =
                                tmate_term::encode_keystroke(&event.keystroke, app_cursor)
                            {
                                if let Some(buf) = this.terminal_buffers.get_mut(&sid) {
                                    buf.selection = None;
                                    if buf.effective_display_offset() > 0 {
                                        buf.scroll_virtual_to_bottom();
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
                    if this.terminal_pane_context_menu.is_some() {
                        this.terminal_pane_context_menu = None;
                        cx.notify();
                        true
                    } else if this.session_context_menu.is_some() {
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
                    } else if this.dismiss_todo_transient(window, cx) {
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
                            this.close_active_modal(cx);
                        }
                        true
                    } else if this.terminal_search_pane().is_some() {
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

        let window_activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.clear_all_scrollbar_hovers(None, true, cx);
            } else if this.active_view == ActiveView::Sessions && this.right_panel_open {
                this.refresh_workspace_inspector(cx);
            }
        });

        let mut app = Self {
            client,
            runtime,
            locale: ui_prefs.locale,
            local_protocol_mismatch: None,
            active_view: ActiveView::Sessions,
            right_tab: RightInspectorTab::Files,
            right_panel_open: false,
            right_drawer_shown: None,
            todo_panel: Default::default(),
            todo_input,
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
            terminal_scrollback_lines,
            terminal_scrollback_lines_input,
            term_search_pane_id: None,
            term_search_gen: 0,
            term_search_input,
            term_search_matches: Vec::new(),
            term_search_active_idx: 0,
            term_search_ahead: None,
            term_search_refresh_owed: false,
            session_context_menu: None,
            terminal_pane_context_menu: None,
            keymap: crate::keymap::keymap_path()
                .map(|p| {
                    crate::keymap::Keymap::load_from_path(&p, crate::keymap::KeymapOs::current())
                })
                .unwrap_or_default(),
            keymap_saver: std::sync::Arc::new(crate::keymap::KeymapSaver::new()),
            shortcuts_search_input,
            recording_shortcut_action: None,
            pending_shortcut_conflict: None,
            confirming_reset_all_shortcuts: false,
            zoomed_pane_id: None,
            active_split_drag: None,
            pending_split_root: None,
            pending_split_wait_pane_id: None,
            notifications_open: false,
            session_group_aliases: ui_prefs.session_group_aliases,
            alias_migration_in_flight: std::collections::HashSet::new(),
            alias_migration_retry_after: std::collections::HashMap::new(),
            rename_workspace_unsupported_owners: std::collections::HashMap::new(),
            team_chat_error: None,
            labs_bots_enabled: ui_prefs.labs_bots_enabled,
            agent_diagnostics: None,
            dynamic_creds_probing: false,
            rename_session_input,
            rename_server_input,
            rename_team_member_alias_input,
            daemon_reconnecting: false,
            dirty_output_panes: std::collections::HashSet::new(),
            catchup: Default::default(),
            sync_flush_timers: std::collections::HashSet::new(),
            predict_expire_timers: std::collections::HashSet::new(),
            last_synced_visible_panes: Vec::new(),
            sub_vis_tx,
            sub_stop_tx,
            file_watch_viewer_id: format!(
                "desktop-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ),
            active_file_watch: None,
            _file_watch_lease_task: None,
            current_files_dir: String::new(),
            files_filter_input,
            pending_clear_files_filter: false,
            quick_switcher_input,
            quick_switcher_selected: 0,
            quick_switcher_scroll_handle: ScrollHandle::new(),
            workspace_files: Vec::new(),
            workspace_diffs: Vec::new(),
            preview: None,
            preview_gen: 0,
            snapshot: WorkbenchSnapshot::default(),
            banner_message: None,
            notification_history: Vec::new(),
            next_notification_id: 1,
            status_notice_last: None,
            status_notice_shown_at: None,
            last_recorded_banner: None,
            pane_needs_you: Default::default(),
            node_update_status: BTreeMap::new(),
            bootstrap_progress: BTreeMap::new(),
            update_check: None,
            upgrade_rollback_notice: None,
            upgrade_rollback_dismissed: false,
            checking_updates: false,
            last_update_check_failure_kind: None,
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
            add_srv_verify_state: AddServerVerifyState::Idle,
            add_srv_verify_gen: 0,
            bootstrap_os: "linux".to_string(),
            bootstrap_arch: "x86_64".to_string(),
            bootstrap_plan: None,
            bootstrap_probe: None,
            bootstrap_outcome: None,
            bootstrap_busy: None,
            bootstrap_commands_expanded: false,
            connect_notice: None,
            pending_connect_servers: BTreeMap::new(),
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
            bot_name_input,
            bot_cron_input,
            bot_precheck_input,
            pair_mesh_tab: PairMeshTab::Invite,
            mesh_generated_token: None,
            mesh_peer_addr_input,
            mesh_peer_token_input,
            active_team_id: None,
            team_messages: Vec::new(),
            dispatches: Vec::new(),
            dispatch_acked_flash: std::collections::HashMap::new(),
            dispatch_anim_running: false,
            reduced_motion: team_chat::detect_reduced_motion(),
            team_chat_input,
            team_new_name_input,
            team_new_member_filter_input,
            team_new_selected_sessions: Vec::new(),
            expanded_dispatch_ids: std::collections::BTreeSet::new(),
            team_add_member_picker_open: false,
            team_context_menu: None,
            row_overflow_menu: None,
            team_chat_scroll_handle: ScrollHandle::new(),
            team_chat_history: team_chat::TeamChatHistory::default(),
            team_chat_older_retry_task: None,
            team_chat_rendered_ids: std::cell::RefCell::new(Vec::new()),
            tab_scroll_handle: ScrollHandle::new(),
            team_ac_selected: 0,
            team_ac_dismissed: false,
            last_saved_window_state: window_state::capture_window_state(window, cx),
            _subscriptions: vec![
                search_sub,
                ns_cwd_sub,
                rename_sub,
                rename_server_sub,
                rename_team_member_alias_sub,
                add_srv_search_sub,
                team_chat_sub,
                team_new_name_sub,
                team_new_member_filter_sub,
                terminal_font_size_sub,
                terminal_scrollback_lines_sub,
                files_filter_sub,
                todo_input_sub,
                shortcuts_search_sub,
                quick_switcher_sub,
                window_bounds_sub,
                window_activation_sub,
            ],
            _sub_task: sub_task,
            _snapshot_task: None,
            _keystroke_sub: keystroke_sub,
        };

        // Stage 1 (sync, 5 fast core RPCs): populate Servers, Workspaces, Sessions, and Teams
        // before first paint so switching to Workspaces or Teams never flashes an empty panel.
        let core_client = Arc::clone(&app.client);
        match app.runtime.block_on(fetch_core_snapshot(core_client)) {
            Ok(mut snap) => {
                app.local_protocol_mismatch = None;
                app.sync_tabs_with_snapshot(&mut snap);
                if let Some(lines) = snap
                    .status
                    .as_ref()
                    .and_then(|s| s.terminal_scrollback_lines)
                {
                    let clamped = tmate_protocol::clamp_scrollback_lines(lines);
                    app.terminal_scrollback_lines = clamped;
                    app.terminal_scrollback_lines_input.update(cx, |st, cx| {
                        st.set_value(clamped.to_string(), window, cx);
                    });
                }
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
            app.refresh_dispatches_async(cx);
            // Seed the Todo cache (rail badge); `todo.updated` pushes keep it current.
            app.refresh_todos_async(cx);

            // Stage 2 (async background): hydrate secondary panels (credentials, bots,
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
                            this.apply_snapshot(snap, cx);
                            this.migrate_legacy_workspace_aliases(cx);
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
        self.reconcile_terminal_search();
        self.sync_visible_panes_if_changed(cx);
        self.reconcile_todo_transient();
        self.sync_right_drawer_edge(cx);
        self.sync_workspace_file_watch_if_changed(cx);
        if !window.is_window_hovered()
            && self
                .terminal_buffers
                .values()
                .any(|buf| buf.scrollbar.hovered && !buf.scrollbar.dragging)
        {
            let weak = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.clear_all_scrollbar_hovers(None, false, cx);
                });
            });
        }
        let main_body = match self.active_view {
            ActiveView::Sessions => self.render_panes_view(cx).into_any_element(),
            ActiveView::TeamChat => self.render_team_chat_view(window, cx).into_any_element(),
            ActiveView::Bots if self.labs_bots_enabled => {
                self.render_bots_view(cx).into_any_element()
            }
            ActiveView::Servers => self.render_servers_view(window, cx).into_any_element(),
            ActiveView::Bots => self.render_panes_view(cx).into_any_element(),
            ActiveView::Settings => self.render_settings_view(cx).into_any_element(),
            ActiveView::SelfImproveDebug => {
                self.render_self_improve_debug_view(cx).into_any_element()
            }
        };

        let modal = self.render_active_modal(cx);
        let connect_toast = self.render_connect_toast(cx);
        let session_ctx_menu = self.render_pane_context_menu(cx);
        let terminal_pane_ctx_menu = self.render_terminal_pane_context_menu(cx);
        let team_ctx_menu = self.render_team_context_menu(cx);
        let server_ctx_menu = self.render_row_overflow_menu(cx);
        let todo_ctx_menu = self.render_todo_context_menu(cx);
        let right_drawer = self.render_right_drawer(cx);
        let tool_rail = self.render_tool_rail(cx);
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
                            )
                            .children(right_drawer)
                            .children(tool_rail),
                    )
                    .child(self.render_status_bar(cx)),
            )
            .children(connect_toast)
            .children(notifications_popover)
            .children(session_ctx_menu)
            .children(terminal_pane_ctx_menu)
            .children(team_ctx_menu)
            .children(server_ctx_menu)
            .children(todo_ctx_menu)
            .children(modal)
            .into_any_element()
    }
}

/// Fast Stage-1 startup snapshot: fetches the core RPCs needed to render a fully
/// populated Sidebar, Servers list, Workspaces, Sessions, and Teams on the very first frame.
/// Uses a zero upgrade-wait budget so if an in-place upgrade/rollback is active (e.g. Desktop
/// relaunched while the helper is still running), first paint fails fast instead of blocking
/// the GPUI main thread for 25s; background refresh/subscription will reconnect automatically.
async fn fetch_core_snapshot(
    client: Arc<TmateClient>,
) -> Result<WorkbenchSnapshot, tmate_client::ClientError> {
    let client = client.with_upgrade_wait_budget(Duration::ZERO);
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
    let credentials = client.list_credentials().await.ok();
    let dotenv_config = client.get_dotenv_config().await.unwrap_or_default();
    let shared_user_settings = client.get_shared_user_settings().await.ok();
    let (bot_rules, bot_runs) = client.list_bots().await.unwrap_or_default();
    // A failed fetch fails the refresh instead of faking "no approvals": an empty list would
    // hide live in-pane cards and drop their decided-version floors.
    let approvals_gen = crate::views::pane_needs_you::next_approval_fetch_gen();
    let approvals = client.list_approvals().await?;
    let audit_log = client.list_audit_log(60).await.unwrap_or_default();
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
        credentials,
        dotenv_config,
        shared_user_settings,
        bot_rules,
        bot_runs,
        approvals,
        approvals_gen,
        audit_log,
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

pub(crate) fn spawn_detached_desktop_restart(bin_path: &str) -> bool {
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

pub(crate) fn clean_terminal_tab_title(raw: &str) -> String {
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

impl Drop for TmateApp {
    fn drop(&mut self) {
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
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ParsedSshTarget, TmateApp, WorkbenchSnapshot, clean_terminal_tab_title,
        compute_outdated_dev_sync_targets, compute_outdated_release_targets, parse_ssh_command,
    };
    use tmate_domain::{
        DynamicCredentialKind, DynamicCredentialState, PaneRecord, PaneStatus, RuntimeKind,
        ServerRecord, ServerSource, ServerStatus,
    };
    use tmate_i18n::{Locale, TextKey, t};
    use tmate_protocol::CredentialCatalogView;

    #[test]
    fn r5_foreign_known_platform_skips_desktop_ssh_probe() {
        let make_srv = |status: ServerStatus, os: &str, arch: &str| {
            let mut srv = ServerRecord {
                id: "dvt02".into(),
                status,
                ..Default::default()
            };
            srv.capabilities.os = os.into();
            srv.capabilities.arch = arch.into();
            srv
        };

        let foreign_known = make_srv(ServerStatus::Foreign, "linux", "x86_64");
        assert_eq!(
            super::app::servers::known_platform_for_foreign_update(&foreign_known),
            Some(("linux".to_string(), "x86_64".to_string()))
        );

        let foreign_unknown_os = make_srv(ServerStatus::Foreign, "unknown", "x86_64");
        assert_eq!(
            super::app::servers::known_platform_for_foreign_update(&foreign_unknown_os),
            None
        );

        let foreign_empty_arch = make_srv(ServerStatus::Foreign, "linux", "");
        assert_eq!(
            super::app::servers::known_platform_for_foreign_update(&foreign_empty_arch),
            None
        );

        // Offline/Online peers still run the normal SSH probe path.
        let offline_known = make_srv(ServerStatus::Offline, "linux", "x86_64");
        assert_eq!(
            super::app::servers::known_platform_for_foreign_update(&offline_known),
            None
        );
    }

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
            dotenv_config: Default::default(),
            shared_user_settings: None,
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
            approvals_gen: 0,
            audit_log: Vec::new(),
            incompatible: Default::default(),
            last_error: None,
        };

        assert_eq!(snap.servers.len(), 2);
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
                agent_name: None,
                title: "teammate".into(),
                meta: "~/code/teammate".into(),
                right_label: "w1".into(),
                search_text: "teammate bash bmg-dev node-abc123 bmg-dev/w1/t1/p1".into(),
                exact_keys: Vec::new(),
                action: super::QuickSwitcherAction::SelectSession("s1".into()),
            },
            super::QuickSwitcherItem {
                id: "2".into(),
                kind: super::QuickSwitcherKind::Action,
                group_label: String::new(),
                is_active: false,
                agent_name: None,
                title: "New Terminal Tab".into(),
                meta: String::new(),
                right_label: "Ctrl+Shift+T".into(),
                search_text: "New Terminal Tab new tab terminal shell".into(),
                exact_keys: Vec::new(),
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
            agent_name: None,
            is_active: false,
            title: id.into(),
            meta: String::new(),
            right_label: String::new(),
            search_text: id.into(),
            exact_keys: Vec::new(),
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
        let missing = super::parse_ui_prefs("terminal_font_size=14\nunknown_legacy_pref=true\n");
        assert_eq!(missing.locale, Locale::En);

        let zh = super::UiPrefs {
            locale: Locale::ZhCn,
            terminal_font_size: 15.0,
            labs_bots_enabled: true,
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

    fn top_row_text(buf: &super::PaneTerminalBuffer) -> String {
        let (rows, _) = buf.grid.snapshot_rows();
        rows[0]
            .runs
            .iter()
            .map(|r| r.text.as_str())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn scrolled_back_view_stays_anchored_when_output_arrives() {
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        for i in 0..100 {
            buf.feed_output(format!("line-{i:03}\r\n").as_bytes());
        }
        buf.scroll_virtual_display(10);
        let top = top_row_text(&buf);
        assert_eq!(top, "line-081");

        for i in 100..105 {
            buf.feed_output(format!("line-{i:03}\r\n").as_bytes());
        }
        assert_eq!(buf.effective_display_offset(), 15);
        assert_eq!(buf.grid.display_offset(), 15);
        assert_eq!(top_row_text(&buf), top);

        // The next wheel-up step must reveal older lines, never snap back toward the bottom.
        buf.scroll_virtual_display(3);
        assert_eq!(top_row_text(&buf), "line-078");

        // At the live bottom new output keeps following the tail.
        buf.scroll_virtual_to_bottom();
        buf.feed_output(b"line-105\r\n");
        assert_eq!(buf.effective_display_offset(), 0);
    }

    #[test]
    fn paged_history_view_stays_anchored_when_local_scrollback_is_full() {
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        for i in 0..2_500 {
            buf.feed_output(format!("local-{i:04}\r\n").as_bytes());
        }
        buf.apply_history_metadata(Some(10_000), Some(0), Some(1));
        buf.set_virtual_display_offset(3_000);

        for i in 2_500..2_505 {
            buf.feed_output(format!("local-{i:04}\r\n").as_bytes());
        }
        // Runner scrollback is at its cap too: five more lines evict the five oldest.
        buf.apply_history_metadata(Some(10_000), Some(5), None);
        assert_eq!(buf.effective_display_offset(), 3_005);

        // A metadata-only update without new output must not move the view.
        buf.apply_history_metadata(Some(10_000), Some(5), None);
        assert_eq!(buf.effective_display_offset(), 3_005);
    }

    /// Page / search replies are snapshots of other instants and must never move the
    /// output-stream base: the first visible row and the local/page seam stay put after every
    /// single callback, whatever order page replies and output chunks arrive in.
    #[test]
    fn paged_view_first_row_and_seam_hold_after_every_racing_callback() {
        fn row_text(row: &tmate_term::RenderRow) -> String {
            row.runs
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        }
        let page = |start: u64| -> Vec<tmate_protocol::TerminalHistoryLine> {
            (start..start + 500)
                .map(|seq| tmate_protocol::TerminalHistoryLine {
                    seq,
                    ansi: format!("line-{seq:05}"),
                    wrapped: false,
                })
                .collect()
        };
        // Runner seq `k` is the line printed as `line-k`.
        let check = |buf: &super::PaneTerminalBuffer, step: &str| {
            let end = buf.stream_history_end_seq();
            let top = end - buf.effective_display_offset() as u64;
            assert_eq!(top, 7_000, "first row seq moved after {step}");
            let local_hist = buf.grid.history_size() as u64;
            let seam = end - local_hist;
            assert_eq!(
                row_text(&buf.grid.snapshot_grid_line(-(local_hist as i32))),
                format!("line-{seam:05}"),
                "local/page seam misaligned after {step}"
            );
            if let Some(cached) = buf.lookup_cached_history_row(top) {
                assert_eq!(
                    row_text(cached),
                    "line-07000",
                    "cached first row after {step}"
                );
                let (rows, _) = buf.compose_paginated_rows().expect("paged view");
                assert_eq!(
                    row_text(&rows[0]),
                    "line-07000",
                    "rendered first row after {step}"
                );
            }
        };
        let mut next = 0u64;
        let mut feed = |buf: &mut super::PaneTerminalBuffer, n: u64| {
            for _ in 0..n {
                buf.feed_output(format!("line-{next:05}\r\n").as_bytes());
                next += 1;
            }
        };

        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        feed(&mut buf, 10_010);
        // 10_010 lines on a 10-row grid: lines 0..=10_000 scrolled off.
        buf.apply_history_metadata(Some(10_001), Some(0), Some(1));
        buf.set_virtual_display_offset(3_001);
        check(&buf, "setup");

        // 1. Page reply produced after five more lines (it reports total 10_006) lands first.
        buf.insert_history_page(&page(7_000), 1);
        check(&buf, "page reply ahead of output");

        // 2. The output chunk carrying those five lines. Feed + metadata run in one callback
        //    (`apply_terminal_chunks`), so the view is only observable after both.
        feed(&mut buf, 5);
        buf.apply_history_metadata(Some(10_006), None, None);
        check(&buf, "output chunk");

        // 3. A same-generation page requested before the output lands late.
        buf.insert_history_page(&page(6_500), 1);
        check(&buf, "late stale page");

        // 4. Runner scrollback saturated: five more lines arrive as an oldest-only delta.
        feed(&mut buf, 5);
        buf.apply_history_metadata(None, Some(5), None);
        check(&buf, "saturated oldest-only output chunk");

        // 5. Page / search replies from another generation are ignored entirely.
        buf.insert_history_page(&page(7_000), 2);
        check(&buf, "foreign-generation page");
    }

    /// Regression: when new output pushed rows of a view straddling the local/page seam out of
    /// local scrollback, those already-received rows turned into placeholders and nothing
    /// re-read them until the next scroll. Checks every row of the viewport, not just its ends.
    #[test]
    fn paged_view_keeps_seam_rows_when_output_pushes_them_out_of_local() {
        fn row_text(row: &tmate_term::RenderRow) -> String {
            row.runs
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        }
        let viewport = |buf: &super::PaneTerminalBuffer| -> Vec<String> {
            let (rows, _) = buf.compose_paginated_rows().expect("paged view");
            rows.iter().map(row_text).collect()
        };
        let want = |top: u64| -> Vec<String> {
            (top..top + 10)
                .map(|seq| format!("line-{seq:05}"))
                .collect()
        };
        let page = |start: u64| -> Vec<tmate_protocol::TerminalHistoryLine> {
            (start..start + 500)
                .map(|seq| tmate_protocol::TerminalHistoryLine {
                    seq,
                    ansi: format!("line-{seq:05}"),
                    wrapped: false,
                })
                .collect()
        };
        let mut next = 0u64;
        let mut feed = |buf: &mut super::PaneTerminalBuffer, n: u64| {
            let mut bytes = String::new();
            for _ in 0..n {
                bytes.push_str(&format!("line-{next:05}\r\n"));
                next += 1;
            }
            buf.feed_output(bytes.as_bytes());
        };

        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        for _ in 0..10_010 {
            feed(&mut buf, 1);
        }
        buf.apply_history_metadata(Some(10_001), Some(0), Some(1));
        // Local scrollback holds 8_001..; cache holds ..=8_000. The view spans the seam.
        buf.insert_history_page(&page(7_501), 1);
        buf.set_virtual_display_offset(2_001);
        assert_eq!(viewport(&buf), want(8_000));

        // Five lines push 8_001..=8_005 out of local scrollback.
        feed(&mut buf, 5);
        buf.apply_history_metadata(Some(10_006), None, None);
        assert_eq!(viewport(&buf), want(8_000), "seam rows after output");
        assert_eq!(buf.desired_prefetch_before_seq(false), None);

        // A burst in one chunk pushes every remaining local row of the view out.
        feed(&mut buf, 30);
        buf.apply_history_metadata(Some(10_036), None, None);
        assert_eq!(viewport(&buf), want(8_000), "seam rows after a burst");

        // A view far from the seam is not copied; rows a burst pushes out are re-read by the
        // post-output prefetch (wired in `apply_terminal_chunks`) instead of staying blank.
        let mut far = super::PaneTerminalBuffer::with_size(80, 10);
        let mut next = 0u64;
        let mut feed_far = |buf: &mut super::PaneTerminalBuffer, n: u64| {
            let mut bytes = String::new();
            for _ in 0..n {
                bytes.push_str(&format!("line-{next:05}\r\n"));
                next += 1;
            }
            buf.feed_output(bytes.as_bytes());
        };
        for _ in 0..10_010 {
            feed_far(&mut far, 1);
        }
        far.apply_history_metadata(Some(10_001), Some(0), Some(1));
        far.set_virtual_display_offset(1_980);
        feed_far(&mut far, 40);
        far.apply_history_metadata(Some(10_041), None, None);
        assert!(far.desired_prefetch_before_seq(false).is_some());
        let panes_rs = include_str!("app/panes.rs");
        assert!(panes_rs.contains("for pid in scrolled_back_panes {\n            self.maybe_prefetch_terminal_history(&pid, cx);"));
    }

    /// Regression: a same-generation search reply taken after output the Desktop has not
    /// received yet mapped its future hits onto live rows (`+2`) and highlighted the wrong line.
    #[test]
    fn runner_search_hits_outside_stream_history_are_dropped() {
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        buf.apply_history_metadata(Some(10_000), Some(0), Some(1));
        buf.apply_history_metadata(None, Some(100), None);
        // Stream history is now [100, 10_100).
        assert_eq!(buf.runner_search_hit_line(10_099), Some(-1));
        assert_eq!(buf.runner_search_hit_line(100), Some(-10_000));
        assert_eq!(buf.runner_search_hit_line(10_100), None);
        assert_eq!(buf.runner_search_hit_line(10_102), None);
        assert_eq!(buf.runner_search_hit_line(99), None);
        let panes_rs = include_str!("app/panes.rs");
        assert!(panes_rs.contains("if let Some(line) = buf.runner_search_hit_line(m.seq) {"));
    }

    /// Regression: same-generation hits that raced ahead of the output stream were dropped for
    /// good, so the current search missed them even after the output caught up.
    #[test]
    fn ed3_generation_deferred_behind_a_catch_up_still_drops_stale_search_hits() {
        use crate::app::catchup::{CatchupReply, CatchupTracker, DeferredLive};
        use tmate_term::SearchMatch;
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        buf.apply_history_metadata(Some(1_000), Some(0), Some(1));
        buf.next_offset = 4_096;
        let hist_page: Vec<_> = (500..600)
            .map(|seq| tmate_protocol::TerminalHistoryLine {
                seq,
                ansi: format!("hist-{seq}"),
                wrapped: false,
            })
            .collect();
        buf.insert_history_page(&hist_page, 1);
        let mut matches = vec![SearchMatch {
            line: -5,
            start_col: 0,
            end_col: 3,
        }];
        let mut active = 0;
        let mut ahead = super::AheadSearchHits {
            pane_id: "p".into(),
            query: "abc".into(),
            generation: 1,
            base_end_seq: 1_000,
            hits: vec![(1_002, 0, 3)],
        };
        let mut owed = false;

        // A catch-up read is in flight when the ED3 frame arrives; the frame is deferred.
        let mut tracker = CatchupTracker::default();
        let ticket = tracker.begin("p").expect("catch-up read");
        let ed3 = tmate_protocol::TerminalChunk {
            pane_id: "p".into(),
            next_offset: 4_100,
            data: b"\x1b[3J".to_vec(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: Some(0),
            history_oldest_seq: Some(0),
            history_generation: Some(2),
        };
        assert!(tracker.defers_live("p"));
        assert_eq!(
            tracker.defer_live("p", buf.next_offset, &ed3),
            DeferredLive::Rerun
        );
        assert!(buf.absorb_deferred_history_generation(ed3.history_generation));
        assert_eq!(buf.history_generation, 2);
        assert!(buf.history_pages.is_empty(), "old-generation pages dropped");
        assert_eq!(
            buf.next_offset, 4_096,
            "the stream offset is the catch-up's"
        );
        assert_eq!(
            buf.runner_total_history_lines, 1_000,
            "sizes wait for the bytes"
        );
        // A stale or repeated generation is not absorbed again.
        assert!(!buf.absorb_deferred_history_generation(Some(2)));
        assert!(!buf.absorb_deferred_history_generation(Some(1)));
        assert!(!buf.absorb_deferred_history_generation(None));

        // The batch's search merge drops the old matches and held hits at once, but the
        // re-search waits: the screen has not received the clear yet.
        let regenerated = ahead.generation != buf.history_generation;
        assert!(ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert!(matches.is_empty() && ahead.hits.is_empty());
        assert!(!super::search_refresh_due(
            &mut owed,
            regenerated,
            tracker.catching_up("p")
        ));
        assert!(owed);
        assert!(!super::search_refresh_due(&mut owed, false, true));

        // The pre-ED3 read's reply lands first: its bytes predate the clear, and the deferred
        // frame is still owed by a rerun. Searching now would bring the old hits back.
        assert_eq!(
            tracker.finish(&ticket, true),
            CatchupReply::Apply { rerun: true }
        );
        assert!(!tracker.defers_live("p"), "live frames flow again");
        assert!(tracker.catching_up("p"), "the rerun is still owed");
        assert!(!ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert!(!super::search_refresh_due(
            &mut owed,
            false,
            tracker.catching_up("p")
        ));
        assert!(owed);

        // The rerun (carrying the clear) is in flight, then lands: the owed search runs once.
        let rerun = tracker.begin("p").expect("owed rerun");
        assert!(tracker.catching_up("p"));
        assert!(!super::search_refresh_due(
            &mut owed,
            false,
            tracker.catching_up("p")
        ));
        assert_eq!(
            tracker.finish(&rerun, true),
            CatchupReply::Apply { rerun: false }
        );
        assert!(super::search_refresh_due(
            &mut owed,
            false,
            tracker.catching_up("p")
        ));
        assert!(!owed);
        assert!(!super::search_refresh_due(&mut owed, false, false));

        // A failed read with a retry timer pending has not settled either.
        let failing = tracker.begin("p").expect("read");
        assert!(matches!(
            tracker.finish(&failing, false),
            CatchupReply::Failed { retry: Some(_) }
        ));
        assert!(tracker.catching_up("p"));

        // Wiring: deferred frames hand over their generation; the re-search honours catch-up.
        let panes_rs = include_str!("app/panes.rs");
        assert!(panes_rs.contains(
            "                } else if let Some(buf) = self.terminal_buffers.get_mut(&chunk.pane_id)\n                    && buf.absorb_deferred_history_generation(chunk.history_generation)\n                    && buf.virtual_display_offset > 0\n                {\n                    // The old generation's pages are gone: re-read the view's rows.\n                    scrolled_back_panes.push(chunk.pane_id.clone());"
        ));
        assert!(panes_rs.contains("let catching_up = self.catchup.catching_up(&ahead.pane_id);"));
        // A live frame settles (and un-dirties) only from the local end it actually advances.
        assert!(panes_rs.contains(
            "            let settled = if is_live_push {\n                self.catchup\n                    .caught_up_live(&chunk.pane_id, buf.next_offset, chunk.next_offset)\n            } else {\n                self.catchup\n                    .reply_reaches_reported_end(&chunk.pane_id, chunk.next_offset)\n            };\n            if settled {\n                self.dirty_output_panes.remove(&chunk.pane_id);"
        ));
        assert!(panes_rs.contains(
            "                        self.catchup\n                            .note_reported_end(&chunk.pane_id, chunk.next_offset);"
        ));
        assert!(panes_rs.contains(
            "                // its last reply carried nothing new.\n                this.merge_caught_up_search_hits(cx);"
        ));
        // An announced end is noted before the pane turns dirty, and an authoritative rebuild
        // drops the old stream's ends.
        assert!(panes_rs.contains(
            "                        this.catchup.note_announced_end(&pid, end);\n                        this.dirty_output_panes.insert(pid.clone());"
        ));
        assert!(panes_rs.contains(
            "                } else {\n                    self.catchup\n                        .stream_rebuilt(&chunk.pane_id, chunk.next_offset);"
        ));
        assert!(panes_rs.contains(
            "                            if let Ok(chunk) = &chunk_res {\n                                this.catchup.stream_rebuilt(&pane_id, chunk.next_offset);"
        ));
        assert!(panes_rs.contains(
            "if crate::search_refresh_due(&mut self.term_search_refresh_owed, regenerated, catching_up) {\n            self.refresh_terminal_search(cx);"
        ));
    }

    #[test]
    fn same_offset_history_change_refetches_the_paged_view() {
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        for i in 0..2_500 {
            buf.grid.feed(format!("local-{i:04}\r\n").as_bytes());
        }
        assert!(buf.apply_history_metadata(Some(10_000), Some(0), Some(1)));
        buf.set_virtual_display_offset(3_995);
        let page: Vec<_> = (6_000..6_500)
            .map(|seq| tmate_protocol::TerminalHistoryLine {
                seq,
                ansi: format!("hist-{seq:05}"),
                wrapped: false,
            })
            .collect();
        buf.insert_history_page(&page, 1);
        let lower: Vec<_> = (5_500..6_000)
            .map(|seq| tmate_protocol::TerminalHistoryLine {
                seq,
                ansi: format!("hist-{seq:05}"),
                wrapped: false,
            })
            .collect();
        buf.insert_history_page(&lower, 1);
        assert!(buf.compose_paginated_rows().is_some());
        assert_eq!(buf.desired_prefetch_before_seq(false), None, "view covered");

        // Repeated metadata is no change and must not refetch.
        assert!(!buf.apply_history_metadata(Some(10_000), Some(0), Some(1)));
        assert!(!buf.apply_history_metadata(None, None, None));

        // A resize reflow at the same byte offset: new generation, history still deep.
        assert!(buf.apply_history_metadata(Some(9_000), Some(0), Some(2)));
        assert!(buf.virtual_display_offset > 0);
        assert!(
            buf.desired_prefetch_before_seq(false).is_some(),
            "the paged view has rows to re-read"
        );
        // Eviction or growth within a generation also changes what the view shows.
        assert!(buf.apply_history_metadata(Some(9_000), Some(100), Some(2)));
        assert!(buf.apply_history_metadata(Some(9_050), None, None));
        // An older generation's frame is ignored.
        assert!(!buf.apply_history_metadata(Some(1), Some(0), Some(1)));

        // Wiring: a metadata change queues the scrolled-back pane even without new bytes.
        let panes_rs = include_str!("app/panes.rs");
        assert!(panes_rs.contains(
            "                || chunk.history_generation.is_some())\n                && buf.apply_history_metadata(\n                    chunk.total_history_lines,\n                    chunk.history_oldest_seq,\n                    chunk.history_generation,\n                )\n                && buf.virtual_display_offset > 0\n            {\n                // A reflow or clear at the same byte offset still replaces the paged rows.\n                scrolled_back_panes.push(chunk.pane_id.clone());"
        ));
    }

    /// Regression: a catch-up reply at the requested offset with no bytes but new history
    /// metadata (resize reflow, ED3) was dropped, so the paged view kept the old row count.
    #[test]
    fn same_offset_catch_up_reply_with_new_history_metadata_is_applied() {
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        assert!(buf.apply_history_metadata(Some(10_000), Some(100), Some(2)));
        let reply = |total, oldest, generation| tmate_protocol::TerminalChunk {
            pane_id: "p".into(),
            next_offset: 4_096,
            data: Vec::new(),
            exited: false,
            exit_code: None,
            last_command_exit_code: None,
            total_history_lines: total,
            history_oldest_seq: oldest,
            history_generation: generation,
        };
        assert!(!buf.history_metadata_differs(&reply(None, None, None)));
        assert!(!buf.history_metadata_differs(&reply(Some(10_000), Some(100), Some(2))));
        assert!(
            !buf.history_metadata_differs(&reply(None, Some(50), Some(1))),
            "older generation / evicted floor is not news"
        );
        assert!(buf.history_metadata_differs(&reply(Some(9_000), None, None)));
        assert!(buf.history_metadata_differs(&reply(None, Some(200), None)));
        assert!(buf.history_metadata_differs(&reply(None, None, Some(3))));

        // Wiring: such a reply reaches apply_terminal_chunks (apply_history_metadata + refetch).
        let panes_rs = include_str!("app/panes.rs");
        // A reply that paints nothing still settles the pane once it reaches the reported end.
        let settle = panes_rs
            .find(
                "                        if !rerun\n                            && let Ok(chunk) = &chunk_res\n                            && this\n                                .catchup\n                                .reply_reaches_reported_end(&pane_id, chunk.next_offset)\n                        {\n                            this.dirty_output_panes.remove(&pane_id);\n                        }",
            )
            .expect("reply handler settles before deciding to paint");
        let paint = panes_rs
            .find("                        if let Ok(chunk) = chunk_res\n")
            .expect("paint check");
        assert!(settle < paint);
        assert!(panes_rs.contains(
            "                                || chunk.next_offset != offset\n                                || this\n                                    .terminal_buffers\n                                    .get(&pane_id)\n                                    .is_none_or(|b| b.history_metadata_differs(&chunk)))"
        ));
    }

    #[test]
    fn ahead_search_hits_merge_once_output_catches_up() {
        use tmate_term::SearchMatch;
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        buf.apply_history_metadata(Some(1_000), Some(0), Some(1));
        // Stream history is [0, 1_000).
        let m = |line: i32, start_col: usize| SearchMatch {
            line,
            start_col,
            end_col: start_col + 3,
        };
        let mut matches = vec![m(-5, 0), m(3, 1)];
        let mut active = 0; // the history hit at line -5
        let mut ahead = super::AheadSearchHits {
            pane_id: "pane-a".into(),
            query: "abc".into(),
            generation: 1,
            base_end_seq: 1_000,
            hits: vec![(1_002, 4, 7), (1_010, 2, 5)],
        };

        // Output not yet there: nothing merges, nothing moves.
        assert!(!ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert_eq!(matches, vec![m(-5, 0), m(3, 1)]);

        // Three lines arrive: seq 1_002 is now the newest history row (line -1).
        buf.apply_history_metadata(Some(1_003), None, None);
        assert!(ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert_eq!(
            matches,
            vec![
                m(-8, 0),
                SearchMatch {
                    line: -1,
                    start_col: 4,
                    end_col: 7
                },
                m(0, 1)
            ]
        );
        assert_eq!(active, 0, "active match follows its row");
        assert_eq!(ahead.hits, vec![(1_010, 2, 5)]);

        // The rest catches up; a hit that is also a re-based live match is not duplicated.
        let mut dup = vec![m(0, 2)]; // live row 0 at base 1_005 is seq 1_005
        let mut dup_active = 0;
        let mut dup_ahead = super::AheadSearchHits {
            hits: vec![(1_005, 2, 5)],
            base_end_seq: 1_005,
            ..ahead.clone()
        };
        buf.apply_history_metadata(Some(1_011), None, None);
        assert!(ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert!(ahead.hits.is_empty());
        assert!(matches.contains(&SearchMatch {
            line: -1,
            start_col: 2,
            end_col: 5
        }));
        assert!(dup_ahead.merge_caught_up(&buf, &mut dup, &mut dup_active));
        assert_eq!(dup, vec![m(-6, 2)]);

        // A new generation invalidates held hits instead of mapping them onto wrong rows.
        let mut stale = super::AheadSearchHits {
            hits: vec![(1_012, 0, 3)],
            base_end_seq: 1_011,
            ..ahead.clone()
        };
        buf.apply_history_metadata(Some(50), Some(0), Some(2));
        assert!(!matches.is_empty());
        active = matches.len() - 1;
        assert!(stale.merge_caught_up(&buf, &mut matches, &mut active));
        assert!(stale.hits.is_empty());
        // Shown matches carry old-generation coordinates: they must not stay visible or
        // navigable, and later output must not revive them.
        assert!(matches.is_empty(), "stale matches survive a new generation");
        assert_eq!(active, 0);
        assert_eq!(stale.generation, 2);
        buf.apply_history_metadata(Some(60), None, None);
        let _ = stale.merge_caught_up(&buf, &mut matches, &mut active);
        assert!(matches.is_empty());

        // Wiring: merged after every output batch; dropped on close and on a new search.
        let panes_rs = include_str!("app/panes.rs");
        assert!(
            panes_rs.contains("self.merge_caught_up_search_hits(cx);\n        all_answerbacks")
        );
        // A new generation re-runs the search for the same pane and query (once any
        // in-flight catch-up has landed; see the ED3 + catch-up test).
        assert!(panes_rs.contains(
            "regenerated, catching_up) {\n            self.refresh_terminal_search(cx);"
        ));
        assert!(panes_rs.contains("ahead.push((m.seq, start_col, end_col));"));
        assert!(
            panes_rs.contains(
                "self.term_search_matches.clear();\n        self.term_search_ahead = None;"
            )
        );
        assert!(panes_rs.contains(
            "let search_gen = self.term_search_gen;\n        self.term_search_ahead = None;"
        ));
    }

    /// Regression: scrolling along the local/page seam while output streams appended every
    /// retained screen to one page without bound, and rows the runner evicted stayed cached.
    #[test]
    fn seam_cache_stays_bounded_and_drops_runner_evicted_rows() {
        fn row_text(row: &tmate_term::RenderRow) -> String {
            row.runs
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        }
        let page = |start: u64| -> Vec<tmate_protocol::TerminalHistoryLine> {
            (start..start + 500)
                .map(|seq| tmate_protocol::TerminalHistoryLine {
                    seq,
                    ansi: format!("line-{seq:05}"),
                    wrapped: false,
                })
                .collect()
        };
        let check_cache = |buf: &super::PaneTerminalBuffer, step: &str| {
            let total: usize = buf.history_pages.iter().map(|p| p.rows.len()).sum();
            assert!(
                total <= super::MAX_CACHED_HISTORY_ROWS,
                "{step}: {total} rows"
            );
            assert!(buf.history_pages.len() <= super::MAX_CACHED_HISTORY_PAGES);
            for p in &buf.history_pages {
                assert!(p.rows.len() <= super::HISTORY_PAGE_SIZE as usize, "{step}");
                assert_eq!(p.rows.len() as u64, p.end_seq - p.start_seq, "{step}");
                assert!(p.start_seq >= buf.runner_history_oldest_seq, "{step}");
                for (seq, row) in (p.start_seq..p.end_seq).zip(&p.rows) {
                    assert_eq!(row_text(row), format!("line-{seq:05}"), "{step}");
                }
            }
        };
        let mut next = 0u64;
        let mut feed = |buf: &mut super::PaneTerminalBuffer, n: u64| {
            let mut bytes = String::new();
            for _ in 0..n {
                bytes.push_str(&format!("line-{next:05}\r\n"));
                next += 1;
            }
            buf.feed_output(bytes.as_bytes());
        };

        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        for _ in 0..10_010 {
            feed(&mut buf, 1);
        }
        let mut total = 10_001u64;
        buf.apply_history_metadata(Some(total), Some(0), Some(1));
        buf.insert_history_page(&page(7_501), 1);
        buf.set_virtual_display_offset(2_001);
        // Follow the seam for 3_000 lines of output: every viewport stays fully populated.
        for step in 0..600 {
            feed(&mut buf, 5);
            total += 5;
            buf.apply_history_metadata(Some(total), None, None);
            let v = buf.effective_display_offset();
            buf.set_virtual_display_offset(v - 5);
            let top = buf.stream_history_end_seq() - buf.effective_display_offset() as u64;
            let (rows, _) = buf.compose_paginated_rows().expect("paged view");
            let got: Vec<String> = rows.iter().map(row_text).collect();
            let want: Vec<String> = (top..top + 10).map(|s| format!("line-{s:05}")).collect();
            assert_eq!(got, want, "viewport at step {step}");
        }
        check_cache(&buf, "after seam scrolling");

        // The runner evicts into the middle of a cached page: its evicted prefix goes too.
        let first = buf.history_pages.iter().map(|p| p.start_seq).min().unwrap();
        let oldest = first + 7;
        buf.apply_history_metadata(Some(total - oldest), Some(oldest), None);
        check_cache(&buf, "after oldest advanced");
        assert_eq!(
            buf.history_pages.iter().map(|p| p.start_seq).min(),
            Some(oldest)
        );
        // A page reply straddling `oldest` caches only rows the runner still holds.
        buf.insert_history_page(&page(oldest - 100), 1);
        check_cache(&buf, "after straddling page reply");
    }

    /// Regression: with the cache full, output and page replies evicted the seam page on screen
    /// by pure LRU (rendering never refreshes `last_used_tick`), so the view's first rows fell
    /// back to placeholders until a re-read landed.
    #[test]
    fn full_seam_cache_never_evicts_the_page_on_screen() {
        fn row_text(row: &tmate_term::RenderRow) -> String {
            row.runs
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        }
        let page = |start: u64| -> Vec<tmate_protocol::TerminalHistoryLine> {
            (start..start + 500)
                .map(|seq| tmate_protocol::TerminalHistoryLine {
                    seq,
                    ansi: format!("line-{seq:05}"),
                    wrapped: false,
                })
                .collect()
        };
        let mut next = 0u64;
        let mut feed = |buf: &mut super::PaneTerminalBuffer, n: u64| {
            let mut bytes = String::new();
            for _ in 0..n {
                bytes.push_str(&format!("line-{next:05}\r\n"));
                next += 1;
            }
            buf.feed_output(bytes.as_bytes());
        };
        let check = |buf: &super::PaneTerminalBuffer, step: &str| {
            let top = buf.stream_history_end_seq() - buf.effective_display_offset() as u64;
            let (rows, _) = buf.compose_paginated_rows().expect("paged view");
            let got: Vec<String> = rows.iter().map(row_text).collect();
            let want: Vec<String> = (top..top + 10).map(|s| format!("line-{s:05}")).collect();
            assert_eq!(got, want, "viewport after {step}");
            assert!(buf.history_pages.len() <= super::MAX_CACHED_HISTORY_PAGES);
        };

        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        for _ in 0..10_010 {
            feed(&mut buf, 1);
        }
        buf.apply_history_metadata(Some(10_001), Some(0), Some(1));
        // The view spans the local/page seam at 8_001; its page is the least recently used.
        buf.insert_history_page(&page(7_501), 1);
        buf.set_virtual_display_offset(2_001);
        buf.insert_history_page(&page(7_001), 1);
        buf.insert_history_page(&page(6_501), 1);
        assert_eq!(buf.history_pages.len(), super::MAX_CACHED_HISTORY_PAGES);
        check(&buf, "full cache");

        // Output turns the seam rows into a new cached page: the cache is over its cap.
        feed(&mut buf, 5);
        buf.apply_history_metadata(Some(10_006), None, None);
        check(&buf, "output with a full cache");
        // A late page reply for an older range must not push the view's pages out either.
        buf.insert_history_page(&page(6_001), 1);
        check(&buf, "page reply with a full cache");
        feed(&mut buf, 30);
        buf.apply_history_metadata(Some(10_036), None, None);
        check(&buf, "burst with a full cache");
    }

    /// Regression: when every cached page overlapped the view, the cap fell back to pure LRU and
    /// dropped the seam page that alone covered an on-screen row (`seq 8000` became a placeholder)
    /// while two redundant pages stayed.
    #[test]
    fn full_cache_of_overlapping_pages_keeps_the_only_page_for_a_visible_row() {
        fn row_text(row: &tmate_term::RenderRow) -> String {
            row.runs
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        }
        let page = |start: u64| -> Vec<tmate_protocol::TerminalHistoryLine> {
            (start..start + 500)
                .map(|seq| tmate_protocol::TerminalHistoryLine {
                    seq,
                    ansi: format!("line-{seq:05}"),
                    wrapped: false,
                })
                .collect()
        };
        let mut next = 0u64;
        let mut feed = |buf: &mut super::PaneTerminalBuffer, n: u64| {
            let mut bytes = String::new();
            for _ in 0..n {
                bytes.push_str(&format!("line-{next:05}\r\n"));
                next += 1;
            }
            buf.feed_output(bytes.as_bytes());
        };
        let check = |buf: &super::PaneTerminalBuffer, step: &str| {
            let top = buf.stream_history_end_seq() - buf.effective_display_offset() as u64;
            let (rows, _) = buf.compose_paginated_rows().expect("paged view");
            let got: Vec<String> = rows.iter().map(row_text).collect();
            let want: Vec<String> = (top..top + 10).map(|s| format!("line-{s:05}")).collect();
            assert_eq!(got, want, "viewport after {step}");
            assert!(buf.history_pages.len() <= super::MAX_CACHED_HISTORY_PAGES);
            assert!(buf.cached_history_rows() <= super::MAX_CACHED_HISTORY_ROWS);
        };

        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        for _ in 0..10_010 {
            feed(&mut buf, 1);
        }
        buf.apply_history_metadata(Some(10_001), Some(0), Some(1));
        // View [7998, 8008) straddles the local/page seam at 8_001; only the oldest-used page
        // `[7501, 8001)` holds seq 8000.
        buf.insert_history_page(&page(7_501), 1);
        buf.set_virtual_display_offset(2_003);
        buf.insert_history_page(&page(7_499), 1);
        buf.insert_history_page(&page(7_500), 1);
        assert_eq!(buf.history_pages.len(), super::MAX_CACHED_HISTORY_PAGES);
        check(&buf, "three overlapping pages");

        // Output turns the seam rows into a fourth page: all four overlap the view.
        feed(&mut buf, 7);
        buf.apply_history_metadata(Some(10_008), None, None);
        check(&buf, "output with four overlapping pages");
        feed(&mut buf, 30);
        buf.apply_history_metadata(Some(10_038), None, None);
        check(&buf, "burst with overlapping pages");
    }

    /// Regression: when the runner evicted rows within one generation (`oldest` 4000 -> 4001),
    /// matches were only re-based, so the stale seq-4000 match stayed and Next/Prev clamped to
    /// the wrong row.
    #[test]
    fn search_matches_drop_rows_the_runner_evicted_within_a_generation() {
        use tmate_term::SearchMatch;
        let m = |line: i32| SearchMatch {
            line,
            start_col: 0,
            end_col: 4,
        };
        let seq_of = |buf: &super::PaneTerminalBuffer, line: i32| {
            (buf.stream_history_end_seq() as i64 + line as i64) as u64
        };
        let ahead = |base_end_seq| super::AheadSearchHits {
            pane_id: "pane-a".into(),
            query: "line".into(),
            generation: 1,
            base_end_seq,
            hits: Vec::new(),
        };

        // Output moves `oldest` with the end: the active seq-4000 match falls out of the window.
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        buf.apply_history_metadata(Some(5_000), Some(4_000), Some(1));
        // Seqs 4000, 4002, 4500.
        let mut matches = vec![m(-1_000), m(-998), m(-500)];
        let mut active = 0;
        let mut hold = ahead(5_000);
        buf.apply_history_metadata(Some(5_001), Some(4_001), None);
        assert!(hold.merge_caught_up(&buf, &mut matches, &mut active));
        let seqs: Vec<u64> = matches.iter().map(|x| seq_of(&buf, x.line)).collect();
        assert_eq!(seqs, vec![4_002, 4_500]);
        assert_eq!(seq_of(&buf, matches[active].line), 4_002);

        // The runner trims its window without new output (end stays 5000): still dropped.
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        buf.apply_history_metadata(Some(5_000), Some(4_000), Some(1));
        let mut matches = vec![m(-1_000), m(-998), m(-500)];
        let mut active = 2;
        let mut hold = ahead(5_000);
        buf.apply_history_metadata(Some(999), Some(4_001), None);
        assert_eq!(buf.stream_history_end_seq(), 5_000);
        assert!(hold.merge_caught_up(&buf, &mut matches, &mut active));
        assert_eq!(matches.len(), 2);
        assert_eq!(seq_of(&buf, matches[active].line), 4_500);

        // Every match evicted: the list empties without an out-of-range index.
        buf.apply_history_metadata(Some(5_002), Some(4_600), None);
        assert!(hold.merge_caught_up(&buf, &mut matches, &mut active));
        assert!(matches.is_empty());
        assert_eq!(active, 0);
        assert!(!hold.merge_caught_up(&buf, &mut matches, &mut active));
    }

    /// Regression: while ahead hits were still pending, output did not re-base the matches
    /// already shown, so the highlight slid one row per line (`line-0996` lit `line-0997`).
    #[test]
    fn existing_search_matches_follow_output_while_ahead_hits_pend() {
        use tmate_term::SearchMatch;
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        buf.apply_history_metadata(Some(1_000), Some(0), Some(1));
        let m = |line: i32| SearchMatch {
            line,
            start_col: 0,
            end_col: 9,
        };
        // `line-0996` is seq 996: line -4 at stream end 1_000.
        let mut matches = vec![m(-4)];
        let mut active = 0;
        let mut ahead = super::AheadSearchHits {
            pane_id: "pane-a".into(),
            query: "line".into(),
            generation: 1,
            base_end_seq: 1_000,
            hits: vec![(1_005, 0, 9)],
        };
        let seq_of = |buf: &super::PaneTerminalBuffer, line: i32| {
            (buf.stream_history_end_seq() as i64 + line as i64) as u64
        };

        // One line arrives; the held hit is still ahead.
        buf.apply_history_metadata(Some(1_001), None, None);
        assert!(ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert_eq!(seq_of(&buf, matches[active].line), 996);
        assert_eq!(ahead.hits.len(), 1);
        // No new output: nothing moves.
        assert!(!ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert_eq!(seq_of(&buf, matches[active].line), 996);

        // The held hit catches up: active index and highlight keep the same text row.
        buf.apply_history_metadata(Some(1_006), None, None);
        assert!(ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert_eq!(matches.len(), 2);
        assert_eq!(seq_of(&buf, matches[active].line), 996);
        assert!(ahead.hits.is_empty());

        // With nothing held, later output still re-bases the matches.
        buf.apply_history_metadata(Some(1_010), None, None);
        assert!(ahead.merge_caught_up(&buf, &mut matches, &mut active));
        assert_eq!(seq_of(&buf, matches[active].line), 996);
        assert_eq!(seq_of(&buf, matches[1].line), 1_005);

        // Wiring: the anchor lives for the whole search, not just while hits are held.
        let panes_rs = include_str!("app/panes.rs");
        assert!(!panes_rs.contains("if ahead.hits.is_empty() {"));
        assert!(panes_rs.contains("this.term_search_ahead = Some(crate::AheadSearchHits {"));
        assert!(panes_rs.contains(
            "self.term_search_matches = buf.grid.search_text(&query);\n        self.term_search_ahead = (!query.is_empty())"
        ));
    }

    #[test]
    fn pane_terminal_buffer_paginates_lru_evicts_and_invalidates_generation() {
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        for i in 0..2_500 {
            buf.grid.feed(format!("local-{i:04}\r\n").as_bytes());
        }
        assert_eq!(
            buf.grid.history_size(),
            tmate_term::DESKTOP_LOCAL_SCROLLBACK_LINES
        );

        buf.apply_history_metadata(Some(10_000), Some(0), Some(1));
        assert_eq!(buf.effective_total_history_lines(), 10_000);

        buf.set_virtual_display_offset(1_800);
        assert_eq!(buf.desired_prefetch_before_seq(false), Some(8_000));
        assert!(buf.compose_paginated_rows().is_none());

        let make_page = |start: u64| -> Vec<tmate_protocol::TerminalHistoryLine> {
            (start..start + 500)
                .map(|seq| tmate_protocol::TerminalHistoryLine {
                    seq,
                    ansi: format!("hist-{seq:05}"),
                    wrapped: false,
                })
                .collect()
        };
        buf.insert_history_page(&make_page(7500), 1);
        buf.insert_history_page(&make_page(7000), 1);
        buf.insert_history_page(&make_page(6500), 1);
        buf.insert_history_page(&make_page(6000), 1);
        // Over the cap the page farthest from the view (top seq 8_200) goes first.
        assert_eq!(buf.history_pages.len(), super::MAX_CACHED_HISTORY_PAGES);
        assert!(buf.lookup_cached_history_row(7500).is_some());
        assert!(buf.lookup_cached_history_row(6000).is_none());

        buf.set_virtual_display_offset(3_995);
        buf.insert_history_page(&make_page(6000), 1);
        assert!(buf.lookup_cached_history_row(7500).is_none());
        assert!(buf.lookup_cached_history_row(6000).is_some());
        let (rows, v_off) = buf
            .compose_paginated_rows()
            .expect("should compose paginated rows above local window");
        assert_eq!(v_off, 3_995);
        assert_eq!(rows.len(), 10);

        // Normal eviction advances oldest_seq without bumping generation; cached absolute-seq
        // pages above oldest_seq stay valid and address the exact same line.
        buf.apply_history_metadata(Some(10_000), Some(300), Some(1));
        assert_eq!(buf.history_generation, 1);
        assert_eq!(buf.runner_history_oldest_seq, 300);
        assert!(buf.lookup_cached_history_row(6000).is_some());
        // With end_seq = 10_300, local_start = 8_300; approaching local top requests before 8_300.
        buf.set_virtual_display_offset(1_800);
        assert_eq!(buf.desired_prefetch_before_seq(false), Some(8_300));

        buf.apply_history_metadata(Some(5_000), Some(0), Some(2));
        assert!(buf.history_pages.is_empty());
        assert_eq!(buf.history_generation, 2);
        assert_eq!(buf.effective_total_history_lines(), 5_000);

        // Stale older-generation page reply must be discarded and must not roll back cache/metadata.
        buf.insert_history_page(&make_page(1000), 1);
        assert_eq!(buf.history_generation, 2);
        assert_eq!(buf.runner_total_history_lines, 5_000);
        assert_eq!(buf.runner_history_oldest_seq, 0);
        assert!(buf.history_pages.is_empty());

        // Newer page in current generation is accepted, then an older-generation reply still cannot overwrite it.
        buf.insert_history_page(&make_page(2000), 2);
        assert_eq!(buf.history_pages.len(), 1);
        buf.insert_history_page(&make_page(1500), 1);
        assert_eq!(buf.history_generation, 2);
        assert_eq!(buf.runner_total_history_lines, 5_000);
        assert_eq!(buf.history_pages.len(), 1);
        assert!(buf.lookup_cached_history_row(2000).is_some());
        assert!(buf.lookup_cached_history_row(1500).is_none());

        buf.history_paging_supported = false;
        assert_eq!(
            buf.effective_total_history_lines(),
            tmate_term::DESKTOP_LOCAL_SCROLLBACK_LINES
        );
        assert!(buf.desired_prefetch_before_seq(false).is_none());
    }

    #[test]
    fn pane_terminal_buffer_accepts_new_runner_history_after_restart() {
        let mut buf = super::PaneTerminalBuffer::with_size(80, 10);
        let make_page = |start: u64, prefix: &str| -> Vec<tmate_protocol::TerminalHistoryLine> {
            (start..start + 50)
                .map(|seq| tmate_protocol::TerminalHistoryLine {
                    seq,
                    ansi: format!("{prefix}-{seq:05}"),
                    wrapped: false,
                })
                .collect()
        };

        // Old runner at generation 5_000 with evicted history (oldest_seq = 400).
        buf.apply_history_metadata(Some(3_000), Some(400), Some(5_000));
        buf.insert_history_page(&make_page(400, "old"), 5_000);
        assert_eq!(buf.history_generation, 5_000);
        assert_eq!(buf.runner_history_oldest_seq, 400);
        assert_eq!(buf.history_pages.len(), 1);

        // Case 1: Runner restarts with a strictly higher time-seeded generation (e.g. 6_024)
        // even before an offset-0 reset chunk arrives: old pages are invalidated and oldest_seq resets.
        buf.apply_history_metadata(Some(2_500), Some(0), Some(6_024));
        assert_eq!(buf.history_generation, 6_024);
        assert_eq!(buf.runner_history_oldest_seq, 0);
        assert!(buf.history_pages.is_empty());
        buf.insert_history_page(&make_page(0, "new1"), 6_024);
        assert_eq!(buf.history_pages.len(), 1);
        assert!(buf.lookup_cached_history_row(0).is_some());

        // Case 2: Desktop receives an authoritative runner-restart reset (`reset_for_runner_restart`),
        // e.g. followed by an older runner binary or clock-stepped instance whose generation starts at 1.
        buf.reset_for_runner_restart(80, 10);
        assert_eq!(buf.history_generation, 0);
        assert_eq!(buf.runner_history_oldest_seq, 0);
        assert!(buf.history_pages.is_empty());

        buf.apply_history_metadata(Some(2_200), Some(10), Some(1));
        assert_eq!(buf.history_generation, 1);
        assert_eq!(buf.runner_total_history_lines, 2_200);
        assert_eq!(buf.runner_history_oldest_seq, 10);
        buf.insert_history_page(&make_page(10, "new2"), 1);
        assert_eq!(buf.history_pages.len(), 1);
        assert!(buf.lookup_cached_history_row(10).is_some());
    }

    #[test]
    fn bootstrap_progress_formats_all_stages_in_en_and_zh() {
        let delegating = super::BootstrapProgressUi {
            stage: "delegating".into(),
            peer: Some("bmg-dev".into()),
            fetched_bytes: None,
            total_bytes: None,
        };
        assert_eq!(
            super::format_bootstrap_progress(Locale::En, &delegating),
            "Delegating to bmg-dev…"
        );
        assert_eq!(
            super::format_bootstrap_progress(Locale::ZhCn, &delegating),
            "委托给 bmg-dev…"
        );

        let fetching = super::BootstrapProgressUi {
            stage: "fetching".into(),
            peer: Some("majian-desk".into()),
            fetched_bytes: Some(12 * 1024 * 1024 + 307 * 1024),
            total_bytes: Some(27 * 1024 * 1024 + 717 * 1024),
        };
        assert_eq!(
            super::format_bootstrap_progress(Locale::En, &fetching),
            "Fetching from majian-desk 12.3/27.7 MiB (44%)"
        );
        assert_eq!(
            super::format_bootstrap_progress(Locale::ZhCn, &fetching),
            "正在从 majian-desk 拉取 12.3/27.7 MiB (44%)"
        );

        let installing = super::BootstrapProgressUi {
            stage: "installing".into(),
            peer: None,
            fetched_bytes: None,
            total_bytes: None,
        };
        assert_eq!(
            super::format_bootstrap_progress(Locale::En, &installing),
            "Installing via SSH…"
        );
        assert_eq!(
            super::format_bootstrap_progress(Locale::ZhCn, &installing),
            "通过 SSH 安装…"
        );

        let starting = super::BootstrapProgressUi {
            stage: "starting".into(),
            peer: None,
            fetched_bytes: None,
            total_bytes: None,
        };
        assert_eq!(
            super::format_bootstrap_progress(Locale::En, &starting),
            "Waiting for startup…"
        );
        assert_eq!(
            super::format_bootstrap_progress(Locale::ZhCn, &starting),
            "等待启动…"
        );
    }

    #[test]
    fn reconcile_pending_connect_servers_drops_stale_failures_on_recovery() {
        use super::{PendingConnectCard, PendingConnectState, ServerConnectNotice, TmateApp};
        use std::collections::BTreeMap;
        use tmate_domain::{ServerRecord, ServerStatus};

        let make_srv = |id: &str, status: ServerStatus| ServerRecord {
            id: id.into(),
            display_name: id.into(),
            status,
            ..Default::default()
        };
        let make_failed = |id: &str, recorded: Option<ServerStatus>| PendingConnectCard {
            server_id: id.into(),
            display_label: id.into(),
            ssh_summary: None,
            is_update: false,
            recorded_status: recorded,
            state: PendingConnectState::Failed {
                friendly_error: "err".into(),
                raw_detail: "raw".into(),
                details_expanded: false,
                copied: false,
            },
        };

        let mut pending = BTreeMap::new();
        pending.insert(
            "srv-online".into(),
            make_failed("srv-online", Some(ServerStatus::Offline)),
        );
        pending.insert(
            "srv-changed".into(),
            make_failed("srv-changed", Some(ServerStatus::Offline)),
        );
        pending.insert(
            "srv-removed".into(),
            make_failed("srv-removed", Some(ServerStatus::Offline)),
        );
        pending.insert(
            "srv-still-offline".into(),
            make_failed("srv-still-offline", Some(ServerStatus::Offline)),
        );
        pending.insert(
            "srv-connecting".into(),
            PendingConnectCard {
                server_id: "srv-connecting".into(),
                display_label: "srv-connecting".into(),
                ssh_summary: None,
                is_update: false,
                recorded_status: None,
                state: PendingConnectState::Connecting,
            },
        );

        let mut notice = Some(ServerConnectNotice::Failed {
            server_id: "srv-online".into(),
            detail: "err".into(),
            raw_detail: "raw".into(),
            details_expanded: false,
            copied: false,
            is_update: false,
        });

        let servers = vec![
            make_srv("srv-online", ServerStatus::Online),
            make_srv("srv-changed", ServerStatus::Upgrading),
            make_srv("srv-still-offline", ServerStatus::Offline),
            make_srv("srv-connecting", ServerStatus::Offline),
        ];

        TmateApp::reconcile_pending_connect_servers(&mut pending, &mut notice, &servers);

        assert!(!pending.contains_key("srv-online"));
        assert!(!pending.contains_key("srv-changed"));
        assert!(!pending.contains_key("srv-removed"));
        assert!(pending.contains_key("srv-still-offline"));
        assert!(pending.contains_key("srv-connecting"));
        assert!(notice.is_none());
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

    /// Static regression guard (FU98): Desktop must NEVER perform local workspace Lead election
    /// or persist `workspace_lead_sessions` / `workspace_root_paths` in local UI prefs.
    /// `WorkspaceRecord.lead_pane_id` and `WorkspaceRecord.root_path` from the owner daemon are
    /// the single source of truth.
    #[test]
    fn desktop_never_locally_elects_workspace_lead() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let src_dir = manifest_dir.join("src");
        let forbidden = [
            "fn elect_workspace_lead_pane",
            "workspace_lead_sessions",
            "workspace_root_paths",
            "\"workspace_lead.\"",
            "\"workspace_root.\"",
        ];
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        walk(&src_dir, &mut files);
        for file in files {
            let content = std::fs::read_to_string(&file).unwrap();
            let code_only = content
                .split("#[cfg(test)]")
                .next()
                .unwrap_or(content.as_str());
            for pat in forbidden {
                assert!(
                    !code_only.contains(pat),
                    "Desktop file {} must not contain forbidden local-lead pattern `{}`",
                    file.display(),
                    pat
                );
            }
        }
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

    fn collect_desktop_src_files() -> Vec<(String, std::path::PathBuf)> {
        fn walk(
            base: &std::path::Path,
            dir: &std::path::Path,
            out: &mut Vec<(String, std::path::PathBuf)>,
        ) {
            for entry in std::fs::read_dir(dir).expect("read apps/desktop/src") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    walk(base, &path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    let rel = path
                        .strip_prefix(base)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((rel, path));
                }
            }
        }
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let src_dir = manifest_dir.join("src");
        let mut files = Vec::new();
        walk(&manifest_dir, &src_dir, &mut files);
        let workspace_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("apps/desktop sits two levels below workspace root");
        let term_src_dir = workspace_root.join("crates").join("term").join("src");
        assert!(
            term_src_dir.is_dir(),
            "expected crates/term/src at {}",
            term_src_dir.display()
        );
        walk(workspace_root, &term_src_dir, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }

    fn strip_cfg_test_mod(content: &str) -> &str {
        let mut offset = 0usize;
        let mut lines = content.split_inclusive('\n').peekable();
        while let Some(line) = lines.next() {
            if line.trim_end_matches(['\r', '\n']) == "#[cfg(test)]"
                && lines.peek().is_some_and(|next| next.starts_with("mod "))
            {
                return &content[..offset];
            }
            offset += line.len();
        }
        content
    }

    fn collect_desktop_views_source() -> String {
        let mut combined = String::new();
        for (rel, path) in collect_desktop_src_files() {
            if rel == "src/views.rs" || rel.starts_with("src/views/") {
                let content = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
                let prod = strip_cfg_test_mod(&content);
                combined.push_str(prod);
                combined.push('\n');
            }
        }
        assert!(
            !combined.is_empty(),
            "desktop views source must exist in src/views.rs or src/views/**"
        );
        combined
    }

    #[test]
    fn strip_cfg_test_mod_retains_desktop_production_code() {
        let mut saw_lib = false;
        let mut saw_views_mod = false;
        let mut saw_views_servers = false;
        let mut saw_views_workspaces = false;
        let mut saw_term_element = false;
        let mut saw_term_grid = false;
        for (rel, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = strip_cfg_test_mod(&content);
            match rel.as_str() {
                "src/lib.rs" => {
                    assert!(
                        prod.contains("impl Render for TmateApp"),
                        "strip_cfg_test_mod truncated src/lib.rs before production code ({}/{} bytes)",
                        prod.len(),
                        content.len()
                    );
                    saw_lib = true;
                }
                "src/views/mod.rs" => {
                    assert!(
                        prod.contains("pub(crate) fn header_action_button(")
                            && prod.contains("pub(crate) fn render_page_header("),
                        "strip_cfg_test_mod truncated src/views/mod.rs before shared view helpers ({}/{} bytes)",
                        prod.len(),
                        content.len()
                    );
                    assert!(
                        prod.len() * 100 >= content.len() * 80,
                        "src/views/mod.rs retained <80% ({}/{} bytes)",
                        prod.len(),
                        content.len()
                    );
                    saw_views_mod = true;
                }
                "src/views/servers.rs" => {
                    assert!(
                        prod.contains("fn render_servers_view(")
                            && prod.len() * 100 >= content.len() * 80,
                        "src/views/servers.rs truncated unexpectedly ({}/{} bytes)",
                        prod.len(),
                        content.len()
                    );
                    saw_views_servers = true;
                }
                "src/views/workspaces.rs" => {
                    assert!(
                        prod.contains("fn render_pane_terminal(")
                            && prod.len() * 100 >= content.len() * 80,
                        "src/views/workspaces.rs truncated unexpectedly ({}/{} bytes)",
                        prod.len(),
                        content.len()
                    );
                    saw_views_workspaces = true;
                }
                "crates/term/src/element.rs" => {
                    assert!(
                        prod.contains("pub fn render_terminal("),
                        "strip_cfg_test_mod truncated crates/term/src/element.rs before production code ({}/{} bytes)",
                        prod.len(),
                        content.len()
                    );
                    saw_term_element = true;
                }
                "crates/term/src/grid.rs" => {
                    assert!(
                        prod.contains("pub struct TermGrid"),
                        "strip_cfg_test_mod truncated crates/term/src/grid.rs before production code ({}/{} bytes)",
                        prod.len(),
                        content.len()
                    );
                    saw_term_grid = true;
                }
                _ => {
                    if !content.contains("#[cfg(test)]\nmod ")
                        && !content.contains("#[cfg(test)]\r\nmod ")
                    {
                        assert!(
                            prod.len() * 100 >= content.len() * 80,
                            "strip_cfg_test_mod unexpectedly truncated {rel} ({}/{} bytes)",
                            prod.len(),
                            content.len()
                        );
                    }
                }
            }
        }
        assert!(
            saw_lib
                && saw_views_mod
                && saw_views_servers
                && saw_views_workspaces
                && saw_term_element
                && saw_term_grid,
            "missing expected desktop/term source files in static guard scan"
        );
    }

    #[test]
    fn first_paint_core_snapshot_uses_zero_upgrade_wait_budget() {
        let src = include_str!("lib.rs");
        let start = src
            .find("async fn fetch_core_snapshot(")
            .expect("fetch_core_snapshot must exist");
        let body = &src[start..src.len().min(start + 700)];
        assert!(
            body.contains("with_upgrade_wait_budget(Duration::ZERO)"),
            "fetch_core_snapshot runs under block_on on the GPUI main thread and MUST use \
             with_upgrade_wait_budget(Duration::ZERO) so an active upgrade never stalls first paint"
        );
    }

    #[test]
    fn l1_subscription_connected_triggers_snapshot_refresh_after_empty_startup_or_reconnect() {
        // First paint fast-failed during an upgrade (status is None): initial Connected must refresh.
        assert!(TmateApp::should_refresh_snapshot_on_l1_connect(
            Some(false),
            false,
            false
        ));
        // Reconnected after daemon restart/upgrade (new daemon event_seq starts at 0): must refresh.
        assert!(TmateApp::should_refresh_snapshot_on_l1_connect(
            Some(false),
            true,
            true
        ));
        assert!(TmateApp::should_refresh_snapshot_on_l1_connect(
            Some(false),
            true,
            false
        ));
        // Healthy normal startup (Stage-1 already populated status, no drop): skip redundant fetch.
        assert!(!TmateApp::should_refresh_snapshot_on_l1_connect(
            Some(false),
            false,
            true
        ));
        // Reconnecting or no connection state change: do not trigger Connected refresh.
        assert!(!TmateApp::should_refresh_snapshot_on_l1_connect(
            Some(true),
            false,
            false
        ));
        assert!(!TmateApp::should_refresh_snapshot_on_l1_connect(
            None, false, false
        ));

        // Guard wiring: start_l1_subscription must consult should_refresh_snapshot_on_l1_connect
        // and feed it into the snapshot_notify branch.
        let panes_src = include_str!("app/panes.rs");
        assert!(
            panes_src.contains("Self::should_refresh_snapshot_on_l1_connect(")
                && panes_src.contains("if need_snapshot_refresh || connect_needs_snapshot"),
            "start_l1_subscription must trigger snapshot_notify when Connected recovers empty/dropped state"
        );
    }

    #[test]
    fn ui_thread_never_calls_blocking_runtime_block_on_or_refresh_sync() {
        for (rel, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = strip_cfg_test_mod(&content);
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
    fn all_terminal_scroll_to_bottom_paths_use_helper_and_notify_scrollbar() {
        for (rel, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = strip_cfg_test_mod(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                assert!(
                    !trimmed.contains(".scroll_to_bottom("),
                    "{rel}:{} calls raw `.scroll_to_bottom(` bypassing scrollbar notification; use `self.scroll_terminal_to_bottom(...)` instead.",
                    idx + 1
                );
            }
        }
    }

    #[test]
    fn render_clears_scrollbar_hover_when_window_loses_pointer_hover() {
        let content = include_str!("lib.rs");
        let prod = strip_cfg_test_mod(content);
        assert!(
            prod.contains("window.is_window_hovered()"),
            "TmateApp::render must check `window.is_window_hovered()` so WM_MOUSELEAVE clears scrollbar hover when the pointer exits directly from the scrollbar hit zone."
        );
        assert!(
            prod.contains("this.clear_all_scrollbar_hovers(None, false, cx)"),
            "TmateApp::render must defer `clear_all_scrollbar_hovers(None, false, cx)` when `!window.is_window_hovered()`."
        );
    }

    #[test]
    fn p0_2_desktop_has_no_periodic_polling_loops() {
        for (rel, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = strip_cfg_test_mod(&content);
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
            super::views::servers::format_release_summary(true, Some("v0.3.2"), None, Locale::En)
                .is_empty()
        );
        assert!(
            super::views::servers::format_release_summary(
                true,
                None,
                Some("timeout"),
                Locale::ZhCn
            )
            .is_empty()
        );
    }

    #[test]
    fn release_summary_formats_latest_tag_or_error_when_idle() {
        assert_eq!(
            super::views::servers::format_release_summary(false, Some("v0.3.2"), None, Locale::En),
            format!(
                "{}: v0.3.2",
                t(Locale::En, TextKey::UpdatesLatestReleaseLabel)
            )
        );
        // FU62: update-check errors & rate limits route to bottom-right notifications,
        // never permanently occupying the Servers header summary slot.
        assert!(
            super::views::servers::format_release_summary(
                false,
                None,
                Some("DNS lookup failed"),
                Locale::En
            )
            .is_empty()
        );
        assert!(
            super::views::servers::format_release_summary(
                false,
                None,
                Some("Failed to check GitHub Releases: Invoke-RestMethod : (403) Forbidden"),
                Locale::En
            )
            .is_empty()
        );
        assert!(
            super::views::servers::format_release_summary(
                false,
                None,
                Some("HTTP 429 Too Many Requests"),
                Locale::ZhCn
            )
            .is_empty()
        );
        assert!(
            super::views::servers::format_release_summary(false, None, None, Locale::En).is_empty()
        );
    }

    #[test]
    fn update_check_failure_notice_classifies_and_gates_manual_vs_background() {
        use super::views::servers::{
            UpdateCheckFailureKind, classify_update_check_failure,
            format_update_check_failure_notice, should_notify_update_check_failure,
        };

        assert_eq!(
            classify_update_check_failure("HTTP 429 Too Many Requests"),
            UpdateCheckFailureKind::RateLimited
        );
        assert_eq!(
            classify_update_check_failure("Timed out checking GitHub Releases"),
            UpdateCheckFailureKind::Network
        );
        assert_eq!(
            classify_update_check_failure("invalid release JSON payload"),
            UpdateCheckFailureKind::Other
        );

        assert_eq!(
            format_update_check_failure_notice("HTTP 429 Too Many Requests", Locale::En),
            t(Locale::En, TextKey::UpdatesCheckFailedRateLimitNotice)
        );
        assert_eq!(
            format_update_check_failure_notice("DNS lookup failed", Locale::ZhCn),
            t(Locale::ZhCn, TextKey::UpdatesCheckFailedNetworkNotice)
        );
        assert_eq!(
            format_update_check_failure_notice("parse error", Locale::ZhCn),
            t(Locale::ZhCn, TextKey::UpdatesCheckFailedOtherNotice)
        );

        let mut last_kind = None;
        // Background check failures stay silent.
        assert!(!should_notify_update_check_failure(
            false,
            Some(UpdateCheckFailureKind::Network),
            &mut last_kind
        ));
        // Manual check failures notify every time.
        assert!(should_notify_update_check_failure(
            true,
            Some(UpdateCheckFailureKind::Network),
            &mut last_kind
        ));
        assert!(should_notify_update_check_failure(
            true,
            Some(UpdateCheckFailureKind::Network),
            &mut last_kind
        ));
        // Subsequent background failure still stays silent.
        assert!(!should_notify_update_check_failure(
            false,
            Some(UpdateCheckFailureKind::RateLimited),
            &mut last_kind
        ));
        // Success resets tracked failure state and stays silent.
        assert!(!should_notify_update_check_failure(
            true,
            None,
            &mut last_kind
        ));
        assert_eq!(last_kind, None);
    }

    #[test]
    fn notification_history_deduplicates_non_adjacent_messages() {
        let mut history = Vec::new();
        let mut next_id = 1u64;
        super::app::shell::record_notification_dedup(
            &mut history,
            &mut next_id,
            "Couldn't check for updates (network error)".to_string(),
        );
        super::app::shell::record_notification_dedup(
            &mut history,
            &mut next_id,
            "Workspace renamed".to_string(),
        );
        super::app::shell::record_notification_dedup(
            &mut history,
            &mut next_id,
            "Couldn't check for updates (network error)".to_string(),
        );
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].1, "Couldn't check for updates (network error)");
        assert_eq!(history[1].1, "Workspace renamed");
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
            super::views::servers::format_incompatible_peer_summary_for_version(
                &foreign,
                "0.4.0",
                Locale::En,
            ),
            "Needs update"
        );
        assert_eq!(
            super::views::servers::format_incompatible_peer_summary_for_version(
                &foreign,
                "0.4.0",
                Locale::ZhCn,
            ),
            "需要更新"
        );
        let row_zh = super::views::servers::format_incompatible_peer_row_detail(
            &foreign,
            1,
            1,
            Locale::ZhCn,
        );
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
            super::views::servers::format_incompatible_peer_summary_for_version(
                &older_epoch1,
                "0.5.0",
                Locale::En,
            ),
            "Needs update"
        );
        assert_eq!(
            super::views::servers::format_incompatible_peer_summary_for_version(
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
            super::views::servers::format_incompatible_peer_summary_for_version(
                &newer_peer,
                "0.4.0",
                Locale::En,
            ),
            "Newer version — update this machine"
        );
        assert_eq!(
            super::views::servers::format_incompatible_peer_summary_for_version(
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
            super::views::servers::extract_dev_build_profile_label(Some(
                r"C:\Users\alice\code\teammate\target\debug"
            )),
            Some("debug")
        );
        assert_eq!(
            super::views::servers::extract_dev_build_profile_label(Some(
                "/home/alice/teammate/target/release/"
            )),
            Some("release")
        );
        assert_eq!(
            super::views::servers::extract_dev_build_profile_label(Some(
                r"C:\Users\alice\target\debug\"
            )),
            Some("debug")
        );
        assert_eq!(
            super::views::servers::extract_dev_build_profile_label(None),
            None
        );
        assert_eq!(
            super::views::servers::extract_dev_build_profile_label(Some("   ")),
            None
        );

        let sub = super::views::servers::format_dev_sync_subtitle(
            "0.4.0+bb1db0d",
            "windows",
            "x86_64",
            Some(r"C:\Users\alice\code\teammate\target\debug"),
        );
        assert_eq!(sub, "v0.4.0+bb1db0d (windows/x86_64) · debug");
        assert!(!sub.contains("alice"));

        let sub_none = super::views::servers::format_dev_sync_subtitle(
            "0.4.0+bb1db0d",
            "linux",
            "x86_64",
            None,
        );
        assert_eq!(sub_none, "v0.4.0+bb1db0d (linux/x86_64)");
    }

    #[test]
    fn release_compatibility_helper_enforces_pre_1_0_major_minor_floor() {
        assert!(!super::views::servers::is_release_compatible_with_local(
            Some("0.2.4"),
            "0.4.0+16c942f (debug)"
        ));
        assert!(!super::views::servers::is_release_compatible_with_local(
            Some("v0.3.9"),
            "0.4.0"
        ));
        assert!(!super::views::servers::is_release_compatible_with_local(
            None, "0.4.0"
        ));
        assert!(super::views::servers::is_release_compatible_with_local(
            Some("v0.4.0"),
            "0.4.0+16c942f"
        ));
        assert!(super::views::servers::is_release_compatible_with_local(
            Some("0.4.1"),
            "0.4.0"
        ));
        assert!(super::views::servers::is_release_compatible_with_local(
            Some("1.0.0"),
            "0.4.0"
        ));

        assert_eq!(
            super::views::servers::format_no_compatible_release_tooltip(Some("v0.2.4"), Locale::En),
            "No compatible release available yet (latest v0.2.4)"
        );
        assert_eq!(
            super::views::servers::format_no_compatible_release_tooltip(
                Some("v0.2.4"),
                Locale::ZhCn
            ),
            "暂无兼容的发布版本（最新为 v0.2.4）"
        );
        assert_eq!(
            super::views::servers::format_no_compatible_release_tooltip(None, Locale::En),
            "No compatible release available yet"
        );
        assert_eq!(
            super::views::servers::format_no_compatible_release_tooltip(None, Locale::ZhCn),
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
            super::views::workspaces::format_workspace_row_tooltip(true, "~/teammate", Locale::En),
            format!(
                "{} · ~/teammate",
                t(Locale::En, TextKey::WorkspaceNameLockedTooltip)
            )
        );
        assert_eq!(
            super::views::workspaces::format_workspace_row_tooltip(
                true,
                "~/teammate",
                Locale::ZhCn
            ),
            format!(
                "{} · ~/teammate",
                t(Locale::ZhCn, TextKey::WorkspaceNameLockedTooltip)
            )
        );
        assert_eq!(
            super::views::workspaces::format_workspace_row_tooltip(false, "~/teammate", Locale::En),
            "~/teammate"
        );
    }

    #[test]
    fn full_page_views_do_not_render_text_base_title_outside_page_header() {
        let views_src = collect_desktop_views_source();
        let full_page_fns = [
            "pub(crate) fn render_bots_view(",
            "pub(crate) fn render_servers_view(",
            "pub(crate) fn render_credentials_view(",
            "pub(crate) fn render_settings_view(",
            "pub(crate) fn render_self_improve_debug_view(",
        ];
        for sig in full_page_fns {
            let start = views_src
                .find(sig)
                .unwrap_or_else(|| panic!("missing {sig} in desktop views"));
            let rest = &views_src[start + sig.len()..];
            let end = [
                rest.find("\n    pub(crate) fn "),
                rest.find("\n    fn "),
                rest.find("\n}\n"),
            ]
            .into_iter()
            .flatten()
            .min()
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
        for (rel, path) in collect_desktop_src_files() {
            if !rel.starts_with("src/views") && rel != "src/modals.rs" {
                continue;
            }
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = strip_cfg_test_mod(&content);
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
    fn stable_server_sort_pins_local_and_ignores_status_flips() {
        let mk = |id: &str, name: &str, status: ServerStatus| tmate_domain::ServerRecord {
            id: id.into(),
            display_name: name.into(),
            status,
            ..Default::default()
        };
        let mut servers = [
            mk("z-host", "zeta", ServerStatus::Online),
            mk("local", "zz-this-machine", ServerStatus::Offline),
            mk("a-host-2", "Alpha", ServerStatus::Foreign),
            mk("a-host-1", "alpha", ServerStatus::Offline),
            mk("m-host", "Mid", ServerStatus::Upgrading),
        ];

        servers.sort_by(super::views::cmp_servers_stable);
        let initial_order: Vec<String> = servers.iter().map(|s| s.id.clone()).collect();
        assert_eq!(
            initial_order,
            vec!["local", "a-host-1", "a-host-2", "m-host", "z-host"]
        );

        let flipped_statuses = [
            ServerStatus::Online,
            ServerStatus::Foreign,
            ServerStatus::Online,
            ServerStatus::NotInitialized,
            ServerStatus::Offline,
        ];
        for (srv, status) in servers.iter_mut().zip(flipped_statuses) {
            srv.status = status;
        }
        servers.reverse();
        servers.sort_by(super::views::cmp_servers_stable);
        let after_flip: Vec<String> = servers.iter().map(|s| s.id.clone()).collect();
        assert_eq!(after_flip, initial_order);

        let mut bucket_ids: Vec<String> = servers.iter().map(|s| s.id.clone()).collect();
        bucket_ids.reverse();
        bucket_ids.sort_by(|a, b| {
            let a_rec = servers.iter().find(|s| &s.id == a);
            let b_rec = servers.iter().find(|s| &s.id == b);
            super::views::cmp_server_entries_stable(a, a_rec, b, b_rec)
        });
        assert_eq!(bucket_ids, initial_order);
    }

    #[test]
    fn secondary_local_alias_only_shown_for_joined_peers_with_different_alias() {
        let mut joined_diff = tmate_domain::ServerRecord {
            id: "my-desk".into(),
            display_name: "bmg-dev".into(),
            server_slug: Some("bmg-dev".into()),
            source: tmate_domain::ServerSource::SshConfig,
            status: ServerStatus::Online,
            ssh: Some(tmate_domain::SshEndpoint {
                host_alias: "my-desk".into(),
                hostname: "10.0.0.5".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            super::views::secondary_local_alias(&joined_diff, "bmg-dev"),
            Some("my-desk")
        );
        assert_eq!(
            super::views::secondary_local_alias(&joined_diff, "MY-DESK"),
            None
        );

        joined_diff.server_slug = None;
        assert_eq!(
            super::views::secondary_local_alias(&joined_diff, "my-desk"),
            None
        );
        assert_eq!(
            super::views::canonical_server_name(&joined_diff, "my-desk"),
            "bmg-dev"
        );

        let local = tmate_domain::ServerRecord {
            id: "local".into(),
            display_name: "bmg-dev".into(),
            server_slug: Some("bmg-dev".into()),
            status: ServerStatus::Online,
            ..Default::default()
        };
        assert_eq!(super::views::secondary_local_alias(&local, "bmg-dev"), None);
    }

    #[test]
    fn desktop_ui_guards_against_known_hardcoded_english_regressions() {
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
        for (rel, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = strip_cfg_test_mod(&content);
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
        let mut violations = Vec::new();
        for (rel, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = strip_cfg_test_mod(&content);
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
        let mut violations = Vec::new();
        for (rel, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = strip_cfg_test_mod(&content);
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

        let mut violations = Vec::new();
        for (rel, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path).expect("read desktop source");
            let prod = strip_cfg_test_mod(&content);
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
        let mut violations = Vec::new();
        for (file, path) in collect_desktop_src_files() {
            let content = std::fs::read_to_string(&path).expect("read desktop source");
            let prod = strip_cfg_test_mod(&content);
            // Strip the shared helper definitions themselves before checking call sites.
            let check_body =
                if let Some(helper_start) = prod.find("pub(crate) fn header_action_button(") {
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

        // Verify all full-page header sections in views construct header actions exclusively
        // via `header_action_button(` (never raw `Button::new(`).
        let views_prod = collect_desktop_views_source();
        for (fn_sig, header_end_marker) in [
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
    #[test]
    fn workspace_file_watch_desired_state_switches_with_dir_tab_panel_and_view() {
        use crate::{ActiveFileWatch, ActiveView, RightInspectorTab};
        let p1 = PaneRecord {
            id: "pane-1".into(),
            workspace_id: "ws-1".into(),
            workspace_name: "demo".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "majian-mobl".into(),
            working_dir: "C:/src/demo".into(),
            status: PaneStatus::Running,
            ..Default::default()
        };

        // Hidden right panel -> never subscribed.
        assert!(
            TmateApp::compute_desired_file_watch(
                ActiveView::Sessions,
                false,
                RightInspectorTab::Files,
                Some(&p1),
                "C:/src/demo".into(),
                "src",
            )
            .is_none()
        );

        // Changes tab -> never subscribed (FU54: Changes refreshes on tab switch / focus regain).
        assert!(
            TmateApp::compute_desired_file_watch(
                ActiveView::Sessions,
                true,
                RightInspectorTab::Changes,
                Some(&p1),
                "C:/src/demo".into(),
                "src",
            )
            .is_none()
        );

        // Non-workspace view -> never subscribed.
        assert!(
            TmateApp::compute_desired_file_watch(
                ActiveView::Servers,
                true,
                RightInspectorTab::Files,
                Some(&p1),
                "C:/src/demo".into(),
                "src",
            )
            .is_none()
        );

        // Visible Files tab -> subscribed with normalized rel_dir.
        let desired = TmateApp::compute_desired_file_watch(
            ActiveView::Sessions,
            true,
            RightInspectorTab::Files,
            Some(&p1),
            "C:/src/demo".into(),
            "/src/ui/",
        )
        .expect("visible Files tab must subscribe");
        assert_eq!(
            desired,
            ActiveFileWatch {
                workspace_id: "ws-1".into(),
                working_dir: "C:/src/demo".into(),
                server_id: Some("majian-mobl".into()),
                rel_dir: "src/ui".into(),
            }
        );

        // Switching dir produces a new ActiveFileWatch target.
        let next = TmateApp::compute_desired_file_watch(
            ActiveView::Sessions,
            true,
            RightInspectorTab::Files,
            Some(&p1),
            "C:/src/demo".into(),
            "crates",
        )
        .expect("dir switch must update watch");
        assert_ne!(desired, next);
        assert_eq!(next.rel_dir, "crates");

        // Invalidation matching checks workspace_id and normalized rel_dir.
        assert!(TmateApp::matches_files_changed_invalidation(
            Some(&desired),
            "ws-1",
            "src/ui",
        ));
        assert!(TmateApp::matches_files_changed_invalidation(
            Some(&desired),
            "ws-1",
            "/src/ui/",
        ));
        assert!(!TmateApp::matches_files_changed_invalidation(
            Some(&desired),
            "ws-1",
            "crates",
        ));
        assert!(!TmateApp::matches_files_changed_invalidation(
            Some(&desired),
            "ws-other",
            "src/ui",
        ));
        assert!(!TmateApp::matches_files_changed_invalidation(
            None, "ws-1", "src/ui",
        ));
    }

    #[test]
    fn split_pane_upserts_before_select_preserving_group_and_inspector_state() {
        let p1 = PaneRecord {
            id: "pane-1".into(),
            workspace_id: "ws-1".into(),
            workspace_name: "teammate".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            status: PaneStatus::Running,
            ..Default::default()
        };
        let p2 = PaneRecord {
            id: "pane-2".into(),
            workspace_id: "ws-1".into(),
            workspace_name: "teammate".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 2,
            server_id: "local".into(),
            status: PaneStatus::Starting,
            ..Default::default()
        };

        let mut sessions = vec![p1];
        let mut open_tabs = vec!["pane-1".to_string()];
        let mut buffers = std::collections::BTreeMap::new();
        let mut selected = Some("pane-1".to_string());
        let mut inspector_dir = "apps/desktop/src".to_string();
        let mut inspector_files = vec!["lib.rs".to_string()];
        let mut inspector_diffs = vec!["apps/desktop/src/app/panes.rs".to_string()];

        assert_eq!(
            TmateApp::active_pane_group_id_for(&sessions, selected.as_deref()),
            Some("ws-1".to_string())
        );

        let group_changed = TmateApp::apply_created_pane_in_state(
            &mut sessions,
            &mut open_tabs,
            &mut buffers,
            &mut selected,
            p2.clone(),
            None,
            false,
        );
        assert_eq!(group_changed, Some(false));
        if group_changed == Some(true) {
            inspector_dir.clear();
            inspector_files.clear();
            inspector_diffs.clear();
        }

        assert_eq!(selected.as_deref(), Some("pane-2"));
        assert_eq!(
            TmateApp::active_pane_group_id_for(&sessions, selected.as_deref()),
            Some("ws-1".to_string()),
            "active_pane_group_id must stay unchanged immediately after split"
        );
        assert_eq!(inspector_dir, "apps/desktop/src");
        assert_eq!(inspector_files, vec!["lib.rs".to_string()]);
        assert_eq!(
            inspector_diffs,
            vec!["apps/desktop/src/app/panes.rs".to_string()]
        );
        assert!(buffers.contains_key("pane-2"));
        assert_eq!(sessions.len(), 2);

        // Insert-only invariant: a fresher record already in sessions (Running + updated cwd)
        // must NOT be overwritten by an older creation-time record.
        if let Some(existing) = sessions.iter_mut().find(|s| s.id == "pane-2") {
            existing.status = PaneStatus::Running;
            existing.working_dir = "/srv/project".into();
        }
        TmateApp::insert_pane_if_absent_in_sessions(&mut sessions, p2);
        assert_eq!(sessions.len(), 2);
        let kept = sessions.iter().find(|s| s.id == "pane-2").unwrap();
        assert_eq!(kept.status, PaneStatus::Running);
        assert_eq!(kept.working_dir, "/srv/project");

        // Exited-pane case after fresh snapshot: if the newly created pane is absent from the
        // applied snapshot (already exited), skip both insert and select so no ghost tab appears.
        let p_exited = PaneRecord {
            id: "pane-exited".into(),
            workspace_id: "ws-1".into(),
            workspace_name: "teammate".into(),
            workspace_num: 1,
            tab_num: 2,
            pane_num: 1,
            server_id: "local".into(),
            status: PaneStatus::Starting,
            ..Default::default()
        };
        let exited_result = TmateApp::apply_created_pane_in_state(
            &mut sessions,
            &mut open_tabs,
            &mut buffers,
            &mut selected,
            p_exited,
            None,
            true,
        );
        assert_eq!(
            exited_result, None,
            "absent pane in fresh snapshot must be skipped"
        );
        assert_eq!(selected.as_deref(), Some("pane-2"));
        assert!(!sessions.iter().any(|s| s.id == "pane-exited"));
        assert!(!open_tabs.iter().any(|id| id == "pane-exited"));
        assert!(!buffers.contains_key("pane-exited"));

        // Immediate-failure case after fresh snapshot: if the newly created pane IS present in
        // the snapshot with Completed/Failed status, still select it so the user sees the error
        // output, without overwriting the snapshot's Failed status.
        let p_failed_creation = PaneRecord {
            id: "pane-failed".into(),
            workspace_id: "ws-1".into(),
            workspace_name: "teammate".into(),
            workspace_num: 1,
            tab_num: 3,
            pane_num: 1,
            server_id: "local".into(),
            status: PaneStatus::Starting,
            ..Default::default()
        };
        let mut p_failed_snap = p_failed_creation.clone();
        p_failed_snap.status = PaneStatus::Failed;
        sessions.push(p_failed_snap);
        let failed_result = TmateApp::apply_created_pane_in_state(
            &mut sessions,
            &mut open_tabs,
            &mut buffers,
            &mut selected,
            p_failed_creation,
            None,
            true,
        );
        assert_eq!(
            failed_result,
            Some(false),
            "Failed pane present in fresh snapshot must still be selected"
        );
        assert_eq!(selected.as_deref(), Some("pane-failed"));
        assert_eq!(
            sessions
                .iter()
                .find(|s| s.id == "pane-failed")
                .unwrap()
                .status,
            PaneStatus::Failed
        );

        // Selecting a pane in a different workspace still reports Some(true).
        let p3_other_ws = PaneRecord {
            id: "pane-3".into(),
            workspace_id: "ws-2".into(),
            workspace_name: "other".into(),
            workspace_num: 2,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            status: PaneStatus::Running,
            ..Default::default()
        };
        let cross_ws_changed = TmateApp::apply_created_pane_in_state(
            &mut sessions,
            &mut open_tabs,
            &mut buffers,
            &mut selected,
            p3_other_ws,
            None,
            false,
        );
        assert_eq!(cross_ws_changed, Some(true));
        assert_eq!(
            TmateApp::active_pane_group_id_for(&sessions, selected.as_deref()),
            Some("ws-2".to_string())
        );
    }

    #[test]
    fn optimistic_pending_split_renders_column_before_layout_arrives_and_clears_on_sync() {
        let p1 = PaneRecord {
            id: "pane-1".into(),
            workspace_id: "ws-1".into(),
            workspace_name: "demo".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            status: PaneStatus::Running,
            ..Default::default()
        };
        let p2 = PaneRecord {
            id: "pane-2".into(),
            workspace_id: "ws-1".into(),
            workspace_name: "demo".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 2,
            server_id: "local".into(),
            status: PaneStatus::Running,
            ..Default::default()
        };
        // Workspace snapshot still has NO tab_layouts (pane arrived before workspace layout).
        let ws_without_layout = tmate_domain::WorkspaceRecord {
            id: "ws-1".into(),
            workspace_num: 1,
            name: "demo".into(),
            primary_server_id: "local".into(),
            root_path: "/tmp/demo".into(),
            ..Default::default()
        };
        let sessions = vec![p1, p2];
        let workspaces = vec![ws_without_layout.clone()];

        let optimistic = TmateApp::build_optimistic_split_root(
            &workspaces,
            &sessions,
            None,
            "ws-1",
            1,
            "pane-1",
            "pane-2",
            tmate_domain::SplitDirection::Column,
        );
        let mut pending_split_root = Some(("ws-1".to_string(), 1u32, optimistic));
        let mut pending_split_wait = Some("pane-2".to_string());

        let live_ids = vec!["pane-1".to_string(), "pane-2".to_string()];
        let (_, rendered) = TmateApp::resolve_tab_layout_for_render(
            &workspaces,
            pending_split_root.as_ref(),
            "ws-1",
            1,
            &live_ids,
        )
        .expect("resolved layout");
        assert!(
            matches!(
                rendered,
                tmate_domain::LayoutNode::Split {
                    direction: tmate_domain::SplitDirection::Column,
                    ..
                }
            ),
            "before workspace layout arrives, rendered split must be Column (not default Row), got {rendered:?}"
        );

        // Stale snapshot (pane-2 present in sessions, still absent from workspace.tab_layouts)
        // must keep pending_split_root intact.
        let stale_snap = WorkbenchSnapshot {
            sessions: sessions.clone(),
            workspaces: workspaces.clone(),
            ..Default::default()
        };
        TmateApp::reconcile_pending_split_with_snapshot(
            &mut pending_split_root,
            &mut pending_split_wait,
            &stale_snap,
        );
        assert!(pending_split_root.is_some());
        assert_eq!(pending_split_wait.as_deref(), Some("pane-2"));

        // Authoritative snapshot containing pane-2 in tab_layouts[1] clears pending_split_root.
        let mut ws_with_layout = ws_without_layout;
        ws_with_layout.tab_layouts.insert(
            1,
            tmate_domain::TabLayout {
                root: tmate_domain::LayoutNode::Split {
                    direction: tmate_domain::SplitDirection::Column,
                    ratio_milli: tmate_domain::DEFAULT_SPLIT_RATIO_MILLI,
                    first: Box::new(tmate_domain::LayoutNode::Leaf {
                        pane_id: "pane-1".into(),
                    }),
                    second: Box::new(tmate_domain::LayoutNode::Leaf {
                        pane_id: "pane-2".into(),
                    }),
                },
                revision: 1,
                updated_at: chrono::Utc::now(),
                ..Default::default()
            },
        );
        let synced_snap = WorkbenchSnapshot {
            sessions,
            workspaces: vec![ws_with_layout],
            ..Default::default()
        };
        TmateApp::reconcile_pending_split_with_snapshot(
            &mut pending_split_root,
            &mut pending_split_wait,
            &synced_snap,
        );
        assert!(pending_split_root.is_none());
        assert!(pending_split_wait.is_none());
    }

    #[test]
    fn stale_in_flight_snapshots_never_roll_back_a_confirmed_rename() {
        let t0 = chrono::Utc::now();
        let ws = |id: &str, name: &str, secs: i64| tmate_domain::WorkspaceRecord {
            id: id.into(),
            name: name.into(),
            updated_at: t0 + chrono::Duration::seconds(secs),
            ..Default::default()
        };
        // The rename response (t0+1) is applied; a snapshot fetched before it (t0) lands.
        let mut shown = vec![ws("ws-1", "old", 0), ws("ws-2", "other", 0)];
        TmateApp::upsert_confirmed_workspace(&mut shown, {
            let mut r = ws("ws-1", "new", 1);
            r.name_pinned = true;
            r
        });
        let mut incoming = vec![ws("ws-1", "old", 0), ws("ws-3", "added", 0)];
        TmateApp::keep_newer_workspaces(&shown, &mut incoming);
        assert_eq!(incoming[0].name, "new");
        assert!(incoming[0].name_pinned);
        // New workspaces are taken; ws-2, missing from the snapshot, stays deleted.
        assert_eq!(
            incoming.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            ["ws-1", "ws-3"]
        );

        // Same-stamp and newer snapshots still apply.
        let shown = incoming;
        let mut same = vec![ws("ws-1", "same", 1)];
        TmateApp::keep_newer_workspaces(&shown, &mut same);
        assert_eq!(same[0].name, "same");
        let mut newer = vec![ws("ws-1", "cd-name", 2)];
        TmateApp::keep_newer_workspaces(&shown, &mut newer);
        assert_eq!(newer[0].name, "cd-name");

        // A rename response older than what is already shown is ignored.
        let mut shown = newer;
        TmateApp::upsert_confirmed_workspace(&mut shown, ws("ws-1", "late", 1));
        assert_eq!(shown[0].name, "cd-name");
        TmateApp::upsert_confirmed_workspace(&mut shown, ws("ws-1", "now", 2));
        assert_eq!(shown[0].name, "now");

        // A late rename / alias-migration reply for a workspace a snapshot meanwhile deleted
        // never brings it back.
        TmateApp::upsert_confirmed_workspace(&mut shown, ws("ws-9", "fresh", 5));
        assert_eq!(
            shown.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            ["ws-1"]
        );

        // Layout replies carry only layouts: a late one (older stamp, old name) cannot lower
        // the stamp so a stale snapshot overwrites the name; a newer one cannot raise it.
        let layout = |secs: i64, name: &str| {
            let mut r = ws("ws-1", name, secs);
            r.tab_layouts.insert(
                1,
                tmate_domain::TabLayout {
                    revision: secs as u64,
                    ..Default::default()
                },
            );
            r
        };
        TmateApp::apply_layout_reply(&mut shown, layout(0, "old"));
        assert_eq!(shown[0].tab_layouts[&1].revision, 0);
        assert_eq!(
            (shown[0].name.as_str(), shown[0].updated_at),
            ("now", t0 + chrono::Duration::seconds(2))
        );
        let mut stale = vec![ws("ws-1", "old", 1)];
        TmateApp::keep_newer_workspaces(&shown, &mut stale);
        assert_eq!(stale[0].name, "now");
        TmateApp::apply_layout_reply(&mut shown, layout(9, "unsynced"));
        assert_eq!(shown[0].tab_layouts[&1].revision, 9);
        assert_eq!(
            (shown[0].name.as_str(), shown[0].updated_at),
            ("now", t0 + chrono::Duration::seconds(2))
        );
        let mut next = vec![ws("ws-1", "cd", 3)];
        TmateApp::keep_newer_workspaces(&shown, &mut next);
        assert_eq!(next[0].name, "cd");
        let mut gone = layout(1, "gone");
        gone.id = "ws-9".into();
        TmateApp::apply_layout_reply(&mut shown, gone);
        assert_eq!(shown.len(), 1);

        // Static guard: every snapshot apply runs the stale-workspace merge before replacing.
        let panes_src = include_str!("app/panes.rs");
        let apply = &panes_src[panes_src
            .find("pub(crate) fn apply_snapshot(")
            .expect("apply_snapshot")..];
        let merge = apply
            .find("Self::keep_newer_workspaces(&self.snapshot.workspaces, &mut snap.workspaces)")
            .expect("apply_snapshot must keep newer workspace records");
        assert!(merge < apply.find("std::mem::replace(&mut self.snapshot").unwrap());
        // Rename confirmations (explicit rename, alias migration) go through the same guard.
        let ws_src = include_str!("app/workspaces.rs");
        assert_eq!(ws_src.matches("upsert_confirmed_workspace(").count(), 2);
        assert!(!ws_src.contains("*existing = updated"));
        assert!(!ws_src.contains("workspaces.push("));
        // Layout replies go through the layout-only helper.
        assert!(
            panes_src
                .contains("Self::apply_layout_reply(&mut this.snapshot.workspaces, updated_ws)")
        );
        assert!(!panes_src.contains("ws.updated_at = updated_ws.updated_at"));
        // Alias clean-up after rename replies saves prefs through the background writer.
        assert_eq!(ws_src.matches("persist_ui_prefs()").count(), 4);
    }

    /// Every UI prefs save (locale, font size, Labs toggles, alias clean-up) only hands a
    /// snapshot to the single background writer: the UI thread never writes the file nor
    /// waits on a lock held during the write.
    #[test]
    fn ui_prefs_are_only_written_by_the_background_writer() {
        let prefs_src = include_str!("app/prefs.rs");
        let persist = &prefs_src[prefs_src
            .find("pub(crate) fn persist_ui_prefs(&self)")
            .expect("persist_ui_prefs")..];
        let persist = &persist[..persist.find("\n    }\n").unwrap()];
        assert!(persist.contains("ui_prefs_writer().submit(self.ui_prefs_snapshot())"));
        assert_eq!(
            prefs_src.matches("save_ui_prefs(").count(),
            1,
            "only the writer thread saves prefs"
        );
        assert!(
            prefs_src.contains(
                "LatestWriter::spawn(\"tmate-ui-prefs\", |_, prefs| save_ui_prefs(&prefs))"
            )
        );
        for (file, src) in [
            ("app/workspaces.rs", include_str!("app/workspaces.rs")),
            ("app/panes.rs", include_str!("app/panes.rs")),
            ("views/settings.rs", include_str!("views/settings.rs")),
        ] {
            assert!(
                !src.contains("save_ui_prefs("),
                "{file} writes prefs directly"
            );
        }
        let main_src = include_str!("main.rs");
        let on_quit = &main_src[main_src.find("cx.on_app_quit(").expect("quit hook")..];
        assert!(
            on_quit[..on_quit.find("detach()").unwrap()]
                .contains("tmate_desktop::flush_ui_prefs(PREFS_EXIT_FLUSH)"),
            "normal exit drains the prefs writer"
        );
    }

    #[test]
    fn snapshot_apply_detects_active_workspace_root_or_lead_changes() {
        let ws_a = tmate_domain::WorkspaceRecord {
            id: "ws-1".into(),
            root_path: "/tmp/alpha".into(),
            lead_pane_id: Some("pane-1".into()),
            ..Default::default()
        };
        assert!(!TmateApp::workspace_root_or_lead_changed(
            Some(&ws_a),
            Some(&ws_a),
        ));
        let mut ws_cd = ws_a.clone();
        ws_cd.root_path = "/tmp/beta".into();
        assert!(TmateApp::workspace_root_or_lead_changed(
            Some(&ws_a),
            Some(&ws_cd),
        ));
        let mut ws_handover = ws_a.clone();
        ws_handover.lead_pane_id = Some("pane-2".into());
        assert!(TmateApp::workspace_root_or_lead_changed(
            Some(&ws_a),
            Some(&ws_handover),
        ));
        assert!(!TmateApp::workspace_root_or_lead_changed(None, Some(&ws_a)));

        // Static guard: Files/Changes refresh must be driven by authoritative snapshot apply,
        // never prematurely inside `apply_terminal_chunks` on raw OSC 7 before snapshot updates.
        let panes_src = include_str!("app/panes.rs");
        let chunks_start = panes_src
            .find("pub(crate) fn apply_terminal_chunks(")
            .expect("apply_terminal_chunks must exist");
        let chunks_end = panes_src[chunks_start..]
            .find("pub(crate) fn schedule_sync_update_flush(")
            .map(|rel| chunks_start + rel)
            .expect("schedule_sync_update_flush must follow apply_terminal_chunks");
        let chunks_body = &panes_src[chunks_start..chunks_end];
        assert!(
            !chunks_body.contains("refresh_workspace_inspector"),
            "apply_terminal_chunks must not prematurely call refresh_workspace_inspector"
        );
    }
}
