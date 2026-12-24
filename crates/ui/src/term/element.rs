//! Custom GPUI rendering for a [`crate::term::TermGrid`]: a `canvas()`-based element that
//! shapes/paints each visible row as colored text runs plus a cursor overlay, and wires up
//! real-time (per-keystroke) keyboard input instead of the old line-buffered `Input` + "Send"
//! composer.
use gpui::{
    App, Bounds, FocusHandle, Font, FontFallbacks, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Pixels, Rgba, ScrollEvent,
    SharedString, Styled, TextAlign, TextRun, Window, fill, point, px, size,
};

use super::glyphs::{is_geometric_cell_glyph, paint_geometric_cell_glyph};
use super::grid::{GridCursor, RenderRow, TermGrid};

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
    font: Font,
    font_size: Pixels,
    bg: Hsla,
    negotiated_size: (usize, usize),
}

/// Render a live [`TermGrid`] as a colored terminal viewport, and wire up keyboard/mouse/resize
/// callbacks.
///
/// `on_key_down`/`on_mouse_down` should typically be built with `cx.listener(...)` by the
/// caller so they can mutate `TmateApp` state (e.g. to encode + send bytes to the PTY, or to
/// request keyboard focus). `on_measured` is invoked on every paint with the just-computed
/// `(cols, rows, cell_width, cell_height)` so the caller can detect size changes and trigger a
/// debounced `resize_terminal` request — this function itself does not track previous size.
#[allow(clippy::too_many_arguments)]
pub fn render_terminal(
    grid: &TermGrid,
    font: Font,
    font_size: Pixels,
    bg: Hsla,
    negotiated_size: (usize, usize),
    focus_handle: FocusHandle,
    on_key_down: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    on_mouse_down: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    on_scroll_wheel: impl Fn(&ScrollEvent, &mut Window, &mut App) + 'static,
    on_measured: impl Fn((usize, usize), &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (rows, cursor) = grid.snapshot_rows();
    let snapshot = TerminalSnapshot {
        rows,
        cursor,
        font,
        font_size,
        bg,
        negotiated_size,
    };

    gpui::div()
        .flex_1()
        .size_full()
        .min_w_0()
        .min_h_0()
        .track_focus(&focus_handle)
        .overflow_hidden()
        .on_key_down(on_key_down)
        .on_mouse_down(MouseButton::Left, on_mouse_down)
        .on_scroll(on_scroll_wheel)
        .child(
            gpui::canvas(
                move |_bounds, _window, _cx| (),
                move |bounds, _state, window, cx| {
                    paint_terminal(&snapshot, bounds, window, cx, on_measured);
                },
            )
            .size_full(),
        )
}

fn paint_terminal(
    snapshot: &TerminalSnapshot,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
    on_measured: impl Fn((usize, usize), &mut Window, &mut App) + 'static,
) {
    if bounds.size.width <= px(1.0) || bounds.size.height <= px(1.0) {
        return;
    }

    let default_fg = rgb_to_hsla(super::palette::DEFAULT_FG);
    let palette_default_bg = rgb_to_hsla(super::palette::DEFAULT_BG);
    let default_bg = snapshot.bg;

    // Measure a representative monospace cell by shaping a run of "M"s and dividing — avoids
    // needing a direct `FontId`/advance-width lookup API.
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
    // Only schedule a deferred resize callback when the measured cell grid actually changed —
    // avoiding unnecessary entity updates on every hover/cursor/output paint frame.
    if (cols, visible_rows) != snapshot.negotiated_size {
        window.defer(cx, move |window, cx| {
            on_measured((cols, visible_rows), window, cx);
        });
    }

    for (row_idx, row) in snapshot.rows.iter().enumerate() {
        if row.runs.is_empty() {
            continue;
        }
        let y = origin_y + line_height * row_idx as f32;
        if y > bounds.origin.y + bounds.size.height {
            break;
        }

        let mut text = String::new();
        let mut runs = Vec::with_capacity(row.runs.len());
        let mut powerline_glyphs: Vec<(usize, char, Hsla)> = Vec::new();
        for run in &row.runs {
            let fg = rgb_to_hsla(run.fg);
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
            let underline = run.underline.then_some(gpui::UnderlineStyle {
                thickness: px(1.0),
                color: Some(fg),
                wavy: false,
            });
            let strikethrough = run.strikethrough.then_some(gpui::StrikethroughStyle {
                thickness: px(1.0),
                color: Some(fg),
            });

            let run_start = text.len();
            if run.text.chars().any(is_geometric_cell_glyph) {
                for ch in run.text.chars() {
                    if is_geometric_cell_glyph(ch) {
                        powerline_glyphs.push((text.len(), ch, fg));
                        // Reserve an exact single-cell advance so background fills and subsequent
                        // columns align cleanly, while the symbol itself is drawn geometrically.
                        text.push(' ');
                    } else {
                        text.push(ch);
                    }
                }
            } else {
                text.push_str(&run.text);
            }
            let run_len = text.len() - run_start;
            runs.push(TextRun {
                len: run_len,
                font,
                color: fg,
                background_color,
                underline,
                strikethrough,
            });
        }

        if text.is_empty() {
            continue;
        }
        let shaped = window
            .text_system()
            .shape_line(text.into(), snapshot.font_size, &runs, None);
        let _ = shaped.paint_background(
            point(origin_x, y),
            line_height,
            TextAlign::Left,
            None,
            window,
            cx,
        );
        let _ = shaped.paint(
            point(origin_x, y),
            line_height,
            TextAlign::Left,
            None,
            window,
            cx,
        );

        for (byte_idx, ch, fg) in powerline_glyphs {
            let x0 = origin_x + shaped.x_for_index(byte_idx);
            let x1 = origin_x + shaped.x_for_index(byte_idx + 1);
            let w = (x1 - x0).max(cell_width);
            paint_geometric_cell_glyph(ch, x0, y, w, line_height, fg, window);
        }
    }

    if snapshot.cursor.visible && snapshot.cursor.row < snapshot.rows.len() {
        let cursor_origin = point(
            origin_x + cell_width * snapshot.cursor.col as f32,
            origin_y + line_height * snapshot.cursor.row as f32,
        );
        window.paint_quad(fill(
            Bounds {
                origin: cursor_origin,
                size: size(cell_width, line_height),
            },
            Hsla {
                h: 0.58,
                s: 0.7,
                l: 0.7,
                a: 0.45,
            },
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
