//! Wraps `alacritty_terminal::Term` to turn a live PTY byte stream into a real, color-aware
//! VT100 terminal grid instead of the flat "strip all escapes" scrollback text we had before
//! (see `crates/ui/src/ansi.rs`, still used for non-interactive log-style buffers elsewhere).
use std::cell::RefCell;
use std::rc::Rc;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, Processor, Rgb};

use super::palette::apply_default_palette;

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
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GridCursor {
    pub row: usize,
    pub col: usize,
    pub visible: bool,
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
}

impl TermGrid {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(10);
        let rows = rows.max(4);
        let sink = EventSink::default();
        let mut term = Term::new(
            Config {
                scrolling_history: 10_000,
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
        }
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

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Feed a chunk of raw PTY output bytes through the VT100 parser, mutating the grid.
    /// Returns any answerback bytes the terminal itself wants written back to the PTY (cursor
    /// position reports, DA/DSR replies, OSC color queries, …) — the caller should forward
    /// these to `write_terminal` immediately.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        if let Some(cwd) = extract_last_osc7_path(bytes) {
            self.live_cwd = Some(cwd);
        }
        self.parser.advance(&mut self.term, bytes);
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

    /// Current working directory reported by the shell via OSC 7 (`file://host/path`).
    pub fn cwd(&self) -> Option<&str> {
        self.live_cwd.as_deref()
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
        self.cols = cols;
        self.rows = rows;
        self.term.resize(GridSize { cols, rows });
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

        let push_styled = |row: &mut RenderRow,
                           text: &str,
                           fg: Rgb,
                           bg: Rgb,
                           bold: bool,
                           italic: bool,
                           underline: bool,
                           strikethrough: bool| {
            match row.runs.last_mut() {
                Some(run)
                    if run.fg == fg
                        && run.bg == bg
                        && run.bold == bold
                        && run.italic == italic
                        && run.underline == underline
                        && run.strikethrough == strikethrough =>
                {
                    run.text.push_str(text);
                }
                _ => row.runs.push(RenderRun {
                    text: text.to_string(),
                    fg,
                    bg,
                    bold,
                    italic,
                    underline,
                    strikethrough,
                }),
            }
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
            if cell
                .flags
                .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                || cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }

            let col = indexed.point.column.0;
            if col > row_cols[r] {
                let gap = " ".repeat(col - row_cols[r]);
                push_styled(
                    row, &gap, default_fg, default_bg, false, false, false, false,
                );
                row_cols[r] = col;
            }

            let bold = cell
                .flags
                .contains(alacritty_terminal::term::cell::Flags::BOLD);
            let inverse = cell
                .flags
                .contains(alacritty_terminal::term::cell::Flags::INVERSE);
            let (mut fg, mut bg) = (self.resolve(cell.fg, bold), self.resolve(cell.bg, false));
            if inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            let italic = cell
                .flags
                .contains(alacritty_terminal::term::cell::Flags::ITALIC);
            let underline = cell
                .flags
                .intersects(alacritty_terminal::term::cell::Flags::ALL_UNDERLINES);
            let strikethrough = cell
                .flags
                .contains(alacritty_terminal::term::cell::Flags::STRIKEOUT);

            let ch = if cell.c == '\0' { ' ' } else { cell.c };
            let mut ch_buf = [0u8; 4];
            let ch_str = ch.encode_utf8(&mut ch_buf);
            push_styled(row, ch_str, fg, bg, bold, italic, underline, strikethrough);
            let width = if cell
                .flags
                .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR)
            {
                2
            } else {
                1
            };
            row_cols[r] = col + width;
        }

        let cursor = GridCursor {
            row: (content.cursor.point.line.0 + content.display_offset as i32).max(0) as usize,
            col: content.cursor.point.column.0,
            visible: content.cursor.shape != alacritty_terminal::vte::ansi::CursorShape::Hidden,
        };
        (rows, cursor)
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

fn extract_last_osc7_path(bytes: &[u8]) -> Option<String> {
    let prefix = b"\x1b]7;";
    let mut last = None;
    let mut i = 0;
    while i + prefix.len() <= bytes.len() {
        if &bytes[i..i + prefix.len()] == prefix {
            let start = i + prefix.len();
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
            if terminated
                && let Ok(raw) = std::str::from_utf8(&bytes[start..end])
                && let Some(rest) = raw.strip_prefix("file://")
                && let Some(slash) = rest.find('/')
            {
                let decoded = percent_decode(&rest[slash..]);
                let trimmed = if decoded.len() > 1 {
                    decoded.trim_end_matches('/').to_string()
                } else {
                    decoded
                };
                if !trimmed.is_empty() {
                    last = Some(trimmed);
                }
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    last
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
}
