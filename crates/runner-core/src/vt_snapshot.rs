//! Runner-side VT100/ANSI screen state machine (`alacritty_terminal`).
//!
//! Keeps an exact live terminal screen inside `tmate-runner` (just like `tmux`), so when
//! `tmate-desktop` restarts or attaches to a running full-screen TUI (Copilot, OpenCode, Claude,
//! vim), `ReadOutput { since_offset: 0 }` returns a compact, self-contained ANSI screen snapshot
//! instead of replaying a potentially truncated raw byte stream.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};

/// Maximum primary-screen scrollback lines included in a reconnect snapshot.
const MAX_SNAPSHOT_HISTORY_LINES: usize = 300;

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

pub struct RunnerVtScreen {
    term: Term<RunnerEventSink>,
    parser: Processor,
    sink: RunnerEventSink,
}

impl RunnerVtScreen {
    pub fn new(cols: u16, rows: u16) -> Self {
        let sink = RunnerEventSink::default();
        let cfg = Config {
            scrolling_history: 1000,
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
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    pub fn take_pty_writes(&mut self) -> Vec<Vec<u8>> {
        self.sink
            .pty_writes
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let size = RunnerGridSize {
            cols: cols.max(10) as usize,
            rows: rows.max(4) as usize,
        };
        self.term.resize(size);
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
                write_row(&mut out, &mut cur_style, grid, Line(row_idx as i32), cols);
            }
        } else {
            out.push_str("\x1b[2J\x1b[H");
            let history = grid.history_size().min(MAX_SNAPSHOT_HISTORY_LINES);
            let mut cur_style = CellStyle::default();

            if history > 0 {
                for line_i in (-(history as i32))..0 {
                    write_row(&mut out, &mut cur_style, grid, Line(line_i), cols);
                    if cur_style != CellStyle::default() {
                        out.push_str("\x1b[0m");
                        cur_style = CellStyle::default();
                    }
                    out.push_str("\r\n");
                }
                for row_idx in 0..rows {
                    write_row(&mut out, &mut cur_style, grid, Line(row_idx as i32), cols);
                    if cur_style != CellStyle::default() {
                        out.push_str("\x1b[0m");
                        cur_style = CellStyle::default();
                    }
                    if row_idx + 1 < rows {
                        out.push_str("\r\n");
                    }
                }
            } else {
                for row_idx in 0..rows {
                    let _ = write!(out, "\x1b[{};1H", row_idx + 1);
                    write_row(&mut out, &mut cur_style, grid, Line(row_idx as i32), cols);
                }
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

fn write_row(
    out: &mut String,
    cur_style: &mut CellStyle,
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    line: Line,
    cols: usize,
) {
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
}
