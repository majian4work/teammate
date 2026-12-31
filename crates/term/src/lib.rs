//! Standalone VT100 terminal emulator crate for Teammate Desktop — plugs
//! `alacritty_terminal` into a GPUI-rendered session pane (colors, cursor-addressed redraws,
//! Powerline/block/box-drawing geometric glyphs, selection, search, and full-screen apps).

extern crate gpui_kit as gpui;

mod element;
mod glyphs;
mod grid;
mod ime;
mod keys;
mod palette;
mod scrollbar;

pub use element::{
    TerminalCallbacks, TerminalLayout, TerminalRenderOptions, render_terminal,
    resolve_terminal_font,
};
pub use grid::{
    DESKTOP_LOCAL_SCROLLBACK_LINES, GridPoint, HoveredLink, MouseButtonCode, RenderRow,
    SearchMatch, SelectionRange, TermGrid, encode_mouse_event, parse_ansi_lines_to_render_rows,
    placeholder_render_row,
};
pub use ime::{ImeState, SharedImeState, TextInputCallback};
pub use keys::encode_keystroke;
pub use scrollbar::{
    SCROLLBAR_ACTIVE_WIDTH, SCROLLBAR_HOVER_ZONE_PX, SCROLLBAR_IDLE_WIDTH, SCROLLBAR_MARGIN_RIGHT,
    SCROLLBAR_MARGIN_Y, ScrollbarMetrics, ScrollbarPhase, ScrollbarState, ScrollbarTick,
    TrackClickAction, prefers_reduced_motion,
};
