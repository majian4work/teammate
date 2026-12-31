//! Custom GPUI rendering for a [`crate::TermGrid`]: a `canvas()`-based element that
//! shapes/paints each visible row as colored text runs plus a cursor overlay, and wires up
//! real-time (per-keystroke) keyboard input instead of the old line-buffered `Input` + "Send"
//! composer.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    App, Bounds, CursorStyle, FocusHandle, Font, FontFallbacks, FontId, GlyphId, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Rgba, ScrollEvent, SharedString, Styled, TextAlign,
    TextRun, Window, fill, point, px, size,
};

use super::glyphs::{is_geometric_cell_glyph, paint_geometric_cell_glyph};
use super::grid::{
    GridCursor, HoveredLink, RenderRow, RenderRun, SearchMatch, SelectionRange, TermCursorShape,
    TermGrid, UnderlineKind,
};
use super::ime::{
    SharedImeState, SharedTextInputCallback, TerminalInputHandler, TextInputCallback,
};

/// Last painted cell geometry for a terminal pane, used to convert mouse pixel positions into
/// exact `(row, col)` viewport cells.
#[derive(Debug, Clone, Copy, Default)]
pub struct TerminalLayout {
    pub bounds_x: Pixels,
    pub bounds_y: Pixels,
    pub bounds_width: Pixels,
    pub bounds_height: Pixels,
    pub origin_x: Pixels,
    pub origin_y: Pixels,
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub cols: usize,
    pub rows: usize,
}

impl TerminalLayout {
    pub fn point_to_cell(&self, pos: Point<Pixels>) -> Option<(usize, usize)> {
        if self.cell_width <= px(0.0)
            || self.line_height <= px(0.0)
            || self.cols == 0
            || self.rows == 0
        {
            return None;
        }
        let col = (((pos.x - self.origin_x) / self.cell_width).floor() as isize)
            .clamp(0, self.cols.saturating_sub(1) as isize) as usize;
        let row = (((pos.y - self.origin_y) / self.line_height).floor() as isize)
            .clamp(0, self.rows.saturating_sub(1) as isize) as usize;
        Some((row, col))
    }
}

/// Visual overlays and style options passed into [`render_terminal`].
pub struct TerminalRenderOptions {
    pub font: Font,
    pub font_size: Pixels,
    pub bg: Hsla,
    pub accent: Hsla,
    /// Opaque, high-contrast cursor color (theme `foreground`). A block cursor repaints the glyph
    /// under it in `bg` so the covered character stays legible.
    pub cursor: Hsla,
    pub negotiated_size: (usize, usize),
    pub layout: Rc<Cell<TerminalLayout>>,
    pub selection: Option<SelectionRange>,
    pub search_matches: Vec<SearchMatch>,
    pub active_search_match: Option<usize>,
    pub hovered_link: Option<HoveredLink>,
    /// Optional pre-composited `(rows, virtual_display_offset)` when viewing paginated runner
    /// history above the local `TermGrid` window.
    pub rows_override: Option<(Vec<RenderRow>, usize)>,
    /// Per-pane IME composition state (painted at the cursor while composing).
    pub ime: SharedImeState,
    /// Whether this pane owns keyboard and IME input. Every visible pane shares one focus
    /// handle and GPUI routes keys/IME to the last element that claims it, so exactly one
    /// visible terminal (the selected pane) must set this.
    pub input_target: bool,
}

/// Event callback signature used by [`TerminalCallbacks`].
pub type EventCallback<E> = Box<dyn Fn(&E, &mut Window, &mut App)>;
pub type MeasuredCallback = Box<dyn Fn((usize, usize), &mut Window, &mut App)>;
type SharedMeasuredCallback = Rc<dyn Fn((usize, usize), &mut Window, &mut App)>;

/// Event callbacks wired to the terminal container.
pub struct TerminalCallbacks {
    pub on_key_down: EventCallback<KeyDownEvent>,
    pub on_mouse_down: EventCallback<MouseDownEvent>,
    pub on_mouse_up: EventCallback<MouseUpEvent>,
    pub on_mouse_move: EventCallback<MouseMoveEvent>,
    pub on_scroll: EventCallback<ScrollEvent>,
    pub on_measured: MeasuredCallback,
    /// Text committed through the platform input method (IME), to be written to the PTY.
    pub on_text_input: TextInputCallback,
}

/// Pick the best monospace terminal font from the system's installed fonts.
///
/// Prefers an installed Nerd Font (excluding proportional `"Propo"` and symbols-only faces) so
/// Starship / Powerlevel10k / Oh-My-Zsh prompts render their Powerline arrows and dev icons with
/// matching monospace cell metrics, while keeping symbol fonts and the theme's monospace family in
/// `fallbacks`.
pub fn resolve_terminal_font(default_mono: SharedString, installed_fonts: &[String]) -> Font {
    let mut primary_candidates: Vec<&String> = installed_fonts
        .iter()
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            (lower.contains("nerd font") || lower.contains("meslolgs nf"))
                && !lower.contains("propo")
                && !lower.contains("symbols")
        })
        .collect();

    // Prefer the base/regular family name (shortest, without Light/Semibold/Xlight/Bold variants),
    // and prefer explicit Term/Mono variants when multiple Nerd Fonts are installed.
    primary_candidates.sort_by_key(|name| {
        let lower = name.to_ascii_lowercase();
        let is_weight_variant = lower.contains("light")
            || lower.contains("semibold")
            || lower.contains("bold")
            || lower.contains("italic")
            || lower.contains("thin");
        let is_term_or_mono = lower.contains("term") || lower.contains("mono");
        (is_weight_variant, !is_term_or_mono, name.len())
    });

    let primary = primary_candidates
        .first()
        .map(|s| SharedString::from((*s).clone()))
        .unwrap_or_else(|| default_mono.clone());

    let mut fallback_list: Vec<String> = Vec::new();
    for name in installed_fonts {
        let lower = name.to_ascii_lowercase();
        if lower.contains("symbols nerd font") && !fallback_list.contains(name) {
            fallback_list.push(name.clone());
        }
    }
    if primary != default_mono {
        fallback_list.push(default_mono.to_string());
    }
    let fallbacks = (!fallback_list.is_empty()).then(|| FontFallbacks::from_fonts(fallback_list));

    Font {
        family: primary,
        fallbacks,
        ..Default::default()
    }
}

fn rgb_to_hsla(rgb: alacritty_terminal::vte::ansi::Rgb) -> Hsla {
    Rgba {
        r: rgb.r as f32 / 255.0,
        g: rgb.g as f32 / 255.0,
        b: rgb.b as f32 / 255.0,
        a: 1.0,
    }
    .into()
}

/// Everything the paint closure needs, captured by value since `canvas()` closures are
/// `'static` (no borrowing `&TermGrid` across prepaint/paint).
struct TerminalSnapshot {
    rows: Vec<RenderRow>,
    cursor: GridCursor,
    display_offset: usize,
    cols: usize,
    font: Font,
    font_size: Pixels,
    bg: Hsla,
    accent: Hsla,
    cursor_color: Hsla,
    negotiated_size: (usize, usize),
    focus_handle: FocusHandle,
    layout: Rc<Cell<TerminalLayout>>,
    selection: Option<SelectionRange>,
    search_matches: Vec<SearchMatch>,
    active_search_match: Option<usize>,
    hovered_link: Option<HoveredLink>,
    ime: SharedImeState,
    input_target: bool,
}

/// Render a live [`TermGrid`] as a colored terminal viewport, and wire up keyboard/mouse/resize
/// callbacks.
pub fn render_terminal(
    grid: &TermGrid,
    opts: TerminalRenderOptions,
    focus_handle: FocusHandle,
    callbacks: TerminalCallbacks,
) -> impl IntoElement {
    let (rows, cursor, display_offset) = if let Some((override_rows, v_offset)) = opts.rows_override
    {
        (
            override_rows,
            GridCursor {
                // Live cursor is off-screen while paging virtual history.
                row: usize::MAX,
                col: 0,
                visible: false,
                shape: TermCursorShape::Hidden,
            },
            v_offset,
        )
    } else {
        let (rows, cursor) = grid.snapshot_rows();
        (rows, cursor, grid.display_offset())
    };
    let pointer_cursor = opts.hovered_link.is_some();
    let snapshot = TerminalSnapshot {
        rows,
        cursor,
        display_offset,
        cols: grid.cols(),
        font: opts.font,
        font_size: opts.font_size,
        bg: opts.bg,
        accent: opts.accent,
        cursor_color: opts.cursor,
        negotiated_size: opts.negotiated_size,
        focus_handle: focus_handle.clone(),
        layout: opts.layout,
        selection: opts.selection,
        search_matches: opts.search_matches,
        active_search_match: opts.active_search_match,
        hovered_link: opts.hovered_link,
        ime: opts.ime,
        input_target: opts.input_target,
    };

    type SharedEventCb<E> = Rc<dyn Fn(&E, &mut Window, &mut App)>;
    let on_mouse_down: SharedEventCb<MouseDownEvent> = Rc::from(callbacks.on_mouse_down);
    let on_mouse_down_mid = Rc::clone(&on_mouse_down);
    let on_mouse_down_right = Rc::clone(&on_mouse_down);

    let on_mouse_up: SharedEventCb<MouseUpEvent> = Rc::from(callbacks.on_mouse_up);
    let on_mouse_up_mid = Rc::clone(&on_mouse_up);
    let on_mouse_up_right = Rc::clone(&on_mouse_up);

    let on_measured: SharedMeasuredCallback = Rc::from(callbacks.on_measured);
    let on_text_input: SharedTextInputCallback = Rc::from(callbacks.on_text_input);

    let mut root = gpui::div();
    if snapshot.input_target {
        root = root.track_focus(&focus_handle);
    }
    root.flex_1()
        .size_full()
        .min_w_0()
        .min_h_0()
        .cursor(if pointer_cursor {
            CursorStyle::PointingHand
        } else {
            CursorStyle::IBeam
        })
        .overflow_hidden()
        .on_key_down(move |ev, w, cx| (callbacks.on_key_down)(ev, w, cx))
        .on_mouse_down(MouseButton::Left, move |ev, w, cx| on_mouse_down(ev, w, cx))
        .on_mouse_down(MouseButton::Middle, move |ev, w, cx| {
            on_mouse_down_mid(ev, w, cx)
        })
        .on_mouse_down(MouseButton::Right, move |ev, w, cx| {
            on_mouse_down_right(ev, w, cx)
        })
        .on_mouse_up(MouseButton::Left, move |ev, w, cx| on_mouse_up(ev, w, cx))
        .on_mouse_up(MouseButton::Middle, move |ev, w, cx| {
            on_mouse_up_mid(ev, w, cx)
        })
        .on_mouse_up(MouseButton::Right, move |ev, w, cx| {
            on_mouse_up_right(ev, w, cx)
        })
        .on_mouse_move(move |ev, w, cx| (callbacks.on_mouse_move)(ev, w, cx))
        .on_scroll(move |ev, w, cx| (callbacks.on_scroll)(ev, w, cx))
        .child(
            gpui::canvas(
                move |_bounds, _window, _cx| (),
                move |bounds, _state, window, cx| {
                    let owns_input = owns_text_input(
                        snapshot.input_target,
                        snapshot.focus_handle.is_focused(window),
                    );
                    if !owns_input {
                        // A composition never outlives terminal focus or pane selection.
                        snapshot.ime.borrow_mut().clear();
                    }
                    let caret_bounds = paint_terminal(&snapshot, bounds, window, cx, &on_measured);
                    if owns_input {
                        window.handle_input(
                            &snapshot.focus_handle,
                            TerminalInputHandler {
                                ime: Rc::clone(&snapshot.ime),
                                caret_bounds,
                                on_text_input,
                            },
                            cx,
                        );
                    }
                },
            )
            .size_full(),
        )
}

/// Only the input-target pane, while the shared terminal focus handle is focused, may register
/// the platform input handler; otherwise IME text could land in a non-selected split pane.
fn owns_text_input(input_target: bool, focused: bool) -> bool {
    input_target && focused
}

/// A contiguous slice of a row's runs painted as one unit at `start_col`. Narrow runs are shaped
/// together (keeping kerning/ligature behavior); each wide run is its own segment so every
/// double-width glyph can be placed in its two-cell slot.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RowSegment {
    start_col: usize,
    wide: bool,
    runs: std::ops::Range<usize>,
}

fn row_segments(row: &RenderRow) -> Vec<RowSegment> {
    let mut segments: Vec<RowSegment> = Vec::new();
    let mut col = 0usize;
    for (idx, run) in row.runs.iter().enumerate() {
        match segments.last_mut() {
            Some(last) if !last.wide && !run.wide => last.runs.end = idx + 1,
            _ => segments.push(RowSegment {
                start_col: col,
                wide: run.wide,
                runs: idx..idx + 1,
            }),
        }
        col += run.cols();
    }
    segments
}

/// The grid cell under the cursor: a wide glyph spans two columns, and a cursor parked on its
/// spacer column snaps back to the glyph's first column.
struct CursorCell<'a> {
    start_col: usize,
    cols: usize,
    /// The run under the cursor (also for blank cells, whose background still matters).
    run: Option<&'a RenderRun>,
    glyph: Option<(char, &'a RenderRun)>,
}

fn cursor_cell(row: &RenderRow, col: usize) -> CursorCell<'_> {
    let mut start = 0usize;
    for run in &row.runs {
        let width = if run.wide { 2 } else { 1 };
        for ch in run.text.chars() {
            if col < start + width {
                return CursorCell {
                    start_col: start,
                    cols: width,
                    run: Some(run),
                    glyph: (!ch.is_whitespace()).then_some((ch, run)),
                };
            }
            start += width;
        }
    }
    CursorCell {
        start_col: col,
        cols: 1,
        run: None,
        glyph: None,
    }
}

impl CursorCell<'_> {
    /// Painted `(background, foreground)` of the cell; inverse video is already resolved into the
    /// run, and the palette default background paints as the terminal background.
    fn colors(&self, palette_default_bg: Hsla, term_bg: Hsla, term_fg: Hsla) -> (Hsla, Hsla) {
        let bg = self
            .run
            .map(|r| rgb_to_hsla(r.bg))
            .filter(|bg| *bg != palette_default_bg)
            .unwrap_or(term_bg);
        let fg = self.run.map(|r| rgb_to_hsla(r.fg)).unwrap_or(term_fg);
        (bg, fg)
    }
}

/// WCAG 2 contrast ratio (1.0..=21.0) between two opaque colors.
fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
    fn luminance(c: Hsla) -> f32 {
        let c = Rgba::from(c);
        let lin = |v: f32| {
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
    }
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Below this ratio against the cell background the theme caret is swapped for a cell color.
const MIN_CARET_CONTRAST: f32 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct CaretColors {
    /// Fill of a block cursor and stroke of beam / underline / hollow cursors.
    caret: Hsla,
    /// Glyph redrawn inside a block cursor.
    glyph: Hsla,
}

/// Picks cursor colors from the theme caret and the actual painted colors of the cell under it
/// (inverse video already resolved). The theme caret (near-white on dark) is kept whenever it
/// stands out from the cell; on light or inverse-video cells the best-contrasting of the cell
/// foreground and terminal background takes over, so the cursor never melts into the cell.
fn caret_colors(theme_caret: Hsla, cell_bg: Hsla, cell_fg: Hsla, term_bg: Hsla) -> CaretColors {
    let best = |candidates: &[Hsla], against: Hsla| {
        candidates
            .iter()
            .copied()
            .fold((theme_caret, 0.0f32), |(best, best_ratio), c| {
                let ratio = contrast_ratio(c, against);
                if ratio > best_ratio {
                    (c, ratio)
                } else {
                    (best, best_ratio)
                }
            })
            .0
    };
    let caret = if contrast_ratio(theme_caret, cell_bg) >= MIN_CARET_CONTRAST {
        theme_caret
    } else {
        best(&[theme_caret, cell_fg, term_bg], cell_bg)
    };
    let glyph = best(&[term_bg, cell_bg, cell_fg, theme_caret], caret);
    CaretColors { caret, glyph }
}

fn run_text_style(
    run: &RenderRun,
    snapshot: &TerminalSnapshot,
    palette_default_bg: Hsla,
    default_bg: Hsla,
) -> TextRun {
    let mut fg = rgb_to_hsla(run.fg);
    if run.dim {
        fg = fg.opacity(0.62);
    }
    let bg = rgb_to_hsla(run.bg);
    let background_color = if bg == palette_default_bg || bg == default_bg {
        None
    } else {
        Some(bg)
    };
    let mut font = snapshot.font.clone();
    if run.bold {
        font = font.bold();
    }
    if run.italic {
        font.style = gpui::FontStyle::Italic;
    }
    let underline = match run.underline {
        UnderlineKind::None => None,
        UnderlineKind::Single | UnderlineKind::Double => Some(gpui::UnderlineStyle {
            thickness: px(1.0),
            color: Some(fg),
            wavy: false,
        }),
        UnderlineKind::Wavy => Some(gpui::UnderlineStyle {
            thickness: px(1.0),
            color: Some(fg),
            wavy: true,
        }),
    };
    let strikethrough = run.strikethrough.then_some(gpui::StrikethroughStyle {
        thickness: px(1.0),
        color: Some(fg),
    });
    TextRun {
        len: run.text.len(),
        font,
        color: fg,
        background_color,
        underline,
        strikethrough,
    }
}

/// One glyph of a double-width char shaped on its own, already centered in its two-cell slot.
#[derive(Clone, Copy, Debug, PartialEq)]
struct WideGlyph {
    font_id: FontId,
    id: GlyphId,
    is_emoji: bool,
    dx: Pixels,
    dy: Pixels,
}

/// A double-width char shaped on its own: its glyphs plus the ascent/descent of that one-char
/// line layout, i.e. exactly what `ShapedLine::paint` would position it with. Metrics stay
/// per slot and are used as-is (signed, platform-defined), so a slot's baseline never depends on
/// its neighbors' fallback fonts or on how SGR splits the segment.
#[derive(Clone, Debug, PartialEq)]
struct WideSlot {
    ascent: Pixels,
    descent: Pixels,
    glyphs: Box<[WideGlyph]>,
}

/// Row-relative vertical positions of one slot, following `gpui`'s `paint_line`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SlotMetrics {
    baseline: Pixels,
    underline: Pixels,
    strikethrough: Pixels,
}

fn slot_metrics(line_height: Pixels, ascent: Pixels, descent: Pixels) -> SlotMetrics {
    let padding_top = (line_height - ascent - descent) / 2.0;
    let baseline = padding_top + ascent;
    SlotMetrics {
        baseline,
        underline: gpui::underline_y_offset(line_height, ascent, descent),
        strikethrough: (ascent * 0.5 + baseline) * 0.5,
    }
}

/// Splits `slots` (per-slot ascent/descent) into maximal runs of equal metrics, so decorations
/// are drawn seamlessly across slots that share a baseline and step only where it changes.
fn equal_metric_spans(
    slots: &[(Pixels, Pixels)],
) -> impl Iterator<Item = (std::ops::Range<usize>, (Pixels, Pixels))> + '_ {
    let mut start = 0;
    std::iter::from_fn(move || {
        let first = *slots.get(start)?;
        let len = slots[start..].iter().take_while(|m| **m == first).count();
        let span = start..start + len;
        start += len;
        Some((span, first))
    })
}

/// Entries per cache generation; at most two generations are alive. One generation covers the
/// whole CJK Unified Ideographs block (~21k chars, roughly 70 bytes each), so even random CJK
/// output stops re-shaping once warm, while total memory stays bounded at a few MiB.
const WIDE_GLYPH_GENERATION_CAP: usize = 24 * 1024;
const WIDE_GLYPH_STYLE_CAP: usize = 32;

type WideGlyphKey = (char, u32);
/// A run's decorations: (x, width, kind, underline, strikethrough, first slot, end slot).
type WideDecoration = (
    Pixels,
    Pixels,
    UnderlineKind,
    Option<gpui::UnderlineStyle>,
    Option<gpui::StrikethroughStyle>,
    usize,
    usize,
);

/// Per-char shaping results for double-width chars, reused across frames and panes so steady CJK
/// output does not re-shape every newly scrolled line.
///
/// Every wide char occupies its own slot and is shaped in isolation, so a char's glyphs never
/// depend on its neighbors: a cold segment and the same segment painted from a warm cache are
/// glyph-for-glyph identical. Bounded by two generations: when `current` fills up it becomes
/// `previous` (the old `previous` is dropped) and chars still in use are promoted back on hit, so
/// a full cache never drops everything at once.
#[derive(Default)]
struct WideGlyphCache {
    /// (font, font size bits, cell width bits); the index is the style id used in the keys.
    styles: Vec<(Font, u32, u32)>,
    current: HashMap<WideGlyphKey, WideSlot>,
    previous: HashMap<WideGlyphKey, WideSlot>,
    /// Per-segment scratch reused across calls: (slot, glyph, color).
    scratch: Vec<(usize, WideGlyph, Hsla)>,
    /// Per-segment scratch: (ascent, descent) of each slot.
    slot_metrics: Vec<(Pixels, Pixels)>,
    decorations: Vec<WideDecoration>,
}

impl WideGlyphCache {
    fn style_id(&mut self, font: &Font, font_size: Pixels, cell_width: Pixels) -> u32 {
        let key = (
            f32::from(font_size).to_bits(),
            f32::from(cell_width).to_bits(),
        );
        if let Some(ix) = self
            .styles
            .iter()
            .position(|(f, size, cw)| (*size, *cw) == key && f == font)
        {
            return ix as u32;
        }
        if self.styles.len() >= WIDE_GLYPH_STYLE_CAP {
            self.styles.clear();
            self.current.clear();
            self.previous.clear();
        }
        self.styles.push((font.clone(), key.0, key.1));
        (self.styles.len() - 1) as u32
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.current.len() + self.previous.len()
    }

    fn insert(&mut self, key: WideGlyphKey, entry: WideSlot) {
        if self.current.len() >= WIDE_GLYPH_GENERATION_CAP {
            std::mem::swap(&mut self.current, &mut self.previous);
            self.current.clear();
        }
        self.current.insert(key, entry);
    }

    /// Appends `ch` as the next slot (its glyphs and metrics) to the scratch lists, shaping `ch`
    /// on its own via `shape` only when no generation holds it. An empty layout (shaping failed)
    /// is used for this paint only and never cached, so a transient failure is retried.
    fn push_char(
        &mut self,
        ch: char,
        style: u32,
        color: Hsla,
        shape: impl FnOnce(char) -> WideSlot,
    ) {
        let slot = self.slot_metrics.len();
        let key = (ch, style);
        if !self.current.contains_key(&key) {
            let entry = match self.previous.remove(&key) {
                Some(entry) => entry,
                None => {
                    let entry = shape(ch);
                    if entry.glyphs.is_empty() {
                        self.slot_metrics.push((entry.ascent, entry.descent));
                        return;
                    }
                    entry
                }
            };
            self.insert(key, entry);
        }
        let entry = &self.current[&key];
        self.slot_metrics.push((entry.ascent, entry.descent));
        self.scratch
            .extend(entry.glyphs.iter().map(|glyph| (slot, *glyph, color)));
    }
}

thread_local! {
    static WIDE_GLYPHS: RefCell<WideGlyphCache> = RefCell::default();
}

/// Paints a run of double-width chars on two-column slots. Each char's glyphs come from
/// [`WideGlyphCache`] (shaped once per char and style, on its own, exactly like painting the cell
/// alone), so the result never depends on the cache history. Backgrounds and decorations span
/// whole runs, so there are no seams between wide cells; a fully cached segment allocates nothing.
#[allow(clippy::too_many_arguments)]
fn paint_wide_segment(
    seg_runs: &[RenderRun],
    origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    snapshot: &TerminalSnapshot,
    palette_default_bg: Hsla,
    default_bg: Hsla,
    window: &mut Window,
) {
    if seg_runs.iter().all(|run| run.text.is_empty()) {
        return;
    }
    let font_size = snapshot.font_size;
    WIDE_GLYPHS.with_borrow_mut(|cache| {
        cache.scratch.clear();
        cache.slot_metrics.clear();
        cache.decorations.clear();
        let mut col = 0usize;
        for run in seg_runs {
            let style = run_text_style(run, snapshot, palette_default_bg, default_bg);
            let x0 = origin.x + cell_width * col as f32;
            let width = cell_width * run.cols() as f32;
            col += run.cols();
            if let Some(bg) = style.background_color {
                window.paint_quad(fill(
                    Bounds {
                        origin: point(x0, origin.y),
                        size: size(width, line_height),
                    },
                    bg,
                ));
            }
            let first_slot = cache.slot_metrics.len();
            let style_id = cache.style_id(&style.font, font_size, cell_width);
            for ch in run.text.chars() {
                cache.push_char(ch, style_id, style.color, |ch| {
                    shape_wide_char(ch, &style.font, font_size, cell_width, window)
                });
            }
            cache.decorations.push((
                x0,
                width,
                run.underline,
                style.underline,
                style.strikethrough,
                first_slot,
                cache.slot_metrics.len(),
            ));
        }

        let span = cell_width * 2.0;
        window.paint_layer(|window| {
            for (slot, glyph, color) in &cache.scratch {
                let (ascent, descent) = cache.slot_metrics[*slot];
                let baseline = slot_metrics(line_height, ascent, descent).baseline;
                let glyph_origin = point(
                    origin.x + span * *slot as f32 + glyph.dx,
                    origin.y + baseline + glyph.dy,
                );
                let _ = if glyph.is_emoji {
                    window.paint_emoji(glyph_origin, glyph.font_id, glyph.id, font_size)
                } else {
                    window.paint_glyph(glyph_origin, glyph.font_id, glyph.id, font_size, *color)
                };
            }

            for (x0, width, kind, underline, strikethrough, first, end) in &cache.decorations {
                if underline.is_some() || strikethrough.is_some() {
                    let run_end = *x0 + *width;
                    for (slots, (ascent, descent)) in
                        equal_metric_spans(&cache.slot_metrics[*first..*end])
                    {
                        let left = *x0 + span * slots.start as f32;
                        let right = if first + slots.end == *end {
                            run_end
                        } else {
                            *x0 + span * slots.end as f32
                        };
                        let m = slot_metrics(line_height, ascent, descent);
                        if let Some(underline) = underline {
                            window.paint_underline(
                                point(left, origin.y + m.underline),
                                right - left,
                                underline,
                            );
                        }
                        if let Some(strikethrough) = strikethrough {
                            window.paint_strikethrough(
                                point(left, origin.y + m.strikethrough),
                                right - left,
                                strikethrough,
                            );
                        }
                    }
                }
                if *kind == UnderlineKind::Double
                    && let Some(color) = underline.as_ref().and_then(|u| u.color)
                {
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(*x0, origin.y + line_height - px(1.0)),
                            size: size(*width, px(1.0)),
                        },
                        color,
                    ));
                }
            }
        });
    });
}

/// Cache-miss path of [`paint_wide_segment`]: shapes one double-width char in isolation,
/// centers its glyphs in the two-cell slot by the char's own advance, and keeps that line
/// layout's own ascent/descent for the slot's baseline and decorations.
fn shape_wide_char(
    ch: char,
    font: &Font,
    font_size: Pixels,
    cell_width: Pixels,
    window: &mut Window,
) -> WideSlot {
    let mut buf = [0u8; 4];
    let text: &str = ch.encode_utf8(&mut buf);
    let run = TextRun {
        len: text.len(),
        font: font.clone(),
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shaped = window.text_system().shape_line(
        SharedString::from(text.to_string()),
        font_size,
        &[run],
        None,
    );
    let center = ((cell_width * 2.0 - shaped.width) / 2.0).max(px(0.0));
    WideSlot {
        ascent: shaped.ascent,
        descent: shaped.descent,
        glyphs: shaped
            .runs
            .iter()
            .flat_map(|run| run.glyphs.iter().map(move |g| (run.font_id, g)))
            .map(|(font_id, g)| WideGlyph {
                font_id,
                id: g.id,
                is_emoji: g.is_emoji,
                dx: center + g.position.x,
                dy: g.position.y,
            })
            .collect(),
    }
}

/// Paints the terminal and returns the window-space bounds of the cursor cell, which anchor the
/// IME composition text and candidate window.
fn paint_terminal(
    snapshot: &TerminalSnapshot,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
    on_measured: &SharedMeasuredCallback,
) -> Bounds<Pixels> {
    if bounds.size.width <= px(1.0) || bounds.size.height <= px(1.0) {
        return bounds;
    }

    let default_fg = rgb_to_hsla(super::palette::DEFAULT_FG);
    let palette_default_bg = rgb_to_hsla(super::palette::DEFAULT_BG);
    let default_bg = snapshot.bg;

    let probe_run = TextRun {
        len: 10,
        font: snapshot.font.clone(),
        color: default_fg,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let probe = window.text_system().shape_line(
        "MMMMMMMMMM".into(),
        snapshot.font_size,
        &[probe_run],
        None,
    );
    let cell_width = (probe.width() / 10.0).max(px(1.0));
    let line_height = (probe.ascent.abs() + probe.descent.abs())
        .ceil()
        .max(snapshot.font_size.ceil())
        .max(px(1.0));

    window.paint_quad(fill(bounds, default_bg));

    let pad_x = px(10.0);
    let pad_y = px(8.0);
    let origin_x = bounds.origin.x + pad_x;
    let origin_y = bounds.origin.y + pad_y;
    let inner_width = (bounds.size.width - pad_x * 2.0).max(cell_width);
    let inner_height = (bounds.size.height - pad_y * 2.0).max(line_height);

    let cols = ((inner_width / cell_width).floor() as isize).max(1) as usize;
    let visible_rows = ((inner_height / line_height).floor() as isize).max(1) as usize;

    snapshot.layout.set(TerminalLayout {
        bounds_x: bounds.origin.x,
        bounds_y: bounds.origin.y,
        bounds_width: bounds.size.width,
        bounds_height: bounds.size.height,
        origin_x,
        origin_y,
        cell_width,
        line_height,
        cols: snapshot.cols.min(cols).max(1),
        rows: snapshot.rows.len().min(visible_rows).max(1),
    });

    if (cols, visible_rows) != snapshot.negotiated_size {
        let cb = Rc::clone(on_measured);
        window.defer(cx, move |window, cx| {
            cb((cols, visible_rows), window, cx);
        });
    }

    // 1. Paint search match highlights (under text so text remains crisp).
    let match_bg = Hsla {
        h: 0.12,
        s: 0.85,
        l: 0.52,
        a: 0.28,
    };
    let active_match_bg = Hsla {
        h: 0.08,
        s: 0.92,
        l: 0.55,
        a: 0.55,
    };
    let display_offset = snapshot.display_offset as i32;
    for (idx, m) in snapshot.search_matches.iter().enumerate() {
        let vr = m.line + display_offset;
        if vr < 0 || vr as usize >= snapshot.rows.len() {
            continue;
        }
        let y = origin_y + line_height * vr as f32;
        let x0 = origin_x + cell_width * m.start_col as f32;
        let w = cell_width * m.end_col.saturating_sub(m.start_col).max(1) as f32;
        let color = if snapshot.active_search_match == Some(idx) {
            active_match_bg
        } else {
            match_bg
        };
        window.paint_quad(fill(
            Bounds {
                origin: point(x0, y),
                size: size(w, line_height),
            },
            color,
        ));
    }

    // 2. Paint text runs + geometric glyphs + double underlines.
    for (row_idx, row) in snapshot.rows.iter().enumerate() {
        if row.runs.is_empty() {
            continue;
        }
        let y = origin_y + line_height * row_idx as f32;
        if y > bounds.origin.y + bounds.size.height {
            break;
        }

        // Each segment is anchored at its own grid column so glyph advances that differ from the
        // cell width (CJK/emoji fallback fonts) never accumulate into drift along the row.
        for segment in row_segments(row) {
            let seg_x = origin_x + cell_width * segment.start_col as f32;
            let seg_runs = &row.runs[segment.runs];
            if segment.wide {
                paint_wide_segment(
                    seg_runs,
                    point(seg_x, y),
                    cell_width,
                    line_height,
                    snapshot,
                    palette_default_bg,
                    default_bg,
                    window,
                );
                continue;
            }

            let mut text = String::new();
            let mut runs = Vec::with_capacity(seg_runs.len());
            let mut geometric_glyphs: Vec<(usize, char, Hsla)> = Vec::new();
            let mut double_underlines: Vec<(usize, usize, Hsla)> = Vec::new();
            for run in seg_runs {
                let style = run_text_style(run, snapshot, palette_default_bg, default_bg);
                let fg = style.color;
                let run_start = text.len();
                if run.text.chars().any(is_geometric_cell_glyph) {
                    for ch in run.text.chars() {
                        if is_geometric_cell_glyph(ch) {
                            geometric_glyphs.push((text.len(), ch, fg));
                            text.push(' ');
                        } else {
                            text.push(ch);
                        }
                    }
                } else {
                    text.push_str(&run.text);
                }
                let run_len = text.len() - run_start;
                if run.underline == UnderlineKind::Double && run_len > 0 {
                    double_underlines.push((run_start, run_start + run_len, fg));
                }
                runs.push(TextRun {
                    len: run_len,
                    ..style
                });
            }

            if text.is_empty() {
                continue;
            }
            let shaped =
                window
                    .text_system()
                    .shape_line(text.into(), snapshot.font_size, &runs, None);
            let _ = shaped.paint_background(
                point(seg_x, y),
                line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
            let _ = shaped.paint(
                point(seg_x, y),
                line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );

            for (start_b, end_b, fg) in double_underlines {
                let x0 = seg_x + shaped.x_for_index(start_b);
                let x1 = seg_x + shaped.x_for_index(end_b);
                if x1 > x0 {
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(x0, y + line_height - px(1.0)),
                            size: size(x1 - x0, px(1.0)),
                        },
                        fg,
                    ));
                }
            }

            for (byte_idx, ch, fg) in geometric_glyphs {
                let x0 = seg_x + shaped.x_for_index(byte_idx);
                let x1 = seg_x + shaped.x_for_index(byte_idx + 1);
                let w = (x1 - x0).max(cell_width);
                paint_geometric_cell_glyph(ch, x0, y, w, line_height, fg, window);
            }
        }
    }

    // 3. Paint selection highlight overlay.
    if let Some(sel) = snapshot.selection {
        let sel_color = snapshot.accent.opacity(0.32);
        for row_idx in 0..snapshot.rows.len() {
            let abs_line = row_idx as i32 - display_offset;
            if let Some((c0, c1)) = sel.cols_for_line(abs_line, snapshot.cols) {
                let y = origin_y + line_height * row_idx as f32;
                let x0 = origin_x + cell_width * c0 as f32;
                let w = cell_width * (c1 - c0 + 1) as f32;
                window.paint_quad(fill(
                    Bounds {
                        origin: point(x0, y),
                        size: size(w, line_height),
                    },
                    sel_color,
                ));
            }
        }
    }

    // 4. Paint hovered clickable link underline.
    if let Some(link) = &snapshot.hovered_link
        && link.row < snapshot.rows.len()
    {
        let y = origin_y + line_height * (link.row as f32 + 1.0) - px(1.5);
        let x0 = origin_x + cell_width * link.start_col as f32;
        let w = cell_width * (link.end_col.saturating_sub(link.start_col) + 1) as f32;
        window.paint_quad(fill(
            Bounds {
                origin: point(x0, y),
                size: size(w, px(1.5)),
            },
            snapshot.accent,
        ));
    }

    // 5. Paint cursor with accurate DECSCUSR shape (unfocused Block falls back to HollowBlock).
    //    While the IME is composing, the preedit text at the caret stands in for the cursor.
    let focused = snapshot.focus_handle.is_focused(window);
    let composing = focused && snapshot.ime.borrow().is_composing();
    if snapshot.cursor.visible && !composing && snapshot.cursor.row < snapshot.rows.len() {
        let cell = cursor_cell(&snapshot.rows[snapshot.cursor.row], snapshot.cursor.col);
        let cx0 = origin_x + cell_width * cell.start_col as f32;
        let cy0 = origin_y + line_height * snapshot.cursor.row as f32;
        let span = cell_width * cell.cols as f32;
        let (cell_bg, cell_fg) = cell.colors(palette_default_bg, default_bg, default_fg);
        let CaretColors {
            caret: cursor_color,
            glyph: glyph_color,
        } = caret_colors(snapshot.cursor_color, cell_bg, cell_fg, default_bg);
        let effective_shape = match (snapshot.cursor.shape, focused) {
            (TermCursorShape::Block, false) => TermCursorShape::HollowBlock,
            (s, _) => s,
        };
        match effective_shape {
            TermCursorShape::Block => {
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0),
                        size: size(span, line_height),
                    },
                    cursor_color,
                ));
                if let Some((ch, run)) = cell.glyph {
                    let style = run_text_style(run, snapshot, palette_default_bg, default_bg);
                    if is_geometric_cell_glyph(ch) {
                        paint_geometric_cell_glyph(
                            ch,
                            cx0,
                            cy0,
                            span,
                            line_height,
                            glyph_color,
                            window,
                        );
                    } else {
                        let mut buf = [0u8; 4];
                        let glyph: &str = ch.encode_utf8(&mut buf);
                        let shaped = window.text_system().shape_line(
                            glyph.to_string().into(),
                            snapshot.font_size,
                            &[TextRun {
                                len: glyph.len(),
                                color: glyph_color,
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                                ..style
                            }],
                            None,
                        );
                        let glyph_x = if cell.cols > 1 {
                            cx0 + ((span - shaped.width()) / 2.0).max(px(0.0))
                        } else {
                            cx0
                        };
                        let _ = shaped.paint(
                            point(glyph_x, cy0),
                            line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                    }
                }
            }
            TermCursorShape::Beam => {
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0),
                        size: size(px(2.0), line_height),
                    },
                    cursor_color,
                ));
            }
            TermCursorShape::Underline => {
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0 + line_height - px(2.0)),
                        size: size(span, px(2.0)),
                    },
                    cursor_color,
                ));
            }
            TermCursorShape::HollowBlock => {
                let t = px(1.0);
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0),
                        size: size(span, t),
                    },
                    cursor_color,
                ));
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0 + line_height - t),
                        size: size(span, t),
                    },
                    cursor_color,
                ));
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0),
                        size: size(t, line_height),
                    },
                    cursor_color,
                ));
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0 + span - t, cy0),
                        size: size(t, line_height),
                    },
                    cursor_color,
                ));
            }
            TermCursorShape::Hidden => {}
        }
    }

    // 6. IME composition (preedit) text at the cursor, and the caret anchor for the candidate
    //    window. Composition is display-only: nothing reaches the PTY until the IME commits.
    //    When the live cursor is scrolled off-screen, anchor at the start of the last visible row.
    let last_row = snapshot.rows.len().saturating_sub(1);
    let (caret_row, caret_col) = if snapshot.cursor.row <= last_row {
        (
            snapshot.cursor.row,
            snapshot.cursor.col.min(cols.saturating_sub(1)),
        )
    } else {
        (last_row, 0)
    };
    let mut caret_x = origin_x + cell_width * caret_col as f32;
    let caret_y = origin_y + line_height * caret_row as f32;
    let ime = snapshot.ime.borrow();
    if ime.is_composing() && snapshot.focus_handle.is_focused(window) {
        let preedit = ime.preedit().to_string();
        let run = TextRun {
            len: preedit.len(),
            font: snapshot.font.clone(),
            color: default_fg,
            background_color: None,
            underline: Some(gpui::UnderlineStyle {
                thickness: px(1.0),
                color: Some(snapshot.accent),
                wavy: false,
            }),
            strikethrough: None,
        };
        let shaped =
            window
                .text_system()
                .shape_line(preedit.into(), snapshot.font_size, &[run], None);
        let width = shaped.width().max(cell_width);
        // Keep long compositions inside the viewport instead of clipping at the right edge.
        let max_x = (origin_x + inner_width - width).max(origin_x);
        caret_x = caret_x.min(max_x);
        window.paint_quad(fill(
            Bounds {
                origin: point(caret_x, caret_y),
                size: size(width, line_height),
            },
            default_bg,
        ));
        let _ = shaped.paint(
            point(caret_x, caret_y),
            line_height,
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }

    Bounds {
        origin: point(caret_x, caret_y),
        size: size(cell_width, line_height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_focused_input_target_owns_text_input() {
        assert!(owns_text_input(true, true));
        assert!(!owns_text_input(false, true));
        assert!(!owns_text_input(true, false));
        assert!(!owns_text_input(false, false));
    }

    fn segments_after(input: &str) -> (Vec<(usize, bool, String)>, GridCursor) {
        let mut grid = TermGrid::new(40, 3);
        grid.feed(input.as_bytes());
        let (rows, cursor) = grid.snapshot_rows();
        let row = &rows[cursor.row];
        let segs = row_segments(row)
            .into_iter()
            .map(|s| {
                let text: String = row.runs[s.runs].iter().map(|r| r.text.as_str()).collect();
                (s.start_col, s.wide, text.trim_end().to_string())
            })
            .collect();
        (segs, cursor)
    }

    // Regression (ime-caret-drift): wide glyphs must be anchored on the cell grid, so the text
    // end, the terminal cursor and the IME candidate anchor (all `cell_width * col`) coincide
    // no matter how far the fallback font's CJK advance differs from two cells.
    #[test]
    fn row_segments_anchor_wide_and_following_text_on_grid_columns() {
        for n in [1usize, 5, 10] {
            let han = "中".repeat(n);
            let (segs, cursor) = segments_after(&format!("> {han}ab"));
            assert_eq!(
                segs,
                vec![
                    (0, false, ">".to_string()),
                    (2, true, han.clone()),
                    (2 + 2 * n, false, "ab".to_string()),
                ],
                "{n} han chars"
            );
            assert_eq!(cursor.col, 2 + 2 * n + 2, "{n} han chars");
        }

        let (segs, cursor) = segments_after("a中b文c");
        let starts: Vec<(usize, bool)> = segs.iter().map(|s| (s.0, s.1)).collect();
        assert_eq!(
            starts,
            vec![(0, false), (1, true), (3, false), (4, true), (6, false)]
        );
        assert_eq!(cursor.col, 7);
    }

    #[test]
    fn wide_chars_are_shaped_only_on_their_own() {
        let src = include_str!("element.rs");
        let body = |name: &str| {
            src.split(&format!("fn {name}("))
                .nth(1)
                .and_then(|s| s.split("\nfn ").next())
                .expect("function body")
        };
        let paint = body("paint_wide_segment");
        let shape = body("shape_wide_char");
        assert!(
            !paint.contains("shape_line(") && !paint.contains(".paint("),
            "wide glyphs must come from per-char cache entries, never from shaping the segment"
        );
        assert!(shape.contains(".shape_line(") && shape.starts_with("\n    ch: char,"));
        assert!(
            !shape.contains(".ascent(") && !shape.contains(".descent(") && !paint.contains(".max("),
            "slot metrics come from the slot's own line layout, never from per-face or \
             segment-wide maxima"
        );
    }

    fn glyph(id: u32) -> WideGlyph {
        WideGlyph {
            font_id: FontId(1),
            id: GlyphId(id),
            is_emoji: false,
            dx: px(1.0),
            dy: px(0.0),
        }
    }

    fn slot(glyphs: Box<[WideGlyph]>) -> WideSlot {
        WideSlot {
            ascent: px(12.0),
            descent: px(3.0),
            glyphs,
        }
    }

    /// Per-char line metrics of a fake fallback chain: CJK, emoji and the skin-tone modifier
    /// each resolve to a different face, and the emoji face reports a negative descent the way
    /// DirectWrite does.
    fn fake_metrics(ch: char) -> (Pixels, Pixels) {
        match ch {
            '👍' => (px(15.0), px(-4.0)),
            '🏽' => (px(13.5), px(2.5)),
            _ => (px(12.0), px(3.0)),
        }
    }

    /// Fake per-char shaper: distinct, multi-glyph output per char with char-dependent offsets.
    fn fake_shape(ch: char) -> WideSlot {
        let c = ch as u32;
        let n = 1 + (c % 3) as usize;
        let (ascent, descent) = fake_metrics(ch);
        WideSlot {
            ascent,
            descent,
            glyphs: (0..n)
                .map(|i| WideGlyph {
                    id: GlyphId(c * 4 + i as u32),
                    dx: px((c % 7) as f32 + i as f32 * 3.0),
                    dy: px(-((c % 5) as f32)),
                    ..glyph(0)
                })
                .collect(),
        }
    }

    type Layout = (Vec<(usize, WideGlyph)>, Vec<(Pixels, Pixels)>);

    fn layout_with(
        cache: &mut WideGlyphCache,
        text: &str,
        style: u32,
        shaped: &mut usize,
        shape: impl Fn(char) -> WideSlot,
    ) -> Layout {
        cache.scratch.clear();
        cache.slot_metrics.clear();
        for ch in text.chars() {
            cache.push_char(ch, style, Hsla::default(), |ch| {
                *shaped += 1;
                shape(ch)
            });
        }
        (
            cache.scratch.iter().map(|(s, g, _)| (*s, *g)).collect(),
            cache.slot_metrics.clone(),
        )
    }

    fn layout(cache: &mut WideGlyphCache, text: &str, style: u32, shaped: &mut usize) -> Layout {
        layout_with(cache, text, style, shaped, fake_shape)
    }

    // ime-caret-perf P2: per-slot glyph ids and offsets must not depend on the cache history, so
    // a cold segment (e.g. emoji + skin-tone modifier + CJK) matches the same segment after its
    // chars were warmed up separately, out of order, or partly evicted.
    #[test]
    fn cold_and_warm_wide_segments_lay_out_identically_per_slot() {
        let text = "👍🏽中";
        let mut shaped = 0;
        let mut cold_cache = WideGlyphCache::default();
        let cold = layout(&mut cold_cache, text, 0, &mut shaped);
        assert_eq!(shaped, 3, "each char is shaped on its own exactly once");
        assert_eq!(
            cold.0.iter().map(|(slot, _)| *slot).max(),
            Some(2),
            "the modifier keeps its own slot"
        );

        let mut warm = WideGlyphCache::default();
        let mut n = 0;
        for part in ["中", "🏽", "👍", "中👍"] {
            layout(&mut warm, part, 0, &mut n);
        }
        let before = n;
        assert_eq!(layout(&mut warm, text, 0, &mut n), cold);
        assert_eq!(n, before, "a fully warm segment shapes nothing");

        // Push the segment's chars into the previous generation, then past it.
        for ch in ('\u{4e00}'..).take(WIDE_GLYPH_GENERATION_CAP) {
            layout(&mut warm, &ch.to_string(), 0, &mut n);
        }
        let before = n;
        assert_eq!(layout(&mut warm, text, 0, &mut n), cold);
        assert_eq!(
            n, before,
            "previous-generation hits are promoted, not re-shaped"
        );
        for ch in ('\u{5e00}'..).take(WIDE_GLYPH_GENERATION_CAP * 2) {
            layout(&mut warm, &ch.to_string(), 0, &mut n);
        }
        assert_eq!(layout(&mut warm, text, 0, &mut n), cold);
    }

    // ime-caret-perf: the per-char cache stays bounded without dropping everything at once, and
    // keeps styles apart.
    #[test]
    fn wide_glyph_cache_is_bounded_and_keyed_by_style() {
        let mut cache = WideGlyphCache::default();
        let font = Font::default();
        let regular = cache.style_id(&font, px(14.0), px(8.0));
        let bold = cache.style_id(&font.clone().bold(), px(14.0), px(8.0));
        let zoomed = cache.style_id(&font, px(16.0), px(9.0));
        assert_eq!(cache.style_id(&font, px(14.0), px(8.0)), regular);
        assert!(regular != bold && regular != zoomed && bold != zoomed);

        let mut n = 0;
        layout(&mut cache, "中", regular, &mut n);
        layout(&mut cache, "中", bold, &mut n);
        assert_eq!(n, 2, "each style misses once");
        assert!(!layout(&mut cache, "中", regular, &mut n).0.is_empty());
        layout(&mut cache, "中", bold, &mut n);
        assert_eq!(n, 2, "warm styles do not miss again");

        for ch in ('\u{4e00}'..).take(WIDE_GLYPH_GENERATION_CAP * 3) {
            cache.insert((ch, regular), slot(Box::new([glyph(1)])));
            assert!(cache.len() <= WIDE_GLYPH_GENERATION_CAP * 2);
            assert!(cache.current.len() <= WIDE_GLYPH_GENERATION_CAP);
        }
        // A generation flip keeps the most recent generation instead of starting from empty.
        assert!(cache.len() >= WIDE_GLYPH_GENERATION_CAP);

        // Overflowing the style table drops every entry: nothing keyed by a recycled style id
        // can leak glyphs shaped for another font or size.
        let last = ('\u{4e00}'..)
            .nth(WIDE_GLYPH_GENERATION_CAP * 3 - 1)
            .unwrap();
        assert!(cache.current.contains_key(&(last, regular)));
        for size in 0..WIDE_GLYPH_STYLE_CAP * 2 {
            cache.style_id(&font, px(size as f32), px(8.0));
            assert!(cache.styles.len() <= WIDE_GLYPH_STYLE_CAP);
        }
        assert_eq!(
            cache.len(),
            0,
            "old glyphs are gone after the style table resets"
        );
        let reused = cache.style_id(&font, px(14.0), px(8.0));
        let before = n;
        layout(&mut cache, "中", reused, &mut n);
        assert_eq!(n, before + 1, "a re-registered style shapes again");
    }

    // ime-caret-perf P3: a failed shape (empty layout) is painted as-is but never cached.
    #[test]
    fn empty_wide_layouts_are_not_cached() {
        let mut cache = WideGlyphCache::default();
        let mut n = 0;
        let empty = |_| slot(Box::new([]));
        let (glyphs, metrics) = layout_with(&mut cache, "中", 0, &mut n, empty);
        assert!(glyphs.is_empty());
        assert_eq!(
            metrics,
            vec![(px(12.0), px(3.0))],
            "the slot still occupies its place"
        );
        assert_eq!(cache.len(), 0);
        layout_with(&mut cache, "中", 0, &mut n, empty);
        assert_eq!(n, 2, "a failed shape is retried on the next paint");
        let (glyphs, _) = layout(&mut cache, "中", 0, &mut n);
        assert!(!glyphs.is_empty() && cache.len() == 1, "recovery is cached");
    }

    // ime-caret-perf Windows P2: every slot keeps the metrics of its own one-char line layout,
    // used as-is like `ShapedLine::paint` (a negative DirectWrite descent is not clamped), so a
    // slot's baseline and decorations do not move with neighboring fallback fonts or SGR splits.
    #[test]
    fn wide_slots_keep_their_own_line_metrics() {
        let line_height = px(20.0);
        let text = "中👍🏽中";
        let mut n = 0;
        let mut cache = WideGlyphCache::default();
        let (_, whole) = layout(&mut cache, text, 0, &mut n);
        assert_eq!(
            whole,
            text.chars().map(fake_metrics).collect::<Vec<_>>(),
            "each slot reports the metrics of its own char"
        );
        // The same chars painted as separate SGR segments, cold, in another order.
        let mut split = Vec::new();
        let mut fresh = WideGlyphCache::default();
        for part in ["中👍", "🏽", "中"] {
            split.extend(layout(&mut fresh, part, 0, &mut n).1);
        }
        assert_eq!(split, whole);

        let emoji = slot_metrics(line_height, px(15.0), px(-4.0));
        // paint_line: padding_top = (20 - 15 - (-4)) / 2 = 4.5, baseline = 4.5 + 15.
        assert_eq!(emoji.baseline, px(19.5));
        assert_eq!(
            emoji.underline,
            gpui::underline_y_offset(line_height, px(15.0), px(-4.0))
        );
        let cjk = slot_metrics(line_height, px(12.0), px(3.0));
        assert_eq!(cjk.baseline, px(14.5));
        let per_slot: Vec<_> = whole
            .iter()
            .map(|(a, d)| slot_metrics(line_height, *a, *d).baseline)
            .collect();
        assert_eq!(
            per_slot[0], per_slot[3],
            "CJK baseline is unaffected by the emoji"
        );
        assert_eq!(per_slot[0], cjk.baseline);

        let spans: Vec<_> = equal_metric_spans(&whole).map(|(r, _)| r).collect();
        assert_eq!(spans, vec![0..1, 1..2, 2..3, 3..4]);
        let same = [(px(12.0), px(3.0)); 3];
        assert_eq!(
            equal_metric_spans(&same)
                .map(|(r, _)| r)
                .collect::<Vec<_>>(),
            vec![0..3],
            "slots sharing a baseline get one seamless decoration"
        );
        assert_eq!(equal_metric_spans(&[]).count(), 0);
    }

    #[test]
    fn wide_char_cursor_tracks_backspace_and_newline() {
        // Line editors erase a wide char with two backspaces + two spaces + two backspaces.
        let (segs, cursor) = segments_after("中文\x08\x08  \x08\x08");
        assert_eq!(cursor.col, 2);
        assert_eq!(segs[0], (0, true, "中".to_string()));

        let (segs, cursor) = segments_after("中文\r\n汉x");
        assert_eq!((cursor.row, cursor.col), (1, 3));
        assert_eq!(
            segs,
            vec![(0, true, "汉".to_string()), (2, false, "x".to_string())]
        );
    }

    #[test]
    fn block_cursor_cell_covers_whole_wide_glyph() {
        let mut grid = TermGrid::new(40, 3);
        grid.feed("a中 b".as_bytes());
        let (rows, _) = grid.snapshot_rows();
        let at = |col| {
            let c = cursor_cell(&rows[0], col);
            (c.start_col, c.cols, c.glyph.map(|(ch, _)| ch))
        };
        assert_eq!(at(0), (0, 1, Some('a')));
        // Cursor on either half of a wide glyph covers both cells and repaints the glyph.
        assert_eq!(at(1), (1, 2, Some('中')));
        assert_eq!(at(2), (1, 2, Some('中')));
        assert_eq!(at(3), (3, 1, None));
        assert_eq!(at(4), (4, 1, Some('b')));
        assert_eq!(at(20), (20, 1, None));
    }

    /// Caret colors for the cell under the cursor, resolved like the paint path does.
    fn caret_at(input: &str, col: usize) -> (CaretColors, Hsla) {
        let mut grid = TermGrid::new(40, 3);
        grid.feed(input.as_bytes());
        let (rows, cursor) = grid.snapshot_rows();
        let term_bg = rgb_to_hsla(crate::palette::DEFAULT_BG);
        let cell = cursor_cell(&rows[cursor.row], col);
        let (cell_bg, cell_fg) =
            cell.colors(term_bg, term_bg, rgb_to_hsla(crate::palette::DEFAULT_FG));
        (
            caret_colors(theme_caret(), cell_bg, cell_fg, term_bg),
            cell_bg,
        )
    }

    /// Near-white Teammate Dark foreground, the theme caret on dark.
    fn theme_caret() -> Hsla {
        rgb_to_hsla(alacritty_terminal::vte::ansi::Rgb {
            r: 0xe6,
            g: 0xe9,
            b: 0xef,
        })
    }

    fn assert_legible(c: CaretColors, cell_bg: Hsla, what: &str) {
        let caret = contrast_ratio(c.caret, cell_bg);
        let glyph = contrast_ratio(c.glyph, c.caret);
        assert!(caret >= MIN_CARET_CONTRAST, "{what}: caret vs cell {caret}");
        assert!(glyph >= 4.5, "{what}: block glyph vs caret {glyph}");
    }

    #[test]
    fn caret_stays_theme_near_white_on_default_dark_cells() {
        let term_bg = rgb_to_hsla(crate::palette::DEFAULT_BG);
        for (input, col) in [
            ("ab", 0),
            ("ab", 2),
            ("a中b", 2),
            ("\x1b[48;2;40;30;90mx\x1b[0m", 0),
        ] {
            let (c, bg) = caret_at(input, col);
            assert_eq!(c.caret, theme_caret(), "{input:?}@{col}");
            assert_legible(c, bg, input);
            if bg == term_bg {
                assert_eq!(c.glyph, term_bg, "{input:?}@{col}");
            }
        }
    }

    // Regression (tmsg-21fbccfdfbbd P2): on inverse-video cells (vim visual, less status, htop
    // header) the cell background is the default foreground, so a near-white caret vanished.
    #[test]
    fn caret_switches_on_inverse_and_light_cells() {
        for (input, col) in [
            ("\x1b[7mselected\x1b[0m", 0),
            ("\x1b[7m        \x1b[0m", 3),
            ("\x1b[7m中文\x1b[0m", 1),
            ("\x1b[47;30mlight\x1b[0m", 1),
            ("\x1b[48;2;250;250;250mx\x1b[0m", 0),
            ("\x1b[43;30mwarn\x1b[0m", 0),
        ] {
            let (c, bg) = caret_at(input, col);
            assert_ne!(c.caret, theme_caret(), "{input:?}@{col}");
            assert_legible(c, bg, input);
        }
    }

    #[test]
    fn resolve_terminal_font_prefers_base_nerd_font() {
        let installed = vec![
            "DejaVu Sans Mono".to_string(),
            "Sarasa Term SC Nerd Font Light".to_string(),
            "Sarasa Term SC Nerd Font".to_string(),
            "Sarasa Term SC Nerd Font Semibold".to_string(),
        ];
        let font = resolve_terminal_font("JetBrains Mono".into(), &installed);
        assert_eq!(font.family.as_ref(), "Sarasa Term SC Nerd Font");
    }

    #[test]
    fn resolve_terminal_font_falls_back_to_default_mono() {
        let installed = vec!["DejaVu Sans Mono".to_string(), "Ubuntu Mono".to_string()];
        let font = resolve_terminal_font("JetBrains Mono".into(), &installed);
        assert_eq!(font.family.as_ref(), "JetBrains Mono");
    }
}
