//! Default 256-color ANSI palette for the embedded terminal emulator.
//!
//! `alacritty_terminal::term::color::Colors` starts out completely empty (all `None`) — it is
//! normally populated by an application's own theme/config loader. We are not a full terminal
//! emulator app with user-configurable color schemes (yet), so this module fills in the
//! standard xterm 16/256-color table plus Foreground/Background/Cursor defaults that match
//! Teammate's own dark theme, so the embedded terminal looks consistent with the rest of the
//! app chrome instead of using alacritty's own (unset) defaults.
//!
//! There is no public `Term::colors_mut()`; colors are set one at a time through the `Handler`
//! trait's `set_color`, which is how alacritty's own OSC color-setting escape sequences work.
use alacritty_terminal::event::EventListener;
use alacritty_terminal::term::Term;
use alacritty_terminal::vte::ansi::{Handler, NamedColor, Rgb};

const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    Rgb { r, g, b }
}

/// Standard xterm 16-color table (Atom One Dark inspired, matching modern dark terminals).
const ANSI_16: [Rgb; 16] = [
    rgb(0x45, 0x4c, 0x59), // Black
    rgb(0xe0, 0x6c, 0x75), // Red
    rgb(0x98, 0xc3, 0x79), // Green
    rgb(0xe5, 0xc0, 0x7b), // Yellow
    rgb(0x61, 0xaf, 0xef), // Blue
    rgb(0xc6, 0x78, 0xdd), // Magenta
    rgb(0x56, 0xb6, 0xc2), // Cyan
    rgb(0xab, 0xb2, 0xbf), // White
    rgb(0x63, 0x6d, 0x83), // Bright Black
    rgb(0xef, 0x8f, 0x97), // Bright Red
    rgb(0xb3, 0xdb, 0x9a), // Bright Green
    rgb(0xf0, 0xd4, 0x9a), // Bright Yellow
    rgb(0x8a, 0xc6, 0xf5), // Bright Blue
    rgb(0xd8, 0x9e, 0xe9), // Bright Magenta
    rgb(0x7b, 0xd8, 0xe4), // Bright Cyan
    rgb(0xe6, 0xed, 0xf3), // Bright White
];

pub const DEFAULT_FG: Rgb = rgb(0xd8, 0xde, 0xe9);
pub const DEFAULT_BG: Rgb = rgb(0x21, 0x25, 0x2b);
pub const DEFAULT_CURSOR: Rgb = rgb(0x81, 0x8c, 0xf8);

/// Fill in the standard xterm 256-color table plus Foreground/Background/Cursor defaults on a
/// freshly-constructed `Term`.
pub fn apply_default_palette<T: EventListener>(term: &mut Term<T>) {
    for (i, c) in ANSI_16.iter().enumerate() {
        term.set_color(i, *c);
    }

    // 6x6x6 color cube (indices 16..232).
    const STEPS: [u8; 6] = [0x00, 0x5f, 0x87, 0xaf, 0xd7, 0xff];
    let mut idx = 16usize;
    for r in STEPS {
        for g in STEPS {
            for b in STEPS {
                term.set_color(idx, rgb(r, g, b));
                idx += 1;
            }
        }
    }

    // Grayscale ramp (indices 232..256): 24 steps from 0x08 to 0xee.
    for step in 0..24u8 {
        let v = 0x08 + step * 10;
        term.set_color(232 + step as usize, rgb(v, v, v));
    }

    // Foreground/Background/Cursor — Atom One Dark slate palette.
    term.set_color(NamedColor::Foreground as usize, DEFAULT_FG);
    term.set_color(NamedColor::Background as usize, DEFAULT_BG);
    term.set_color(NamedColor::Cursor as usize, DEFAULT_CURSOR);
}
