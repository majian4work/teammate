//! Lightweight ANSI / VT escape sequence sanitizer and bounded scrollback buffer
//! for readable, low-memory PTY output rendering in the GPUI desktop shell.

/// Maximum UTF-8 bytes retained per active session's UI display buffer (256 KiB).
pub const MAX_UI_TERMINAL_BYTES: usize = 256 * 1024;

/// Strip common CSI (`ESC [ ...`), OSC (`ESC ] ... BEL/ST`), and single-char ESC sequences
/// while preserving readable text, tabs, and normalized `\n` newlines.
pub fn strip_ansi_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            0x1b => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                match bytes[i] {
                    // CSI: ESC [ ... final byte 0x40..=0x7e
                    b'[' => {
                        i += 1;
                        while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                            i += 1;
                        }
                        if i < bytes.len() {
                            i += 1;
                        }
                    }
                    // OSC: ESC ] ... BEL (0x07) or ST (ESC \)
                    b']' => {
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == 0x07 {
                                i += 1;
                                break;
                            }
                            if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                    }
                    // Charset / two-byte escape
                    b'(' | b')' => {
                        i = (i + 2).min(bytes.len());
                    }
                    _ => {
                        i += 1;
                    }
                }
            }
            b'\r' => {
                // Normalize CRLF -> LF; ignore lone CR control updates
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    out.push('\n');
                    i += 2;
                } else {
                    i += 1;
                }
            }
            0x08 => {
                // Backspace removes previous char on the current line
                if out.ends_with(|c| c != '\n') {
                    out.pop();
                }
                i += 1;
            }
            0x07 => {
                // Ignore BEL
                i += 1;
            }
            _ => {
                if let Some(ch) = input[i..].chars().next() {
                    out.push(ch);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
    }

    out
}

/// Append sanitized chunk into `buffer` while keeping total memory bounded to `MAX_UI_TERMINAL_BYTES`.
pub fn append_bounded_terminal_text(buffer: &mut String, raw_bytes: &[u8]) {
    if raw_bytes.is_empty() {
        return;
    }
    let decoded = String::from_utf8_lossy(raw_bytes);
    let clean = strip_ansi_escapes(&decoded);
    buffer.push_str(&clean);

    if buffer.len() > MAX_UI_TERMINAL_BYTES {
        let mut cut = buffer.len() - MAX_UI_TERMINAL_BYTES;
        while cut < buffer.len() && !buffer.is_char_boundary(cut) {
            cut += 1;
        }
        if let Some(nl) = buffer[cut..].find('\n') {
            cut += nl + 1;
        }
        buffer.drain(..cut);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_and_normalizes_crlf() {
        let raw = "\x1b]0;zsh title\x07\x1b[32mhello\x1b[0m world\r\nline2\r\n";
        assert_eq!(strip_ansi_escapes(raw), "hello world\nline2\n");
    }

    #[test]
    fn bounds_terminal_buffer_without_panicking_on_utf8() {
        let mut buf = String::new();
        let line = "中文测试输出 line\n".repeat(20_000);
        append_bounded_terminal_text(&mut buf, line.as_bytes());
        assert!(buf.len() <= MAX_UI_TERMINAL_BYTES);
        assert!(buf.contains("中文测试输出"));
    }
}
