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
            Event::Title(t) => state.title = Some(t),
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
        self.parser.advance(&mut self.term, bytes);
        let mut state = self.sink.0.borrow_mut();
        if state.exited {
            self.exited = true;
        }
        std::mem::take(&mut state.pty_writes)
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

        let mut last_line: Option<i32> = None;
        let mut row_idx: i32 = -1;
        for indexed in content.display_iter {
            if last_line != Some(indexed.point.line.0) {
                last_line = Some(indexed.point.line.0);
                row_idx += 1;
            }
            let Some(row) = rows.get_mut(row_idx as usize) else {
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
            match row.runs.last_mut() {
                Some(run)
                    if run.fg == fg
                        && run.bg == bg
                        && run.bold == bold
                        && run.italic == italic
                        && run.underline == underline
                        && run.strikethrough == strikethrough =>
                {
                    run.text.push(ch);
                }
                _ => row.runs.push(RenderRun {
                    text: ch.to_string(),
                    fg,
                    bg,
                    bold,
                    italic,
                    underline,
                    strikethrough,
                }),
            }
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
}
