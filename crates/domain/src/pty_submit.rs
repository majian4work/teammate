//! Shared PTY prompt/command submission encoding and two-phase delivery.
//!
//! Used by both Team Chat / MCP PTY dispatch (`apps/daemon`) and `tmate panes send` (`apps/cli`)
//! so every non-interactive submission shares one consistent behavior across shells (`pwsh`,
//! `bash`, `zsh`) and coding-agent TUIs (Copilot CLI, Claude, Codex, Gemini).

use std::future::Future;
use std::time::Duration;

/// Pause between writing the prompt/command payload and sending Enter (`\r`).
///
/// Sending payload and `\r` in two separate PTY writes prevents TUI input loops (e.g. Copilot CLI
/// 1.0.129, Claude Code, Codex, crossterm/Ink/ratatui) from coalescing `\r` into a bracketed paste
/// or rapid-burst paste heuristic where `\r` is treated as a newline instead of submission.
pub const PTY_SUBMIT_ENTER_DELAY: Duration = Duration::from_millis(50);

/// Prepared two-phase PTY submission: optional payload bytes followed by a separate Enter (`\r`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtySubmitSequence {
    pub payload: Vec<u8>,
    pub submit: Vec<u8>,
    pub enter_delay: Duration,
}

/// Build the two-phase PTY submission sequence for `text`.
///
/// - Normalizes `\r\n` and bare `\r` to `\n`.
/// - Single-line text is sent raw (no bracketed paste wrapper) so plain shells including Windows
///   PowerShell (`pwsh`) execute it cleanly.
/// - Multiline text is wrapped in bracketed paste (`\x1b[200~...\x1b[201~`) with any embedded
///   `\x1b[201~` end markers stripped so untrusted text cannot escape paste mode.
/// - Always submits with `\r` (CR, `0x0d`), never `\n` (LF), as a separate write after
///   [`PTY_SUBMIT_ENTER_DELAY`].
pub fn build_pty_submit_sequence(text: &str) -> PtySubmitSequence {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.is_empty() {
        return PtySubmitSequence {
            payload: Vec::new(),
            submit: vec![b'\r'],
            enter_delay: Duration::ZERO,
        };
    }

    let payload = if normalized.contains('\n') {
        let sanitized = normalized.replace("\x1b[201~", "");
        let mut out = Vec::with_capacity(sanitized.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(sanitized.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    };

    PtySubmitSequence {
        payload,
        submit: vec![b'\r'],
        enter_delay: PTY_SUBMIT_ENTER_DELAY,
    }
}

/// Submit `text` to a PTY using the shared two-phase delivery protocol (payload -> delay -> `\r`).
pub async fn submit_to_pty<W, WFut, S, SFut, E>(text: &str, mut write: W, sleep: S) -> Result<(), E>
where
    W: FnMut(Vec<u8>) -> WFut,
    WFut: Future<Output = Result<(), E>>,
    S: FnOnce(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    let seq = build_pty_submit_sequence(text);
    if !seq.payload.is_empty() {
        write(seq.payload).await?;
        if !seq.enter_delay.is_zero() {
            sleep(seq.enter_delay).await;
        }
    }
    if !seq.submit.is_empty() {
        write(seq.submit).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match pin!(fut).poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("test future unexpectedly returned Pending"),
        }
    }

    #[test]
    fn single_line_sends_plain_payload_then_separate_cr() {
        let seq = build_pty_submit_sequence("echo hi");
        assert_eq!(seq.payload, b"echo hi");
        assert_eq!(seq.submit, b"\r");
        assert_eq!(seq.enter_delay, PTY_SUBMIT_ENTER_DELAY);
        assert!(!seq.payload.contains(&b'\n'));
        assert!(!seq.payload.contains(&b'\r'));
    }

    #[test]
    fn multiline_uses_sanitized_bracketed_paste_and_separate_cr() {
        let seq = build_pty_submit_sequence("line 1\r\n\x1b[201~line 2");
        assert_eq!(seq.payload, b"\x1b[200~line 1\nline 2\x1b[201~");
        assert_eq!(seq.submit, b"\r");
        assert_eq!(seq.enter_delay, PTY_SUBMIT_ENTER_DELAY);
    }

    #[test]
    fn empty_input_sends_only_cr_without_delay() {
        let seq = build_pty_submit_sequence("");
        assert!(seq.payload.is_empty());
        assert_eq!(seq.submit, b"\r");
        assert_eq!(seq.enter_delay, Duration::ZERO);
    }

    #[test]
    fn submit_to_pty_writes_payload_sleeps_then_writes_cr() {
        let events: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let res: Result<(), &str> = block_on_ready(submit_to_pty(
            "line 1\nline 2",
            |bytes| {
                events
                    .borrow_mut()
                    .push(format!("write:{}", String::from_utf8_lossy(&bytes)));
                async { Ok(()) }
            },
            |dur| {
                events
                    .borrow_mut()
                    .push(format!("sleep:{}ms", dur.as_millis()));
                async {}
            },
        ));
        assert_eq!(res, Ok(()));
        assert_eq!(
            *events.borrow(),
            vec![
                "write:\x1b[200~line 1\nline 2\x1b[201~".to_string(),
                format!("sleep:{}ms", PTY_SUBMIT_ENTER_DELAY.as_millis()),
                "write:\r".to_string(),
            ]
        );
    }

    #[test]
    fn submit_to_pty_aborts_before_cr_when_payload_write_fails() {
        let writes: RefCell<usize> = RefCell::new(0);
        let slept: RefCell<bool> = RefCell::new(false);
        let res: Result<(), &str> = block_on_ready(submit_to_pty(
            "echo hi",
            |_bytes| {
                *writes.borrow_mut() += 1;
                async { Err("runner_offline") }
            },
            |_dur| {
                *slept.borrow_mut() = true;
                async {}
            },
        ));
        assert_eq!(res, Err("runner_offline"));
        assert_eq!(*writes.borrow(), 1);
        assert!(!*slept.borrow());
    }
}
