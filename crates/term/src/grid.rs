//! Wraps `alacritty_terminal::Term` to turn a live PTY byte stream into a real, color-aware
//! VT100 terminal grid instead of the flat "strip all escapes" scrollback text we had before
//! (see `apps/desktop/src/ansi.rs`, still used for non-interactive log-style buffers elsewhere).
use std::cell::RefCell;
use std::rc::Rc;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags as CellFlags};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};

use super::palette::apply_default_palette;

/// Underline decoration style for a terminal text run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnderlineKind {
    #[default]
    None,
    Single,
    Double,
    Wavy,
}

/// Cursor geometry reported by the VT100 state (`DECSCUSR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TermCursorShape {
    #[default]
    Block,
    Beam,
    Underline,
    HollowBlock,
    Hidden,
}

/// Absolute grid coordinate where `line >= 0` is the live bottom screen and `line < 0` is
/// scrollback history (matching `alacritty_terminal::index::Line`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct GridPoint {
    pub line: i32,
    pub col: usize,
}

/// Inclusive cell range in absolute grid coordinates (`start <= end` when normalized).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionRange {
    pub start: GridPoint,
    pub end: GridPoint,
}

impl SelectionRange {
    pub fn normalized(a: GridPoint, b: GridPoint) -> Self {
        if a <= b {
            Self { start: a, end: b }
        } else {
            Self { start: b, end: a }
        }
    }

    /// Returns the inclusive `(start_col, end_col)` selected on `line`, if any.
    pub fn cols_for_line(&self, line: i32, max_cols: usize) -> Option<(usize, usize)> {
        if line < self.start.line || line > self.end.line || max_cols == 0 {
            return None;
        }
        let c0 = if line == self.start.line {
            self.start.col
        } else {
            0
        };
        let c1 = if line == self.end.line {
            self.end.col.min(max_cols - 1)
        } else {
            max_cols - 1
        };
        (c0 <= c1).then_some((c0, c1))
    }
}

/// Clickable hyperlink (from OSC 8 or HTTP(S) URL detection) at a visible viewport row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoveredLink {
    pub url: String,
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

/// A search hit in absolute grid coordinates (`end_col` exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub line: i32,
    pub start_col: usize,
    pub end_col: usize,
}

/// Active PTY mouse-reporting flags negotiated by full-screen TUIs (`vim`, `tmux`, `htop`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MouseReportingMode {
    pub click: bool,
    pub drag: bool,
    pub motion: bool,
    pub sgr: bool,
}

impl MouseReportingMode {
    pub fn is_active(&self) -> bool {
        self.click || self.drag || self.motion
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButtonCode {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

/// Encode a mouse event for PTY reporting (SGR 1006 or legacy X10/normal).
/// `col` and `row` are 0-based viewport cell coordinates.
#[allow(clippy::too_many_arguments)]
pub fn encode_mouse_event(
    button: MouseButtonCode,
    col: usize,
    row: usize,
    pressed: bool,
    is_motion: bool,
    shift: bool,
    alt: bool,
    ctrl: bool,
    sgr: bool,
) -> Option<Vec<u8>> {
    let mut cb: u8 = match button {
        MouseButtonCode::Left => 0,
        MouseButtonCode::Middle => 1,
        MouseButtonCode::Right => 2,
        MouseButtonCode::WheelUp => 64,
        MouseButtonCode::WheelDown => 65,
    };
    if is_motion {
        cb |= 32;
    }
    if shift {
        cb |= 4;
    }
    if alt {
        cb |= 8;
    }
    if ctrl {
        cb |= 16;
    }
    let cx = col + 1;
    let cy = row + 1;
    if sgr {
        let suffix = if pressed
            || matches!(
                button,
                MouseButtonCode::WheelUp | MouseButtonCode::WheelDown
            ) {
            'M'
        } else {
            'm'
        };
        Some(format!("\x1b[<{cb};{cx};{cy}{suffix}").into_bytes())
    } else {
        // Legacy X10/normal encoding caps coordinates at 223 (223 + 32 = 255).
        if cx > 223 || cy > 223 {
            return None;
        }
        let code = if !pressed
            && !is_motion
            && !matches!(
                button,
                MouseButtonCode::WheelUp | MouseButtonCode::WheelDown
            ) {
            (cb & !0b11) | 3
        } else {
            cb
        };
        Some(vec![
            0x1b,
            b'[',
            b'M',
            code + 32,
            cx as u8 + 32,
            cy as u8 + 32,
        ])
    }
}

/// A row of the terminal, already decomposed into maximal runs of cells sharing identical
/// paint attributes (so the renderer can shape/paint one `TextRun` per run instead of per-cell).
#[derive(Debug, Clone, Default)]
pub struct RenderRow {
    pub runs: Vec<RenderRun>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderRun {
    pub text: String,
    pub fg: Rgb,
    pub bg: Rgb,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: UnderlineKind,
    pub strikethrough: bool,
    /// Every char in this run occupies two grid columns (CJK, wide emoji). Spacer cells are
    /// omitted from `text`, so the renderer needs this to keep glyphs on the cell grid.
    pub wide: bool,
}

impl RenderRun {
    /// Number of grid columns this run spans.
    pub fn cols(&self) -> usize {
        self.text.chars().count() * if self.wide { 2 } else { 1 }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GridCursor {
    pub row: usize,
    pub col: usize,
    pub visible: bool,
    pub shape: TermCursorShape,
}

/// Collects terminal-generated side-effect events (answerback writes, title changes, bell,
/// exit) so the owner of a [`TermGrid`] can react after each `feed()` call — e.g. echoing a
/// `PtyWrite` (cursor-position report, color query reply, …) straight back to the PTY.
#[derive(Clone, Default)]
struct EventSink(Rc<RefCell<SinkState>>);

#[derive(Default)]
struct SinkState {
    pty_writes: Vec<Vec<u8>>,
    title: Option<String>,
    bell: bool,
    exited: bool,
}

impl EventListener for EventSink {
    fn send_event(&self, event: Event) {
        let mut state = self.0.borrow_mut();
        match event {
            Event::PtyWrite(s) => state.pty_writes.push(s.into_bytes()),
            Event::Title(t) => {
                let trimmed = t.trim().to_string();
                state.title = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                };
            }
            Event::ResetTitle => state.title = None,
            Event::Bell => state.bell = true,
            Event::Exit | Event::ChildExit(_) => state.exited = true,
            _ => {}
        }
    }
}

/// Minimal `Dimensions` impl: we only ever construct/resize `Term` with a flat viewport (no
/// separate "total scrollback lines" tracking needed here — `Term` manages its own history
/// internally once created).
struct GridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Live VT100 terminal state for one session: owns the `alacritty_terminal::Term` grid plus the
/// `vte` byte parser that feeds it, and exposes a renderer/keyboard-friendly snapshot API.
pub struct TermGrid {
    term: Term<EventSink>,
    parser: Processor,
    sink: EventSink,
    cols: usize,
    rows: usize,
    exited: bool,
    live_cwd: Option<String>,
    /// True once the shell has emitted an explicit OSC 7 or OSC 9;9 directory sequence.
    /// When false (e.g. Windows PowerShell 5.1 / cmd.exe), we fall back to reading the
    /// live prompt line (`PS C:\path>` / `C:\path>`).
    has_osc_cwd: bool,
    /// DEC Mode 2026 (`\x1b[?2026h` .. `\x1b[?2026l`) synchronized-output buffering state so
    /// full-screen TUIs (Copilot, Claude, vim) paint atomically without mid-redraw tearing.
    sync_updating: bool,
    sync_started_at: Option<std::time::Instant>,
    sync_buf: Vec<u8>,
    /// Mosh-style speculative local echo cells `(viewport_row, col, ch)` awaiting confirmation
    /// from the remote PTY (only used on the primary screen, never in alternate-screen TUIs).
    predicted_echo: Vec<(usize, usize, char)>,
    predicted_started_at: Option<std::time::Instant>,
    scrollback_limit: usize,
}

const DEC_SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const DEC_SYNC_END: &[u8] = b"\x1b[?2026l";
const DEC_SYNC_MAX_BYTES: usize = 256 * 1024;
const DEC_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(120);
const PREDICT_ECHO_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(600);

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Local scrollback window retained in Desktop's `TermGrid` (older history is paged on demand
/// from `tmate-runner` so Desktop memory stays bounded regardless of runner scrollback depth).
pub const DESKTOP_LOCAL_SCROLLBACK_LINES: usize = 2_000;

impl TermGrid {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::new_with_history(cols, rows, DESKTOP_LOCAL_SCROLLBACK_LINES)
    }

    pub(crate) fn new_with_history(cols: usize, rows: usize, scrolling_history: usize) -> Self {
        let cols = cols.max(10);
        let rows = rows.max(1);
        let sink = EventSink::default();
        let mut term = Term::new(
            Config {
                scrolling_history,
                ..Config::default()
            },
            &GridSize { cols, rows },
            sink.clone(),
        );
        apply_default_palette(&mut term);
        Self {
            term,
            parser: Processor::new(),
            sink,
            cols,
            rows,
            exited: false,
            live_cwd: None,
            has_osc_cwd: false,
            sync_updating: false,
            sync_started_at: None,
            sync_buf: Vec::new(),
            predicted_echo: Vec::new(),
            predicted_started_at: None,
            scrollback_limit: scrolling_history,
        }
    }

    /// Maximum scrollback lines this grid retains; `display_offset()` can never exceed it.
    pub fn scrollback_limit(&self) -> usize {
        self.scrollback_limit
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn exited(&self) -> bool {
        self.exited
    }

    pub fn set_exited(&mut self, exited: bool) {
        self.exited = exited;
    }

    /// App Cursor Keys mode (`DECCKM`) — arrow keys must be encoded differently while this is
    /// set (full-screen apps like `vim`/`htop` rely on it).
    pub fn app_cursor_keys(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    /// Alternate Scroll mode (`DECSET 1007`, on by default): on the alternate screen, wheel
    /// scrolling is sent to the program as cursor up/down keys instead of moving scrollback.
    pub fn alternate_scroll(&self) -> bool {
        self.term.mode().contains(TermMode::ALTERNATE_SCROLL)
    }

    /// Cursor key bytes a wheel scroll of `lines` (positive = up) should send under Alternate
    /// Scroll mode, honouring `DECCKM`. `None` when the wheel should scroll locally instead.
    /// Always `None` while mouse tracking is on: the wheel then belongs to mouse reporting even
    /// when a report can't be encoded (legacy X10 coordinates stop at column/row 223).
    pub fn alternate_scroll_bytes(&self, lines: i32) -> Option<Vec<u8>> {
        if lines == 0
            || !self.is_alt_screen()
            || !self.alternate_scroll()
            || self.mouse_mode().is_active()
        {
            return None;
        }
        let key: &[u8] = match (lines > 0, self.app_cursor_keys()) {
            (true, true) => b"\x1bOA",
            (true, false) => b"\x1b[A",
            (false, true) => b"\x1bOB",
            (false, false) => b"\x1b[B",
        };
        Some(key.repeat(lines.unsigned_abs() as usize))
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// True when a full-screen TUI (`vim`, `copilot`, `htop`, `less`) is using the alternate
    /// screen buffer. Speculative local echo is always disabled on the alternate screen.
    pub fn is_alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// True while inside a DEC Mode 2026 (`\x1b[?2026h` .. `\x1b[?2026l`) synchronized update.
    pub fn is_sync_updating(&self) -> bool {
        self.sync_updating
    }

    /// Flush buffered DEC 2026 synchronized output if the safety timeout elapsed without a
    /// closing `\x1b[?2026l`, returning `true` if bytes were flushed.
    pub fn flush_stale_sync_update(&mut self) -> bool {
        if self.sync_updating
            && self
                .sync_started_at
                .is_some_and(|t| t.elapsed() >= DEC_SYNC_TIMEOUT)
        {
            self.flush_sync_buf();
            return true;
        }
        false
    }

    /// Clear any unconfirmed speculative local-echo predictions (e.g. on timeout or cancel).
    pub fn clear_predictions(&mut self) {
        self.predicted_echo.clear();
        self.predicted_started_at = None;
    }

    /// Expire unconfirmed local-echo predictions if the remote PTY has not confirmed them
    /// (e.g. password prompt with `ECHO` disabled). Returns `true` if any were cleared.
    pub fn expire_stale_predictions(&mut self) -> bool {
        if !self.predicted_echo.is_empty()
            && self
                .predicted_started_at
                .is_some_and(|t| t.elapsed() >= PREDICT_ECHO_TIMEOUT)
        {
            self.clear_predictions();
            return true;
        }
        false
    }

    /// Mosh-style speculative local echo for remote interactive typing.
    /// Safely predicts printable ASCII characters and Backspace on the primary screen only;
    /// automatically clears predictions on control keys, Enter, Tab, or alternate-screen TUIs.
    pub fn predict_local_input(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.exited || self.is_alt_screen() || self.display_offset() != 0 {
            self.clear_predictions();
            return;
        }

        // Backspace / DEL pops the last unconfirmed predicted character if any.
        if bytes == b"\x7f" || bytes == b"\x08" {
            self.predicted_echo.pop();
            if self.predicted_echo.is_empty() {
                self.predicted_started_at = None;
            }
            return;
        }

        // Only predict pure printable ASCII runs; any control byte (Enter, Tab, Ctrl-C, Esc,
        // arrow sequences) cancels speculation immediately.
        if !bytes.iter().all(|b| (0x20..=0x7e).contains(b)) {
            self.clear_predictions();
            return;
        }

        let (mut row, mut col) = if let Some(&(r, c, _)) = self.predicted_echo.last() {
            (r, c + 1)
        } else {
            let content = self.term.renderable_content();
            let r = (content.cursor.point.line.0 + content.display_offset as i32).max(0) as usize;
            let c = content.cursor.point.column.0;
            (r, c)
        };

        for &b in bytes {
            if row >= self.rows || col >= self.cols {
                break;
            }
            self.predicted_echo.push((row, col, b as char));
            col += 1;
            if col >= self.cols {
                row += 1;
                col = 0;
            }
        }
        if !self.predicted_echo.is_empty() {
            self.predicted_started_at = Some(std::time::Instant::now());
        }
    }

    fn flush_sync_buf(&mut self) {
        if !self.sync_buf.is_empty() {
            let pending = std::mem::take(&mut self.sync_buf);
            self.parser.advance(&mut self.term, &pending);
        }
        self.sync_updating = false;
        self.sync_started_at = None;
    }

    fn reconcile_predictions(&mut self) {
        if self.predicted_echo.is_empty() {
            return;
        }
        if self.is_alt_screen() || self.exited || self.display_offset() != 0 {
            self.clear_predictions();
            return;
        }
        let content = self.term.renderable_content();
        let display_offset = content.display_offset as i32;
        let mut cell_map: std::collections::HashMap<(usize, usize), char> =
            std::collections::HashMap::new();
        for indexed in content.display_iter {
            let r = indexed.point.line.0 + display_offset;
            if r >= 0 && (r as usize) < self.rows {
                let ch = if indexed.cell.c == '\0' {
                    ' '
                } else {
                    indexed.cell.c
                };
                cell_map.insert((r as usize, indexed.point.column.0), ch);
            }
        }

        // Confirm any leading predicted characters that now match the authoritative remote grid.
        let mut confirmed = 0usize;
        for &(r, c, expected) in &self.predicted_echo {
            if cell_map.get(&(r, c)).copied() == Some(expected) {
                confirmed += 1;
            } else {
                break;
            }
        }
        if confirmed > 0 {
            self.predicted_echo.drain(0..confirmed);
            if self.predicted_echo.is_empty() {
                self.predicted_started_at = None;
            } else {
                self.predicted_started_at = Some(std::time::Instant::now());
            }
        } else {
            // Remote PTY produced output that didn't confirm our prediction (e.g. password prompt,
            // shell completion, or async background print) — drop speculation immediately.
            self.clear_predictions();
        }
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    pub fn set_display_offset(&mut self, offset: usize) {
        let clamped = offset.min(self.term.grid().history_size());
        let current = self.term.grid().display_offset();
        let delta = clamped as i32 - current as i32;
        if delta != 0 {
            self.scroll_display(delta);
        }
    }

    pub fn mouse_mode(&self) -> MouseReportingMode {
        let mode = self.term.mode();
        MouseReportingMode {
            click: mode.contains(TermMode::MOUSE_REPORT_CLICK),
            drag: mode.contains(TermMode::MOUSE_DRAG),
            motion: mode.contains(TermMode::MOUSE_MOTION),
            sgr: mode.contains(TermMode::SGR_MOUSE),
        }
    }

    /// Convert a 0-based visible viewport `(row, col)` into an absolute `GridPoint`.
    pub fn viewport_to_grid_point(&self, row: usize, col: usize) -> GridPoint {
        let offset = self.term.grid().display_offset() as i32;
        let line = row.min(self.rows.saturating_sub(1)) as i32 - offset;
        let col = col.min(self.cols.saturating_sub(1));
        GridPoint { line, col }
    }

    fn grid_line_bounds(&self) -> (i32, i32) {
        let g = self.term.grid();
        let min_line = -(g.history_size() as i32);
        let max_line = (g.screen_lines() as i32) - 1;
        (min_line, max_line)
    }

    fn row_chars(&self, line: i32) -> Vec<(usize, char)> {
        let (min_line, max_line) = self.grid_line_bounds();
        if line < min_line || line > max_line {
            return Vec::new();
        }
        let g = self.term.grid();
        let row = &g[Line(line)];
        let cols = g.columns();
        let mut out = Vec::with_capacity(cols);
        for c in 0..cols {
            let cell = &row[Column(c)];
            if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
                || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let ch = if cell.c == '\0' { ' ' } else { cell.c };
            out.push((c, ch));
        }
        out
    }

    /// Double-click word selection bounds on `point.line`.
    pub fn word_bounds_at(&self, point: GridPoint) -> SelectionRange {
        let is_word_char = |ch: char| {
            !ch.is_whitespace()
                && !matches!(
                    ch,
                    '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | '`' | ',' | ';'
                )
        };
        let chars = self.row_chars(point.line);
        if chars.is_empty() {
            return SelectionRange {
                start: point,
                end: point,
            };
        }
        let idx = chars
            .iter()
            .position(|(c, _)| *c >= point.col)
            .unwrap_or(chars.len() - 1);
        let target_is_word = is_word_char(chars[idx].1);
        let mut start_idx = idx;
        while start_idx > 0 && is_word_char(chars[start_idx - 1].1) == target_is_word {
            start_idx -= 1;
        }
        let mut end_idx = idx;
        while end_idx + 1 < chars.len() && is_word_char(chars[end_idx + 1].1) == target_is_word {
            end_idx += 1;
        }
        SelectionRange {
            start: GridPoint {
                line: point.line,
                col: chars[start_idx].0,
            },
            end: GridPoint {
                line: point.line,
                col: chars[end_idx].0,
            },
        }
    }

    /// Triple-click full-line selection bounds on `point.line`.
    pub fn line_bounds_at(&self, point: GridPoint) -> SelectionRange {
        SelectionRange {
            start: GridPoint {
                line: point.line,
                col: 0,
            },
            end: GridPoint {
                line: point.line,
                col: self.cols.saturating_sub(1),
            },
        }
    }

    /// Extract plain text for a normalized `SelectionRange`, preserving wrapped lines and trimming
    /// trailing blank cells on non-wrapped lines.
    pub fn extract_text(&self, range: SelectionRange) -> String {
        let (min_line, max_line) = self.grid_line_bounds();
        let start_line = range.start.line.max(min_line);
        let end_line = range.end.line.min(max_line);
        if start_line > end_line {
            return String::new();
        }
        let g = self.term.grid();
        let cols = g.columns();
        let mut out = String::new();
        for line in start_line..=end_line {
            let row = &g[Line(line)];
            let c0 = if line == range.start.line {
                range.start.col.min(cols.saturating_sub(1))
            } else {
                0
            };
            let c1 = if line == range.end.line {
                range.end.col.min(cols.saturating_sub(1))
            } else {
                cols.saturating_sub(1)
            };
            let mut line_buf = String::new();
            for c in c0..=c1 {
                let cell = &row[Column(c)];
                if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
                    || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                line_buf.push(if cell.c == '\0' { ' ' } else { cell.c });
            }
            let wrapped =
                c1 + 1 == cols && row[Column(cols - 1)].flags.contains(CellFlags::WRAPLINE);
            if !wrapped {
                let trimmed_len = line_buf.trim_end_matches(' ').len();
                line_buf.truncate(trimmed_len);
            }
            out.push_str(&line_buf);
            if line < end_line && !wrapped {
                out.push('\n');
            }
        }
        out
    }

    /// Detect an OSC 8 hyperlink or plain HTTP(S) URL under viewport cell `(row, col)`.
    pub fn hyperlink_at(&self, row: usize, col: usize) -> Option<HoveredLink> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        let gp = self.viewport_to_grid_point(row, col);
        let (min_line, max_line) = self.grid_line_bounds();
        if gp.line < min_line || gp.line > max_line {
            return None;
        }
        let g = self.term.grid();
        let grid_row = &g[Line(gp.line)];
        let cols = g.columns();

        // 1. Native OSC 8 hyperlink on the cell.
        if let Some(link) = grid_row[Column(col)].hyperlink() {
            let uri = link.uri().to_string();
            let mut start_col = col;
            while start_col > 0
                && grid_row[Column(start_col - 1)]
                    .hyperlink()
                    .is_some_and(|l| l.uri() == uri)
            {
                start_col -= 1;
            }
            let mut end_col = col;
            while end_col + 1 < cols
                && grid_row[Column(end_col + 1)]
                    .hyperlink()
                    .is_some_and(|l| l.uri() == uri)
            {
                end_col += 1;
            }
            return Some(HoveredLink {
                url: uri,
                row,
                start_col,
                end_col,
            });
        }

        // 2. Fallback: HTTP(S) URL regex-free scan on the row text.
        let mut row_str = String::with_capacity(cols);
        let mut byte_to_col: Vec<usize> = Vec::with_capacity(cols);
        for c in 0..cols {
            let cell = &grid_row[Column(c)];
            if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
                || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let ch = if cell.c == '\0' { ' ' } else { cell.c };
            let start_b = row_str.len();
            row_str.push(ch);
            for _ in start_b..row_str.len() {
                byte_to_col.push(c);
            }
        }

        let mut scan = 0;
        while scan < row_str.len() {
            let next_http = row_str[scan..].find("http://").map(|i| scan + i);
            let next_https = row_str[scan..].find("https://").map(|i| scan + i);
            let Some(start_b) = (match (next_http, next_https) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }) else {
                break;
            };
            let mut end_b = start_b;
            for (rel, ch) in row_str[start_b..].char_indices() {
                if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '`') {
                    break;
                }
                end_b = start_b + rel + ch.len_utf8();
            }
            // Trim trailing sentence punctuation.
            while end_b > start_b {
                let last = row_str[start_b..end_b].chars().next_back().unwrap();
                if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}') {
                    end_b -= last.len_utf8();
                } else {
                    break;
                }
            }
            if end_b > start_b {
                let start_col = byte_to_col[start_b];
                let end_col = byte_to_col[end_b - 1];
                if col >= start_col && col <= end_col {
                    return Some(HoveredLink {
                        url: row_str[start_b..end_b].to_string(),
                        row,
                        start_col,
                        end_col,
                    });
                }
            }
            scan = end_b.max(start_b + 1);
        }
        None
    }

    /// Case-insensitive substring search across the full scrollback + visible screen.
    pub fn search_text(&self, query: &str) -> Vec<SearchMatch> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let (min_line, max_line) = self.grid_line_bounds();
        let g = self.term.grid();
        let cols = g.columns();
        let mut matches = Vec::new();
        for line in min_line..=max_line {
            let row = &g[Line(line)];
            let mut text = String::with_capacity(cols);
            let mut byte_to_col: Vec<usize> = Vec::with_capacity(cols);
            for c in 0..cols {
                let cell = &row[Column(c)];
                if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
                    || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let ch = if cell.c == '\0' { ' ' } else { cell.c };
                let lower_ch = ch.to_ascii_lowercase();
                let start_b = text.len();
                text.push(lower_ch);
                for _ in start_b..text.len() {
                    byte_to_col.push(c);
                }
            }
            let mut pos = 0;
            while let Some(found) = text[pos..].find(&needle) {
                let start_b = pos + found;
                let end_b = start_b + needle.len();
                let start_col = byte_to_col[start_b];
                let end_col = byte_to_col[end_b - 1] + 1;
                matches.push(SearchMatch {
                    line,
                    start_col,
                    end_col,
                });
                pos = end_b.max(start_b + 1);
            }
        }
        matches
    }

    /// Scroll the viewport so `line` (absolute `alacritty_terminal::index::Line`) is visible.
    pub fn scroll_to_line(&mut self, line: i32) {
        let current_offset = self.term.grid().display_offset() as i32;
        let visible_top = -current_offset;
        let visible_bottom = self.rows as i32 - 1 - current_offset;
        if line >= visible_top && line <= visible_bottom {
            return;
        }
        let target_offset =
            ((self.rows as i32 / 2) - line).clamp(0, self.term.grid().history_size() as i32);
        let delta = target_offset - current_offset;
        if delta != 0 {
            self.scroll_display(delta);
        }
    }

    /// Feed a chunk of raw PTY output bytes through the VT100 parser, mutating the grid.
    /// Supports DEC Mode 2026 (`\x1b[?2026h` .. `\x1b[?2026l`) synchronized output and
    /// reconciles any active Mosh-style speculative local-echo predictions.
    /// Returns any answerback bytes the terminal itself wants written back to the PTY (cursor
    /// position reports, DA/DSR replies, OSC color queries, …) — the caller should forward
    /// these to `write_terminal` immediately.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        if let Some(cwd) = extract_last_osc7_path(bytes) {
            self.live_cwd = Some(cwd);
            self.has_osc_cwd = true;
        }

        let mut rest = bytes;
        let mut advanced_grid = false;
        while !rest.is_empty() {
            if self.sync_updating {
                if let Some(end_idx) = find_subslice(rest, DEC_SYNC_END) {
                    self.sync_buf.extend_from_slice(&rest[..end_idx]);
                    self.flush_sync_buf();
                    advanced_grid = true;
                    rest = &rest[end_idx + DEC_SYNC_END.len()..];
                } else {
                    self.sync_buf.extend_from_slice(rest);
                    if self.sync_buf.len() >= DEC_SYNC_MAX_BYTES
                        || self
                            .sync_started_at
                            .is_some_and(|t| t.elapsed() >= DEC_SYNC_TIMEOUT)
                    {
                        self.flush_sync_buf();
                        advanced_grid = true;
                    }
                    break;
                }
            } else if let Some(begin_idx) = find_subslice(rest, DEC_SYNC_BEGIN) {
                if begin_idx > 0 {
                    self.parser.advance(&mut self.term, &rest[..begin_idx]);
                    advanced_grid = true;
                }
                self.sync_updating = true;
                self.sync_started_at = Some(std::time::Instant::now());
                rest = &rest[begin_idx + DEC_SYNC_BEGIN.len()..];
            } else {
                self.parser.advance(&mut self.term, rest);
                advanced_grid = true;
                break;
            }
        }

        if advanced_grid {
            self.reconcile_predictions();
            if !self.has_osc_cwd
                && !self.term.mode().contains(TermMode::ALT_SCREEN)
                && let Some(cwd) = self.infer_prompt_cwd()
            {
                self.live_cwd = Some(cwd);
            }
        }

        let mut state = self.sink.0.borrow_mut();
        if state.exited {
            self.exited = true;
        }
        std::mem::take(&mut state.pty_writes)
    }

    /// Current dynamic window/tab title set by the shell or running app via OSC 0 / OSC 2.
    pub fn title(&self) -> Option<String> {
        self.sink.0.borrow().title.clone()
    }

    /// Current working directory reported by the shell via OSC 7 / OSC 9;9, or inferred
    /// from the visible Windows PowerShell / CMD prompt when the shell does not emit OSC.
    pub fn cwd(&self) -> Option<&str> {
        self.live_cwd.as_deref()
    }

    fn infer_prompt_cwd(&self) -> Option<String> {
        let grid = self.term.grid();
        let cursor_line = grid.cursor.point.line.0;
        let num_cols = grid.columns();
        // Scan the cursor line first, then up to 2 preceding lines for a Windows prompt.
        for offset in 0..=2 {
            let line_idx = cursor_line - offset;
            if line_idx < 0 {
                break;
            }
            let row = &grid[Line(line_idx)];
            let mut text = String::with_capacity(num_cols);
            for col in 0..num_cols {
                text.push(row[Column(col)].c);
            }
            if let Some(cwd) = extract_windows_prompt_cwd(&text) {
                return Some(cwd);
            }
        }
        None
    }

    pub fn take_title(&self) -> Option<String> {
        self.sink.0.borrow_mut().title.take()
    }

    pub fn take_bell(&self) -> bool {
        std::mem::take(&mut self.sink.0.borrow_mut().bell)
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(10);
        let rows = rows.max(4);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let old_cols = self.cols;
        let is_primary = !self.term.mode().contains(TermMode::ALT_SCREEN);

        // Before narrowing the primary screen, reposition (or hide if too narrow) right-aligned
        // prompt segments on non-wrapped lines so alacritty's reflow never splits a right prompt
        // (e.g. oh-my-posh / starship `  0s `) into the middle of the next line or leaves an
        // orphaned Powerline glyph behind.
        if is_primary && cols < old_cols {
            self.realign_right_prompts(old_cols, cols);
        }

        self.cols = cols;
        self.rows = rows;
        self.term.resize(GridSize { cols, rows });

        // When widening back (e.g. closing the right Inspector panel), glide right-aligned
        // prompt segments back to the new right edge so history rows stay flush-right.
        if is_primary && cols > old_cols {
            self.realign_right_prompts(old_cols, cols);
        }
    }

    /// Re-anchor right-aligned prompt segments (such as oh-my-posh / starship / p10k RPROMPT)
    /// on non-wrapped lines when the primary screen width changes from `old_cols` to `new_cols`.
    fn realign_right_prompts(&mut self, old_cols: usize, new_cols: usize) {
        let grid = self.term.grid_mut();
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0;
        let cursor_line = grid.cursor.point.line.0;
        let cursor_col = grid.cursor.point.column.0;
        let row_len = grid.columns();
        let scan_cols = old_cols.min(row_len);
        if scan_cols < 8 {
            return;
        }

        for line_idx in top..=bottom {
            // Skip any line that is part of a soft-wrapped paragraph (either continued from the
            // line above or wrapping into the line below) so normal text reflow is untouched.
            if line_idx > top {
                let prev_row = &grid[Line(line_idx - 1)];
                if prev_row.len() > 0
                    && prev_row[Column(prev_row.len() - 1)]
                        .flags
                        .contains(CellFlags::WRAPLINE)
                {
                    continue;
                }
            }
            let row = &mut grid[Line(line_idx)];
            if row.len() < scan_cols
                || row[Column(row.len() - 1)]
                    .flags
                    .contains(CellFlags::WRAPLINE)
            {
                continue;
            }

            // Locate the rightmost non-blank cell within the previous column width.
            let Some(last_non_empty) = (0..scan_cols)
                .rev()
                .find(|&c| !is_blank_default_cell(&row[Column(c)]))
            else {
                continue;
            };

            // Only treat as a right-aligned segment if it sat near the right edge of `old_cols`
            // (allowing for zsh's ZLE_RPROMPT_INDENT and wide-glyph padding).
            let trailing_pad = scan_cols - 1 - last_non_empty;
            if trailing_pad > 8 {
                continue;
            }

            // Scan left from `last_non_empty` to find a blank default-background gap of >= 4 cols
            // separating the right-aligned segment from any left-side prompt/command.
            let mut blank_run = 0usize;
            let mut right_start = None;
            for c in (0..=last_non_empty).rev() {
                if is_blank_default_cell(&row[Column(c)]) {
                    blank_run += 1;
                    if blank_run >= 4 {
                        right_start = Some(c + blank_run);
                        break;
                    }
                } else {
                    blank_run = 0;
                }
            }
            let Some(right_start) = right_start else {
                continue;
            };
            if right_start > last_non_empty {
                continue;
            }

            let right_len = last_non_empty - right_start + 1;
            // Guard against misclassifying a long regular line as a right prompt.
            if right_len > scan_cols / 2 {
                continue;
            }
            // A TUI frame's right border (alone or next to status text, e.g. Copilot / Claude
            // input boxes) is not a prompt: moving it strands a copy the app never erases.
            // Judge only the right segment so a box-drawn *left* prompt keeps its RPROMPT.
            // Styled (e.g. background-filled) spaces after an ASCII `|` border still end at it.
            let ends_with_pipe = (right_start..=last_non_empty)
                .rev()
                .map(|c| row[Column(c)].c)
                .find(|&ch| ch != ' ' && ch != '\0')
                == Some('|');
            let seg_chars: Vec<char> = (right_start..=last_non_empty)
                .map(|c| row[Column(c)].c)
                .collect();
            if right_segment_has_frame_border(&seg_chars) || ends_with_pipe {
                continue;
            }

            // Find the end of left-side content before the gap.
            let left_end = (0..right_start)
                .rev()
                .find(|&c| !is_blank_default_cell(&row[Column(c)]));
            let mut left_width = left_end.map(|c| c + 1).unwrap_or(0);
            if line_idx == cursor_line {
                left_width = left_width.max(cursor_col);
            }

            let target_end = new_cols.saturating_sub(1 + trailing_pad);
            let fits = target_end + 1 >= right_len && {
                let target_start = target_end + 1 - right_len;
                target_start >= left_width + usize::from(left_width > 0)
            };

            // Snapshot the segment cells and clear their old positions first.
            let segment: Vec<Cell> = (right_start..=last_non_empty)
                .map(|c| row[Column(c)].clone())
                .collect();
            for c in right_start..=last_non_empty {
                row[Column(c)] = Cell::default();
            }

            if fits && target_end < row.len() {
                let target_start = target_end + 1 - right_len;
                for (offset, cell) in segment.into_iter().enumerate() {
                    row[Column(target_start + offset)] = cell;
                }
            }
            // If it no longer fits after shrinking, leaving the cleared cells gracefully hides
            // the right prompt (matching zsh/starship/oh-my-posh) instead of wrapping fragments.
        }
    }

    pub fn scroll_display(&mut self, delta_lines: i32) {
        if delta_lines == 0 {
            return;
        }
        self.term
            .scroll_display(alacritty_terminal::grid::Scroll::Delta(delta_lines));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term
            .scroll_display(alacritty_terminal::grid::Scroll::Bottom);
    }

    pub fn scroll_to_top(&mut self) {
        self.term
            .scroll_display(alacritty_terminal::grid::Scroll::Top);
    }

    pub fn scroll_page_up(&mut self) {
        self.term
            .scroll_display(alacritty_terminal::grid::Scroll::PageUp);
    }

    pub fn scroll_page_down(&mut self) {
        self.term
            .scroll_display(alacritty_terminal::grid::Scroll::PageDown);
    }

    fn resolve(&self, color: Color, bold: bool) -> Rgb {
        let colors = &self.term.colors();
        let idx = match color {
            Color::Named(named) => {
                // Bold text conventionally brightens the 0..8 named colors, matching how most
                // terminal emulators (xterm, Alacritty, iTerm2) render `ESC[1m`.
                if bold && (named as usize) < 8 {
                    named as usize + 8
                } else {
                    named as usize
                }
            }
            Color::Indexed(i) => i as usize,
            Color::Spec(rgb) => return rgb,
        };
        colors[idx].unwrap_or(Rgb {
            r: 0xcc,
            g: 0xcc,
            b: 0xcc,
        })
    }

    /// Render the currently visible viewport (respecting scrollback position) as plain rows of
    /// maximal same-style runs, ready for text shaping/painting.
    pub fn snapshot_rows(&self) -> (Vec<RenderRow>, GridCursor) {
        let content = self.term.renderable_content();
        let mut rows: Vec<RenderRow> = (0..self.rows).map(|_| RenderRow::default()).collect();
        let mut row_cols: Vec<usize> = vec![0; self.rows];
        let default_fg = self.resolve(
            Color::Named(alacritty_terminal::vte::ansi::NamedColor::Foreground),
            false,
        );
        let default_bg = self.resolve(
            Color::Named(alacritty_terminal::vte::ansi::NamedColor::Background),
            false,
        );

        let show_predictions =
            !self.predicted_echo.is_empty() && content.display_offset == 0 && !self.is_alt_screen();
        let pred_map: std::collections::HashMap<(usize, usize), char> = if show_predictions {
            self.predicted_echo
                .iter()
                .map(|&(r, c, ch)| ((r, c), ch))
                .collect()
        } else {
            std::collections::HashMap::new()
        };

        for indexed in content.display_iter {
            let line = indexed.point.line.0 + content.display_offset as i32;
            if line < 0 {
                continue;
            }
            let r = line as usize;
            let Some(row) = rows.get_mut(r) else {
                continue;
            };
            let cell = indexed.cell;
            if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
                || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }

            let col = indexed.point.column.0;
            if col > row_cols[r] {
                let gap = " ".repeat(col - row_cols[r]);
                push_render_run(
                    row,
                    &gap,
                    default_fg,
                    default_bg,
                    false,
                    false,
                    false,
                    UnderlineKind::None,
                    false,
                    false,
                );
                row_cols[r] = col;
            }

            let pred_ch = pred_map.get(&(r, col)).copied();
            let bold = if pred_ch.is_some() {
                false
            } else {
                cell.flags.contains(CellFlags::BOLD)
            };
            let dim = pred_ch.is_some() || cell.flags.contains(CellFlags::DIM);
            let inverse = pred_ch.is_none() && cell.flags.contains(CellFlags::INVERSE);
            let (mut fg, mut bg) = (self.resolve(cell.fg, bold), self.resolve(cell.bg, false));
            if inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            let italic = pred_ch.is_none() && cell.flags.contains(CellFlags::ITALIC);
            let underline = if pred_ch.is_some() {
                UnderlineKind::Single
            } else if cell.flags.contains(CellFlags::UNDERCURL) {
                UnderlineKind::Wavy
            } else if cell.flags.contains(CellFlags::DOUBLE_UNDERLINE) {
                UnderlineKind::Double
            } else if cell.flags.intersects(CellFlags::ALL_UNDERLINES) {
                UnderlineKind::Single
            } else {
                UnderlineKind::None
            };
            let strikethrough = pred_ch.is_none() && cell.flags.contains(CellFlags::STRIKEOUT);

            let ch = pred_ch.unwrap_or(if cell.c == '\0' { ' ' } else { cell.c });
            let wide = cell.flags.contains(CellFlags::WIDE_CHAR);
            let mut ch_buf = [0u8; 4];
            let ch_str = ch.encode_utf8(&mut ch_buf);
            push_render_run(
                row,
                ch_str,
                fg,
                bg,
                bold,
                dim,
                italic,
                underline,
                strikethrough,
                wide,
            );
            let width = if wide { 2 } else { 1 };
            row_cols[r] = col + width;
        }

        let shape = match content.cursor.shape {
            CursorShape::Block => TermCursorShape::Block,
            CursorShape::Beam => TermCursorShape::Beam,
            CursorShape::Underline => TermCursorShape::Underline,
            CursorShape::HollowBlock => TermCursorShape::HollowBlock,
            CursorShape::Hidden => TermCursorShape::Hidden,
        };
        let mut cursor = GridCursor {
            row: (content.cursor.point.line.0 + content.display_offset as i32).max(0) as usize,
            col: content.cursor.point.column.0,
            visible: shape != TermCursorShape::Hidden,
            shape,
        };

        // Advance the visual cursor immediately past any active speculative local-echo chars.
        if show_predictions && let Some(&(pr, pc, _)) = self.predicted_echo.last() {
            cursor.row = pr.min(self.rows.saturating_sub(1));
            cursor.col = (pc + 1).min(self.cols.saturating_sub(1));
        }

        (rows, cursor)
    }

    /// Snapshot a single grid line (`-(history_size) .. screen_lines`) into a styled [`RenderRow`].
    pub fn snapshot_grid_line(&self, grid_line: i32) -> RenderRow {
        let (min_line, max_line) = self.grid_line_bounds();
        if grid_line < min_line || grid_line > max_line {
            return RenderRow::default();
        }
        let g = self.term.grid();
        let grid_row = &g[Line(grid_line)];
        let cols = g.columns();
        let default_fg = self.resolve(
            Color::Named(alacritty_terminal::vte::ansi::NamedColor::Foreground),
            false,
        );
        let default_bg = self.resolve(
            Color::Named(alacritty_terminal::vte::ansi::NamedColor::Background),
            false,
        );
        let mut row = RenderRow::default();
        let mut cur_col = 0usize;
        for c in 0..cols {
            let cell = &grid_row[Column(c)];
            if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
                || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            if c > cur_col {
                let gap = " ".repeat(c - cur_col);
                push_render_run(
                    &mut row,
                    &gap,
                    default_fg,
                    default_bg,
                    false,
                    false,
                    false,
                    UnderlineKind::None,
                    false,
                    false,
                );
            }
            let bold = cell.flags.contains(CellFlags::BOLD);
            let dim = cell.flags.contains(CellFlags::DIM);
            let inverse = cell.flags.contains(CellFlags::INVERSE);
            let (mut fg, mut bg) = (self.resolve(cell.fg, bold), self.resolve(cell.bg, false));
            if inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            let italic = cell.flags.contains(CellFlags::ITALIC);
            let underline = if cell.flags.contains(CellFlags::UNDERCURL) {
                UnderlineKind::Wavy
            } else if cell.flags.contains(CellFlags::DOUBLE_UNDERLINE) {
                UnderlineKind::Double
            } else if cell.flags.intersects(CellFlags::ALL_UNDERLINES) {
                UnderlineKind::Single
            } else {
                UnderlineKind::None
            };
            let strikethrough = cell.flags.contains(CellFlags::STRIKEOUT);
            let ch = if cell.c == '\0' { ' ' } else { cell.c };
            let wide = cell.flags.contains(CellFlags::WIDE_CHAR);
            let mut ch_buf = [0u8; 4];
            let ch_str = ch.encode_utf8(&mut ch_buf);
            push_render_run(
                &mut row,
                ch_str,
                fg,
                bg,
                bold,
                dim,
                italic,
                underline,
                strikethrough,
                wide,
            );
            let width = if wide { 2 } else { 1 };
            cur_col = c + width;
        }
        row
    }

    /// Plain-text tail (no color), for read-only mini-previews that don't need the full grid.
    /// Trims purely-blank trailing rows first (a freshly-started terminal has its prompt near
    /// the top with lots of blank space below it, not at the physical bottom of the viewport),
    /// so this reflects the last *non-empty* lines rather than the last *physical* rows.
    pub fn tail_plain_text(&self, max_lines: usize) -> String {
        let (rows, _) = self.snapshot_rows();
        let mut lines: Vec<String> = rows
            .iter()
            .map(|row| {
                row.runs
                    .iter()
                    .map(|r| r.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines
            .into_iter()
            .rev()
            .take(max_lines)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[allow(clippy::too_many_arguments)]
fn push_render_run(
    row: &mut RenderRow,
    text: &str,
    fg: Rgb,
    bg: Rgb,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: UnderlineKind,
    strikethrough: bool,
    wide: bool,
) {
    match row.runs.last_mut() {
        Some(run)
            if run.fg == fg
                && run.bg == bg
                && run.bold == bold
                && run.dim == dim
                && run.italic == italic
                && run.underline == underline
                && run.strikethrough == strikethrough
                && run.wide == wide =>
        {
            run.text.push_str(text);
        }
        _ => row.runs.push(RenderRun {
            text: text.to_string(),
            fg,
            bg,
            bold,
            dim,
            italic,
            underline,
            strikethrough,
            wide,
        }),
    }
}

/// Parse a batch of ANSI-encoded history lines from `tmate-runner` into styled [`RenderRow`]s
/// once on page arrival so viewport painting stays O(visible_rows) with zero per-frame parsing.
pub fn parse_ansi_lines_to_render_rows(lines: &[&str], cols: usize) -> Vec<RenderRow> {
    let mut scratch = TermGrid::new_with_history(cols.max(10), 1, 0);
    let mut out = Vec::with_capacity(lines.len());
    for ansi in lines {
        scratch.feed(b"\x1b[0m\x1b[1;1H\x1b[2K");
        if !ansi.is_empty() {
            scratch.feed(ansi.as_bytes());
        }
        out.push(scratch.snapshot_grid_line(0));
    }
    out
}

/// Subtle muted placeholder row shown while a remote history page is loading during fast drag.
pub fn placeholder_render_row(row_idx: usize) -> RenderRow {
    let mut row = RenderRow::default();
    if row_idx.is_multiple_of(3) {
        row.runs.push(RenderRun {
            text: "  ···".to_string(),
            fg: Rgb {
                r: 0x6b,
                g: 0x72,
                b: 0x80,
            },
            bg: Rgb {
                r: 0x11,
                g: 0x14,
                b: 0x18,
            },
            bold: false,
            dim: true,
            italic: false,
            underline: UnderlineKind::None,
            strikethrough: false,
            wide: false,
        });
    }
    row
}

fn extract_last_osc7_path(bytes: &[u8]) -> Option<String> {
    let osc7 = b"\x1b]7;";
    let osc99 = b"\x1b]9;9;";
    let mut last = None;
    let mut i = 0;
    while i < bytes.len() {
        let (is_osc7, start) = if bytes[i..].starts_with(osc7) {
            (true, i + osc7.len())
        } else if bytes[i..].starts_with(osc99) {
            (false, i + osc99.len())
        } else {
            i += 1;
            continue;
        };

        let mut end = start;
        let mut terminated = false;
        while end < bytes.len() {
            if bytes[end] == 0x07 {
                terminated = true;
                break;
            }
            if bytes[end] == 0x1b && end + 1 < bytes.len() && bytes[end + 1] == b'\\' {
                terminated = true;
                break;
            }
            end += 1;
        }
        if terminated && let Ok(raw) = std::str::from_utf8(&bytes[start..end]) {
            if is_osc7 {
                if let Some(rest) = raw.strip_prefix("file://")
                    && let Some(slash) = rest.find('/')
                {
                    let mut decoded = percent_decode(&rest[slash..]);
                    // Windows file URLs arrive as `file:///C:/Users/...` -> strip leading `/` before `C:`.
                    let decoded_bytes = decoded.as_bytes();
                    if decoded_bytes.len() >= 3
                        && decoded_bytes[0] == b'/'
                        && decoded_bytes[1].is_ascii_alphabetic()
                        && decoded_bytes[2] == b':'
                    {
                        decoded.remove(0);
                    }
                    let trimmed =
                        if decoded.len() > 1 && !(decoded.len() == 3 && decoded.ends_with(":/")) {
                            decoded.trim_end_matches('/').to_string()
                        } else {
                            decoded
                        };
                    if !trimmed.is_empty() {
                        last = Some(trimmed);
                    }
                }
            } else {
                // Windows Terminal / PowerShell OSC 9;9: optional quotes around path.
                let unquoted = raw.trim().trim_matches('"');
                let trimmed = if unquoted.len() > 3 {
                    unquoted.trim_end_matches(['\\', '/'])
                } else {
                    unquoted
                };
                if !trimmed.is_empty() {
                    last = Some(trimmed.to_string());
                }
            }
        }
        i = end + 1;
    }
    last
}

/// Whether a right segment (its cell characters) draws a frame border rather than a prompt.
/// Any Box Drawing character (U+2500–U+257F) is a border. A run of Block Elements
/// (U+2580–U+259F) holding a half block TUIs use as a thick frame edge (`▀` `▄` `▌` `▐`) is a
/// border unless it is a gauge: a run followed (spaces allowed) by a digit (`▄50%`, `▄ 50%`,
/// `▄▄50%`) or preceded by `%` (`50%▌`). Half-block runs at both ends wrapping other content
/// (`▌ok▐`, `▌50%▐`) frame it. Other Block Elements alone are gauges (`▇83%`), and so is a
/// run mixing a half block with eighth-level samples (`▁▃▄▅▇`, `▊▌▎`): a level bar whose
/// half-height sample is just one of its levels.
fn right_segment_has_frame_border(seg: &[char]) -> bool {
    let is_block = |ch: char| ('\u{2580}'..='\u{259f}').contains(&ch);
    let is_half = |ch: char| matches!(ch, '▀' | '▄' | '▌' | '▐');
    let is_space = |ch: char| ch == ' ' || ch == '\0';
    // Lower / left eighth blocks other than the half blocks themselves.
    let is_level = |ch: char| {
        (('\u{2581}'..='\u{2587}').contains(&ch) || ('\u{2589}'..='\u{258f}').contains(&ch))
            && !is_half(ch)
    };
    if seg.iter().any(|ch| ('\u{2500}'..='\u{257f}').contains(ch)) {
        return true;
    }
    let Some(first) = seg.iter().position(|&ch| !is_space(ch)) else {
        return false;
    };
    let last = seg.iter().rposition(|&ch| !is_space(ch)).unwrap_or(first);
    let mut runs = Vec::new();
    let mut i = first;
    while i <= last {
        if is_block(seg[i]) {
            let start = i;
            while i <= last && is_block(seg[i]) {
                i += 1;
            }
            let run = &seg[start..i];
            if run.iter().any(|&ch| is_half(ch)) && !run.iter().any(|&ch| is_level(ch)) {
                runs.push(start..i);
            }
        } else {
            i += 1;
        }
    }
    let wraps = runs.len() >= 2
        && runs.first().is_some_and(|r| r.start == first)
        && runs.last().is_some_and(|r| r.end == last + 1);
    wraps
        || runs.iter().any(|run| {
            let after = seg[run.end..=last].iter().find(|&&ch| !is_space(ch));
            let before = seg[first..run.start].iter().rfind(|&&ch| !is_space(ch));
            !(after.is_some_and(|ch| ch.is_ascii_digit()) || before == Some(&'%'))
        })
}

fn is_blank_default_cell(cell: &Cell) -> bool {
    (cell.c == ' ' || cell.c == '\0')
        && cell.bg == Color::Named(NamedColor::Background)
        && !cell.flags.intersects(
            CellFlags::INVERSE
                | CellFlags::ALL_UNDERLINES
                | CellFlags::STRIKEOUT
                | CellFlags::WIDE_CHAR
                | CellFlags::WIDE_CHAR_SPACER,
        )
}

/// Infer a live Windows working directory from a PowerShell (`PS C:\foo\bar>`) or
/// CMD (`C:\foo\bar>`) prompt line when the shell does not emit OSC 7 / OSC 9;9.
fn extract_windows_prompt_cwd(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. PowerShell prompt: take the LAST `PS <Drive>:\...>` occurrence on the line
    //    (handles lines where ConPTY emitted `PS C:\a> cd bPS C:\a\b>`).
    let mut search_from = 0usize;
    let mut last_ps: Option<String> = None;
    while let Some(rel) = trimmed[search_from..].find("PS ") {
        let start = search_from + rel + 3;
        if let Some(path) = parse_windows_drive_prompt(&trimmed[start..]) {
            last_ps = Some(path);
        }
        search_from = start;
    }
    if last_ps.is_some() {
        return last_ps;
    }

    // 2. Plain CMD prompt anchored at line start: `C:\foo\bar>`.
    parse_windows_drive_prompt(trimmed)
}

fn parse_windows_drive_prompt(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.len() < 4
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return None;
    }
    let gt = s.find('>')?;
    let candidate = s[..gt].trim();
    if candidate.len() < 3 || candidate.contains('\n') || candidate.contains('\r') {
        return None;
    }
    // Reject obvious non-path text containing shell redirection/pipes/quotes before `>`.
    if candidate
        .chars()
        .any(|c| matches!(c, '<' | '|' | '"' | '*' | '?' | ';'))
    {
        return None;
    }
    let cleaned = if candidate.len() > 3 {
        candidate.trim_end_matches(['\\', '/'])
    } else {
        candidate
    };
    Some(cleaned.to_string())
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_plain_text_renders_in_top_row() {
        let mut grid = TermGrid::new(80, 24);
        grid.feed(b"user@host:~$ hello\r\n");
        let (rows, _) = grid.snapshot_rows();
        let line: String = rows[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(line.contains("user@host:~$ hello"), "row 0 was: {line:?}");
    }

    #[test]
    fn feed_colored_prompt_resolves_colors() {
        let mut grid = TermGrid::new(80, 24);
        // Typical bash PS1: bold green user@host, plain $.
        grid.feed(b"\x1b[01;32muser@host\x1b[00m:\x1b[01;34m~\x1b[00m$ ");
        let (rows, _) = grid.snapshot_rows();
        assert!(!rows[0].runs.is_empty());
    }

    #[test]
    fn feed_then_resize_preserves_content() {
        let mut grid = TermGrid::new(120, 32);
        grid.feed(b"user@host:~$ ");
        grid.resize(82, 24);
        let (rows, _) = grid.snapshot_rows();
        assert!(rows[0].runs.iter().any(|r| r.text.contains("user@host")));
    }

    #[test]
    fn resize_keeps_right_prompt_flush_right_without_wrapping_or_orphaned_powerline() {
        // Simulate a 120-col zsh + oh-my-posh / starship prompt with a right-aligned ` 0s `
        // segment on a history line, then shrink (Inspector opened) and widen back (closed).
        let mut grid = TermGrid::new(120, 12);
        grid.feed(
            "➜ git st\x1b[110G\x1b[34m\u{e0b2}\x1b[44;37m \u{23f3}0s \x1b[0;34m\u{e0b4}\x1b[0m\r\n"
                .as_bytes(),
        );
        grid.feed(b"On branch main\r\n");

        // Shrink 120 -> 80 (simulating opening the right Inspector panel).
        grid.resize(80, 12);
        let (rows, _) = grid.snapshot_rows();
        let row0: String = rows[0].runs.iter().map(|r| r.text.as_str()).collect();
        let row1: String = rows[1].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(
            row0.contains("➜ git st") && row0.contains("\u{e0b2} \u{23f3}0s \u{e0b4}"),
            "right prompt must stay intact on row 0 after shrinking, got row0={row0:?}"
        );
        assert!(
            row1.starts_with("On branch main"),
            "right prompt must not wrap into row 1, got row1={row1:?}"
        );
        let trimmed_chars = row0.trim_end().chars().count();
        assert!(
            (76..=80).contains(&trimmed_chars),
            "right prompt should stay flush-right near col 80, got width {trimmed_chars} ({row0:?})"
        );

        // Widen back 80 -> 120 (simulating closing the Inspector panel).
        grid.resize(120, 12);
        let (rows, _) = grid.snapshot_rows();
        let row0_wide: String = rows[0].runs.iter().map(|r| r.text.as_str()).collect();
        let wide_chars = row0_wide.trim_end().chars().count();
        assert!(
            (115..=120).contains(&wide_chars),
            "right prompt should re-anchor near col 120 when widened, got width {wide_chars} ({row0_wide:?})"
        );

        // Shrink extremely narrow so `left + right` cannot fit: hide right prompt cleanly
        // instead of splitting Powerline glyphs onto the next line.
        grid.resize(14, 12);
        let (rows, _) = grid.snapshot_rows();
        let narrow0: String = rows[0].runs.iter().map(|r| r.text.as_str()).collect();
        let narrow1: String = rows[1].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(
            narrow0.contains("➜ git st"),
            "left prompt lost: {narrow0:?}"
        );
        assert!(
            !narrow0.contains('\u{e0b2}')
                && !narrow1.contains('\u{e0b2}')
                && !narrow1.contains('\u{e0b4}'),
            "orphaned Powerline glyph leaked after extreme shrink: row0={narrow0:?}, row1={narrow1:?}"
        );
    }

    fn row_text(grid: &TermGrid, row: usize) -> String {
        let (rows, _) = grid.snapshot_rows();
        rows[row].runs.iter().map(|r| r.text.as_str()).collect()
    }

    #[test]
    fn resize_never_moves_box_borders_like_a_right_prompt() {
        let mut grid = TermGrid::new(60, 8);
        let inner = 58;
        grid.feed(format!("╭{}╮\r\n", "─".repeat(inner)).as_bytes());
        grid.feed(format!("│ > ask{}│\r\n", " ".repeat(inner - 6)).as_bytes());
        grid.feed(format!("| ascii{}|\r\n", " ".repeat(inner - 6)).as_bytes());
        grid.feed(format!("╰{}╯\r\n", "─".repeat(inner)).as_bytes());
        for cols in [80, 60] {
            grid.resize(cols, 8);
            for row in 0..4 {
                let text = row_text(&grid, row);
                assert_eq!(
                    text.trim_end().chars().count(),
                    60,
                    "border moved at {cols} cols, row {row}: {text:?}"
                );
            }
        }
    }

    #[test]
    fn resize_keeps_right_prompt_after_box_drawn_left_prompt() {
        let mut grid = TermGrid::new(120, 12);
        grid.feed(
            "┌─ git st\x1b[110G\x1b[34m\u{e0b2}\x1b[44;37m 0s \x1b[0;34m\u{e0b4}\x1b[0m\r\n"
                .as_bytes(),
        );
        grid.feed(b"On branch main\r\n");
        grid.resize(80, 12);
        let row0 = row_text(&grid, 0);
        assert!(
            row0.starts_with("┌─ git st") && row0.contains("\u{e0b2} 0s \u{e0b4}"),
            "right prompt split from a box-drawn left prompt: {row0:?}"
        );
        assert!(row_text(&grid, 1).starts_with("On branch main"));
    }

    #[test]
    fn resize_realigns_right_prompt_with_block_element_gauge() {
        let mut grid = TermGrid::new(120, 12);
        grid.feed("~/repo ❯\x1b[112G\x1b[32m▇83%\x1b[0m\r\n".as_bytes());
        grid.feed(b"On branch main\r\n");
        grid.resize(80, 12);
        let row0 = row_text(&grid, 0);
        assert!(
            row0.starts_with("~/repo ❯") && row0.trim_end().ends_with("▇83%"),
            "Block Elements gauge RPROMPT treated as a box border: {row0:?}"
        );
        assert!(row_text(&grid, 1).starts_with("On branch main"));
    }

    #[test]
    fn resize_realigns_right_prompt_with_half_block_gauge() {
        // Drawn from col 112 of 120: its right pad is kept on resize.
        for gauge in [
            "▄50%",
            "▀12%",
            "▐7%",
            "50%▌",
            "▇83%",
            "▄ 50%",
            "▄▄50%",
            "50% ▌",
            "▁▃▅▇",
            "▁▃▄▅▇",
            "▇▅▄▃▁",
            "▄▆▄▂",
            "▊▌▎",
        ] {
            let mut grid = TermGrid::new(120, 12);
            grid.feed(format!("~/repo ❯\x1b[112G\x1b[32m{gauge}\x1b[0m\r\n").as_bytes());
            grid.feed(b"On branch main\r\n");
            let end = 111 + gauge.chars().count();
            grid.resize(80, 12);
            let row0 = row_text(&grid, 0);
            assert!(
                row0.starts_with("~/repo ❯")
                    && row0.trim_end().ends_with(gauge)
                    && row0.trim_end().chars().count() == end - 40,
                "{gauge:?} gauge RPROMPT not realigned on shrink: {row0:?}"
            );
            assert!(row_text(&grid, 1).starts_with("On branch main"));
            grid.resize(120, 12);
            let wide = row_text(&grid, 0);
            assert!(
                wide.trim_end().ends_with(gauge) && wide.trim_end().chars().count() == end,
                "{gauge:?} gauge RPROMPT not right-aligned after widening: {wide:?}"
            );

            let mut grid = TermGrid::new(120, 12);
            grid.feed(format!("~/repo ❯\x1b[112G\x1b[32m{gauge}\x1b[0m\r\n").as_bytes());
            grid.resize(140, 12);
            let wide = row_text(&grid, 0);
            assert!(
                wide.starts_with("~/repo ❯")
                    && wide.trim_end().ends_with(gauge)
                    && wide.trim_end().chars().count() == end + 20,
                "{gauge:?} gauge RPROMPT not right-aligned on direct widening: {wide:?}"
            );
        }
    }

    #[test]
    fn resize_keeps_half_block_frame_runs_in_place() {
        // Half-block frame edges: a bare run (top/bottom edge) and a side edge beside text
        // separated by a space, drawn at 60 cols.
        for seg in ["▀▀▀▀▀▀", "▄▄▄▄▄▄", "▌ ok ▐", "▐▀▀▀▌", "▌ok▐", "▌50%▐"]
        {
            let mut grid = TermGrid::new(60, 6);
            grid.feed(format!("left panel\x1b[53G{seg}").as_bytes());
            grid.resize(80, 6);
            grid.feed(b"\x1b[1;60H\x1b[1K");
            let row0 = row_text(&grid, 0);
            assert!(
                row0.trim().is_empty(),
                "stale {seg:?} half-block frame left after 60->80: {row0:?}"
            );
        }
    }

    #[test]
    fn resize_tells_mixed_height_bars_from_pure_half_block_runs_at_60_to_80() {
        // Drawn from col 53 of 60: a height bar mixing eighth-level blocks with a half-height
        // sample keeps its right pad like an RPROMPT, while a pure half-block run of the same
        // width is a frame edge and stays in place.
        for (seg, frame) in [
            ("▁▃▄▅▇", false),
            ("▄▆▄▂", false),
            ("▀▀▀▀▀▀", true),
            ("▄▄▄▄▄▄", true),
        ] {
            let mut grid = TermGrid::new(60, 6);
            grid.feed(format!("~/repo ❯\x1b[53G{seg}").as_bytes());
            let end = 52 + seg.chars().count();
            grid.resize(80, 6);
            let row0 = row_text(&grid, 0);
            let want = if frame { end } else { end + 20 };
            assert!(
                row0.starts_with("~/repo ❯")
                    && row0.trim_end().ends_with(seg)
                    && row0.trim_end().chars().count() == want,
                "{seg:?} (frame: {frame}) misplaced after 60->80: {row0:?}"
            );
        }
    }

    #[test]
    fn resize_keeps_pipe_border_before_styled_spaces_in_place() {
        // An ASCII `|` right border followed by background-filled padding, drawn at 60 cols.
        let mut grid = TermGrid::new(60, 6);
        grid.feed(b"left panel\x1b[50Gstatus |\x1b[44m  \x1b[0m");
        grid.resize(80, 6);
        grid.feed(b"\x1b[1;60H\x1b[1K");
        let row0 = row_text(&grid, 0);
        assert!(
            row0.trim().is_empty(),
            "stale `|` border left after the app erased its old area: {row0:?}"
        );
    }

    #[test]
    fn resize_keeps_half_block_borders_in_place() {
        // Half-block frame edges drawn at 60 cols must not be realigned like an RPROMPT.
        for border in ['▐', '▌', '▀', '▄'] {
            let mut grid = TermGrid::new(60, 6);
            grid.feed(format!("left panel\x1b[53Gstatus {border}").as_bytes());
            grid.resize(80, 6);
            grid.feed(b"\x1b[1;60H\x1b[1K");
            let row0 = row_text(&grid, 0);
            assert!(
                row0.trim().is_empty(),
                "stale {border:?} half-block border left after 60->80: {row0:?}"
            );
        }
    }

    #[test]
    fn resize_keeps_status_text_with_right_border_in_place() {
        // A TUI row whose right segment mixes status text and a border, drawn at 60 cols.
        let mut grid = TermGrid::new(60, 6);
        grid.feed("left panel\x1b[53G状态 ┃".as_bytes());
        grid.resize(80, 6);
        // The app repaints for the old geometry: erase columns 1..=60 of that row.
        grid.feed(b"\x1b[1;60H\x1b[1K");
        let row0 = row_text(&grid, 0);
        assert!(
            row0.trim().is_empty(),
            "stale status/border left after the app erased its old area: {row0:?}"
        );
    }

    #[test]
    fn resize_still_reflows_normal_long_lines() {
        let mut grid = TermGrid::new(40, 10);
        let long_line = "abcdefghijklmnopqrstuvwxyz0123456789";
        grid.feed(format!("{long_line}\r\n").as_bytes());
        grid.resize(20, 10);
        // alacritty_terminal pushes the upper wrapped half into scrollback when shrinking;
        // verify both wrapped halves exist intact across scrollback + viewport.
        assert!(
            !grid.search_text("abcdefghijklmnopqrst").is_empty(),
            "first wrapped half should be preserved in scrollback/viewport"
        );
        assert!(
            !grid.search_text("uvwxyz0123456789").is_empty(),
            "second wrapped half should be preserved in viewport"
        );
    }

    #[test]
    fn osc_title_updates_dynamically_and_resets() {
        let mut grid = TermGrid::new(80, 24);
        assert_eq!(grid.title(), None);
        grid.feed(b"\x1b]2;majian@desk:~/teammate\x07");
        assert_eq!(grid.title().as_deref(), Some("majian@desk:~/teammate"));
        grid.feed(b"\x1b]0;cargo test\x1b\\");
        assert_eq!(grid.title().as_deref(), Some("cargo test"));
        grid.feed(b"\x1b]2;\x07");
        assert_eq!(grid.title(), None);
    }

    #[test]
    fn osc7_tracks_live_cwd_with_percent_decoding() {
        let mut grid = TermGrid::new(80, 24);
        grid.feed(b"\x1b]7;file://majian-desk/home/majian/my%20repo/\x1b\\");
        assert_eq!(grid.cwd(), Some("/home/majian/my repo"));
        grid.feed(b"\x1b]7;file:///C:/Users/majian/code/teammate/\x07");
        assert_eq!(grid.cwd(), Some("C:/Users/majian/code/teammate"));
        grid.feed(b"\x1b]9;9;\"C:\\Users\\majian\\code\\other\\\"\x07");
        assert_eq!(grid.cwd(), Some("C:\\Users\\majian\\code\\other"));
    }

    #[test]
    fn windows_prompt_fallback_tracks_powershell_and_cmd_cwd() {
        let mut grid = TermGrid::new(120, 24);
        grid.feed(
            b"PS C:\\Users\\majian> cd code\\teammate\r\nPS C:\\Users\\majian\\code\\teammate> ",
        );
        assert_eq!(grid.cwd(), Some("C:\\Users\\majian\\code\\teammate"));

        let mut same_line = TermGrid::new(120, 24);
        same_line
            .feed(b"PS C:\\Users\\majian> cd code\\teammatePS C:\\Users\\majian\\code\\teammate> ");
        assert_eq!(same_line.cwd(), Some("C:\\Users\\majian\\code\\teammate"));

        let mut cmd_grid = TermGrid::new(80, 24);
        cmd_grid.feed(b"C:\\Users\\majian\\code\\app>");
        assert_eq!(cmd_grid.cwd(), Some("C:\\Users\\majian\\code\\app"));
    }

    #[test]
    fn snapshot_rows_preserves_blank_lines_and_column_offsets() {
        let mut grid = TermGrid::new(80, 10);
        grid.feed(b"line0\r\n\r\n\x1b[10Gline2col9");
        let (rows, cursor) = grid.snapshot_rows();
        let row0: String = rows[0].runs.iter().map(|r| r.text.as_str()).collect();
        let row1: String = rows[1].runs.iter().map(|r| r.text.as_str()).collect();
        let row2: String = rows[2].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(row0.starts_with("line0"));
        assert!(row1.trim().is_empty(), "row 1 must stay blank: {row1:?}");
        assert_eq!(
            row2.find("line2col9"),
            Some(9),
            "row 2 must keep column offset 9: {row2:?}"
        );
        assert_eq!(cursor.row, 2);
    }

    #[test]
    fn tracks_styles_and_cursor_shapes() {
        let mut grid = TermGrid::new(80, 10);
        // Dim, italic, curly underline, double underline, strikethrough, and beam cursor (DECSCUSR 6).
        grid.feed(b"\x1b[2;3;4:3;9mstyled\x1b[0m \x1b[4:2mdbl\x1b[0m\x1b[6 q");
        let (rows, cursor) = grid.snapshot_rows();
        let styled = rows[0].runs.iter().find(|r| r.text == "styled").unwrap();
        assert!(styled.dim);
        assert!(styled.italic);
        assert_eq!(styled.underline, UnderlineKind::Wavy);
        assert!(styled.strikethrough);
        let dbl = rows[0].runs.iter().find(|r| r.text == "dbl").unwrap();
        assert_eq!(dbl.underline, UnderlineKind::Double);
        assert_eq!(cursor.shape, TermCursorShape::Beam);
    }

    #[test]
    fn selection_word_line_and_extract_text() {
        let mut grid = TermGrid::new(40, 10);
        grid.feed(b"hello world_foo (bar)\r\nsecond line\r\n");
        let word = grid.word_bounds_at(GridPoint { line: 0, col: 8 });
        assert_eq!(grid.extract_text(word), "world_foo");

        let line = grid.line_bounds_at(GridPoint { line: 1, col: 2 });
        assert_eq!(grid.extract_text(line), "second line");

        let multi = SelectionRange::normalized(
            GridPoint { line: 0, col: 6 },
            GridPoint { line: 1, col: 5 },
        );
        assert_eq!(grid.extract_text(multi), "world_foo (bar)\nsecond");
    }

    #[test]
    fn detects_osc8_and_plain_http_hyperlinks() {
        let mut grid = TermGrid::new(80, 10);
        grid.feed(
            b"\x1b]8;;https://github.com/majian4work/teammate\x1b\\Teammate\x1b]8;;\x1b\\\r\n",
        );
        grid.feed(b"See https://example.com/docs?a=1. Done\r\n");

        let osc8 = grid.hyperlink_at(0, 3).expect("OSC 8 link");
        assert_eq!(osc8.url, "https://github.com/majian4work/teammate");
        assert_eq!((osc8.start_col, osc8.end_col), (0, 7));

        let plain = grid.hyperlink_at(1, 10).expect("plain https link");
        assert_eq!(plain.url, "https://example.com/docs?a=1");
        assert_eq!(grid.hyperlink_at(1, 0), None);
    }

    #[test]
    fn search_text_finds_matches_across_scrollback() {
        let mut grid = TermGrid::new(40, 4);
        for i in 0..8 {
            grid.feed(format!("item {i} needle\r\n").as_bytes());
        }
        let matches = grid.search_text("NEEDLE");
        assert_eq!(matches.len(), 8);
        assert!(matches[0].line < 0, "oldest match should be in scrollback");
        grid.scroll_to_line(matches[0].line);
        assert!(grid.display_offset() > 0);
    }

    #[test]
    fn encodes_sgr_and_legacy_mouse_events() {
        let sgr_press = encode_mouse_event(
            MouseButtonCode::Left,
            4,
            2,
            true,
            false,
            false,
            false,
            false,
            true,
        );
        assert_eq!(sgr_press, Some(b"\x1b[<0;5;3M".to_vec()));

        let sgr_release = encode_mouse_event(
            MouseButtonCode::Left,
            4,
            2,
            false,
            false,
            false,
            false,
            false,
            true,
        );
        assert_eq!(sgr_release, Some(b"\x1b[<0;5;3m".to_vec()));

        let sgr_wheel = encode_mouse_event(
            MouseButtonCode::WheelUp,
            1,
            1,
            true,
            false,
            false,
            false,
            false,
            true,
        );
        assert_eq!(sgr_wheel, Some(b"\x1b[<64;2;2M".to_vec()));

        let x10 = encode_mouse_event(
            MouseButtonCode::Left,
            0,
            0,
            true,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(x10, Some(vec![0x1b, b'[', b'M', 32, 33, 33]));
    }

    #[test]
    fn dec_mode_2026_buffers_synchronized_frame_until_end_marker() {
        let mut grid = TermGrid::new(40, 5);
        grid.feed(b"old");
        assert!(!grid.is_sync_updating());

        // Start a synchronized TUI redraw without closing it yet — grid must still show "old".
        grid.feed(b"\x1b[?2026h\x1b[2J\x1b[Hnew frame");
        assert!(grid.is_sync_updating());
        let (rows, _) = grid.snapshot_rows();
        assert_eq!(rows[0].runs[0].text.trim_end(), "old");

        // Closing marker atomically applies the entire buffered redraw.
        grid.feed(b" ready\x1b[?2026l");
        assert!(!grid.is_sync_updating());
        let (rows, _) = grid.snapshot_rows();
        assert_eq!(rows[0].runs[0].text.trim_end(), "new frame ready");
    }

    #[test]
    fn speculative_local_echo_renders_confirms_backspaces_and_disables_in_alt_screen() {
        let mut grid = TermGrid::new(40, 5);
        grid.feed(b"$ ");

        // Predict "ls" locally on primary screen -> dim + single underline + cursor advances.
        grid.predict_local_input(b"ls");
        let (rows, cursor) = grid.snapshot_rows();
        assert_eq!(cursor.col, 4);
        let pred_run = rows[0].runs.iter().find(|r| r.dim).expect("predicted run");
        assert_eq!(pred_run.text, "ls");
        assert_eq!(pred_run.underline, UnderlineKind::Single);

        // Backspace pops last predicted char.
        grid.predict_local_input(b"\x7f");
        let (rows, cursor) = grid.snapshot_rows();
        assert_eq!(cursor.col, 3);
        let pred_run = rows[0].runs.iter().find(|r| r.dim).expect("predicted run");
        assert_eq!(pred_run.text, "l");

        // Matching remote PTY echo confirms prediction -> turns into normal non-dim text.
        grid.feed(b"l");
        let (rows, cursor) = grid.snapshot_rows();
        assert_eq!(cursor.col, 3);
        assert!(!rows[0].runs.iter().any(|r| r.dim));

        // Mismatched remote output (e.g. password prompt) drops predictions immediately.
        grid.predict_local_input(b"secret");
        grid.feed(b"\r\n");
        let (rows, _) = grid.snapshot_rows();
        assert!(!rows.iter().flat_map(|r| r.runs.iter()).any(|r| r.dim));

        // Alternate screen (full-screen TUI like vim/copilot) never predicts.
        grid.feed(b"\x1b[?1049h");
        assert!(grid.is_alt_screen());
        grid.predict_local_input(b"abc");
        let (rows, _) = grid.snapshot_rows();
        assert!(!rows.iter().flat_map(|r| r.runs.iter()).any(|r| r.dim));
    }

    #[test]
    fn alternate_scroll_sends_cursor_keys_only_on_alt_screen() {
        let mut g = TermGrid::new(80, 24);
        assert!(g.alternate_scroll(), "DECSET 1007 is on by default");
        assert_eq!(
            g.alternate_scroll_bytes(3),
            None,
            "primary screen scrolls locally"
        );

        g.feed(b"\x1b[?1049h");
        assert_eq!(g.alternate_scroll_bytes(0), None);
        assert_eq!(
            g.alternate_scroll_bytes(2).as_deref(),
            Some(&b"\x1b[A\x1b[A"[..])
        );
        assert_eq!(
            g.alternate_scroll_bytes(-1).as_deref(),
            Some(&b"\x1b[B"[..])
        );

        g.feed(b"\x1b[?1h");
        assert_eq!(g.alternate_scroll_bytes(1).as_deref(), Some(&b"\x1bOA"[..]));
        assert_eq!(
            g.alternate_scroll_bytes(-2).as_deref(),
            Some(&b"\x1bOB\x1bOB"[..])
        );

        g.feed(b"\x1b[?1007l");
        assert!(!g.alternate_scroll());
        assert_eq!(g.alternate_scroll_bytes(1), None);
        g.feed(b"\x1b[?1007h");
        assert!(g.alternate_scroll_bytes(1).is_some());

        g.feed(b"\x1b[?1049l");
        assert_eq!(g.alternate_scroll_bytes(1), None);
    }

    #[test]
    fn alternate_scroll_never_sends_cursor_keys_under_unencodable_legacy_mouse_tracking() {
        let mut g = TermGrid::new(240, 24);
        g.feed(b"\x1b[?1049h\x1b[?1000h");
        assert!(g.mouse_mode().is_active() && !g.mouse_mode().sgr);
        assert_eq!(
            encode_mouse_event(
                MouseButtonCode::WheelUp,
                230,
                5,
                true,
                false,
                false,
                false,
                false,
                false
            ),
            None,
            "legacy X10 cannot encode columns past 223"
        );
        assert_eq!(g.alternate_scroll_bytes(3), None);
        assert_eq!(g.alternate_scroll_bytes(-3), None);

        g.feed(b"\x1b[?1000l");
        assert!(g.alternate_scroll_bytes(3).is_some());
    }
}
