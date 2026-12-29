//! Standalone VT100 terminal emulator crate for Teammate Desktop — plugs
//! `alacritty_terminal` into a GPUI-rendered session pane (colors, cursor-addressed redraws,
//! Powerline/block/box-drawing geometric glyphs, selection, search, and full-screen apps).

extern crate gpui_kit as gpui;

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
    GridPoint, HoveredLink, MouseButtonCode, SearchMatch, SelectionRange, TermGrid,
    encode_mouse_event,
};
pub use keys::encode_keystroke;
