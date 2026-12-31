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

/// Places the shaped glyphs of a wide segment on the cell grid, without allocating.
///
/// `glyphs` yields `(byte_index, shaped_x, data)` in paint order for `text` (one char per
/// two-column slot). Each cluster is centered in its slot by its own advance (the next cluster's
/// x, or `line_width` for the last one); glyphs inside a cluster keep their relative offsets.
/// `emit` receives each glyph's slot index and its x offset inside that slot.
fn place_wide_glyphs<T>(
    text: &str,
    glyphs: impl Iterator<Item = (usize, Pixels, T)> + Clone,
    line_width: Pixels,
    cell_width: Pixels,
    mut emit: impl FnMut(usize, Pixels, T),
) {
    let span = cell_width * 2.0;
    let mut scanned = 0usize;
    let mut chars_before = 0usize;
    // (cluster byte index, cluster shaped x, slot index, centering offset)
    let mut cluster: Option<(usize, Pixels, usize, Pixels)> = None;
    let mut iter = glyphs;
    while let Some((index, x, data)) = iter.next() {
        let (_, start_x, slot, center) = match cluster {
            Some(c) if c.0 == index => c,
            _ => {
                let idx = index.min(text.len());
                if idx < scanned {
                    scanned = 0;
                    chars_before = 0;
                }
                chars_before += text
                    .get(scanned..idx)
                    .map_or(0, |between| between.chars().count());
                scanned = idx;
                let next_x = iter
                    .clone()
                    .find(|next| next.0 != index)
                    .map_or(line_width, |next| next.1);
                let c = (
                    index,
                    x,
                    chars_before,
                    ((span - (next_x - x)) / 2.0).max(px(0.0)),
                );
                cluster = Some(c);
                c
            }
        };
        emit(slot, center + (x - start_x), data);
    }
}

/// One double-width char shaped on its own font: a single glyph already centered in its slot.
#[derive(Clone, Copy, Debug, PartialEq)]
struct WideGlyph {
    font_id: FontId,
    id: GlyphId,
    is_emoji: bool,
    dx: Pixels,
    dy: Pixels,
    ascent: Pixels,
    descent: Pixels,
}

const WIDE_GLYPH_CACHE_CAP: usize = 4096;
const WIDE_GLYPH_STYLE_CAP: usize = 32;

/// Shaping results for double-width chars, reused across frames and panes so steady CJK output
/// does not re-shape every newly scrolled line. Bounded: cleared wholesale once full.
#[derive(Default)]
struct WideGlyphCache {
    /// (font, font size bits, cell width bits); the index is the style id used in `glyphs`.
    styles: Vec<(Font, u32, u32)>,
    glyphs: HashMap<(char, u32), WideGlyph>,
    /// Per-segment scratch reused across calls: (slot, glyph, color).
    scratch: Vec<(usize, WideGlyph, Hsla)>,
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
            self.glyphs.clear();
        }
        self.styles.push((font.clone(), key.0, key.1));
        (self.styles.len() - 1) as u32
    }

    fn insert(&mut self, ch: char, style: u32, glyph: WideGlyph) {
        if self.glyphs.len() >= WIDE_GLYPH_CACHE_CAP {
            self.glyphs.clear();
        }
        self.glyphs.insert((ch, style), glyph);
    }
}

thread_local! {
    static WIDE_GLYPHS: RefCell<WideGlyphCache> = RefCell::default();
}

/// The char a shaped cluster stands for, if the cluster spans exactly one char of `text`
/// (`next_index` is where the following cluster starts). Only such clusters can be cached.
fn single_char_cluster(text: &str, index: usize, next_index: usize) -> Option<char> {
    let ch = text.get(index..)?.chars().next()?;
    (index + ch.len_utf8() == next_index).then_some(ch)
}

/// Paints a run of double-width chars on two-column slots. Chars seen before are placed straight
/// from [`WideGlyphCache`]; otherwise the segment is shaped once as a whole (never per char) and
/// its single-glyph clusters are cached. Backgrounds and decorations span whole runs, so there are
/// no seams between wide cells.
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
    let mut runs = Vec::with_capacity(seg_runs.len());
    let mut decorations = Vec::with_capacity(seg_runs.len());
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
        decorations.push((
            x0,
            width,
            run.underline,
            style.underline,
            style.strikethrough,
        ));
        runs.push(TextRun {
            background_color: None,
            underline: None,
            strikethrough: None,
            ..style
        });
    }
    if runs.iter().all(|run| run.len == 0) {
        return;
    }

    let font_size = snapshot.font_size;
    WIDE_GLYPHS.with_borrow_mut(|cache| {
        let mut scratch = std::mem::take(&mut cache.scratch);
        scratch.clear();
        let mut hit = true;
        let mut slot = 0usize;
        'runs: for (run, style) in seg_runs.iter().zip(&runs) {
            let style_id = cache.style_id(&style.font, font_size, cell_width);
            for ch in run.text.chars() {
                match cache.glyphs.get(&(ch, style_id)) {
                    Some(glyph) => scratch.push((slot, *glyph, style.color)),
                    None => {
                        hit = false;
                        break 'runs;
                    }
                }
                slot += 1;
            }
        }
        if !hit {
            scratch.clear();
            shape_wide_segment(
                seg_runs,
                &runs,
                font_size,
                cell_width,
                cache,
                &mut scratch,
                window,
            );
        }

        let (ascent, descent) = scratch
            .iter()
            .fold((px(0.0), px(0.0)), |(a, d), (_, g, _)| {
                (a.max(g.ascent), d.max(g.descent))
            });
        let padding_top = (line_height - ascent - descent) / 2.0;
        let baseline_y = origin.y + padding_top + ascent;
        let span = cell_width * 2.0;
        window.paint_layer(|window| {
            for (slot, glyph, color) in &scratch {
                let glyph_origin = point(
                    origin.x + span * *slot as f32 + glyph.dx,
                    baseline_y + glyph.dy,
                );
                let _ = if glyph.is_emoji {
                    window.paint_emoji(glyph_origin, glyph.font_id, glyph.id, font_size)
                } else {
                    window.paint_glyph(glyph_origin, glyph.font_id, glyph.id, font_size, *color)
                };
            }

            let underline_y = origin.y + gpui::underline_y_offset(line_height, ascent, descent);
            let strike_y = origin.y + (ascent * 0.5 + padding_top + ascent) * 0.5;
            for (x0, width, kind, underline, strikethrough) in &decorations {
                if let Some(underline) = underline {
                    window.paint_underline(point(*x0, underline_y), *width, underline);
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
                if let Some(strikethrough) = strikethrough {
                    window.paint_strikethrough(point(*x0, strike_y), *width, strikethrough);
                }
            }
        });
        cache.scratch = scratch;
    });
}

/// Cache-miss path of [`paint_wide_segment`]: shapes the whole segment once, fills `out` with
/// every glyph on its slot and caches the clusters that are exactly one char and one glyph.
fn shape_wide_segment(
    seg_runs: &[RenderRun],
    runs: &[TextRun],
    font_size: Pixels,
    cell_width: Pixels,
    cache: &mut WideGlyphCache,
    out: &mut Vec<(usize, WideGlyph, Hsla)>,
    window: &mut Window,
) {
    let mut text = String::with_capacity(seg_runs.iter().map(|r| r.text.len()).sum());
    for run in seg_runs {
        text.push_str(&run.text);
    }
    let shaped = window
        .text_system()
        .shape_line(text.into(), font_size, runs, None);
    let text_system = window.text_system();
    let glyphs = shaped.runs.iter().flat_map(|run| {
        let font_id = run.font_id;
        run.glyphs
            .iter()
            .map(move |g| (g.index, g.position.x, (font_id, g)))
    });

    let mut run_ix = 0usize;
    let mut run_end = runs[0].len;
    let mut metrics: Option<(FontId, Pixels, Pixels)> = None;
    // Last emitted glyph's (byte index, run index), and whether its cluster had a single glyph.
    let mut pending: Option<(usize, usize, bool)> = None;
    let cache_pending = |cache: &mut WideGlyphCache,
                         out: &[(usize, WideGlyph, Hsla)],
                         pending: Option<(usize, usize, bool)>,
                         next_index: usize| {
        if let Some((index, run_ix, true)) = pending
            && let Some(ch) = single_char_cluster(&shaped.text, index, next_index)
            && let Some((_, glyph, _)) = out.last()
        {
            let style_id = cache.style_id(&runs[run_ix].font, font_size, cell_width);
            cache.insert(ch, style_id, *glyph);
        }
    };
    place_wide_glyphs(
        &shaped.text,
        glyphs,
        shaped.width,
        cell_width,
        |slot, dx, (font_id, glyph)| {
            while glyph.index >= run_end && run_ix + 1 < runs.len() {
                run_ix += 1;
                run_end += runs[run_ix].len;
            }
            match pending {
                Some((index, ix, _)) if index == glyph.index => pending = Some((index, ix, false)),
                _ => {
                    cache_pending(cache, out, pending, glyph.index);
                    pending = Some((glyph.index, run_ix, true));
                }
            }
            let (ascent, descent) = match metrics {
                Some((id, ascent, descent)) if id == font_id => (ascent, descent),
                _ => {
                    let m = (
                        text_system.ascent(font_id, font_size),
                        text_system.descent(font_id, font_size),
                    );
                    metrics = Some((font_id, m.0, m.1));
                    m
                }
            };
            out.push((
                slot,
                WideGlyph {
                    font_id,
                    id: glyph.id,
                    is_emoji: glyph.is_emoji,
                    dx,
                    dy: glyph.position.y,
                    ascent,
                    descent,
                },
                runs[run_ix].color,
            ));
        },
    );
    cache_pending(cache, out, pending, shaped.text.len());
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
    if snapshot.cursor.visible && snapshot.cursor.row < snapshot.rows.len() {
        let cx0 = origin_x + cell_width * snapshot.cursor.col as f32;
        let cy0 = origin_y + line_height * snapshot.cursor.row as f32;
        let cursor_color = snapshot.accent.opacity(0.75);
        let focused = snapshot.focus_handle.is_focused(window);
        let effective_shape = match (snapshot.cursor.shape, focused) {
            (TermCursorShape::Block, false) => TermCursorShape::HollowBlock,
            (s, _) => s,
        };
        match effective_shape {
            TermCursorShape::Block => {
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0),
                        size: size(cell_width, line_height),
                    },
                    snapshot.accent.opacity(0.45),
                ));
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
                        size: size(cell_width, px(2.0)),
                    },
                    cursor_color,
                ));
            }
            TermCursorShape::HollowBlock => {
                let t = px(1.0);
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0),
                        size: size(cell_width, t),
                    },
                    cursor_color,
                ));
                window.paint_quad(fill(
                    Bounds {
                        origin: point(cx0, cy0 + line_height - t),
                        size: size(cell_width, t),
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
                        origin: point(cx0 + cell_width - t, cy0),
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

    fn placed(text: &str, glyphs: &[(usize, f32)], line_width: f32) -> Vec<f32> {
        let mut out = Vec::new();
        place_wide_glyphs(
            text,
            glyphs.iter().map(|&(i, x)| (i, px(x), ())),
            px(line_width),
            px(8.0),
            |slot, dx, ()| out.push(16.0 * slot as f32 + f32::from(dx)),
        );
        out
    }

    // ime-caret-perf: a wide segment is shaped once; each glyph must still land centered in its
    // own two-cell slot exactly like the old per-char shaping did.
    #[test]
    fn wide_glyphs_from_one_shaped_segment_land_centered_in_their_slots() {
        // 14px CJK advance in 16px slots → 1px margin each side, no accumulated drift.
        assert_eq!(
            placed("中文字", &[(0, 0.0), (3, 14.0), (6, 28.0)], 42.0),
            vec![1.0, 17.0, 33.0]
        );
        // A 4-byte emoji wider than its slot is left-anchored; the next char still uses slot 2.
        assert_eq!(
            placed("😀中", &[(0, 0.0), (4, 20.0)], 34.0),
            vec![0.0, 17.0]
        );
        // Multi-glyph clusters keep their relative offsets and are centered by total advance.
        assert_eq!(
            placed("中文", &[(0, 0.0), (0, 6.0), (3, 14.0)], 28.0),
            vec![1.0, 7.0, 17.0]
        );
    }

    #[test]
    fn wide_segments_are_not_shaped_or_painted_per_char() {
        let src = include_str!("element.rs");
        let body = |name: &str| {
            src.split(&format!("fn {name}("))
                .nth(1)
                .and_then(|s| s.split("\nfn ").next())
                .expect("function body")
        };
        let (paint, shape) = (body("paint_wide_segment"), body("shape_wide_segment"));
        assert_eq!(
            paint.matches("shape_line(").count() + shape.matches("shape_line(").count(),
            1,
            "a wide segment must be shaped at most once, as a whole"
        );
        assert!(
            !shape.contains(".chars()") && !paint.contains(".paint(") && !shape.contains(".paint("),
            "wide glyphs must come from the cache or one shaped segment, not per-char shaping"
        );
    }

    fn glyph(id: u32) -> WideGlyph {
        WideGlyph {
            font_id: FontId(1),
            id: GlyphId(id),
            is_emoji: false,
            dx: px(1.0),
            dy: px(0.0),
            ascent: px(12.0),
            descent: px(3.0),
        }
    }

    // ime-caret-perf: the per-char cache must stay bounded and keep styles apart.
    #[test]
    fn wide_glyph_cache_is_bounded_and_keyed_by_style() {
        let mut cache = WideGlyphCache::default();
        let font = Font::default();
        let regular = cache.style_id(&font, px(14.0), px(8.0));
        let bold = cache.style_id(&font.clone().bold(), px(14.0), px(8.0));
        let zoomed = cache.style_id(&font, px(16.0), px(9.0));
        assert_eq!(cache.style_id(&font, px(14.0), px(8.0)), regular);
        assert!(regular != bold && regular != zoomed && bold != zoomed);

        cache.insert('中', regular, glyph(1));
        cache.insert('中', bold, glyph(2));
        assert_eq!(cache.glyphs[&('中', regular)].id, GlyphId(1));
        assert_eq!(cache.glyphs[&('中', bold)].id, GlyphId(2));

        for (i, ch) in ('\u{4e00}'..).take(WIDE_GLYPH_CACHE_CAP * 2).enumerate() {
            cache.insert(ch, regular, glyph(i as u32));
            assert!(cache.glyphs.len() <= WIDE_GLYPH_CACHE_CAP);
        }
        for size in 0..WIDE_GLYPH_STYLE_CAP * 2 {
            cache.style_id(&font, px(size as f32), px(8.0));
            assert!(cache.styles.len() <= WIDE_GLYPH_STYLE_CAP);
        }
    }

    // Only clusters that are exactly one char may be cached by char; a base char shaped together
    // with a combining mark / variation selector must not be.
    #[test]
    fn only_single_char_clusters_are_cacheable() {
        assert_eq!(single_char_cluster("中文", 0, 3), Some('中'));
        assert_eq!(single_char_cluster("中文", 3, 6), Some('文'));
        assert_eq!(single_char_cluster("中\u{fe0f}文", 0, 6), None);
        assert_eq!(single_char_cluster("中", 1, 3), None);
        assert_eq!(single_char_cluster("中", 3, 3), None);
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
