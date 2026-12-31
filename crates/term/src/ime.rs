//! Native text-input (IME) bridge for the terminal element.
//!
//! GPUI only keeps the platform input method attached to the window while the focused element
//! registers an [`InputHandler`] (on Windows it otherwise detaches the IMM context, so the user
//! cannot even switch to a Chinese/Japanese/Korean input method). The terminal registers
//! [`TerminalInputHandler`] every frame it is focused: committed IME text is forwarded to the
//! PTY through a callback, and in-progress composition (preedit) text is kept in a per-pane
//! [`ImeState`] that the element paints at the cursor. Composition text is never sent to the
//! PTY; only the final committed string is.
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{App, Bounds, InputHandler, Pixels, Point, UTF16Selection, Window};

/// Called with text committed by the platform input method (IME result, dead-key output, or
/// unhandled printable keys), which the owner writes to the PTY.
pub type TextInputCallback = Box<dyn Fn(&str, &mut Window, &mut App)>;

/// Shared form of [`TextInputCallback`]; a fresh input handler is registered every frame.
pub(crate) type SharedTextInputCallback = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// Per-pane IME composition state shared between the element (painting) and its input handler.
pub type SharedImeState = Rc<RefCell<ImeState>>;

/// In-progress IME composition for one terminal pane.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImeState {
    preedit: String,
}

impl ImeState {
    pub fn shared() -> SharedImeState {
        Rc::new(RefCell::new(Self::default()))
    }

    /// Uncommitted composition text currently shown at the cursor.
    pub fn preedit(&self) -> &str {
        &self.preedit
    }

    /// `true` while the input method is composing; keys then belong to the IME, not the PTY.
    pub fn is_composing(&self) -> bool {
        !self.preedit.is_empty()
    }

    /// Replace the composition text. An empty string (IME cancel / last char deleted) ends it.
    pub fn set_preedit(&mut self, text: &str) {
        self.preedit.clear();
        self.preedit.push_str(text);
    }

    /// End composition and return the text that must be written to the PTY, if any.
    pub fn commit(&mut self, text: &str) -> Option<String> {
        self.preedit.clear();
        (!text.is_empty()).then(|| text.to_string())
    }

    pub fn clear(&mut self) {
        self.preedit.clear();
    }

    fn preedit_len_utf16(&self) -> usize {
        self.preedit.encode_utf16().count()
    }

    fn marked_range(&self) -> Option<Range<usize>> {
        self.is_composing().then(|| 0..self.preedit_len_utf16())
    }
}

/// GPUI [`InputHandler`] registered by the terminal element while it has focus.
pub(crate) struct TerminalInputHandler {
    pub(crate) ime: SharedImeState,
    /// Window-space bounds of the composition start (the terminal cursor cell), used to place
    /// the IME candidate window.
    pub(crate) caret_bounds: Bounds<Pixels>,
    pub(crate) on_text_input: SharedTextInputCallback,
}

impl InputHandler for TerminalInputHandler {
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<UTF16Selection> {
        let caret = self.ime.borrow().preedit_len_utf16();
        Some(UTF16Selection {
            range: caret..caret,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _window: &mut Window, _cx: &mut App) -> Option<Range<usize>> {
        self.ime.borrow().marked_range()
    }

    fn text_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(
        &mut self,
        _replacement_range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let committed = self.ime.borrow_mut().commit(text);
        if let Some(text) = committed {
            (self.on_text_input)(&text, window, cx);
        }
        window.refresh();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        _cx: &mut App,
    ) {
        self.ime.borrow_mut().set_preedit(new_text);
        window.refresh();
    }

    fn unmark_text(&mut self, window: &mut Window, _cx: &mut App) {
        self.ime.borrow_mut().clear();
        window.refresh();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        Some(self.caret_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_is_never_committed_until_result() {
        let mut ime = ImeState::default();
        ime.set_preedit("ni");
        ime.set_preedit("ni'hao");
        assert!(ime.is_composing());
        assert_eq!(ime.preedit(), "ni'hao");
        assert_eq!(ime.marked_range(), Some(0..6));

        assert_eq!(ime.commit("你好"), Some("你好".to_string()));
        assert!(!ime.is_composing());
        assert_eq!(ime.marked_range(), None);
    }

    #[test]
    fn cancel_clears_composition_without_commit() {
        let mut ime = ImeState::default();
        ime.set_preedit("zhong");
        ime.set_preedit("");
        assert!(!ime.is_composing());
        assert_eq!(ime.commit(""), None);
    }

    #[test]
    fn marked_range_counts_utf16_units() {
        let mut ime = ImeState::default();
        ime.set_preedit("中文😀");
        assert_eq!(ime.marked_range(), Some(0..4));
    }

    /// Regression guard: without a registered input handler GPUI detaches the Windows IME from
    /// the window whenever the terminal is focused, so Chinese input becomes impossible.
    #[test]
    fn terminal_element_registers_input_handler_when_painting() {
        let src = include_str!("element.rs");
        // Checkouts may use LF or CRLF (core.autocrlf); the guard must hold for both.
        assert_input_handler_guards(&src.replace("\r\n", "\n"));
        assert_input_handler_guards(&src.replace("\r\n", "\n").replace('\n', "\r\n"));
    }

    fn assert_input_handler_guards(src: &str) {
        let compact: String = src.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(compact.contains("window.handle_input("));
        assert!(compact.contains("TerminalInputHandler{"));
        // Split panes share one focus handle; only the input target may claim focus and IME.
        assert!(compact.contains("ifsnapshot.input_target{root=root.track_focus("));
        assert!(compact.contains("ifowns_input{window.handle_input("));
    }
}
