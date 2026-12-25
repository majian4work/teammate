//! Builds an `mod.rs` entry point for the embedded VT100 terminal emulator — plugs
//! `alacritty_terminal` into Teammate's GPUI-rendered session pane so the center pane behaves
//! like a real terminal (colors, cursor-addressed redraws, full-screen apps) instead of a flat
//! "strip ANSI and append text" scrollback (see `apps/desktop/src/ansi.rs` for the old approach,
//! still used for simpler non-interactive log buffers elsewhere).
mod element;
mod glyphs;
mod grid;
mod keys;
mod palette;

pub use element::{
    TerminalCallbacks, TerminalLayout, TerminalRenderOptions, render_terminal,
    resolve_terminal_font,
};
pub use grid::{
    GridCursor, GridPoint, HoveredLink, MouseButtonCode, MouseReportingMode, RenderRow, RenderRun,
    SearchMatch, SelectionRange, TermCursorShape, TermGrid, UnderlineKind, encode_mouse_event,
};
pub use keys::encode_keystroke;
