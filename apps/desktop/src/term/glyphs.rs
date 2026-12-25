//! Geometric vector/quad rendering for full-bleed terminal cell glyphs:
//! - Powerline & Powerline-Extra separators (`U+E0B0`–`U+E0BE`)
//! - Block Elements & Shades (`U+2580`–`U+259F`)
//! - Box Drawing (`U+2500`–`U+257F`, light/heavy/double/rounded)
//!
//! Drawing these three closed Unicode ranges directly against the exact `(cell_width, line_height)`
//! cell bounds avoids FreeType font-hinting height mismatches across font sizes.

use gpui::{Bounds, Hsla, PathBuilder, Pixels, Window, fill, point, px, size};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
    None,
    Light,
    Heavy,
    Double,
}

/// Returns true if `ch` should be rendered geometrically against the exact cell rectangle.
pub(crate) fn is_geometric_cell_glyph(ch: char) -> bool {
    is_powerline(ch) || is_block_element(ch) || is_box_drawing(ch)
}

fn is_powerline(ch: char) -> bool {
    matches!(
        ch,
        '\u{E0B0}'
            | '\u{E0B1}'
            | '\u{E0B2}'
            | '\u{E0B3}'
            | '\u{E0B4}'
            | '\u{E0B5}'
            | '\u{E0B6}'
            | '\u{E0B7}'
            | '\u{E0B8}'
            | '\u{E0BA}'
            | '\u{E0BC}'
            | '\u{E0BE}'
    )
}

fn is_block_element(ch: char) -> bool {
    ('\u{2580}'..='\u{259F}').contains(&ch)
}

fn is_box_drawing(ch: char) -> bool {
    box_arms(ch).is_some() || matches!(ch, '\u{256D}'..='\u{2570}')
}

/// Paint a geometric cell glyph inside `(x, y, w, h)`.
pub(crate) fn paint_geometric_cell_glyph(
    ch: char,
    x: Pixels,
    y: Pixels,
    w: Pixels,
    h: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    if is_block_element(ch) {
        paint_block_element(ch, x, y, w, h, color, window);
    } else if is_box_drawing(ch) {
        paint_box_drawing(ch, x, y, w, h, color, window);
    } else if is_powerline(ch) {
        paint_powerline(ch, x, y, w, h, color, window);
    }
}

#[inline]
fn quad(x: Pixels, y: Pixels, w: Pixels, h: Pixels, color: Hsla, window: &mut Window) {
    if w > px(0.0) && h > px(0.0) {
        window.paint_quad(fill(
            Bounds {
                origin: point(x, y),
                size: size(w, h),
            },
            color,
        ));
    }
}

fn paint_block_element(
    ch: char,
    x: Pixels,
    y: Pixels,
    w: Pixels,
    h: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    match ch {
        // Upper half block ▀
        '\u{2580}' => quad(x, y, w, h * 0.5, color, window),
        // Lower 1/8 .. 8/8 blocks ▁▂▃▄▅▆▇█
        '\u{2581}'..='\u{2588}' => {
            let eighths = (ch as u32 - 0x2580) as f32;
            let bh = h * (eighths / 8.0);
            quad(x, y + (h - bh), w, bh, color, window);
        }
        // Left 7/8 .. 1/8 blocks ▉▊▋▌▍▎▏
        '\u{2589}'..='\u{258F}' => {
            let eighths = (0x2590 - ch as u32) as f32;
            let bw = w * (eighths / 8.0);
            quad(x, y, bw, h, color, window);
        }
        // Right half block ▐
        '\u{2590}' => quad(x + w * 0.5, y, w * 0.5, h, color, window),
        // Light / medium / dark shades ░▒▓
        '\u{2591}' => quad(x, y, w, h, color.opacity(0.25), window),
        '\u{2592}' => quad(x, y, w, h, color.opacity(0.50), window),
        '\u{2593}' => quad(x, y, w, h, color.opacity(0.75), window),
        // Upper 1/8 ▔ / Right 1/8 ▕
        '\u{2594}' => quad(x, y, w, h * 0.125, color, window),
        '\u{2595}' => quad(x + w * 0.875, y, w * 0.125, h, color, window),
        // Quadrants ▖▗▘▙▚▛▜▝▞▟ (bitmask: TL=1, TR=2, BL=4, BR=8)
        '\u{2596}'..='\u{259F}' => {
            let mask: u8 = match ch {
                '\u{2596}' => 0b0100, // ▖ BL
                '\u{2597}' => 0b1000, // ▗ BR
                '\u{2598}' => 0b0001, // ▘ TL
                '\u{2599}' => 0b1101, // ▙ TL+BL+BR
                '\u{259A}' => 0b1001, // ▚ TL+BR
                '\u{259B}' => 0b0111, // ▛ TL+TR+BL
                '\u{259C}' => 0b1011, // ▜ TL+TR+BR
                '\u{259D}' => 0b0010, // ▝ TR
                '\u{259E}' => 0b0110, // ▞ TR+BL
                '\u{259F}' => 0b1110, // ▟ TR+BL+BR
                _ => 0,
            };
            let hw = w * 0.5;
            let hh = h * 0.5;
            if mask & 0b0001 != 0 {
                quad(x, y, hw, hh, color, window);
            }
            if mask & 0b0010 != 0 {
                quad(x + hw, y, w - hw, hh, color, window);
            }
            if mask & 0b0100 != 0 {
                quad(x, y + hh, hw, h - hh, color, window);
            }
            if mask & 0b1000 != 0 {
                quad(x + hw, y + hh, w - hw, h - hh, color, window);
            }
        }
        _ => {}
    }
}

/// Returns `(up, right, down, left)` stroke weights for straight/corner/T/cross/double box glyphs.
fn box_arms(ch: char) -> Option<(Arm, Arm, Arm, Arm)> {
    use Arm::{Double as D, Heavy as H, Light as L, None as N};
    Some(match ch {
        // Horizontal / vertical
        '\u{2500}' => (N, L, N, L), // ─
        '\u{2501}' => (N, H, N, H), // ━
        '\u{2502}' => (L, N, L, N), // │
        '\u{2503}' => (H, N, H, N), // ┃
        // Corners: down+right
        '\u{250C}' => (N, L, L, N), // ┌
        '\u{250D}' => (N, H, L, N), // ┍
        '\u{250E}' => (N, L, H, N), // ┎
        '\u{250F}' => (N, H, H, N), // ┏
        // Corners: down+left
        '\u{2510}' => (N, N, L, L), // ┐
        '\u{2511}' => (N, N, L, H), // ┑
        '\u{2512}' => (N, N, H, L), // ┒
        '\u{2513}' => (N, N, H, H), // ┓
        // Corners: up+right
        '\u{2514}' => (L, L, N, N), // └
        '\u{2515}' => (L, H, N, N), // ┕
        '\u{2516}' => (H, L, N, N), // ┖
        '\u{2517}' => (H, H, N, N), // ┗
        // Corners: up+left
        '\u{2518}' => (L, N, N, L), // ┘
        '\u{2519}' => (L, N, N, H), // ┙
        '\u{251A}' => (H, N, N, L), // ┚
        '\u{251B}' => (H, N, N, H), // ┛
        // T: vertical+right
        '\u{251C}' => (L, L, L, N), // ├
        '\u{251D}' => (L, H, L, N), // ┝
        '\u{251E}' => (H, L, L, N), // ┞
        '\u{251F}' => (L, L, H, N), // ┟
        '\u{2520}' => (H, L, H, N), // ┠
        '\u{2521}' => (H, H, L, N), // ┡
        '\u{2522}' => (L, H, H, N), // ┢
        '\u{2523}' => (H, H, H, N), // ┣
        // T: vertical+left
        '\u{2524}' => (L, N, L, L), // ┤
        '\u{2525}' => (L, N, L, H), // ┥
        '\u{2526}' => (H, N, L, L), // ┦
        '\u{2527}' => (L, N, H, L), // ┧
        '\u{2528}' => (H, N, H, L), // ┨
        '\u{2529}' => (H, N, L, H), // ┩
        '\u{252A}' => (L, N, H, H), // ┪
        '\u{252B}' => (H, N, H, H), // ┫
        // T: down+horizontal
        '\u{252C}' => (N, L, L, L), // ┬
        '\u{252D}' => (N, L, L, H), // ┭
        '\u{252E}' => (N, H, L, L), // ┮
        '\u{252F}' => (N, H, L, H), // ┯
        '\u{2530}' => (N, L, H, L), // ┰
        '\u{2531}' => (N, L, H, H), // ┱
        '\u{2532}' => (N, H, H, L), // ┲
        '\u{2533}' => (N, H, H, H), // ┳
        // T: up+horizontal
        '\u{2534}' => (L, L, N, L), // ┴
        '\u{2535}' => (L, L, N, H), // ┵
        '\u{2536}' => (L, H, N, L), // ┶
        '\u{2537}' => (L, H, N, H), // ┷
        '\u{2538}' => (H, L, N, L), // ┸
        '\u{2539}' => (H, L, N, H), // ┹
        '\u{253A}' => (H, H, N, L), // ┺
        '\u{253B}' => (H, H, N, H), // ┻
        // Crosses
        '\u{253C}' => (L, L, L, L), // ┼
        '\u{253D}' => (L, L, L, H), // ┽
        '\u{253E}' => (L, H, L, L), // ┾
        '\u{253F}' => (L, H, L, H), // ┿
        '\u{2540}' => (H, L, L, L), // ╀
        '\u{2541}' => (L, L, H, L), // ╁
        '\u{2542}' => (H, L, H, L), // ╂
        '\u{2543}' => (H, L, L, H), // ╃
        '\u{2544}' => (H, H, L, L), // ╄
        '\u{2545}' => (L, L, H, H), // ╅
        '\u{2546}' => (L, H, H, L), // ╆
        '\u{2547}' => (H, H, L, H), // ╇
        '\u{2548}' => (L, H, H, H), // ╈
        '\u{2549}' => (H, L, H, H), // ╉
        '\u{254A}' => (H, H, H, L), // ╊
        '\u{254B}' => (H, H, H, H), // ╋
        // Double & mixed-double lines
        '\u{2550}' => (N, D, N, D), // ═
        '\u{2551}' => (D, N, D, N), // ║
        '\u{2552}' => (N, D, L, N), // ╒
        '\u{2553}' => (N, L, D, N), // ╓
        '\u{2554}' => (N, D, D, N), // ╔
        '\u{2555}' => (N, N, L, D), // ╕
        '\u{2556}' => (N, N, D, L), // ╖
        '\u{2557}' => (N, N, D, D), // ╗
        '\u{2558}' => (L, D, N, N), // ╘
        '\u{2559}' => (D, L, N, N), // ╙
        '\u{255A}' => (D, D, N, N), // ╚
        '\u{255B}' => (L, N, N, D), // ╛
        '\u{255C}' => (D, N, N, L), // ╜
        '\u{255D}' => (D, N, N, D), // ╝
        '\u{255E}' => (L, D, L, N), // ╞
        '\u{255F}' => (D, L, D, N), // ╟
        '\u{2560}' => (D, D, D, N), // ╠
        '\u{2561}' => (L, N, L, D), // ╡
        '\u{2562}' => (D, N, D, L), // ╢
        '\u{2563}' => (D, N, D, D), // ╣
        '\u{2564}' => (N, D, L, D), // ╤
        '\u{2565}' => (N, L, D, L), // ╥
        '\u{2566}' => (N, D, D, D), // ╦
        '\u{2567}' => (L, D, N, D), // ╧
        '\u{2568}' => (D, L, N, L), // ╨
        '\u{2569}' => (D, D, N, D), // ╩
        '\u{256A}' => (L, D, L, D), // ╪
        '\u{256B}' => (D, L, D, L), // ╫
        '\u{256C}' => (D, D, D, D), // ╬
        // Half lines
        '\u{2574}' => (N, N, N, L), // ╴
        '\u{2575}' => (L, N, N, N), // ╵
        '\u{2576}' => (N, L, N, N), // ╶
        '\u{2577}' => (N, N, L, N), // ╷
        '\u{2578}' => (N, N, N, H), // ╸
        '\u{2579}' => (H, N, N, N), // ╹
        '\u{257A}' => (N, H, N, N), // ╺
        '\u{257B}' => (N, N, H, N), // ╻
        '\u{257C}' => (N, H, N, L), // ╼
        '\u{257D}' => (L, N, H, N), // ╽
        '\u{257E}' => (N, L, N, H), // ╾
        '\u{257F}' => (H, N, L, N), // ╿
        _ => return None,
    })
}

fn paint_box_drawing(
    ch: char,
    x: Pixels,
    y: Pixels,
    w: Pixels,
    h: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    let light_t = px((f32::from(h) * 0.06).round().clamp(1.0, 2.0));
    let heavy_t = px((f32::from(light_t) * 2.0).max(2.0));
    let cx = x + (w * 0.5).floor();
    let cy = y + (h * 0.5).floor();

    // Rounded corners ╭ ╮ ╯ ╰
    if matches!(ch, '\u{256D}'..='\u{2570}') {
        const K: f32 = 0.552_284_8;
        let rx = (w * 0.5).min(h * 0.5);
        let ry = rx;
        let mut b = PathBuilder::stroke(light_t);
        match ch {
            '\u{256D}' => {
                // ╭ down + right
                b.move_to(point(cx, y + h));
                b.line_to(point(cx, cy + ry));
                b.cubic_bezier_to(
                    point(cx + rx, cy),
                    point(cx, cy + ry * (1.0 - K)),
                    point(cx + rx * (1.0 - K), cy),
                );
                b.line_to(point(x + w, cy));
            }
            '\u{256E}' => {
                // ╮ down + left
                b.move_to(point(x, cy));
                b.line_to(point(cx - rx, cy));
                b.cubic_bezier_to(
                    point(cx, cy + ry),
                    point(cx - rx * (1.0 - K), cy),
                    point(cx, cy + ry * (1.0 - K)),
                );
                b.line_to(point(cx, y + h));
            }
            '\u{256F}' => {
                // ╯ up + left
                b.move_to(point(x, cy));
                b.line_to(point(cx - rx, cy));
                b.cubic_bezier_to(
                    point(cx, cy - ry),
                    point(cx - rx * (1.0 - K), cy),
                    point(cx, cy - ry * (1.0 - K)),
                );
                b.line_to(point(cx, y));
            }
            '\u{2570}' => {
                // ╰ up + right
                b.move_to(point(cx, y));
                b.line_to(point(cx, cy - ry));
                b.cubic_bezier_to(
                    point(cx + rx, cy),
                    point(cx, cy - ry * (1.0 - K)),
                    point(cx + rx * (1.0 - K), cy),
                );
                b.line_to(point(x + w, cy));
            }
            _ => {}
        }
        if let Ok(path) = b.build() {
            window.paint_path(path, color);
        }
        return;
    }

    let Some((up, right, down, left)) = box_arms(ch) else {
        return;
    };

    let thick = |arm: Arm| match arm {
        Arm::Heavy => heavy_t,
        Arm::Light | Arm::Double => light_t,
        Arm::None => px(0.0),
    };
    let dbl_gap = (light_t * 1.5).round().max(px(1.5));

    // Horizontal center overlap so corners/T-junctions never show a 1px notch.
    let v_max = thick(up).max(thick(down));
    let h_max = thick(left).max(thick(right));
    let half_v = (v_max * 0.5).floor();
    let half_h = (h_max * 0.5).floor();

    let draw_v = |arm: Arm, y0: Pixels, y1: Pixels, window: &mut Window| match arm {
        Arm::None => {}
        Arm::Light | Arm::Heavy => {
            let t = thick(arm);
            quad(cx - (t * 0.5).floor(), y0, t, y1 - y0, color, window);
        }
        Arm::Double => {
            quad(cx - dbl_gap, y0, light_t, y1 - y0, color, window);
            quad(cx + dbl_gap - light_t, y0, light_t, y1 - y0, color, window);
        }
    };
    let draw_h = |arm: Arm, x0: Pixels, x1: Pixels, window: &mut Window| match arm {
        Arm::None => {}
        Arm::Light | Arm::Heavy => {
            let t = thick(arm);
            quad(x0, cy - (t * 0.5).floor(), x1 - x0, t, color, window);
        }
        Arm::Double => {
            quad(x0, cy - dbl_gap, x1 - x0, light_t, color, window);
            quad(x0, cy + dbl_gap - light_t, x1 - x0, light_t, color, window);
        }
    };

    if up != Arm::None {
        let end_y = if up == Arm::Double {
            cy + dbl_gap
        } else {
            cy + (h_max - half_h).max(px(1.0))
        };
        draw_v(up, y, end_y, window);
    }
    if down != Arm::None {
        let start_y = if down == Arm::Double {
            cy - dbl_gap
        } else {
            cy - half_h
        };
        draw_v(down, start_y, y + h, window);
    }
    if left != Arm::None {
        let end_x = if left == Arm::Double {
            cx + dbl_gap
        } else {
            cx + (v_max - half_v).max(px(1.0))
        };
        draw_h(left, x, end_x, window);
    }
    if right != Arm::None {
        let start_x = if right == Arm::Double {
            cx - dbl_gap
        } else {
            cx - half_v
        };
        draw_h(right, start_x, x + w, window);
    }
}

fn paint_powerline(
    ch: char,
    x: Pixels,
    y: Pixels,
    w: Pixels,
    h: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    // Cubic Bézier kappa for quarter-ellipse approximation: 4/3 * (sqrt(2) - 1).
    const K: f32 = 0.552_284_8;
    let half_h = h * 0.5;
    let stroke_w = px((f32::from(h) * 0.065).clamp(1.0, 2.0));
    let mut b = match ch {
        '\u{E0B1}' | '\u{E0B3}' | '\u{E0B5}' | '\u{E0B7}' => PathBuilder::stroke(stroke_w),
        _ => PathBuilder::fill(),
    };

    match ch {
        '\u{E0B0}' => {
            b.move_to(point(x, y));
            b.line_to(point(x + w, y + half_h));
            b.line_to(point(x, y + h));
            b.close();
        }
        '\u{E0B1}' => {
            b.move_to(point(x, y));
            b.line_to(point(x + w, y + half_h));
            b.line_to(point(x, y + h));
        }
        '\u{E0B2}' => {
            b.move_to(point(x + w, y));
            b.line_to(point(x, y + half_h));
            b.line_to(point(x + w, y + h));
            b.close();
        }
        '\u{E0B3}' => {
            b.move_to(point(x + w, y));
            b.line_to(point(x, y + half_h));
            b.line_to(point(x + w, y + h));
        }
        '\u{E0B4}' | '\u{E0B5}' => {
            b.move_to(point(x, y));
            b.cubic_bezier_to(
                point(x + w, y + half_h),
                point(x + w * K, y),
                point(x + w, y + half_h * (1.0 - K)),
            );
            b.cubic_bezier_to(
                point(x, y + h),
                point(x + w, y + half_h * (1.0 + K)),
                point(x + w * K, y + h),
            );
            if ch == '\u{E0B4}' {
                b.close();
            }
        }
        '\u{E0B6}' | '\u{E0B7}' => {
            b.move_to(point(x + w, y));
            b.cubic_bezier_to(
                point(x, y + half_h),
                point(x + w * (1.0 - K), y),
                point(x, y + half_h * (1.0 - K)),
            );
            b.cubic_bezier_to(
                point(x + w, y + h),
                point(x, y + half_h * (1.0 + K)),
                point(x + w * (1.0 - K), y + h),
            );
            if ch == '\u{E0B6}' {
                b.close();
            }
        }
        '\u{E0B8}' => {
            b.move_to(point(x, y));
            b.line_to(point(x + w, y + h));
            b.line_to(point(x, y + h));
            b.close();
        }
        '\u{E0BA}' => {
            b.move_to(point(x + w, y));
            b.line_to(point(x + w, y + h));
            b.line_to(point(x, y + h));
            b.close();
        }
        '\u{E0BC}' => {
            b.move_to(point(x, y));
            b.line_to(point(x + w, y));
            b.line_to(point(x, y + h));
            b.close();
        }
        '\u{E0BE}' => {
            b.move_to(point(x, y));
            b.line_to(point(x + w, y));
            b.line_to(point(x + w, y + h));
            b.close();
        }
        _ => return,
    }

    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_powerline_blocks_and_box_drawing() {
        for ch in [
            '\u{E0B0}', '\u{E0B4}', '\u{E0B6}', '\u{2580}', '\u{2588}', '\u{2591}', '\u{2592}',
            '\u{2593}', '\u{259F}', '─', '│', '┌', '┘', '┼', '╭', '╯', '═', '╬',
        ] {
            assert!(
                is_geometric_cell_glyph(ch),
                "expected {ch:?} to be rendered geometrically"
            );
        }
        assert!(!is_geometric_cell_glyph('A'));
        assert!(!is_geometric_cell_glyph('中'));
    }
}
