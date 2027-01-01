//! Runner-side VT100/ANSI screen state machine (`alacritty_terminal`).
//!
//! Keeps an exact live terminal screen inside `tmate-runner` (just like `tmux`), so when
//! `tmate-desktop` restarts or attaches to a running full-screen TUI (Copilot, OpenCode, Claude,
//! vim), `ReadOutput { since_offset: 0 }` returns a compact, self-contained ANSI screen snapshot
//! instead of replaying a potentially truncated raw byte stream.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    self, Attr, CharsetIndex, ClearMode, Color, CursorShape, CursorStyle, Handler, Hyperlink,
    KeyboardModes, KeyboardModesApplyBehavior, LineClearMode, Mode, NamedColor, NamedPrivateMode,
    PrivateMode, Processor, Rgb, StandardCharset, TabulationClearMode,
};

/// Maximum primary-screen scrollback lines included in a reconnect snapshot.
pub const MAX_SNAPSHOT_HISTORY_LINES: usize = 500;

#[derive(Clone, Default)]
struct RunnerEventSink {
    title: Arc<Mutex<Option<String>>>,
    pty_writes: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl EventListener for RunnerEventSink {
    fn send_event(&self, event: Event) {
        match event {
            Event::Title(t) => {
                let trimmed = t.trim().to_string();
                if let Ok(mut guard) = self.title.lock() {
                    *guard = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed)
                    };
                }
            }
            Event::ResetTitle => {
                if let Ok(mut guard) = self.title.lock() {
                    *guard = None;
                }
            }
            Event::PtyWrite(reply) => {
                if let Ok(mut guard) = self.pty_writes.lock() {
                    guard.push(reply.into_bytes());
                }
            }
            _ => {}
        }
    }
}

struct RunnerGridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for RunnerGridSize {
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellStyle {
    fg: Color,
    bg: Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
    strikeout: bool,
}

impl Default for CellStyle {
    fn default() -> Self {
        Self {
            fg: Color::Named(NamedColor::Foreground),
            bg: Color::Named(NamedColor::Background),
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            inverse: false,
            strikeout: false,
        }
    }
}

/// Seed `history_generation` from wall-clock microseconds shifted left by 10 bits (with a
/// monotonic atomic floor) so a replacement runner spawned by `restore_orphaned_pane` after a
/// crash starts strictly above the previous runner's generation instead of restarting at 1.
fn initial_history_generation() -> u64 {
    static NEXT_SEED: AtomicU64 = AtomicU64::new(0);
    const STEP: u64 = 1 << 10;
    let now_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(1);
    let candidate = now_us.saturating_mul(STEP).max(1);
    let mut prev = NEXT_SEED.load(Ordering::Relaxed);
    loop {
        let next = candidate.max(prev.saturating_add(STEP));
        match NEXT_SEED.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(cur) => prev = cur,
        }
    }
}

pub struct RunnerVtScreen {
    term: Term<RunnerEventSink>,
    parser: Processor,
    sink: RunnerEventSink,
    scrollback_limit: u32,
    /// Monotonic count of primary-screen scrollback lines evicted at the scrollback limit
    /// within the current `history_generation`. Every retained scrollback line at 0-based
    /// oldest-first index `idx` has absolute sequence number `seq = evicted_lines + idx`.
    evicted_lines: u64,
    /// Top row (0-based) of the active DECSTBM scroll region; tracked so eviction accounting
    /// only counts rotations that push lines into scrollback (`region.start == 0`).
    scroll_region_top: usize,
    history_generation: u64,
}

impl RunnerVtScreen {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::new_with_scrollback(cols, rows, tmate_protocol::DEFAULT_SCROLLBACK_LINES)
    }

    pub fn new_with_scrollback(cols: u16, rows: u16, scrollback_lines: u32) -> Self {
        let sink = RunnerEventSink::default();
        let clamped = tmate_protocol::clamp_scrollback_lines(scrollback_lines);
        let cfg = Config {
            scrolling_history: clamped as usize,
            ..Config::default()
        };
        let size = RunnerGridSize {
            cols: cols.max(10) as usize,
            rows: rows.max(4) as usize,
        };
        let term = Term::new(cfg, &size, sink.clone());
        Self {
            term,
            parser: Processor::new(),
            sink,
            scrollback_limit: clamped,
            evicted_lines: 0,
            scroll_region_top: 0,
            history_generation: initial_history_generation(),
        }
    }

    pub fn is_alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn total_history_lines(&self) -> u64 {
        if self.is_alt_screen() {
            0
        } else {
            self.term.grid().history_size() as u64
        }
    }

    /// Absolute `seq` of the oldest retained primary-screen scrollback line (`evicted_lines`).
    pub fn history_oldest_seq(&self) -> u64 {
        if self.is_alt_screen() {
            0
        } else {
            self.evicted_lines
        }
    }

    pub fn history_generation(&self) -> u64 {
        self.history_generation
    }

    pub fn scrollback_limit(&self) -> u32 {
        self.scrollback_limit
    }

    pub fn set_scrollback_lines(&mut self, lines: u32) {
        let clamped = tmate_protocol::clamp_scrollback_lines(lines);
        if clamped == self.scrollback_limit {
            return;
        }
        let was_alt = self.is_alt_screen();
        let prev_h = if was_alt {
            0
        } else {
            self.term.grid().history_size()
        };
        self.scrollback_limit = clamped;
        self.term.set_options(Config {
            scrolling_history: clamped as usize,
            ..Config::default()
        });
        if !was_alt && self.term.grid().history_size() < prev_h {
            self.history_generation = self.history_generation.saturating_add(1);
            self.evicted_lines = 0;
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut tracker = TrackingHandler {
            term: &mut self.term,
            scrollback_limit: self.scrollback_limit,
            evicted_lines: &mut self.evicted_lines,
            scroll_region_top: &mut self.scroll_region_top,
            history_generation: &mut self.history_generation,
        };
        self.parser.advance(&mut tracker, bytes);
    }

    pub fn take_pty_writes(&mut self) -> Vec<Vec<u8>> {
        self.sink
            .pty_writes
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let was_alt = self.is_alt_screen();
        let prev_cols = self.term.grid().columns();
        let prev_h = if was_alt {
            0
        } else {
            self.term.grid().history_size()
        };
        let new_cols = cols.max(10) as usize;
        let new_rows = rows.max(4) as usize;
        let size = RunnerGridSize {
            cols: new_cols,
            rows: new_rows,
        };
        self.term.resize(size);
        self.scroll_region_top = 0;
        if !was_alt
            && !self.is_alt_screen()
            && (new_cols != prev_cols || self.term.grid().history_size() != prev_h)
        {
            self.history_generation = self.history_generation.saturating_add(1);
            self.evicted_lines = 0;
        }
    }

    /// Read a page of primary-screen scrollback history ending before absolute `before_seq`
    /// (exclusive), returned in oldest-to-newest order (`seq` ascending).
    ///
    /// Enforces server-side caps (`limit <= MAX_HISTORY_PAGE_LIMIT`, serialized payload <= ~1 MB).
    /// When `generation` mismatches the current `history_generation`, ignores `before_seq` and
    /// returns the newest page with the updated `history_generation`.
    pub fn read_history_page(
        &self,
        before_seq: Option<u64>,
        limit: u32,
        generation: Option<u64>,
    ) -> (
        Vec<tmate_protocol::TerminalHistoryLine>,
        u64,
        u64,
        u64,
        bool,
    ) {
        let cur_gen = self.history_generation;
        if self.is_alt_screen() {
            return (Vec::new(), 0, 0, cur_gen, false);
        }
        let grid = self.term.grid();
        let total = grid.history_size() as u64;
        let oldest_seq = self.evicted_lines;
        if total == 0 {
            return (Vec::new(), 0, oldest_seq, cur_gen, false);
        }
        let newest_exclusive = oldest_seq.saturating_add(total);
        let cols = grid.columns();
        let gen_mismatch = generation.is_some_and(|g| g != cur_gen);
        let end_seq = if gen_mismatch {
            newest_exclusive
        } else {
            before_seq.unwrap_or(newest_exclusive).min(newest_exclusive)
        };
        if end_seq <= oldest_seq {
            return (Vec::new(), total, oldest_seq, cur_gen, false);
        }

        let eff_limit = limit.clamp(1, tmate_protocol::MAX_HISTORY_PAGE_LIMIT) as u64;
        let target_start = end_seq.saturating_sub(eff_limit).max(oldest_seq);

        let mut rev_lines = Vec::with_capacity((end_seq - target_start) as usize);
        let mut approx_bytes: usize = 0;
        let mut actual_start = end_seq;

        for seq in (target_start..end_seq).rev() {
            let idx = seq - oldest_seq;
            let line = Line(-((total - idx) as i32));
            let mut ansi = String::new();
            let mut cur_style = CellStyle::default();
            write_row(&mut ansi, &mut cur_style, grid, line, cols, false);
            if cur_style != CellStyle::default() {
                ansi.push_str("\x1b[0m");
            }
            let wrapped = cols > 0 && grid[line][Column(cols - 1)].flags.contains(Flags::WRAPLINE);
            let line_cost = ansi.len() + 48;
            if !rev_lines.is_empty()
                && approx_bytes.saturating_add(line_cost) > tmate_protocol::MAX_HISTORY_PAGE_BYTES
            {
                break;
            }
            approx_bytes = approx_bytes.saturating_add(line_cost);
            rev_lines.push(tmate_protocol::TerminalHistoryLine { seq, ansi, wrapped });
            actual_start = seq;
        }

        rev_lines.reverse();
        let has_more = actual_start > oldest_seq;
        (rev_lines, total, oldest_seq, cur_gen, has_more)
    }

    /// Search primary-screen scrollback history (excludes alternate screen).
    pub fn search_history(
        &self,
        query: &str,
        case_sensitive: bool,
        max_matches: Option<u32>,
    ) -> (
        Vec<tmate_protocol::TerminalHistoryMatch>,
        u64,
        u64,
        u64,
        bool,
    ) {
        let cur_gen = self.history_generation;
        if self.is_alt_screen() || query.is_empty() {
            return (
                Vec::new(),
                self.total_history_lines(),
                self.history_oldest_seq(),
                cur_gen,
                false,
            );
        }
        let query = truncate_utf8_bytes(query, tmate_protocol::MAX_HISTORY_SEARCH_QUERY_LEN);
        if query.is_empty() {
            return (
                Vec::new(),
                self.total_history_lines(),
                self.history_oldest_seq(),
                cur_gen,
                false,
            );
        }
        let cap = max_matches
            .unwrap_or(tmate_protocol::DEFAULT_HISTORY_SEARCH_MAX_MATCHES)
            .clamp(1, tmate_protocol::MAX_HISTORY_SEARCH_MAX_MATCHES) as usize;

        let needle = if case_sensitive {
            query.to_string()
        } else {
            query.to_lowercase()
        };
        if needle.is_empty() {
            return (
                Vec::new(),
                self.total_history_lines(),
                self.history_oldest_seq(),
                cur_gen,
                false,
            );
        }

        let grid = self.term.grid();
        let total = grid.history_size() as u64;
        let oldest_seq = self.evicted_lines;
        let cols = grid.columns();
        let mut matches = Vec::new();
        let mut truncated = false;

        'outer: for idx in 0..total {
            let seq = oldest_seq.saturating_add(idx);
            let line = Line(-((total - idx) as i32));
            let row = &grid[line];
            let mut text = String::with_capacity(cols);
            let mut byte_to_col: Vec<u16> = Vec::with_capacity(cols);
            for col_idx in 0..cols {
                let cell = &row[Column(col_idx)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let start_len = text.len();
                text.push(cell.c);
                if let Some(zw) = cell.zerowidth() {
                    for &ch in zw {
                        text.push(ch);
                    }
                }
                for _ in start_len..text.len() {
                    byte_to_col.push(col_idx as u16);
                }
            }
            let trimmed_len = text.trim_end_matches(' ').len();
            if trimmed_len == 0 {
                continue;
            }
            let slice = &text[..trimmed_len];
            let hay = if case_sensitive {
                std::borrow::Cow::Borrowed(slice)
            } else {
                std::borrow::Cow::Owned(slice.to_lowercase())
            };

            let mut search_from = 0usize;
            while search_from < hay.len() {
                let Some(rel) = hay[search_from..].find(&needle) else {
                    break;
                };
                let start_b = search_from + rel;
                let end_b = start_b + needle.len();
                // Map byte offsets safely back to columns (for ASCII & case-folded Unicode).
                let col_start = byte_to_col
                    .get(start_b)
                    .copied()
                    .unwrap_or_else(|| byte_to_col.last().copied().unwrap_or(0));
                let col_end = if end_b > 0 {
                    byte_to_col
                        .get(end_b - 1)
                        .copied()
                        .unwrap_or(col_start)
                        .saturating_add(1)
                } else {
                    col_start.saturating_add(1)
                };
                if matches.len() >= cap {
                    truncated = true;
                    break 'outer;
                }
                matches.push(tmate_protocol::TerminalHistoryMatch {
                    seq,
                    col_start,
                    col_end,
                });
                let step = hay[start_b..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(1);
                search_from = start_b + step;
            }
        }

        (matches, total, oldest_seq, cur_gen, truncated)
    }

    /// Serialize the exact current terminal state (primary or alternate screen, scrollback,
    /// colors, attributes, terminal modes, title, and cursor position) into a self-contained
    /// ANSI byte stream that any VT100 client (`TermGrid::feed`) can paint in one shot.
    pub fn serialize_ansi_snapshot(&self) -> Vec<u8> {
        let grid = self.term.grid();
        let mode = *self.term.mode();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        let alt_screen = mode.contains(TermMode::ALT_SCREEN);

        let mut out = String::with_capacity(rows * cols + 2048);

        // Soft reset + clear + default SGR so the receiving VT grid starts from a clean slate.
        out.push_str("\x1b[!p\x1b[0m\x1b[?25l");

        if alt_screen {
            out.push_str("\x1b[?1049h\x1b[2J\x1b[H");
            let mut cur_style = CellStyle::default();
            for row_idx in 0..rows {
                let _ = write!(out, "\x1b[{};1H", row_idx + 1);
                let _ = write_row(
                    &mut out,
                    &mut cur_style,
                    grid,
                    Line(row_idx as i32),
                    cols,
                    false,
                );
            }
        } else {
            // `ED 0` from home, not `ED 2`: alacritty's `ED 2` pushes a blank line into the
            // receiver's scrollback, which would show up as a stray empty history line.
            out.push_str("\x1b[H\x1b[J");
            let history = grid.history_size().min(MAX_SNAPSHOT_HISTORY_LINES);
            let mut cur_style = CellStyle::default();

            // Stream history + screen as one flow. Soft-wrapped rows continue without a line
            // break so the receiver re-wraps them at its own width and keeps `WRAPLINE` for
            // reflow; a hard `CRLF` here would strand the overflow as short lines (CJK rows
            // replayed into a narrower grid) that can never be rejoined.
            let first = -(history as i32);
            let last = rows as i32 - 1;
            // Blanks needed to fire the receiver's wrap if the next row writes nothing.
            let mut pending_wrap_blanks = 0;
            for line_i in first..=last {
                let wrapped = row_is_soft_wrapped(grid, Line(line_i), cols);
                let wrote = if pending_wrap_blanks == 2
                    && !grid[Line(line_i)][Column(0)]
                        .flags
                        .contains(Flags::WIDE_CHAR)
                {
                    // The previous row skipped its leading wide-char spacer, so the receiver
                    // sits on the last column without a pending wrap and a narrow first cell
                    // would land there. A wide placeholder recreates the spacer + wrap exactly
                    // (or simply fits on a wider receiver); the cursor then returns to its first
                    // cell and `EL` drops it without clearing the spacer, as overwriting it would.
                    let mut row_out = String::new();
                    let mut row_style = CellStyle::default();
                    let wrote = write_row(
                        &mut row_out,
                        &mut row_style,
                        grid,
                        Line(line_i),
                        cols,
                        wrapped,
                    );
                    if wrote {
                        if cur_style != CellStyle::default() {
                            out.push_str("\x1b[0m");
                        }
                        push_wide_placeholder(&mut out);
                        out.push_str(&row_out);
                        cur_style = row_style;
                    }
                    wrote
                } else {
                    write_row(&mut out, &mut cur_style, grid, Line(line_i), cols, wrapped)
                };
                if pending_wrap_blanks > 0 && !wrote {
                    // A blank continuation writes nothing, so the receiver's pending wrap from
                    // the previous row would never fire and every later row would land one line
                    // up. Default blanks fire it, keeping row alignment and `WRAPLINE`.
                    if cur_style != CellStyle::default() {
                        out.push_str("\x1b[0m");
                        cur_style = CellStyle::default();
                    }
                    for _ in 0..pending_wrap_blanks {
                        out.push(' ');
                    }
                }
                pending_wrap_blanks = match wrapped {
                    false => 0,
                    // A skipped leading wide-char spacer leaves the receiver one column short
                    // of the edge: fill it, then fire the wrap.
                    true if grid[Line(line_i)][Column(cols - 1)]
                        .flags
                        .contains(Flags::LEADING_WIDE_CHAR_SPACER) =>
                    {
                        2
                    }
                    true => 1,
                };
                if wrapped || line_i == last {
                    continue;
                }
                if cur_style != CellStyle::default() {
                    out.push_str("\x1b[0m");
                    cur_style = CellStyle::default();
                }
                out.push_str("\r\n");
            }
        }

        // Reset SGR before restoring terminal modes and cursor.
        out.push_str("\x1b[0m");

        // Restore interactive modes expected by TUIs & shells.
        if mode.contains(TermMode::APP_CURSOR) {
            out.push_str("\x1b[?1h");
        }
        if mode.contains(TermMode::BRACKETED_PASTE) {
            out.push_str("\x1b[?2004h");
        }
        if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            out.push_str("\x1b[?1000h");
        }
        if mode.contains(TermMode::MOUSE_DRAG) {
            out.push_str("\x1b[?1002h");
        }
        if mode.contains(TermMode::MOUSE_MOTION) {
            out.push_str("\x1b[?1003h");
        }
        if mode.contains(TermMode::SGR_MOUSE) {
            out.push_str("\x1b[?1006h");
        }
        if mode.contains(TermMode::SHOW_CURSOR) {
            out.push_str("\x1b[?25h");
        } else {
            out.push_str("\x1b[?25l");
        }

        // Restore dynamic OSC title if set.
        if let Ok(guard) = self.sink.title.lock()
            && let Some(ref title) = *guard
        {
            let _ = write!(out, "\x1b]2;{title}\x07");
        }

        // Position cursor at its exact live coordinates (1-based for ANSI CUP).
        let cursor = grid.cursor.point;
        let cur_row = (cursor.line.0.max(0) as usize).min(rows.saturating_sub(1)) + 1;
        let cur_col = cursor.column.0.min(cols.saturating_sub(1)) + 1;
        let _ = write!(out, "\x1b[{cur_row};{cur_col}H");

        out.into_bytes()
    }
}

/// Tab-stop restore covers receivers up to this many columns.
const TAB_RESTORE_MAX_COLS: usize = 1024;

/// Write a wide placeholder at the cursor and erase it again, leaving the cursor on its first
/// cell whatever the receiver's width. It may wrap (spacer + next row), fit with room to spare,
/// or end exactly on the right edge with a pending wrap, where a plain `BS BS` would land one
/// column early and `EL` would erase the previous character. So the start column is marked as
/// the only tab stop besides column 0: `BS CUF` leaves the cursor just right of the placeholder
/// in every case without a pending wrap, and `CBT` returns to the placeholder's first cell (or to
/// column 0 after a wrap). The receiver's default tab stops (every 8 columns) are then restored.
fn push_wide_placeholder(out: &mut String) {
    // TBC all; DECSC, CR, HTS at column 0, DECRC (keeps a pending wrap); HTS at the start.
    out.push_str("\x1b[3g\x1b7\r\x1bH\x1b8\x1bH");
    out.push_str("\u{4e2d}\x08\x1b[C\x1b[Z\x1b[K");
    // DECSC; TBC all; stops at 0, 8, 16, ... (CUF clamps at the right edge, whose stray stop is
    // cleared again); DECRC.
    out.push_str("\x1b7\x1b[3g\r");
    for _ in 0..TAB_RESTORE_MAX_COLS / 8 {
        out.push_str("\x1bH\x1b[8C");
    }
    out.push_str("\x1b[0g\x1b8");
}

fn row_is_soft_wrapped(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    line: Line,
    cols: usize,
) -> bool {
    cols > 0 && grid[line][Column(cols - 1)].flags.contains(Flags::WRAPLINE)
}

/// `wrapped`: the row soft-wraps into the next one, so every cell up to the edge is written
/// (trailing blanks included) and the receiver's own auto-wrap continues the line.
///
/// Returns whether any cell was written.
fn write_row(
    out: &mut String,
    cur_style: &mut CellStyle,
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    line: Line,
    cols: usize,
    wrapped: bool,
) -> bool {
    let row = &grid[line];
    // Find the last cell that carries visible content or non-default background/attributes
    // so we avoid emitting thousands of trailing default-colored spaces.
    let mut last_non_empty = 0usize;
    for col_idx in 0..cols {
        let cell = &row[Column(col_idx)];
        let is_default_blank = cell.c == ' '
            && cell.zerowidth().is_none_or(|zw| zw.is_empty())
            && cell.bg == Color::Named(NamedColor::Background)
            && !cell.flags.intersects(
                Flags::INVERSE
                    | Flags::UNDERLINE
                    | Flags::DOUBLE_UNDERLINE
                    | Flags::UNDERCURL
                    | Flags::STRIKEOUT
                    | Flags::WIDE_CHAR_SPACER
                    | Flags::LEADING_WIDE_CHAR_SPACER,
            );
        if !is_default_blank {
            last_non_empty = col_idx + 1;
        }
    }
    if wrapped {
        last_non_empty = cols;
    }

    for col_idx in 0..last_non_empty {
        let cell = &row[Column(col_idx)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let style = CellStyle {
            fg: cell.fg,
            bg: cell.bg,
            bold: cell.flags.contains(Flags::BOLD),
            dim: cell.flags.contains(Flags::DIM),
            italic: cell.flags.contains(Flags::ITALIC),
            underline: cell
                .flags
                .intersects(Flags::UNDERLINE | Flags::DOUBLE_UNDERLINE | Flags::UNDERCURL),
            inverse: cell.flags.contains(Flags::INVERSE),
            strikeout: cell.flags.contains(Flags::STRIKEOUT),
        };
        if style != *cur_style {
            write_sgr(out, style);
            *cur_style = style;
        }
        out.push(cell.c);
        if let Some(zw) = cell.zerowidth() {
            for &ch in zw {
                out.push(ch);
            }
        }
    }
    last_non_empty > 0
}

fn write_sgr(out: &mut String, s: CellStyle) {
    out.push_str("\x1b[0");
    if s.bold {
        out.push_str(";1");
    }
    if s.dim {
        out.push_str(";2");
    }
    if s.italic {
        out.push_str(";3");
    }
    if s.underline {
        out.push_str(";4");
    }
    if s.inverse {
        out.push_str(";7");
    }
    if s.strikeout {
        out.push_str(";9");
    }
    write_color_sgr(out, s.fg, false);
    write_color_sgr(out, s.bg, true);
    out.push('m');
}

fn write_color_sgr(out: &mut String, color: Color, is_bg: bool) {
    match color {
        Color::Named(named) => {
            if let Some(code) = named_color_sgr_code(named, is_bg) {
                let _ = write!(out, ";{code}");
            }
        }
        Color::Indexed(idx) => {
            let prefix = if is_bg { 48 } else { 38 };
            let _ = write!(out, ";{prefix};5;{idx}");
        }
        Color::Spec(rgb) => {
            let prefix = if is_bg { 48 } else { 38 };
            let _ = write!(out, ";{prefix};2;{};{};{}", rgb.r, rgb.g, rgb.b);
        }
    }
}

fn named_color_sgr_code(named: NamedColor, is_bg: bool) -> Option<u8> {
    let base = match named {
        NamedColor::Black => 30,
        NamedColor::Red => 31,
        NamedColor::Green => 32,
        NamedColor::Yellow => 33,
        NamedColor::Blue => 34,
        NamedColor::Magenta => 35,
        NamedColor::Cyan => 36,
        NamedColor::White => 37,
        NamedColor::BrightBlack => 90,
        NamedColor::BrightRed => 91,
        NamedColor::BrightGreen => 92,
        NamedColor::BrightYellow => 93,
        NamedColor::BrightBlue => 94,
        NamedColor::BrightMagenta => 95,
        NamedColor::BrightCyan => 96,
        NamedColor::BrightWhite => 97,
        _ => return None,
    };
    Some(if is_bg { base + 10 } else { base })
}

/// Thin `vte::ansi::Handler` wrapper around `alacritty_terminal::Term` that counts exact
/// primary-screen scrollback ring evictions without content hashing, so `seq = evicted_lines + idx`
/// stays strictly monotonic even for blank or identical repeated lines.
struct TrackingHandler<'a> {
    term: &'a mut Term<RunnerEventSink>,
    scrollback_limit: u32,
    evicted_lines: &'a mut u64,
    scroll_region_top: &'a mut usize,
    history_generation: &'a mut u64,
}

impl TrackingHandler<'_> {
    #[inline]
    fn run_with_eviction_tracking(
        &mut self,
        may_push_history: bool,
        max_push: usize,
        f: impl FnOnce(&mut Term<RunnerEventSink>),
    ) {
        if !may_push_history || self.term.mode().contains(TermMode::ALT_SCREEN) {
            f(self.term);
            return;
        }
        let prev_h = self.term.grid().history_size();
        let limit = self.scrollback_limit as usize;
        if prev_h == 0 || limit == 0 || prev_h.saturating_add(max_push) <= limit {
            f(self.term);
            return;
        }
        // `alacritty_terminal::grid::Grid::scroll_up` increments `display_offset` by the exact
        // `positions` rotated whenever `display_offset != 0` (capped at `max_scroll_limit`).
        self.term.scroll_display(Scroll::Delta(1));
        let armed_offset = self.term.grid().display_offset();
        f(self.term);
        let after_offset = self.term.grid().display_offset();
        if after_offset != 0 {
            self.term.scroll_display(Scroll::Bottom);
        }
        let next_h = self.term.grid().history_size();
        let pushed = after_offset.saturating_sub(armed_offset);
        let grew = next_h.saturating_sub(prev_h);
        let evicted = pushed.saturating_sub(grew);
        if evicted > 0 {
            *self.evicted_lines = self.evicted_lines.saturating_add(evicted as u64);
        }
    }
}

impl Handler for TrackingHandler<'_> {
    fn set_title(&mut self, title: Option<String>) {
        self.term.set_title(title);
    }
    fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
        self.term.set_cursor_style(style);
    }
    fn set_cursor_shape(&mut self, shape: CursorShape) {
        self.term.set_cursor_shape(shape);
    }
    fn input(&mut self, c: char) {
        let may_push = *self.scroll_region_top == 0;
        self.run_with_eviction_tracking(may_push, 1, |t| t.input(c));
    }
    fn goto(&mut self, line: i32, col: usize) {
        self.term.goto(line, col);
    }
    fn goto_line(&mut self, line: i32) {
        self.term.goto_line(line);
    }
    fn goto_col(&mut self, col: usize) {
        self.term.goto_col(col);
    }
    fn insert_blank(&mut self, count: usize) {
        self.term.insert_blank(count);
    }
    fn move_up(&mut self, lines: usize) {
        self.term.move_up(lines);
    }
    fn move_down(&mut self, lines: usize) {
        self.term.move_down(lines);
    }
    fn identify_terminal(&mut self, intermediate: Option<char>) {
        self.term.identify_terminal(intermediate);
    }
    fn device_status(&mut self, arg: usize) {
        self.term.device_status(arg);
    }
    fn move_forward(&mut self, col: usize) {
        self.term.move_forward(col);
    }
    fn move_backward(&mut self, col: usize) {
        self.term.move_backward(col);
    }
    fn move_down_and_cr(&mut self, row: usize) {
        self.term.move_down_and_cr(row);
    }
    fn move_up_and_cr(&mut self, row: usize) {
        self.term.move_up_and_cr(row);
    }
    fn put_tab(&mut self, count: u16) {
        self.term.put_tab(count);
    }
    fn backspace(&mut self) {
        self.term.backspace();
    }
    fn carriage_return(&mut self) {
        self.term.carriage_return();
    }
    fn linefeed(&mut self) {
        let may_push = *self.scroll_region_top == 0;
        self.run_with_eviction_tracking(may_push, 1, |t| t.linefeed());
    }
    fn bell(&mut self) {
        self.term.bell();
    }
    fn substitute(&mut self) {
        self.term.substitute();
    }
    fn newline(&mut self) {
        let may_push = *self.scroll_region_top == 0;
        self.run_with_eviction_tracking(may_push, 1, |t| t.newline());
    }
    fn set_horizontal_tabstop(&mut self) {
        self.term.set_horizontal_tabstop();
    }
    fn scroll_up(&mut self, lines: usize) {
        let may_push = *self.scroll_region_top == 0;
        let max_push = lines.min(self.term.screen_lines());
        self.run_with_eviction_tracking(may_push, max_push, |t| t.scroll_up(lines));
    }
    fn scroll_down(&mut self, lines: usize) {
        self.term.scroll_down(lines);
    }
    fn insert_blank_lines(&mut self, lines: usize) {
        self.term.insert_blank_lines(lines);
    }
    fn delete_lines(&mut self, lines: usize) {
        let may_push =
            self.term.grid().cursor.point.line == Line(0) && *self.scroll_region_top == 0;
        let max_push = lines.min(self.term.screen_lines());
        self.run_with_eviction_tracking(may_push, max_push, |t| t.delete_lines(lines));
    }
    fn erase_chars(&mut self, count: usize) {
        self.term.erase_chars(count);
    }
    fn delete_chars(&mut self, count: usize) {
        self.term.delete_chars(count);
    }
    fn move_backward_tabs(&mut self, count: u16) {
        self.term.move_backward_tabs(count);
    }
    fn move_forward_tabs(&mut self, count: u16) {
        self.term.move_forward_tabs(count);
    }
    fn save_cursor_position(&mut self) {
        self.term.save_cursor_position();
    }
    fn restore_cursor_position(&mut self) {
        self.term.restore_cursor_position();
    }
    fn clear_line(&mut self, mode: LineClearMode) {
        self.term.clear_line(mode);
    }
    fn clear_screen(&mut self, mode: ClearMode) {
        match mode {
            ClearMode::All => {
                let max_push = self.term.screen_lines();
                self.run_with_eviction_tracking(true, max_push, |t| t.clear_screen(mode));
            }
            ClearMode::Saved => {
                let was_alt = self.term.mode().contains(TermMode::ALT_SCREEN);
                let prev_h = self.term.grid().history_size();
                self.term.clear_screen(mode);
                if !was_alt && (prev_h > 0 || *self.evicted_lines > 0) {
                    *self.history_generation = self.history_generation.saturating_add(1);
                    *self.evicted_lines = 0;
                }
            }
            _ => {
                self.term.clear_screen(mode);
            }
        }
    }
    fn clear_tabs(&mut self, mode: TabulationClearMode) {
        self.term.clear_tabs(mode);
    }
    fn set_tabs(&mut self, interval: u16) {
        self.term.set_tabs(interval);
    }
    fn reset_state(&mut self) {
        let was_alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let prev_h = self.term.grid().history_size();
        self.term.reset_state();
        *self.scroll_region_top = 0;
        if !was_alt && (prev_h > 0 || *self.evicted_lines > 0) {
            *self.history_generation = self.history_generation.saturating_add(1);
            *self.evicted_lines = 0;
        }
    }
    fn reverse_index(&mut self) {
        self.term.reverse_index();
    }
    fn terminal_attribute(&mut self, attr: Attr) {
        self.term.terminal_attribute(attr);
    }
    fn set_mode(&mut self, mode: Mode) {
        self.term.set_mode(mode);
    }
    fn unset_mode(&mut self, mode: Mode) {
        self.term.unset_mode(mode);
    }
    fn report_mode(&mut self, mode: Mode) {
        self.term.report_mode(mode);
    }
    fn set_private_mode(&mut self, mode: PrivateMode) {
        // Mirror `alacritty_terminal::Term`: `swap_alt` does NOT modify `scroll_region`,
        // whereas DECCOLM (`?3h`) calls `deccolm()` -> `set_scrolling_region(1, None)`.
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::ColumnMode)) {
            *self.scroll_region_top = 0;
        }
        self.term.set_private_mode(mode);
    }
    fn unset_private_mode(&mut self, mode: PrivateMode) {
        // Mirror `alacritty_terminal::Term`: DECCOLM (`?3l`) also calls `deccolm()`.
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::ColumnMode)) {
            *self.scroll_region_top = 0;
        }
        self.term.unset_private_mode(mode);
    }
    fn report_private_mode(&mut self, mode: PrivateMode) {
        self.term.report_private_mode(mode);
    }
    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let eff_bottom = bottom.unwrap_or_else(|| self.term.screen_lines());
        if top < eff_bottom {
            *self.scroll_region_top = top.saturating_sub(1).min(self.term.screen_lines());
        }
        self.term.set_scrolling_region(top, bottom);
    }
    fn set_keypad_application_mode(&mut self) {
        self.term.set_keypad_application_mode();
    }
    fn unset_keypad_application_mode(&mut self) {
        self.term.unset_keypad_application_mode();
    }
    fn set_active_charset(&mut self, index: CharsetIndex) {
        self.term.set_active_charset(index);
    }
    fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset) {
        self.term.configure_charset(index, charset);
    }
    fn set_color(&mut self, index: usize, color: Rgb) {
        self.term.set_color(index, color);
    }
    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        self.term.dynamic_color_sequence(prefix, index, terminator);
    }
    fn reset_color(&mut self, index: usize) {
        self.term.reset_color(index);
    }
    fn clipboard_store(&mut self, clipboard: u8, base64: &[u8]) {
        self.term.clipboard_store(clipboard, base64);
    }
    fn clipboard_load(&mut self, clipboard: u8, terminator: &str) {
        self.term.clipboard_load(clipboard, terminator);
    }
    fn decaln(&mut self) {
        self.term.decaln();
    }
    fn push_title(&mut self) {
        self.term.push_title();
    }
    fn pop_title(&mut self) {
        self.term.pop_title();
    }
    fn text_area_size_pixels(&mut self) {
        self.term.text_area_size_pixels();
    }
    fn text_area_size_chars(&mut self) {
        self.term.text_area_size_chars();
    }
    fn set_hyperlink(&mut self, hyperlink: Option<Hyperlink>) {
        self.term.set_hyperlink(hyperlink);
    }
    fn report_keyboard_mode(&mut self) {
        self.term.report_keyboard_mode();
    }
    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.term.push_keyboard_mode(mode);
    }
    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        self.term.pop_keyboard_modes(to_pop);
    }
    fn set_keyboard_mode(&mut self, mode: KeyboardModes, behavior: KeyboardModesApplyBehavior) {
        self.term.set_keyboard_mode(mode, behavior);
    }
    fn set_modify_other_keys(&mut self, mode: ansi::ModifyOtherKeys) {
        self.term.set_modify_other_keys(mode);
    }
    fn report_modify_other_keys(&mut self) {
        self.term.report_modify_other_keys();
    }
    fn set_scp(&mut self, char_path: ansi::ScpCharPath, update_mode: ansi::ScpUpdateMode) {
        self.term.set_scp(char_path, update_mode);
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alt_screen_snapshot_preserves_tui_layout_colors_and_cursor() {
        let mut src = RunnerVtScreen::new(40, 10);
        // Enter alt screen, paint a colored TUI header and place cursor at row 5, col 8.
        src.feed(
            b"\x1b[?1049h\x1b[2J\x1b[1;1H\x1b[1;38;2;100;180;255mCopilot CLI\x1b[0m\x1b[5;8H>",
        );
        let snap = src.serialize_ansi_snapshot();

        let mut dst = RunnerVtScreen::new(40, 10);
        dst.feed(&snap);

        assert!(dst.term.mode().contains(TermMode::ALT_SCREEN));
        let grid = dst.term.grid();
        let row0: String = (0..11).map(|c| grid[Line(0)][Column(c)].c).collect();
        assert_eq!(row0, "Copilot CLI");
        assert_eq!(
            grid[Line(0)][Column(0)].fg,
            Color::Spec(alacritty_terminal::vte::ansi::Rgb {
                r: 100,
                g: 180,
                b: 255
            })
        );
        assert!(grid[Line(0)][Column(0)].flags.contains(Flags::BOLD));
        assert_eq!(grid[Line(4)][Column(7)].c, '>');
        assert_eq!(grid.cursor.point.line, Line(4));
        assert_eq!(grid.cursor.point.column, Column(8));
    }

    #[test]
    fn primary_screen_snapshot_roundtrips_plain_output() {
        let mut src = RunnerVtScreen::new(60, 12);
        src.feed(b"hello world\r\nsecond line");
        let snap = src.serialize_ansi_snapshot();

        let mut dst = RunnerVtScreen::new(60, 12);
        dst.feed(&snap);

        let grid = dst.term.grid();
        let row0: String = (0..11).map(|c| grid[Line(0)][Column(c)].c).collect();
        let row1: String = (0..11).map(|c| grid[Line(1)][Column(c)].c).collect();
        assert_eq!(row0, "hello world");
        assert_eq!(row1, "second line");
    }

    #[test]
    fn dsr_cursor_position_query_emits_pty_write_reply() {
        let mut vt = RunnerVtScreen::new(80, 24);
        vt.feed(b"\x1b[6n");
        let replies = vt.take_pty_writes();
        assert_eq!(replies, vec![b"\x1b[1;1R".to_vec()]);
        assert!(vt.take_pty_writes().is_empty());

        vt.feed(b"\x1b[3;5H\x1b[6n");
        let replies = vt.take_pty_writes();
        assert_eq!(replies, vec![b"\x1b[3;5R".to_vec()]);
    }

    #[test]
    fn history_paging_covers_first_middle_last_and_generation_reset() {
        let mut vt = RunnerVtScreen::new_with_scrollback(80, 10, 2000);
        for i in 0..1200 {
            let line = format!("line-{i:04}\r\n");
            vt.feed(line.as_bytes());
        }
        let total = vt.total_history_lines();
        assert!(total >= 1190, "expected >=1190 history lines, got {total}");
        let gen1 = vt.history_generation();

        // First page (newest, limit capped at 500 even if caller asks for 999).
        let (p1, t1, oldest1, g1, has_more1) = vt.read_history_page(None, 999, Some(gen1));
        assert_eq!(p1.len(), 500);
        assert_eq!(t1, total);
        assert_eq!(oldest1, 0);
        assert_eq!(g1, gen1);
        assert!(has_more1);
        assert_eq!(p1.last().unwrap().seq, total - 1);
        assert_eq!(p1.first().unwrap().seq, total - 500);

        // Second page before p1.first.
        let (p2, _, _, _, has_more2) =
            vt.read_history_page(Some(p1.first().unwrap().seq), 500, Some(gen1));
        assert_eq!(p2.len(), 500);
        assert!(has_more2);
        assert_eq!(p2.last().unwrap().seq + 1, p1.first().unwrap().seq);

        // Last page reaches seq 0 with has_more == false.
        let (p3, _, _, _, has_more3) =
            vt.read_history_page(Some(p2.first().unwrap().seq), 500, Some(gen1));
        assert!(!p3.is_empty());
        assert!(!has_more3);
        assert_eq!(p3.first().unwrap().seq, 0);
        assert!(p3.first().unwrap().ansi.contains("line-0000"));

        // Generation mismatch ignores stale before_seq and resets to newest page.
        let (pm, _, _, gm, _) = vt.read_history_page(Some(10), 100, Some(gen1 + 99));
        assert_eq!(gm, gen1);
        assert_eq!(pm.len(), 100);
        assert_eq!(pm.last().unwrap().seq, total - 1);
    }

    #[test]
    fn history_generation_bumps_on_ed3_resize_and_scrollback_shrink_not_alt_screen() {
        let mut vt = RunnerVtScreen::new_with_scrollback(80, 10, 2000);
        for i in 0..1500 {
            vt.feed(format!("row-{i}\r\n").as_bytes());
        }
        let g0 = vt.history_generation();

        // Alt screen must not bump history_generation and returns empty history/search.
        vt.feed(b"\x1b[?1049h\x1b[2Jalt content\r\n");
        assert!(vt.is_alt_screen());
        assert_eq!(vt.history_generation(), g0);
        assert_eq!(vt.total_history_lines(), 0);
        let (alt_lines, _, _, _, _) = vt.read_history_page(None, 50, None);
        assert!(alt_lines.is_empty());
        let (alt_matches, _, _, _, _) = vt.search_history("alt", false, None);
        assert!(alt_matches.is_empty());
        vt.feed(b"\x1b[?1049l");
        assert!(!vt.is_alt_screen());
        assert_eq!(vt.history_generation(), g0);

        // Shrinking scrollback truncates oldest lines and bumps generation.
        vt.set_scrollback_lines(1000);
        assert!(vt.total_history_lines() <= 1000);
        let g1 = vt.history_generation();
        assert!(g1 > g0);

        // Resize width bumps generation.
        vt.resize(100, 10);
        let g2 = vt.history_generation();
        assert!(g2 > g1);

        // ED3 (`\x1b[3J`) clears scrollback and bumps generation.
        vt.feed(b"\x1b[3J");
        assert_eq!(vt.total_history_lines(), 0);
        assert!(vt.history_generation() > g2);
    }

    #[test]
    fn search_history_finds_matches_and_enforces_truncation_cap() {
        let mut vt = RunnerVtScreen::new_with_scrollback(80, 10, 2000);
        for i in 0..120 {
            if i % 10 == 0 {
                vt.feed(format!("ERROR: needle-{i}\r\n").as_bytes());
            } else {
                vt.feed(format!("ok-{i}\r\n").as_bytes());
            }
        }
        let (matches, total, oldest, _, truncated) = vt.search_history("error", false, Some(100));
        assert!(total >= 110);
        assert_eq!(oldest, 0);
        assert!(!truncated);
        assert!(matches.len() >= 10);

        let (cs_matches, _, _, _, _) = vt.search_history("error", true, Some(100));
        assert!(cs_matches.is_empty());

        let (capped, _, _, _, was_truncated) = vt.search_history("ERROR", true, Some(3));
        assert_eq!(capped.len(), 3);
        assert!(was_truncated);
    }

    #[test]
    fn absolute_seq_stays_stable_across_blank_and_repeated_line_evictions() {
        let mut vt = RunnerVtScreen::new_with_scrollback(60, 8, 1000);
        let gen0 = vt.history_generation();

        // Fill past the 1,000-line scrollback limit with identical blank lines, then identical
        // repeated lines, then a unique marker line, then more lines so the marker sits in history.
        for _ in 0..1050 {
            vt.feed(b"\r\n");
        }
        for _ in 0..120 {
            vt.feed(b"identical-repeated-line\r\n");
        }
        vt.feed(b"FU71-ANCHOR-MARKER\r\n");
        for _ in 0..50 {
            vt.feed(b"identical-repeated-line\r\n");
        }

        assert_eq!(vt.total_history_lines(), 1000);
        assert_eq!(
            vt.history_generation(),
            gen0,
            "normal ring eviction must not bump history_generation"
        );
        let oldest_before = vt.history_oldest_seq();
        assert!(
            oldest_before > 200,
            "expected >200 evicted lines, got {oldest_before}"
        );

        // Locate the marker's absolute seq via search and verify read_history_page returns it at
        // the exact same seq.
        let (m_before, _, o1, g1, _) = vt.search_history("FU71-ANCHOR-MARKER", true, Some(10));
        assert_eq!(g1, gen0);
        assert_eq!(o1, oldest_before);
        assert_eq!(m_before.len(), 1);
        let anchor_seq = m_before[0].seq;
        let (page_before, _, _, _, _) = vt.read_history_page(Some(anchor_seq + 1), 1, Some(gen0));
        assert_eq!(page_before.len(), 1);
        assert_eq!(page_before[0].seq, anchor_seq);
        assert!(page_before[0].ansi.contains("FU71-ANCHOR-MARKER"));

        // Push 150 more identical blank lines and 150 more identical repeated lines over the limit.
        // Previously, oldest-line hashing missed identical lines and shifted all seqs silently.
        for _ in 0..150 {
            vt.feed(b"\r\n");
        }
        for _ in 0..150 {
            vt.feed(b"identical-repeated-line\r\n");
        }

        assert_eq!(vt.total_history_lines(), 1000);
        assert_eq!(vt.history_generation(), gen0);
        assert_eq!(vt.history_oldest_seq(), oldest_before + 300);

        // The anchor line must still live at the exact same absolute `anchor_seq`.
        let (m_after, _, o2, g2, _) = vt.search_history("FU71-ANCHOR-MARKER", true, Some(10));
        assert_eq!(g2, gen0);
        assert_eq!(o2, oldest_before + 300);
        assert_eq!(m_after.len(), 1);
        assert_eq!(m_after[0].seq, anchor_seq);

        let (page_after, _, _, _, has_more) =
            vt.read_history_page(Some(anchor_seq + 1), 1, Some(gen0));
        assert_eq!(page_after.len(), 1);
        assert_eq!(page_after[0].seq, anchor_seq);
        assert!(page_after[0].ansi.contains("FU71-ANCHOR-MARKER"));
        assert!(has_more);

        // Requesting strictly before oldest_seq returns empty with has_more == false.
        let (empty, _, _, _, more_before_oldest) = vt.read_history_page(Some(o2), 50, Some(gen0));
        assert!(empty.is_empty());
        assert!(!more_before_oldest);
    }

    #[test]
    fn scroll_region_top_gt_1_across_alt_screen_toggle_does_not_count_phantom_evictions() {
        let mut vt = RunnerVtScreen::new(40, 6);
        vt.set_scrollback_lines(1_000);

        // Fill scrollback past capacity with an anchor near the newest end.
        for i in 0..1_100 {
            if i == 1_050 {
                vt.feed(b"FU76-ALT-ANCHOR\r\n");
            } else {
                vt.feed(format!("line-{i:04}\r\n").as_bytes());
            }
        }
        assert_eq!(vt.total_history_lines(), 1_000);
        let oldest_before = vt.history_oldest_seq();
        assert!(oldest_before > 0);
        let (m_before, _, _, gen0, _) = vt.search_history("FU76-ALT-ANCHOR", true, Some(10));
        assert_eq!(m_before.len(), 1);
        let anchor_seq = m_before[0].seq;

        // Set a scroll region starting at row 2 (`top > 1`), then toggle alt screen on and off.
        // `alacritty_terminal::Term::swap_alt` preserves `scroll_region`, so subsequent linefeeds
        // inside the region do NOT push to primary scrollback or evict any history lines.
        vt.feed(b"\x1b[2;6r");
        vt.feed(b"\x1b[?1049hALT-BODY\r\n\x1b[?1049l");
        vt.feed(b"\x1b[6;1H");
        for _ in 0..20 {
            vt.feed(b"in-region-scroll\r\n");
        }

        assert_eq!(vt.total_history_lines(), 1_000);
        assert_eq!(
            vt.history_oldest_seq(),
            oldest_before,
            "scrolling inside a top>1 region after alt-screen toggle must not count phantom evictions"
        );
        let (m_after, _, o_after, g_after, _) =
            vt.search_history("FU76-ALT-ANCHOR", true, Some(10));
        assert_eq!(g_after, gen0);
        assert_eq!(o_after, oldest_before);
        assert_eq!(m_after.len(), 1);
        assert_eq!(m_after[0].seq, anchor_seq);
    }

    #[test]
    fn deccolm_resets_scroll_region_so_subsequent_evictions_are_counted() {
        let mut vt = RunnerVtScreen::new(40, 6);
        vt.set_scrollback_lines(1_000);

        for i in 0..1_100 {
            if i == 1_050 {
                vt.feed(b"FU76-DECCOLM-ANCHOR\r\n");
            } else {
                vt.feed(format!("line-{i:04}\r\n").as_bytes());
            }
        }
        assert_eq!(vt.total_history_lines(), 1_000);
        let oldest_before = vt.history_oldest_seq();
        assert!(oldest_before > 0);
        let (m_before, _, _, gen0, _) = vt.search_history("FU76-DECCOLM-ANCHOR", true, Some(10));
        assert_eq!(m_before.len(), 1);
        let anchor_seq = m_before[0].seq;

        // Set scroll region with top>1, then issue DECCOLM (?3h) which resets scroll_region to
        // full screen inside `alacritty_terminal::Term`.
        vt.feed(b"\x1b[2;6r");
        vt.feed(b"\x1b[?3h");
        vt.feed(b"\x1b[6;1H");
        for _ in 0..10 {
            vt.feed(b"after-deccolm-set\r\n");
        }
        assert_eq!(vt.history_oldest_seq(), oldest_before + 10);

        // Also verify ?3l (unset ColumnMode) resets scroll_region after top>1.
        vt.feed(b"\x1b[3;6r");
        vt.feed(b"\x1b[?3l");
        vt.feed(b"\x1b[6;1H");
        for _ in 0..5 {
            vt.feed(b"after-deccolm-unset\r\n");
        }
        assert_eq!(vt.history_oldest_seq(), oldest_before + 15);

        let (m_after, _, o_after, g_after, _) =
            vt.search_history("FU76-DECCOLM-ANCHOR", true, Some(10));
        assert_eq!(g_after, gen0);
        assert_eq!(o_after, oldest_before + 15);
        assert_eq!(m_after.len(), 1);
        assert_eq!(m_after[0].seq, anchor_seq);
    }

    #[test]
    fn new_runner_instance_starts_with_strictly_higher_history_generation() {
        let mut old_runner = RunnerVtScreen::new(80, 24);
        old_runner.feed(b"before-crash\r\n");
        let g0 = old_runner.history_generation();
        assert!(g0 >= 1);
        // Simulate several resizes and an ED3 clear on the old runner before it crashes.
        old_runner.resize(100, 24);
        old_runner.resize(90, 24);
        old_runner.feed(b"\x1b[3J");
        let old_final_gen = old_runner.history_generation();
        assert!(old_final_gen > g0);

        // Replacement runner spawned by `restore_orphaned_pane` must start strictly higher.
        let new_runner = RunnerVtScreen::new(90, 24);
        assert!(
            new_runner.history_generation() > old_final_gen,
            "new runner generation {} must exceed crashed runner generation {}",
            new_runner.history_generation(),
            old_final_gen
        );
    }
    /// Visible text of every history + screen row, with a trailing `⏎` on soft-wrapped rows.
    fn rows_with_wrap(scr: &RunnerVtScreen) -> Vec<String> {
        let grid = scr.term.grid();
        let cols = grid.columns();
        let mut out: Vec<String> = (-(grid.history_size() as i32)..grid.screen_lines() as i32)
            .map(|l| {
                let row = &grid[Line(l)];
                let text: String = (0..cols)
                    .map(|c| &row[Column(c)])
                    .filter(|cell| {
                        !cell
                            .flags
                            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    })
                    .map(|cell| cell.c)
                    .collect();
                let wrap = if row_is_soft_wrapped(grid, Line(l), cols) {
                    "⏎"
                } else {
                    ""
                };
                format!("{}{wrap}", text.trim_end())
            })
            .collect();
        while out.last().is_some_and(|l| l.is_empty()) {
            out.pop();
        }
        out
    }

    #[test]
    fn primary_snapshot_replays_wide_wrapped_history_at_any_width() {
        let para = "这是一段很长的中文段落用于测试宽字符在终端历史回放时的换行行为".repeat(3);
        let mut text = String::new();
        for i in 0..3 {
            text.push_str(&format!("{i}:{para}\r\n"));
        }
        // A wide char that cannot fit in the last column, a wrapped row ending in spaces,
        // and a colored wrapped row.
        text.push_str(&format!("{}中文\r\n", "x".repeat(79)));
        text.push_str(&format!("{}{}tail\r\n", "y".repeat(70), " ".repeat(10)));
        text.push_str(&format!("\x1b[31m{}\x1b[0m\r\n$ ", "红".repeat(50)));

        for width in [78u16, 80, 120] {
            let mut src = RunnerVtScreen::new(80, 10);
            src.feed(text.as_bytes());
            let snap = src.serialize_ansi_snapshot();

            let mut replay = RunnerVtScreen::new(width, 10);
            replay.feed(&snap);
            src.resize(width, 10);

            let want = rows_with_wrap(&src);
            let got = rows_with_wrap(&replay);
            assert_eq!(
                got, want,
                "replay at {width} cols diverges from source reflow"
            );
            if width == 80 {
                assert_eq!(
                    replay.term.grid().history_size(),
                    src.term.grid().history_size(),
                    "snapshot must not push a stray blank line into scrollback"
                );
            }
        }

        // Replayed at the source width, wrapped rows must stay rejoinable on a later widen.
        let mut src = RunnerVtScreen::new(80, 10);
        src.feed(text.as_bytes());
        let mut replay = RunnerVtScreen::new(80, 10);
        replay.feed(&src.serialize_ansi_snapshot());
        src.resize(160, 10);
        replay.resize(160, 10);
        assert_eq!(rows_with_wrap(&replay), rows_with_wrap(&src));
    }

    /// Regression: a soft wrap whose continuation row was erased used to drop that blank row on
    /// replay, pulling every later row (`tail`) up one line while the final CUP kept the source
    /// row, so text and cursor disagreed. A CJK char that did not fit in the last column leaves a
    /// leading wide-char spacer, which the replay must recreate before a narrow continuation
    /// (`ok`) so it does not slide into that last column.
    #[test]
    fn primary_snapshot_keeps_rows_after_soft_wrap_continuation() {
        // 14 columns: above the 10-column floor, so narrower receivers really reflow.
        for (text, want) in [
            (
                "0123456789abcdXY\x1b[2K\r\ntail\x1b[3;3H",
                ["0123456789abcd⏎", "", "tail"],
            ),
            (
                "0123456789abc中\x1b[2K\r\ntail\x1b[3;3H",
                ["0123456789abc⏎", "", "tail"],
            ),
            (
                "0123456789abc中\r\x1b[2Kok\r\ntail\x1b[2;2H",
                ["0123456789abc⏎", "ok", "tail"],
            ),
            (
                "0123456789abc中\r\x1b[2K文k\r\ntail\x1b[2;4H",
                ["0123456789abc⏎", "文k", "tail"],
            ),
        ] {
            assert_soft_wrap_continuation_replay(text, &want);
        }
    }

    /// Review P2: replayed directly into a receiver exactly one column wider (14->15, 80->81),
    /// the wide placeholder ends on the right edge with a pending wrap; returning to it with
    /// `BS BS` landed on the prefix's last char (`c`) and `EL` erased it. Every nearby width must
    /// keep the full logical line, and the receiver's default tab stops must survive.
    #[test]
    fn wide_placeholder_replay_keeps_text_at_every_receiver_width() {
        for src_cols in [14u16, 80] {
            let prefix = format!("{}c", "x".repeat(usize::from(src_cols) - 2));
            let text = format!("{prefix}\u{4e2d}\r\x1b[2Kok\r\ntail");
            for width in src_cols - 3..=src_cols + 3 {
                let mut src = RunnerVtScreen::new(src_cols, 6);
                src.feed(text.as_bytes());
                let snap = src.serialize_ansi_snapshot();
                let mut replay = RunnerVtScreen::new(width, 6);
                replay.feed(&snap);
                src.resize(width, 6);
                let got = rows_with_wrap(&replay);
                assert_eq!(
                    got,
                    rows_with_wrap(&src),
                    "{src_cols} -> {width} cols diverges from source reflow"
                );
                assert!(
                    got.concat()
                        .replace('⏎', "")
                        .contains(&format!("{prefix}ok")),
                    "{src_cols} -> {width} cols lost text: {got:?}"
                );
                for tabs in 1..=usize::from(width) / 8 + 1 {
                    let seq = format!("\r{}", "\t".repeat(tabs));
                    src.feed(seq.as_bytes());
                    replay.feed(seq.as_bytes());
                    assert_eq!(
                        replay.term.grid().cursor.point.column,
                        src.term.grid().cursor.point.column,
                        "{src_cols} -> {width} cols: tab stop {tabs} not restored"
                    );
                }
            }
        }
    }

    fn assert_soft_wrap_continuation_replay(text: &str, want: &[&str]) {
        const SRC_COLS: u16 = 14;
        let source = || {
            let mut src = RunnerVtScreen::new(SRC_COLS, 4);
            src.feed(text.as_bytes());
            src
        };
        let src = source();
        assert_eq!(rows_with_wrap(&src), want, "{text:?}");

        // Same width: identical rows, cursor, scrollback, and the next live byte lands on the
        // same cell (`ok` + `!` at 2;2 must read `o!`, not `k!`).
        let mut src = source();
        let mut replay = RunnerVtScreen::new(SRC_COLS, 4);
        replay.feed(&src.serialize_ansi_snapshot());
        assert_eq!(rows_with_wrap(&replay), rows_with_wrap(&src), "{text:?}");
        assert_eq!(
            replay.term.grid().cursor.point,
            src.term.grid().cursor.point
        );
        assert_eq!(
            replay.term.grid().history_size(),
            src.term.grid().history_size()
        );
        src.feed(b"!");
        replay.feed(b"!");
        assert_eq!(rows_with_wrap(&replay), rows_with_wrap(&src), "{text:?}");

        // Replayed at the source width, then really narrowed / widened, then live output: the
        // replay must reflow (incl. `WRAPLINE` and the leading spacer) exactly like the source.
        for width in [10u16, 12, 20, 28] {
            let mut src = source();
            let mut replay = RunnerVtScreen::new(SRC_COLS, 4);
            replay.feed(&src.serialize_ansi_snapshot());
            src.resize(width, 4);
            replay.resize(width, 4);
            assert_eq!(
                rows_with_wrap(&replay),
                rows_with_wrap(&src),
                "{text:?} resized to {width} cols"
            );
            assert_eq!(
                replay.term.grid().cursor.point,
                src.term.grid().cursor.point
            );
            src.feed(b"!");
            replay.feed(b"!");
            assert_eq!(
                rows_with_wrap(&replay),
                rows_with_wrap(&src),
                "{text:?} resized to {width} cols, then live output"
            );
        }

        // Replayed directly into a narrower / wider receiver (incl. exactly one column wider,
        // where the wide placeholder ends on the right edge): rows reflow like the source.
        for width in [10u16, 12, 13, 15, 16, 17, 20, 28] {
            let mut src = source();
            let mut replay = RunnerVtScreen::new(width, 4);
            replay.feed(&src.serialize_ansi_snapshot());
            src.resize(width, 4);
            assert_eq!(
                rows_with_wrap(&replay),
                rows_with_wrap(&src),
                "{text:?} replayed at {width} cols diverges from source reflow"
            );
        }
    }
}
