//! Pure keystroke → PTY-bytes encoder. Kept free of GPUI window/app state so it is trivially
//! unit-testable; `apps/desktop/src/term/element.rs` is the only caller.
use gpui::Keystroke;

/// Encode a GPUI `Keystroke` into the raw bytes a real terminal/shell would receive for it.
///
/// `app_cursor_keys` mirrors `DECCKM` (`TermMode::APP_CURSOR`): full-screen apps like `vim`/
/// `htop` request arrow keys be sent as `SS3` (`ESC O A`) instead of the normal `CSI` (`ESC [ A`)
/// sequences, so the caller must pass through the live terminal mode flag.
pub fn encode_keystroke(keystroke: &Keystroke, app_cursor_keys: bool) -> Option<Vec<u8>> {
    let m = &keystroke.modifiers;

    // Shift+Tab sends standard CSI Z (backtab) for reverse completion / TUI navigation.
    if keystroke.key == "tab" && m.shift && !m.control && !m.alt && !m.platform {
        return Some(vec![0x1b, b'[', b'Z']);
    }

    // Named (non-printable) keys first - these ignore `key_char` entirely.
    if let Some(bytes) = encode_named_key(&keystroke.key, app_cursor_keys) {
        return Some(bytes);
    }

    // Ctrl+<letter> (and a handful of punctuation) map to C0 control codes, independent of
    // whatever `key_char` the platform layer produced.
    if m.control
        && !m.alt
        && !m.platform
        && let Some(byte) = ctrl_control_code(&keystroke.key)
    {
        return Some(vec![byte]);
    }

    // Otherwise send whatever printable text the platform resolved for this keystroke (handles
    // IME composition, dead keys, shift-layer punctuation, etc. correctly without us having to
    // reimplement keyboard layout logic).
    if let Some(text) = &keystroke.key_char
        && !text.is_empty()
    {
        let mut bytes = Vec::new();
        if m.alt {
            // Alt+key conventionally prefixes the byte sequence with ESC ("meta" encoding).
            bytes.push(0x1b);
        }
        bytes.extend_from_slice(text.as_bytes());
        return Some(bytes);
    }

    None
}

fn encode_named_key(key: &str, app_cursor_keys: bool) -> Option<Vec<u8>> {
    let csi_or_ss3 = |final_byte: u8| -> Vec<u8> {
        if app_cursor_keys {
            vec![0x1b, b'O', final_byte]
        } else {
            vec![0x1b, b'[', final_byte]
        }
    };

    Some(match key {
        "enter" => vec![b'\r'],
        "tab" => vec![b'\t'],
        "backspace" => vec![0x7f],
        "escape" => vec![0x1b],
        "space" => vec![b' '],
        "up" => csi_or_ss3(b'A'),
        "down" => csi_or_ss3(b'B'),
        "right" => csi_or_ss3(b'C'),
        "left" => csi_or_ss3(b'D'),
        "home" => vec![0x1b, b'[', b'H'],
        "end" => vec![0x1b, b'[', b'F'],
        "pageup" => vec![0x1b, b'[', b'5', b'~'],
        "pagedown" => vec![0x1b, b'[', b'6', b'~'],
        "insert" => vec![0x1b, b'[', b'2', b'~'],
        "delete" => vec![0x1b, b'[', b'3', b'~'],
        "f1" => vec![0x1b, b'O', b'P'],
        "f2" => vec![0x1b, b'O', b'Q'],
        "f3" => vec![0x1b, b'O', b'R'],
        "f4" => vec![0x1b, b'O', b'S'],
        "f5" => vec![0x1b, b'[', b'1', b'5', b'~'],
        "f6" => vec![0x1b, b'[', b'1', b'7', b'~'],
        "f7" => vec![0x1b, b'[', b'1', b'8', b'~'],
        "f8" => vec![0x1b, b'[', b'1', b'9', b'~'],
        "f9" => vec![0x1b, b'[', b'2', b'0', b'~'],
        "f10" => vec![0x1b, b'[', b'2', b'1', b'~'],
        "f11" => vec![0x1b, b'[', b'2', b'3', b'~'],
        "f12" => vec![0x1b, b'[', b'2', b'4', b'~'],
        _ => return None,
    })
}

/// Maps `Ctrl+<key>` to its C0 control-code byte, the same table every terminal emulator uses
/// (`Ctrl+A` => 0x01 .. `Ctrl+Z` => 0x1a, plus a few punctuation special-cases).
fn ctrl_control_code(key: &str) -> Option<u8> {
    if key.len() == 1 {
        let c = key.chars().next().unwrap().to_ascii_lowercase();
        if c.is_ascii_lowercase() {
            return Some(c as u8 - b'a' + 1);
        }
    }
    Some(match key {
        "space" | "2" => 0x00,
        "[" => 0x1b,
        "\\" => 0x1c,
        "]" => 0x1d,
        "6" | "^" => 0x1e,
        "-" | "/" | "_" => 0x1f,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Modifiers;

    fn keystroke(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.to_string(),
            key_char: key_char.map(|s| s.to_string()),
        }
    }

    #[test]
    fn printable_letter_passes_through() {
        let k = keystroke("a", Some("a"), Modifiers::default());
        assert_eq!(encode_keystroke(&k, false), Some(b"a".to_vec()));
    }

    #[test]
    fn enter_sends_carriage_return() {
        let k = keystroke("enter", None, Modifiers::default());
        assert_eq!(encode_keystroke(&k, false), Some(vec![b'\r']));
    }

    #[test]
    fn backspace_sends_del() {
        let k = keystroke("backspace", None, Modifiers::default());
        assert_eq!(encode_keystroke(&k, false), Some(vec![0x7f]));
    }

    #[test]
    fn arrow_keys_normal_mode() {
        let k = keystroke("up", None, Modifiers::default());
        assert_eq!(encode_keystroke(&k, false), Some(vec![0x1b, b'[', b'A']));
    }

    #[test]
    fn arrow_keys_app_cursor_mode() {
        let k = keystroke("up", None, Modifiers::default());
        assert_eq!(encode_keystroke(&k, true), Some(vec![0x1b, b'O', b'A']));
    }

    #[test]
    fn ctrl_c_sends_etx() {
        let m = Modifiers {
            control: true,
            ..Default::default()
        };
        let k = keystroke("c", Some("c"), m);
        assert_eq!(encode_keystroke(&k, false), Some(vec![0x03]));
    }

    #[test]
    fn alt_key_prefixes_escape() {
        let m = Modifiers {
            alt: true,
            ..Default::default()
        };
        let k = keystroke("b", Some("b"), m);
        assert_eq!(encode_keystroke(&k, false), Some(vec![0x1b, b'b']));
    }

    #[test]
    fn tab_and_shift_tab_encode_correctly() {
        let tab = keystroke("tab", None, Modifiers::default());
        assert_eq!(encode_keystroke(&tab, false), Some(vec![b'\t']));
        let shift_tab = keystroke(
            "tab",
            None,
            Modifiers {
                shift: true,
                ..Default::default()
            },
        );
        assert_eq!(
            encode_keystroke(&shift_tab, false),
            Some(vec![0x1b, b'[', b'Z'])
        );
    }
}
