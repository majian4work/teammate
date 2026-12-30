use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{Keystroke, Modifiers};
use tmate_i18n::TextKey;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Target platform family for default keyboard shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeymapOs {
    LinuxWin,
    MacOs,
}

impl KeymapOs {
    pub(crate) const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::LinuxWin
        }
    }
}

/// Execution scope of a registered keyboard action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionScope {
    /// Fires anywhere in the window (except while recording a shortcut).
    Global,
    /// Fires in the Sessions view when no modal is open.
    Sessions,
    /// Fires when a terminal pane has focus.
    Terminal,
}

/// Grouping category displayed in Settings -> Keyboard Shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ActionCategory {
    Navigation,
    Tabs,
    Panes,
    Terminal,
}

impl ActionCategory {
    pub(crate) const ALL: [Self; 4] = [Self::Navigation, Self::Tabs, Self::Panes, Self::Terminal];

    pub(crate) const fn label_key(self) -> TextKey {
        match self {
            Self::Navigation => TextKey::ShortcutsCategoryNavigation,
            Self::Tabs => TextKey::ShortcutsCategoryTabs,
            Self::Panes => TextKey::ShortcutsCategoryPanes,
            Self::Terminal => TextKey::ShortcutsCategoryTerminal,
        }
    }
}

/// Stable identifier for every registered desktop keyboard action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ActionId {
    QuickSwitcherOpen,
    PaletteOpen,
    TabNew,
    TabClose,
    TabNext,
    TabPrev,
    PaneSplitRight,
    PaneSplitDown,
    PaneFocusLeft,
    PaneFocusRight,
    PaneFocusUp,
    PaneFocusDown,
    PaneZoom,
    SearchFind,
    FontZoomIn,
    FontZoomOut,
    FontZoomReset,
}

/// Static metadata row in the central keymap registry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ActionSpec {
    pub(crate) id: ActionId,
    pub(crate) stable_id: &'static str,
    pub(crate) label_key: TextKey,
    pub(crate) category: ActionCategory,
    pub(crate) scope: ActionScope,
    pub(crate) default_linux_win: &'static str,
    pub(crate) default_macos: &'static str,
}

/// Single source of truth for all desktop keyboard shortcuts.
pub(crate) const ACTION_SPECS: &[ActionSpec] = &[
    ActionSpec {
        id: ActionId::QuickSwitcherOpen,
        stable_id: "quick_switcher.open",
        label_key: TextKey::QuickSwitcherOpen,
        category: ActionCategory::Navigation,
        scope: ActionScope::Global,
        default_linux_win: "ctrl-k",
        default_macos: "cmd-k",
    },
    ActionSpec {
        id: ActionId::PaletteOpen,
        stable_id: "palette.open",
        label_key: TextKey::CommandPaletteOpen,
        category: ActionCategory::Navigation,
        scope: ActionScope::Global,
        default_linux_win: "ctrl-shift-p",
        default_macos: "cmd-shift-p",
    },
    ActionSpec {
        id: ActionId::TabNew,
        stable_id: "tab.new",
        label_key: TextKey::QuickSwitcherActionNewTab,
        category: ActionCategory::Tabs,
        scope: ActionScope::Terminal,
        default_linux_win: "ctrl-shift-t",
        default_macos: "cmd-t",
    },
    ActionSpec {
        id: ActionId::TabClose,
        stable_id: "tab.close",
        label_key: TextKey::QuickSwitcherActionCloseTab,
        category: ActionCategory::Tabs,
        scope: ActionScope::Terminal,
        default_linux_win: "ctrl-shift-w",
        default_macos: "cmd-w",
    },
    ActionSpec {
        id: ActionId::TabNext,
        stable_id: "tab.next",
        label_key: TextKey::QuickSwitcherActionNextTab,
        category: ActionCategory::Tabs,
        scope: ActionScope::Sessions,
        default_linux_win: "ctrl-tab",
        default_macos: "ctrl-tab",
    },
    ActionSpec {
        id: ActionId::TabPrev,
        stable_id: "tab.prev",
        label_key: TextKey::QuickSwitcherActionPrevTab,
        category: ActionCategory::Tabs,
        scope: ActionScope::Sessions,
        default_linux_win: "ctrl-shift-tab",
        default_macos: "ctrl-shift-tab",
    },
    ActionSpec {
        id: ActionId::PaneSplitRight,
        stable_id: "pane.split_right",
        label_key: TextKey::SplitPaneRight,
        category: ActionCategory::Panes,
        scope: ActionScope::Sessions,
        default_linux_win: "ctrl-shift-|",
        default_macos: "cmd-shift-|",
    },
    ActionSpec {
        id: ActionId::PaneSplitDown,
        stable_id: "pane.split_down",
        label_key: TextKey::SplitPaneDown,
        category: ActionCategory::Panes,
        scope: ActionScope::Sessions,
        default_linux_win: "ctrl-shift--",
        default_macos: "cmd-shift--",
    },
    ActionSpec {
        id: ActionId::PaneFocusLeft,
        stable_id: "pane.focus_left",
        label_key: TextKey::FocusPaneLeft,
        category: ActionCategory::Panes,
        scope: ActionScope::Sessions,
        default_linux_win: "alt-left",
        default_macos: "alt-left",
    },
    ActionSpec {
        id: ActionId::PaneFocusRight,
        stable_id: "pane.focus_right",
        label_key: TextKey::FocusPaneRight,
        category: ActionCategory::Panes,
        scope: ActionScope::Sessions,
        default_linux_win: "alt-right",
        default_macos: "alt-right",
    },
    ActionSpec {
        id: ActionId::PaneFocusUp,
        stable_id: "pane.focus_up",
        label_key: TextKey::FocusPaneUp,
        category: ActionCategory::Panes,
        scope: ActionScope::Sessions,
        default_linux_win: "alt-up",
        default_macos: "alt-up",
    },
    ActionSpec {
        id: ActionId::PaneFocusDown,
        stable_id: "pane.focus_down",
        label_key: TextKey::FocusPaneDown,
        category: ActionCategory::Panes,
        scope: ActionScope::Sessions,
        default_linux_win: "alt-down",
        default_macos: "alt-down",
    },
    ActionSpec {
        id: ActionId::PaneZoom,
        stable_id: "pane.zoom",
        label_key: TextKey::PaneZoomToggle,
        category: ActionCategory::Panes,
        scope: ActionScope::Sessions,
        default_linux_win: "ctrl-shift-enter",
        default_macos: "cmd-shift-enter",
    },
    ActionSpec {
        id: ActionId::SearchFind,
        stable_id: "search.find",
        label_key: TextKey::QuickSwitcherActionSearchTerminal,
        category: ActionCategory::Terminal,
        scope: ActionScope::Terminal,
        default_linux_win: "ctrl-shift-f",
        default_macos: "cmd-f",
    },
    ActionSpec {
        id: ActionId::FontZoomIn,
        stable_id: "font.zoom_in",
        label_key: TextKey::QuickSwitcherActionZoomIn,
        category: ActionCategory::Terminal,
        scope: ActionScope::Terminal,
        default_linux_win: "ctrl-=",
        default_macos: "cmd-=",
    },
    ActionSpec {
        id: ActionId::FontZoomOut,
        stable_id: "font.zoom_out",
        label_key: TextKey::QuickSwitcherActionZoomOut,
        category: ActionCategory::Terminal,
        scope: ActionScope::Terminal,
        default_linux_win: "ctrl--",
        default_macos: "cmd--",
    },
    ActionSpec {
        id: ActionId::FontZoomReset,
        stable_id: "font.zoom_reset",
        label_key: TextKey::QuickSwitcherActionZoomReset,
        category: ActionCategory::Terminal,
        scope: ActionScope::Terminal,
        default_linux_win: "ctrl-0",
        default_macos: "cmd-0",
    },
];

impl ActionId {
    pub(crate) fn spec(self) -> &'static ActionSpec {
        ACTION_SPECS
            .iter()
            .find(|s| s.id == self)
            .expect("every ActionId must exist in ACTION_SPECS")
    }

    pub(crate) fn stable_id(self) -> &'static str {
        self.spec().stable_id
    }

    pub(crate) fn from_stable_id(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        ACTION_SPECS
            .iter()
            .find(|s| s.stable_id == trimmed)
            .map(|s| s.id)
    }

    pub(crate) fn default_chord(self, os: KeymapOs) -> KeyChord {
        let spec = self.spec();
        let raw = match os {
            KeymapOs::LinuxWin => spec.default_linux_win,
            KeymapOs::MacOs => spec.default_macos,
        };
        KeyChord::parse(raw).expect("built-in default chord must be valid")
    }
}

/// Normalized keyboard chord (`Ctrl`/`Cmd`/`Alt`/`Shift` + canonical key name).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct KeyChord {
    pub(crate) ctrl: bool,
    pub(crate) shift: bool,
    pub(crate) alt: bool,
    pub(crate) cmd: bool,
    pub(crate) key: String,
}

impl KeyChord {
    /// Parse a serialized chord such as `"ctrl-shift-|"`, `"ctrl-shift--"`, `"ctrl--"`,
    /// `"alt-left"`, or `"cmd-k"`.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty chord".to_string());
        }

        // Split modifier prefixes while preserving a literal trailing `-` key
        // (e.g. `"ctrl--"` -> prefix `"ctrl"`, key `"-"` ; `"ctrl-shift--"` -> `"ctrl-shift"`, `"-"`).
        let (mod_part, key_raw) = if let Some(prefix) = trimmed.strip_suffix("--") {
            (prefix, "-")
        } else if trimmed == "-" {
            ("", "-")
        } else if let Some((prefix, last)) = trimmed.rsplit_once('-') {
            (prefix, last)
        } else {
            ("", trimmed)
        };

        let mut ctrl = false;
        let mut shift = false;
        let mut alt = false;
        let mut cmd = false;

        if !mod_part.is_empty() {
            for token in mod_part.split('-') {
                match token.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => ctrl = true,
                    "shift" => shift = true,
                    "alt" | "opt" | "option" => alt = true,
                    "cmd" | "super" | "meta" | "platform" => cmd = true,
                    "" => return Err(format!("invalid empty modifier in '{raw}'")),
                    other => return Err(format!("unknown modifier '{other}' in '{raw}'")),
                }
            }
        }

        let key = normalize_key_name(key_raw)?;
        if is_modifier_only_key(&key) {
            return Err(format!(
                "chord '{raw}' cannot end with modifier key '{key}'"
            ));
        }

        // Normalize shifted punctuation so `"ctrl-|"` / `"ctrl-shift-\\"` share one canonical form.
        if key == "|" {
            shift = true;
        }
        let (key, shift) = if key == "_" {
            ("-".to_string(), true)
        } else if key == "\\" && shift {
            ("|".to_string(), true)
        } else {
            (key, shift)
        };

        Ok(Self {
            ctrl,
            shift,
            alt,
            cmd,
            key,
        })
    }

    /// Capture a GPUI keystroke during Settings shortcut recording.
    /// Returns `None` for pure modifier presses.
    pub(crate) fn from_gpui_keystroke(ks: &Keystroke) -> Option<Self> {
        let key_norm = normalize_key_name(ks.key.as_str()).ok()?;
        if is_modifier_only_key(&key_norm) {
            return None;
        }
        let mut shift = ks.modifiers.shift;
        let key = if key_norm == "|" {
            shift = true;
            "|".to_string()
        } else if key_norm == "\\" && shift {
            "|".to_string()
        } else if key_norm == "_" {
            shift = true;
            "-".to_string()
        } else if key_norm == "+" {
            "=".to_string()
        } else {
            key_norm
        };
        Some(Self {
            ctrl: ks.modifiers.control,
            shift,
            alt: ks.modifiers.alt,
            cmd: ks.modifiers.platform,
            key,
        })
    }

    /// Canonical TOML string (round-trips through `KeyChord::parse`).
    pub(crate) fn to_config_string(&self) -> String {
        let mut parts: Vec<&str> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("ctrl");
        }
        if self.cmd {
            parts.push("cmd");
        }
        if self.alt {
            parts.push("alt");
        }
        if self.shift {
            parts.push("shift");
        }
        parts.push(self.key.as_str());
        parts.join("-")
    }

    /// Human-readable display label (e.g. `"Ctrl+Shift+|"`, `"Alt+Left"`).
    pub(crate) fn format_display(&self, _os: KeymapOs) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.cmd {
            parts.push("Cmd".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        parts.push(display_key_name(&self.key));
        parts.join("+")
    }

    /// Match this chord against an incoming GPUI keystroke (`key`, `mods`).
    pub(crate) fn matches_keystroke(&self, key: &str, mods: &Modifiers) -> bool {
        if self.ctrl != mods.control || self.alt != mods.alt || self.cmd != mods.platform {
            return false;
        }
        // Split right (`Ctrl+Shift+|`): match key `|` OR (`\` with shift).
        if self.key == "|" && self.shift {
            return key == "|" || (key == "\\" && mods.shift);
        }
        // Split down (`Ctrl+Shift+-`): match key `_` OR (`-` with shift).
        if self.key == "-" && self.shift {
            return key == "_" || (key == "-" && mods.shift);
        }
        // Font zoom out (`Ctrl+-`): strictly requires `!mods.shift` so it never collides
        // with `Ctrl+Shift+-`.
        if self.key == "-" && !self.shift {
            return key == "-" && !mods.shift;
        }
        // Font zoom in (`Ctrl+=`): allow both `=` and shifted `+` for ergonomic zoom-in.
        if self.key == "=" && !self.shift {
            return key == "=" || key == "+";
        }
        if self.shift != mods.shift {
            return false;
        }
        key.eq_ignore_ascii_case(&self.key)
    }

    /// Return a short warning string when this chord shadows a common terminal / readline key.
    pub(crate) fn terminal_reserved_warning(&self) -> Option<&'static str> {
        if self.ctrl && !self.alt && !self.cmd && !self.shift {
            return match self.key.as_str() {
                "c" => Some("Ctrl+C (SIGINT interrupt)"),
                "d" => Some("Ctrl+D (EOF / exit shell)"),
                "z" => Some("Ctrl+Z (SIGTSTP suspend)"),
                "l" => Some("Ctrl+L (clear screen)"),
                "r" => Some("Ctrl+R (shell reverse-search)"),
                "a" => Some("Ctrl+A (readline start of line)"),
                "e" => Some("Ctrl+E (readline end of line)"),
                "k" => Some("Ctrl+K (readline kill to end)"),
                "u" => Some("Ctrl+U (readline kill line)"),
                "w" => Some("Ctrl+W (readline delete word)"),
                _ => None,
            };
        }
        if self.ctrl && self.shift && !self.alt && !self.cmd && self.key == "-" {
            return Some("Ctrl+_ (readline undo)");
        }
        None
    }
}

fn is_modifier_only_key(key: &str) -> bool {
    matches!(
        key,
        "control" | "ctrl" | "shift" | "alt" | "option" | "super" | "meta" | "command" | "cmd"
    )
}

fn normalize_key_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty key name".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "return" => "enter",
        "esc" => "escape",
        "spacebar" | " " => "space",
        "arrowleft" => "left",
        "arrowright" => "right",
        "arrowup" => "up",
        "arrowdown" => "down",
        other => other,
    };
    Ok(canonical.to_string())
}

fn display_key_name(key: &str) -> String {
    match key {
        "enter" => "Enter".to_string(),
        "tab" => "Tab".to_string(),
        "escape" => "Esc".to_string(),
        "space" => "Space".to_string(),
        "backspace" => "Backspace".to_string(),
        "delete" => "Delete".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "pageup" => "PageUp".to_string(),
        "pagedown" => "PageDown".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphabetic() => k.to_ascii_uppercase(),
        other => other.to_string(),
    }
}

/// Client-local desktop keymap holding only user overrides against OS defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Keymap {
    os: KeymapOs,
    /// Present only for actions overridden from default:
    /// - `Some(chord)` -> custom binding
    /// - `None` -> explicitly unbound (`"none"`)
    overrides: BTreeMap<ActionId, Option<KeyChord>>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::new(KeymapOs::current())
    }
}

impl Keymap {
    pub(crate) fn new(os: KeymapOs) -> Self {
        Self {
            os,
            overrides: BTreeMap::new(),
        }
    }

    pub(crate) fn os(&self) -> KeymapOs {
        self.os
    }

    pub(crate) fn chord_for(&self, action: ActionId) -> Option<KeyChord> {
        match self.overrides.get(&action) {
            Some(custom) => custom.clone(),
            None => Some(action.default_chord(self.os)),
        }
    }

    pub(crate) fn is_modified(&self, action: ActionId) -> bool {
        self.overrides.contains_key(&action)
    }

    pub(crate) fn has_any_overrides(&self) -> bool {
        !self.overrides.is_empty()
    }

    /// Shortcut hint string for Command Palette and context menus (empty when unbound).
    pub(crate) fn hint_for(&self, action: ActionId) -> String {
        self.chord_for(action)
            .map(|c| c.format_display(self.os))
            .unwrap_or_default()
    }

    /// Match an incoming keystroke against all actions in `scope`.
    pub(crate) fn match_scope(
        &self,
        scope: ActionScope,
        key: &str,
        mods: &Modifiers,
    ) -> Option<ActionId> {
        for spec in ACTION_SPECS {
            if spec.scope != scope {
                continue;
            }
            if let Some(chord) = self.chord_for(spec.id)
                && chord.matches_keystroke(key, mods)
            {
                return Some(spec.id);
            }
        }
        None
    }

    /// Check whether `chord` is already bound to a different action.
    pub(crate) fn find_conflict(&self, for_action: ActionId, chord: &KeyChord) -> Option<ActionId> {
        for spec in ACTION_SPECS {
            if spec.id == for_action {
                continue;
            }
            if self.chord_for(spec.id).as_ref() == Some(chord) {
                return Some(spec.id);
            }
        }
        None
    }

    /// Set a custom binding (`Some(chord)`) or unbind (`None`).
    /// Setting back to the OS default automatically removes the override entry.
    pub(crate) fn set_binding(&mut self, action: ActionId, binding: Option<KeyChord>) {
        if binding.as_ref() == Some(&action.default_chord(self.os)) {
            self.overrides.remove(&action);
        } else {
            self.overrides.insert(action, binding);
        }
    }

    pub(crate) fn reset_action(&mut self, action: ActionId) {
        self.overrides.remove(&action);
    }

    pub(crate) fn reset_all(&mut self) {
        self.overrides.clear();
    }

    /// Parse `keymap.toml` (flat `action_id = "chord" | "none"`).
    /// Unknown action IDs are ignored; invalid chords fall back to default with a stderr warning.
    pub(crate) fn parse_toml(raw: &str, os: KeymapOs) -> Self {
        let mut km = Self::new(os);
        for (line_no, raw_line) in raw.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
                continue;
            }
            let Some((k_raw, v_raw)) = line.split_once('=') else {
                continue;
            };
            let key = unquote_toml_token(k_raw.trim());
            let Some(action) = ActionId::from_stable_id(&key) else {
                continue;
            };
            let val = strip_inline_comment(v_raw.trim());
            let val = unquote_toml_token(val);
            if val.eq_ignore_ascii_case("none") {
                km.set_binding(action, None);
                continue;
            }
            match KeyChord::parse(&val) {
                Ok(chord) => km.set_binding(action, Some(chord)),
                Err(err) => {
                    eprintln!(
                        "keymap.toml:{}: invalid chord '{}' for '{}': {err}; using default",
                        line_no + 1,
                        val,
                        action.stable_id()
                    );
                }
            }
        }
        km
    }

    /// Serialize only user overrides to `keymap.toml`.
    pub(crate) fn serialize_toml(&self) -> String {
        let mut out = String::from(
            "# Teammate client-local keyboard shortcut overrides (diff vs OS defaults)\n",
        );
        for (action, binding) in &self.overrides {
            let val = match binding {
                Some(chord) => chord.to_config_string(),
                None => "none".to_string(),
            };
            let escaped = val.replace('\\', "\\\\").replace('"', "\\\"");
            out.push_str(&format!("\"{}\" = \"{}\"\n", action.stable_id(), escaped));
        }
        out
    }

    pub(crate) fn load_from_path(path: &Path, os: KeymapOs) -> Self {
        match std::fs::read_to_string(path) {
            Ok(raw) => Self::parse_toml(&raw, os),
            Err(_) => Self::new(os),
        }
    }

    pub(crate) fn save_to_path_atomic(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("toml.{}.{}.tmp", std::process::id(), seq));
        let content = self.serialize_toml();
        if let Err(err) = std::fs::write(&tmp, content) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }
}

/// Single serialized writer for `keymap.toml` with latest-snapshot-wins coalescing.
///
/// Concurrent UI edits never spawn overlapping writes or let an older snapshot
/// overwrite a newer one: while a write is in flight, newer snapshots replace the
/// pending slot (bumping `generation`) and the active worker drains until empty.
#[derive(Default)]
pub(crate) struct KeymapSaver {
    state: Mutex<KeymapSaverState>,
}

#[derive(Default)]
struct KeymapSaverState {
    generation: u64,
    pending: Option<(PathBuf, Keymap, u64)>,
    running: bool,
}

impl KeymapSaver {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Enqueue a snapshot for persistence. Returns `true` if the caller must spawn
    /// a background worker calling [`Self::drain_blocking`]; returns `false` when an
    /// active worker is already running and will pick up this newer snapshot.
    pub(crate) fn enqueue(&self, path: PathBuf, keymap: Keymap) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.generation = st.generation.wrapping_add(1);
        let generation = st.generation;
        st.pending = Some((path, keymap, generation));
        if st.running {
            false
        } else {
            st.running = true;
            true
        }
    }

    /// Drain queued snapshots sequentially until none remain, skipping any stale
    /// snapshots that were superseded before their write started.
    pub(crate) fn drain_blocking(&self) {
        self.drain_with(|path, km| km.save_to_path_atomic(path));
    }

    fn drain_with<F>(&self, mut write_fn: F)
    where
        F: FnMut(&Path, &Keymap) -> std::io::Result<()>,
    {
        loop {
            let next = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match st.pending.take() {
                    Some(item) => item,
                    None => {
                        st.running = false;
                        return;
                    }
                }
            };
            let (path, km, _gen) = next;
            if let Err(err) = write_fn(&path, &km) {
                eprintln!("Failed to save keymap.toml: {err}");
            }
        }
    }
}

pub(crate) fn keymap_path() -> Option<PathBuf> {
    crate::ui_prefs_path().and_then(|p| p.parent().map(|dir| dir.join("keymap.toml")))
}

/// Whether a `Sessions`-scoped action may fire from global keystroke interception.
///
/// Pane split, directional focus, and zoom chords must only fire when the
/// terminal itself has focus so text inputs inside Sessions (such as the
/// terminal search box) can receive `Alt+Arrow`, `Ctrl+Shift+Enter`, and split
/// chords normally. Command Palette entries and context menus bypass keystroke
/// interception and continue to work regardless of focus.
pub(crate) fn should_dispatch_sessions_action(action: ActionId, term_focused: bool) -> bool {
    match action {
        ActionId::TabNext | ActionId::TabPrev => true,
        ActionId::PaneSplitRight
        | ActionId::PaneSplitDown
        | ActionId::PaneFocusLeft
        | ActionId::PaneFocusRight
        | ActionId::PaneFocusUp
        | ActionId::PaneFocusDown
        | ActionId::PaneZoom => term_focused,
        _ => false,
    }
}

fn strip_inline_comment(raw: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return raw[..idx].trim(),
            _ => {}
        }
    }
    raw.trim()
}

fn unquote_toml_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        let inner = &trimmed[1..trimmed.len() - 1];
        if trimmed.starts_with('"') {
            return inner.replace("\\\"", "\"").replace("\\\\", "\\");
        }
        return inner.to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn mods(ctrl: bool, shift: bool, alt: bool, cmd: bool) -> Modifiers {
        Modifiers {
            control: ctrl,
            shift,
            alt,
            platform: cmd,
            function: false,
        }
    }

    #[test]
    fn no_default_chord_conflicts_per_os() {
        for os in [KeymapOs::LinuxWin, KeymapOs::MacOs] {
            let mut seen: HashSet<KeyChord> = HashSet::new();
            for spec in ACTION_SPECS {
                let chord = spec.id.default_chord(os);
                assert!(
                    seen.insert(chord.clone()),
                    "duplicate default chord {:?} on {:?} for {}",
                    chord,
                    os,
                    spec.stable_id
                );
            }
        }
    }

    #[test]
    fn split_and_font_zoom_out_chords_never_collide() {
        let km = Keymap::new(KeymapOs::LinuxWin);

        // Ctrl+- (no shift) -> FontZoomOut, NOT PaneSplitDown.
        let m_ctrl = mods(true, false, false, false);
        assert_eq!(
            km.match_scope(ActionScope::Terminal, "-", &m_ctrl),
            Some(ActionId::FontZoomOut)
        );
        assert_eq!(km.match_scope(ActionScope::Sessions, "-", &m_ctrl), None);

        // Ctrl+Shift+- (key "-" with shift) -> PaneSplitDown, NOT FontZoomOut.
        let m_ctrl_shift = mods(true, true, false, false);
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "-", &m_ctrl_shift),
            Some(ActionId::PaneSplitDown)
        );
        assert_eq!(
            km.match_scope(ActionScope::Terminal, "-", &m_ctrl_shift),
            None
        );

        // Ctrl+_ (key "_" with or without shift) -> PaneSplitDown, NOT FontZoomOut.
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "_", &m_ctrl_shift),
            Some(ActionId::PaneSplitDown)
        );
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "_", &m_ctrl),
            Some(ActionId::PaneSplitDown)
        );
        assert_eq!(km.match_scope(ActionScope::Terminal, "_", &m_ctrl), None);

        // Ctrl+Shift+| -> match "|" OR ("\" with shift).
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "|", &m_ctrl_shift),
            Some(ActionId::PaneSplitRight)
        );
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "|", &m_ctrl),
            Some(ActionId::PaneSplitRight)
        );
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "\\", &m_ctrl_shift),
            Some(ActionId::PaneSplitRight)
        );
        assert_eq!(km.match_scope(ActionScope::Sessions, "\\", &m_ctrl), None);

        // Ctrl+Shift+Enter -> PaneZoom; Alt+Arrow -> PaneFocus*.
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "enter", &m_ctrl_shift),
            Some(ActionId::PaneZoom)
        );
        let m_alt = mods(false, false, true, false);
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "left", &m_alt),
            Some(ActionId::PaneFocusLeft)
        );
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "right", &m_alt),
            Some(ActionId::PaneFocusRight)
        );
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "up", &m_alt),
            Some(ActionId::PaneFocusUp)
        );
        assert_eq!(
            km.match_scope(ActionScope::Sessions, "down", &m_alt),
            Some(ActionId::PaneFocusDown)
        );
    }

    #[test]
    fn chord_parse_format_and_toml_overrides_round_trip() {
        let mut km = Keymap::new(KeymapOs::LinuxWin);
        let custom = KeyChord::parse("ctrl-alt-d").unwrap();
        assert_eq!(custom.format_display(KeymapOs::LinuxWin), "Ctrl+Alt+D");

        km.set_binding(ActionId::PaneSplitRight, Some(custom.clone()));
        km.set_binding(ActionId::PaneZoom, None);
        // Setting back to default does not produce an override.
        km.set_binding(
            ActionId::PaletteOpen,
            Some(ActionId::PaletteOpen.default_chord(KeymapOs::LinuxWin)),
        );
        assert!(km.is_modified(ActionId::PaneSplitRight));
        assert!(km.is_modified(ActionId::PaneZoom));
        assert!(!km.is_modified(ActionId::PaletteOpen));

        let serialized = km.serialize_toml();
        let with_noise =
            format!("{serialized}\n\"unknown.action\" = \"ctrl-x\"\n\"tab.new\" = \"badmod-x\"\n");
        let reloaded = Keymap::parse_toml(&with_noise, KeymapOs::LinuxWin);
        assert_eq!(reloaded.chord_for(ActionId::PaneSplitRight), Some(custom));
        assert_eq!(reloaded.chord_for(ActionId::PaneZoom), None);
        assert_eq!(
            reloaded.chord_for(ActionId::TabNew),
            Some(ActionId::TabNew.default_chord(KeymapOs::LinuxWin))
        );
    }

    #[test]
    fn conflict_detection_and_terminal_reserved_warnings() {
        let km = Keymap::new(KeymapOs::LinuxWin);
        let palette_chord = km.chord_for(ActionId::PaletteOpen).unwrap();
        assert_eq!(
            km.find_conflict(ActionId::PaneSplitRight, &palette_chord),
            Some(ActionId::PaletteOpen)
        );
        assert_eq!(
            km.find_conflict(ActionId::PaletteOpen, &palette_chord),
            None
        );

        let ctrl_c = KeyChord::parse("ctrl-c").unwrap();
        assert!(ctrl_c.terminal_reserved_warning().is_some());
        let ctrl_shift_minus = KeyChord::parse("ctrl-shift--").unwrap();
        assert!(ctrl_shift_minus.terminal_reserved_warning().is_some());
        let alt_left = KeyChord::parse("alt-left").unwrap();
        assert!(alt_left.terminal_reserved_warning().is_none());
    }

    #[test]
    fn atomic_save_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "tmate-keymap-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("keymap.toml");
        let mut km = Keymap::new(KeymapOs::LinuxWin);
        km.set_binding(
            ActionId::PaneSplitRight,
            Some(KeyChord::parse("ctrl-alt-r").unwrap()),
        );
        km.save_to_path_atomic(&path).unwrap();
        let loaded = Keymap::load_from_path(&path, KeymapOs::LinuxWin);
        assert_eq!(loaded, km);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rapid_successive_saves_are_serialized_and_latest_snapshot_wins() {
        use std::sync::{Arc, Barrier};

        let dir = std::env::temp_dir().join(format!(
            "tm-keymap-rapid-test-{}-{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("keymap.toml");

        // 1. Coalescing: rapid enqueues before/during an active write skip stale snapshots
        //    and always end with the latest snapshot on disk.
        let saver = Arc::new(KeymapSaver::new());
        let first_write_started = Arc::new(Barrier::new(2));
        let allow_first_write_finish = Arc::new(Barrier::new(2));

        let mut km_first = Keymap::new(KeymapOs::LinuxWin);
        km_first.set_binding(
            ActionId::PaneSplitRight,
            Some(KeyChord::parse("ctrl-alt-a").unwrap()),
        );
        assert!(saver.enqueue(path.clone(), km_first));

        let worker_saver = Arc::clone(&saver);
        let started_clone = Arc::clone(&first_write_started);
        let finish_clone = Arc::clone(&allow_first_write_finish);
        let writes = Arc::new(AtomicU64::new(0));
        let writes_clone = Arc::clone(&writes);

        let handle = std::thread::spawn(move || {
            worker_saver.drain_with(|p, km| {
                let n = writes_clone.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    started_clone.wait();
                    finish_clone.wait();
                }
                km.save_to_path_atomic(p)
            });
        });

        // Wait until the first write is actively in flight, then flood 20 newer snapshots.
        first_write_started.wait();
        let mut expected_final = Keymap::new(KeymapOs::LinuxWin);
        for idx in 0..20u8 {
            let mut km = Keymap::new(KeymapOs::LinuxWin);
            let ch = (b'b' + (idx % 20)) as char;
            km.set_binding(
                ActionId::PaneSplitRight,
                Some(KeyChord::parse(&format!("ctrl-alt-{ch}")).unwrap()),
            );
            // Worker is already running, so enqueue must NOT request a second worker.
            assert!(!saver.enqueue(path.clone(), km.clone()));
            expected_final = km;
        }
        allow_first_write_finish.wait();
        handle.join().unwrap();

        // Exactly 2 writes happened (the in-flight 1st + the coalesced 20th), and the
        // latest snapshot won on disk with no leftover temp files.
        assert_eq!(writes.load(Ordering::SeqCst), 2);
        let loaded = Keymap::load_from_path(&path, KeymapOs::LinuxWin);
        assert_eq!(loaded, expected_final);
        let leftover_tmps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "no leftover .tmp files expected, found: {leftover_tmps:?}"
        );

        // 2. Direct concurrent save_to_path_atomic calls use unique temp filenames.
        let barrier = Arc::new(Barrier::new(4));
        let mut threads = Vec::new();
        for t in 0..4u8 {
            let p = path.clone();
            let b = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                b.wait();
                for iter in 0..5u8 {
                    let mut km = Keymap::new(KeymapOs::LinuxWin);
                    let ch = (b'a' + ((t * 5 + iter) % 26)) as char;
                    km.set_binding(
                        ActionId::PaneSplitDown,
                        Some(KeyChord::parse(&format!("ctrl-alt-{ch}")).unwrap()),
                    );
                    km.save_to_path_atomic(&p).unwrap();
                }
            }));
        }
        for th in threads {
            th.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_guide_documents_every_registered_default_shortcut() {
        let guide = include_str!("../../../docs/USER_GUIDE.md");
        for spec in ACTION_SPECS {
            let display = spec
                .id
                .default_chord(KeymapOs::LinuxWin)
                .format_display(KeymapOs::LinuxWin);
            let escaped_pipe = display.replace('|', "\\|");
            assert!(
                guide.contains(&display) || guide.contains(&escaped_pipe),
                "docs/USER_GUIDE.md must document default shortcut '{}' for '{}'",
                display,
                spec.stable_id
            );
        }
    }

    #[test]
    fn registered_shortcuts_are_not_hardcoded_in_dispatch_paths() {
        let lib_src = include_str!("lib.rs");
        let panes_src = include_str!("app/panes.rs");
        for forbidden in [
            "key.eq_ignore_ascii_case(\"k\")",
            "key.eq_ignore_ascii_case(\"p\")",
        ] {
            assert!(
                !lib_src.contains(forbidden),
                "lib.rs must dispatch via Keymap instead of hardcoded {forbidden}"
            );
        }
        for forbidden in [
            "key.eq_ignore_ascii_case(\"f\")",
            "key.eq_ignore_ascii_case(\"t\")",
            "key.eq_ignore_ascii_case(\"w\")",
        ] {
            assert!(
                !panes_src.contains(forbidden),
                "app/panes.rs must dispatch via Keymap instead of hardcoded {forbidden}"
            );
        }
    }

    #[test]
    fn sessions_pane_shortcuts_require_terminal_focus() {
        for spec in ACTION_SPECS {
            if spec.scope != ActionScope::Sessions {
                continue;
            }
            match spec.id {
                ActionId::TabNext | ActionId::TabPrev => {
                    assert!(should_dispatch_sessions_action(spec.id, false));
                    assert!(should_dispatch_sessions_action(spec.id, true));
                }
                _ => {
                    assert!(
                        !should_dispatch_sessions_action(spec.id, false),
                        "{} must not hijack keys when terminal is unfocused",
                        spec.stable_id
                    );
                    assert!(
                        should_dispatch_sessions_action(spec.id, true),
                        "{} must fire when terminal is focused",
                        spec.stable_id
                    );
                }
            }
        }

        // Static guard: lib.rs Sessions-scope dispatch must check terminal focus.
        let lib_src = include_str!("lib.rs");
        let start = lib_src
            .find("ActionScope::Sessions")
            .expect("lib.rs must dispatch ActionScope::Sessions");
        let window_slice = &lib_src[start.saturating_sub(240)..(start + 240).min(lib_src.len())];
        assert!(
            window_slice.contains("term_focus_handle.is_focused(window)")
                && window_slice.contains("should_dispatch_sessions_action"),
            "lib.rs Sessions-scope keystroke dispatch must guard pane actions with term_focus_handle.is_focused(window) and should_dispatch_sessions_action"
        );
    }
}
