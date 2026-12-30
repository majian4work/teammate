//! Overlay terminal scrollbar geometry and zero-idle-redraw fade state machine.
//!
//! Styled after Ghostty / WezTerm: overlaid on the right edge without consuming terminal column
//! width, hidden when idle (even while scrolled up into history), fades in on scroll or
//! right-edge hover, holds briefly, then fades back out, and hides completely in alternate screen
//! mode.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Resting thumb width in pixels.
pub const SCROLLBAR_IDLE_WIDTH: f32 = 6.0;
/// Widened thumb width while hovered or dragged.
pub const SCROLLBAR_ACTIVE_WIDTH: f32 = 10.0;
/// Right-edge hover trigger zone in pixels.
pub const SCROLLBAR_HOVER_ZONE_PX: f32 = 12.0;
/// Right margin between thumb and pane edge.
pub const SCROLLBAR_MARGIN_RIGHT: f32 = 3.0;
/// Vertical margin at top and bottom of the scrollbar track.
pub const SCROLLBAR_MARGIN_Y: f32 = 4.0;
/// Minimum draggable thumb height in pixels.
pub const SCROLLBAR_MIN_THUMB_PX: f32 = 24.0;
/// Hold duration after scroll/hover stops at the bottom before fading out.
pub const SCROLLBAR_HOLD_DURATION: Duration = Duration::from_millis(1000);
/// Fade-in animation duration.
pub const SCROLLBAR_FADE_IN_DURATION: Duration = Duration::from_millis(120);
/// Fade-out animation duration.
pub const SCROLLBAR_FADE_OUT_DURATION: Duration = Duration::from_millis(240);
/// Frame interval while actively fading (~60fps). Never runs when idle.
pub const SCROLLBAR_ANIM_FRAME: Duration = Duration::from_millis(16);

/// Computed pixel geometry of the overlay scrollbar thumb within a vertical track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollbarMetrics {
    pub visible_rows: usize,
    pub total_history_lines: usize,
    pub display_offset: usize,
    pub track_height: f32,
    pub thumb_top: f32,
    pub thumb_height: f32,
}

/// Action resulting from a left-click on the scrollbar track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrackClickAction {
    /// Clicked inside the thumb; `grab_offset` is `click_y - thumb_top`.
    HitThumb { grab_offset: f32 },
    /// Clicked above the thumb -> page up (older history).
    PageUp,
    /// Clicked below the thumb -> page down (newer history).
    PageDown,
}

impl ScrollbarMetrics {
    /// Compute thumb geometry, or `None` when the scrollbar must not be displayed (alternate
    /// screen, zero scrollback history, or degenerate viewport).
    pub fn compute(
        visible_rows: usize,
        total_history_lines: usize,
        display_offset: usize,
        is_alt_screen: bool,
        track_height: f32,
    ) -> Option<Self> {
        if is_alt_screen || total_history_lines == 0 || visible_rows == 0 || track_height <= 1.0 {
            return None;
        }
        let total_lines = visible_rows.saturating_add(total_history_lines);
        let thumb_ratio = (visible_rows as f32 / total_lines as f32).clamp(0.0, 1.0);
        let min_thumb = SCROLLBAR_MIN_THUMB_PX.min(track_height);
        let thumb_height = (track_height * thumb_ratio).clamp(min_thumb, track_height);
        let scrollable_track = (track_height - thumb_height).max(0.0);
        let clamped_offset = display_offset.min(total_history_lines);
        // `display_offset == 0` is the live bottom -> thumb sits at `scrollable_track`.
        // `display_offset == total_history_lines` is the oldest top -> thumb sits at `0.0`.
        let fraction_from_top = 1.0 - (clamped_offset as f32 / total_history_lines as f32);
        let thumb_top = (scrollable_track * fraction_from_top).clamp(0.0, scrollable_track);

        Some(Self {
            visible_rows,
            total_history_lines,
            display_offset: clamped_offset,
            track_height,
            thumb_top,
            thumb_height,
        })
    }

    /// Map a dragged thumb top Y (relative to track top) back to a `display_offset`.
    pub fn offset_for_thumb_top(&self, thumb_top: f32) -> usize {
        let scrollable_track = (self.track_height - self.thumb_height).max(0.0);
        if scrollable_track <= f32::EPSILON || self.total_history_lines == 0 {
            return 0;
        }
        let clamped = thumb_top.clamp(0.0, scrollable_track);
        let fraction_from_top = clamped / scrollable_track;
        let offset = ((1.0 - fraction_from_top) * self.total_history_lines as f32).round() as usize;
        offset.min(self.total_history_lines)
    }

    /// Classify a click at `click_y` (relative to track top).
    pub fn track_click_action(&self, click_y: f32) -> TrackClickAction {
        if click_y >= self.thumb_top && click_y <= self.thumb_top + self.thumb_height {
            TrackClickAction::HitThumb {
                grab_offset: click_y - self.thumb_top,
            }
        } else if click_y < self.thumb_top {
            TrackClickAction::PageUp
        } else {
            TrackClickAction::PageDown
        }
    }
}

/// Lifecycle phase of the scrollbar fade animation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScrollbarPhase {
    Hidden,
    FadingIn { started_at: Instant, from: f32 },
    Visible,
    Holding { until: Instant },
    FadingOut { started_at: Instant, from: f32 },
}

/// Result of advancing [`ScrollbarState::tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarTick {
    /// Whether opacity or phase changed (caller should notify UI).
    pub changed: bool,
    /// Next wake delay if the animation/hold is still active; `None` means completely idle
    /// (zero timers, zero redraws).
    pub next_wake: Option<Duration>,
}

/// Per-pane overlay scrollbar interaction and fade state.
#[derive(Debug, Clone)]
pub struct ScrollbarState {
    pub hovered: bool,
    pub dragging: bool,
    pub drag_grab_offset: f32,
    pub opacity: f32,
    pub phase: ScrollbarPhase,
    pub anim_generation: u64,
}

impl Default for ScrollbarState {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollbarState {
    pub fn new() -> Self {
        Self {
            hovered: false,
            dragging: false,
            drag_grab_offset: 0.0,
            opacity: 0.0,
            phase: ScrollbarPhase::Hidden,
            anim_generation: 0,
        }
    }

    pub fn is_visible(&self) -> bool {
        self.opacity > 0.005
    }

    pub fn thumb_width(&self) -> f32 {
        if self.hovered || self.dragging {
            SCROLLBAR_ACTIVE_WIDTH
        } else {
            SCROLLBAR_IDLE_WIDTH
        }
    }

    /// Force-hide immediately when the terminal enters alternate screen mode.
    pub fn sync_alt_screen(&mut self, is_alt_screen: bool) -> bool {
        if !is_alt_screen {
            return false;
        }
        let changed = self.hovered
            || self.dragging
            || self.opacity > 0.0
            || self.phase != ScrollbarPhase::Hidden;
        if changed {
            self.hovered = false;
            self.dragging = false;
            self.drag_grab_offset = 0.0;
            self.opacity = 0.0;
            self.phase = ScrollbarPhase::Hidden;
            self.anim_generation = self.anim_generation.wrapping_add(1);
        }
        changed
    }

    /// Record scroll activity (wheel, keyboard scrollback, track click, snap-to-bottom, or thumb drag).
    /// Returns `true` if a background wake timer should be spawned/restarted.
    pub fn on_scroll_activity(
        &mut self,
        is_alt_screen: bool,
        now: Instant,
        reduced_motion: bool,
    ) -> bool {
        if is_alt_screen {
            self.sync_alt_screen(true);
            return false;
        }
        let pinned = self.hovered || self.dragging;
        self.reveal(pinned, now, reduced_motion)
    }

    /// Update right-edge hover state.
    /// Returns `(visual_changed, needs_timer)`.
    pub fn set_hovered(
        &mut self,
        hovered: bool,
        is_alt_screen: bool,
        now: Instant,
        reduced_motion: bool,
    ) -> (bool, bool) {
        if is_alt_screen {
            let changed = self.sync_alt_screen(true);
            return (changed, false);
        }
        if self.hovered == hovered {
            return (false, false);
        }
        self.hovered = hovered;
        let needs_timer = if hovered {
            self.reveal(true, now, reduced_motion)
        } else if self.dragging {
            false
        } else {
            self.start_hold(now)
        };
        (true, needs_timer)
    }

    /// Begin dragging the scrollbar thumb.
    pub fn start_drag(&mut self, grab_offset: f32, now: Instant, reduced_motion: bool) -> bool {
        self.dragging = true;
        self.hovered = true;
        self.drag_grab_offset = grab_offset;
        self.reveal(true, now, reduced_motion)
    }

    /// End dragging the scrollbar thumb.
    pub fn end_drag(&mut self, is_alt_screen: bool, now: Instant) -> bool {
        if !self.dragging {
            return false;
        }
        self.dragging = false;
        self.drag_grab_offset = 0.0;
        if is_alt_screen {
            self.sync_alt_screen(true);
            return false;
        }
        if !self.hovered {
            self.start_hold(now)
        } else {
            false
        }
    }

    /// Advance the fade/hold state machine at `now`.
    pub fn tick(
        &mut self,
        is_alt_screen: bool,
        now: Instant,
        reduced_motion: bool,
    ) -> ScrollbarTick {
        if is_alt_screen {
            let changed = self.sync_alt_screen(true);
            return ScrollbarTick {
                changed,
                next_wake: None,
            };
        }

        let pinned = self.hovered || self.dragging;

        match self.phase {
            ScrollbarPhase::Hidden => ScrollbarTick {
                changed: false,
                next_wake: None,
            },
            ScrollbarPhase::Visible => {
                if !pinned {
                    self.start_hold(now);
                    ScrollbarTick {
                        changed: false,
                        next_wake: Some(SCROLLBAR_HOLD_DURATION),
                    }
                } else {
                    ScrollbarTick {
                        changed: false,
                        next_wake: None,
                    }
                }
            }
            ScrollbarPhase::FadingIn { started_at, from } => {
                if reduced_motion {
                    self.opacity = 1.0;
                    if pinned {
                        self.phase = ScrollbarPhase::Visible;
                        return ScrollbarTick {
                            changed: true,
                            next_wake: None,
                        };
                    } else {
                        self.phase = ScrollbarPhase::Holding {
                            until: now + SCROLLBAR_HOLD_DURATION,
                        };
                        return ScrollbarTick {
                            changed: true,
                            next_wake: Some(SCROLLBAR_HOLD_DURATION),
                        };
                    }
                }
                let elapsed = now.saturating_duration_since(started_at);
                let t = (elapsed.as_secs_f32() / SCROLLBAR_FADE_IN_DURATION.as_secs_f32())
                    .clamp(0.0, 1.0);
                let next_opacity = from + (1.0 - from) * t;
                let changed = (next_opacity - self.opacity).abs() > 0.001;
                self.opacity = next_opacity;
                if t >= 1.0 {
                    self.opacity = 1.0;
                    if pinned {
                        self.phase = ScrollbarPhase::Visible;
                        ScrollbarTick {
                            changed: true,
                            next_wake: None,
                        }
                    } else {
                        self.phase = ScrollbarPhase::Holding {
                            until: now + SCROLLBAR_HOLD_DURATION,
                        };
                        ScrollbarTick {
                            changed: true,
                            next_wake: Some(SCROLLBAR_HOLD_DURATION),
                        }
                    }
                } else {
                    ScrollbarTick {
                        changed,
                        next_wake: Some(SCROLLBAR_ANIM_FRAME),
                    }
                }
            }
            ScrollbarPhase::Holding { until } => {
                if pinned {
                    self.opacity = 1.0;
                    self.phase = ScrollbarPhase::Visible;
                    return ScrollbarTick {
                        changed: false,
                        next_wake: None,
                    };
                }
                if now >= until {
                    if reduced_motion {
                        self.opacity = 0.0;
                        self.phase = ScrollbarPhase::Hidden;
                        ScrollbarTick {
                            changed: true,
                            next_wake: None,
                        }
                    } else {
                        self.phase = ScrollbarPhase::FadingOut {
                            started_at: now,
                            from: self.opacity,
                        };
                        ScrollbarTick {
                            changed: false,
                            next_wake: Some(SCROLLBAR_ANIM_FRAME),
                        }
                    }
                } else {
                    ScrollbarTick {
                        changed: false,
                        next_wake: Some(until.saturating_duration_since(now)),
                    }
                }
            }
            ScrollbarPhase::FadingOut { started_at, from } => {
                if pinned {
                    return if reduced_motion {
                        self.opacity = 1.0;
                        self.phase = ScrollbarPhase::Visible;
                        ScrollbarTick {
                            changed: true,
                            next_wake: None,
                        }
                    } else {
                        self.phase = ScrollbarPhase::FadingIn {
                            started_at: now,
                            from: self.opacity,
                        };
                        ScrollbarTick {
                            changed: false,
                            next_wake: Some(SCROLLBAR_ANIM_FRAME),
                        }
                    };
                }
                if reduced_motion {
                    self.opacity = 0.0;
                    self.phase = ScrollbarPhase::Hidden;
                    return ScrollbarTick {
                        changed: true,
                        next_wake: None,
                    };
                }
                let elapsed = now.saturating_duration_since(started_at);
                let t = (elapsed.as_secs_f32() / SCROLLBAR_FADE_OUT_DURATION.as_secs_f32())
                    .clamp(0.0, 1.0);
                let next_opacity = from * (1.0 - t);
                let changed = (next_opacity - self.opacity).abs() > 0.001;
                self.opacity = next_opacity;
                if t >= 1.0 {
                    self.opacity = 0.0;
                    self.phase = ScrollbarPhase::Hidden;
                    ScrollbarTick {
                        changed: true,
                        next_wake: None,
                    }
                } else {
                    ScrollbarTick {
                        changed,
                        next_wake: Some(SCROLLBAR_ANIM_FRAME),
                    }
                }
            }
        }
    }

    fn reveal(&mut self, pinned: bool, now: Instant, reduced_motion: bool) -> bool {
        if reduced_motion {
            self.opacity = 1.0;
            if pinned {
                self.phase = ScrollbarPhase::Visible;
                self.anim_generation = self.anim_generation.wrapping_add(1);
                return false;
            }
            return self.start_hold(now);
        }

        if self.opacity >= 0.999 {
            self.opacity = 1.0;
            if pinned {
                self.phase = ScrollbarPhase::Visible;
                self.anim_generation = self.anim_generation.wrapping_add(1);
                return false;
            }
            return self.start_hold(now);
        }

        self.phase = ScrollbarPhase::FadingIn {
            started_at: now,
            from: self.opacity,
        };
        self.anim_generation = self.anim_generation.wrapping_add(1);
        true
    }

    fn start_hold(&mut self, now: Instant) -> bool {
        if self.opacity <= 0.001 && self.phase == ScrollbarPhase::Hidden {
            return false;
        }
        self.phase = ScrollbarPhase::Holding {
            until: now + SCROLLBAR_HOLD_DURATION,
        };
        self.anim_generation = self.anim_generation.wrapping_add(1);
        true
    }
}

/// Check OS reduced-motion preference once per process (cached in `OnceLock` so `render()` never
/// touches syscalls or environment lookups).
pub fn prefers_reduced_motion() -> bool {
    static REDUCED: OnceLock<bool> = OnceLock::new();
    *REDUCED.get_or_init(detect_os_reduced_motion)
}

#[cfg(target_os = "windows")]
fn detect_os_reduced_motion() -> bool {
    // SPI_GETCLIENTAREAANIMATION = 0x1042: returns non-zero BOOL when animations are enabled.
    const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut i32,
            f_win_ini: u32,
        ) -> i32;
    }
    let mut enabled: i32 = 1;
    let ok = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &mut enabled, 0) };
    ok != 0 && enabled == 0
}

#[cfg(not(target_os = "windows"))]
fn detect_os_reduced_motion() -> bool {
    std::env::var("GTK_ENABLE_ANIMATIONS")
        .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
        || std::env::var("REDUCE_MOTION")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollbar_hidden_in_alt_screen_or_empty_history() {
        assert!(ScrollbarMetrics::compute(32, 0, 0, false, 600.0).is_none());
        assert!(ScrollbarMetrics::compute(32, 500, 0, true, 600.0).is_none());
        assert!(ScrollbarMetrics::compute(0, 500, 0, false, 600.0).is_none());
        assert!(ScrollbarMetrics::compute(32, 500, 0, false, 0.0).is_none());
    }

    #[test]
    fn thumb_geometry_and_roundtrip_drag_mapping() {
        // 40 visible rows + 160 history = 200 total -> thumb is 20% of 500px = 100px.
        let at_bottom = ScrollbarMetrics::compute(40, 160, 0, false, 500.0).unwrap();
        assert!((at_bottom.thumb_height - 100.0).abs() < 0.01);
        assert!((at_bottom.thumb_top - 400.0).abs() < 0.01);
        assert_eq!(at_bottom.offset_for_thumb_top(400.0), 0);

        let at_top = ScrollbarMetrics::compute(40, 160, 160, false, 500.0).unwrap();
        assert!((at_top.thumb_top - 0.0).abs() < 0.01);
        assert_eq!(at_top.offset_for_thumb_top(0.0), 160);

        let mid = ScrollbarMetrics::compute(40, 160, 80, false, 500.0).unwrap();
        assert!((mid.thumb_top - 200.0).abs() < 0.01);
        assert_eq!(mid.offset_for_thumb_top(200.0), 80);

        // Very large history enforces minimum thumb height.
        let huge = ScrollbarMetrics::compute(30, 100_000, 50_000, false, 600.0).unwrap();
        assert!((huge.thumb_height - SCROLLBAR_MIN_THUMB_PX).abs() < 0.01);
    }

    #[test]
    fn track_click_distinguishes_thumb_page_up_and_page_down() {
        let m = ScrollbarMetrics::compute(40, 160, 80, false, 500.0).unwrap();
        // thumb sits at [200.0, 300.0]
        assert_eq!(m.track_click_action(150.0), TrackClickAction::PageUp);
        assert_eq!(m.track_click_action(350.0), TrackClickAction::PageDown);
        assert_eq!(
            m.track_click_action(225.0),
            TrackClickAction::HitThumb { grab_offset: 25.0 }
        );
    }

    #[test]
    fn scrolled_up_without_hover_holds_then_fades_out_to_hidden() {
        let t0 = Instant::now();
        let mut st = ScrollbarState::new();
        assert!(!st.is_visible());
        assert_eq!(st.tick(false, t0, false).next_wake, None);

        // Scroll up into history (display_offset > 0) without hover -> fades in, then holds,
        // then fades out to Hidden with zero idle timers.
        assert!(st.on_scroll_activity(false, t0, false));
        assert_eq!(st.thumb_width(), SCROLLBAR_IDLE_WIDTH);
        let t1 = t0 + SCROLLBAR_FADE_IN_DURATION;
        let tick = st.tick(false, t1, false);
        assert!(tick.changed);
        assert_eq!(tick.next_wake, Some(SCROLLBAR_HOLD_DURATION));
        assert!(matches!(st.phase, ScrollbarPhase::Holding { .. }));
        assert!((st.opacity - 1.0).abs() < 0.001);

        let t2 = t1 + SCROLLBAR_HOLD_DURATION;
        let tick2 = st.tick(false, t2, false);
        assert_eq!(tick2.next_wake, Some(SCROLLBAR_ANIM_FRAME));
        assert!(matches!(st.phase, ScrollbarPhase::FadingOut { .. }));

        let t3 = t2 + SCROLLBAR_FADE_OUT_DURATION;
        let tick3 = st.tick(false, t3, false);
        assert!(tick3.changed);
        assert_eq!(tick3.next_wake, None);
        assert_eq!(st.phase, ScrollbarPhase::Hidden);
        assert_eq!(st.opacity, 0.0);
    }

    #[test]
    fn hover_cleared_while_scrolled_up_arms_hold_and_fades_out() {
        let t0 = Instant::now();
        let mut st = ScrollbarState::new();

        // Hover while scrolled up -> widens to 10px and pins Visible with zero idle timers.
        let (changed, needs_timer) = st.set_hovered(true, false, t0, false);
        assert!(changed);
        assert!(needs_timer);
        assert_eq!(st.thumb_width(), SCROLLBAR_ACTIVE_WIDTH);
        let t1 = t0 + SCROLLBAR_FADE_IN_DURATION;
        let tick = st.tick(false, t1, false);
        assert_eq!(st.phase, ScrollbarPhase::Visible);
        assert_eq!(tick.next_wake, None);

        // Pointer leaves hit zone -> immediately shrinks to 6px and arms hold timer.
        let (changed2, needs_timer2) = st.set_hovered(false, false, t1, false);
        assert!(changed2);
        assert!(needs_timer2);
        assert_eq!(st.thumb_width(), SCROLLBAR_IDLE_WIDTH);
        assert!(matches!(st.phase, ScrollbarPhase::Holding { .. }));

        let t2 = t1 + SCROLLBAR_HOLD_DURATION;
        let tick2 = st.tick(false, t2, false);
        assert!(matches!(st.phase, ScrollbarPhase::FadingOut { .. }));
        assert_eq!(tick2.next_wake, Some(SCROLLBAR_ANIM_FRAME));

        let t3 = t2 + SCROLLBAR_FADE_OUT_DURATION;
        let tick3 = st.tick(false, t3, false);
        assert_eq!(st.phase, ScrollbarPhase::Hidden);
        assert_eq!(tick3.next_wake, None);
    }

    #[test]
    fn visible_pinned_by_hover_arms_hold_timer_when_hover_cleared() {
        let t0 = Instant::now();
        let mut st = ScrollbarState::new();
        let (changed, needs_timer) = st.set_hovered(true, false, t0, true);
        assert!(changed);
        assert!(!needs_timer);
        assert_eq!(st.phase, ScrollbarPhase::Visible);
        assert_eq!(st.opacity, 1.0);
        assert_eq!(st.tick(false, t0, true).next_wake, None);

        let (changed2, needs_timer2) = st.set_hovered(false, false, t0, true);
        assert!(changed2);
        assert!(needs_timer2);
        assert!(matches!(st.phase, ScrollbarPhase::Holding { .. }));
        let tick = st.tick(false, t0 + SCROLLBAR_HOLD_DURATION, true);
        assert!(tick.changed);
        assert_eq!(st.phase, ScrollbarPhase::Hidden);
        assert_eq!(tick.next_wake, None);
    }

    #[test]
    fn reduced_motion_skips_fade_frames() {
        let t0 = Instant::now();
        let mut st = ScrollbarState::new();

        // Scroll activity with reduced_motion -> immediately opacity 1.0 in Holding, then Hidden.
        assert!(st.on_scroll_activity(false, t0, true));
        assert!(matches!(st.phase, ScrollbarPhase::Holding { .. }));
        assert_eq!(st.opacity, 1.0);

        let tick = st.tick(false, t0 + SCROLLBAR_HOLD_DURATION, true);
        assert!(tick.changed);
        assert_eq!(tick.next_wake, None);
        assert_eq!(st.phase, ScrollbarPhase::Hidden);
        assert_eq!(st.opacity, 0.0);
    }

    #[test]
    fn entering_alt_screen_immediately_hides_and_cancels_drag() {
        let t0 = Instant::now();
        let mut st = ScrollbarState::new();
        st.start_drag(10.0, t0, true);
        assert!(st.dragging);
        assert!(st.is_visible());

        assert!(st.sync_alt_screen(true));
        assert!(!st.dragging);
        assert!(!st.hovered);
        assert!(!st.is_visible());
        assert_eq!(st.phase, ScrollbarPhase::Hidden);
    }
}
