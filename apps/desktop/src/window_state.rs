//! Multi-monitor window bounds & display persistence (`tmate/window-state.conf`).
//!
//! Saves the window's restore bounds, mode (`windowed` / `maximized` / `fullscreen`),
//! and stable `PlatformDisplay::uuid()` so Teammate reopens on the exact monitor and
//! position where the user left it, with automatic fallback to the primary display if
//! an external monitor was disconnected or bounds fell off-screen.

use gpui_kit::{
    App, Bounds, DisplayId, Pixels, Point, Size, Window, WindowBounds, point, px, size,
};
use std::path::PathBuf;

pub const DEFAULT_WINDOW_WIDTH: f32 = 1360.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 860.0;
pub const MIN_WINDOW_WIDTH: f32 = 760.0;
pub const MIN_WINDOW_HEIGHT: f32 = 480.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Windowed,
    Maximized,
    Fullscreen,
}

impl WindowMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Windowed => "windowed",
            Self::Maximized => "maximized",
            Self::Fullscreen => "fullscreen",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw.trim() {
            "maximized" => Self::Maximized,
            "fullscreen" => Self::Fullscreen,
            _ => Self::Windowed,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PersistedWindowState {
    pub display_uuid: Option<String>,
    pub mode: WindowMode,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl PersistedWindowState {
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= 200.0
            && self.height >= 200.0
    }

    fn serialize(&self) -> String {
        let mut out = format!(
            "mode={}\nx={:.1}\ny={:.1}\nwidth={:.1}\nheight={:.1}\n",
            self.mode.as_str(),
            self.x,
            self.y,
            self.width,
            self.height
        );
        if let Some(uuid) = self.display_uuid.as_deref().filter(|s| !s.is_empty()) {
            out.push_str(&format!("display_uuid={uuid}\n"));
        }
        out
    }

    fn parse(raw: &str) -> Option<Self> {
        let mut display_uuid: Option<String> = None;
        let mut mode = WindowMode::Windowed;
        let mut x: Option<f32> = None;
        let mut y: Option<f32> = None;
        let mut width: Option<f32> = None;
        let mut height: Option<f32> = None;

        for line in raw.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("display_uuid=") {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    display_uuid = Some(trimmed.to_string());
                }
            } else if let Some(v) = line.strip_prefix("mode=") {
                mode = WindowMode::parse(v);
            } else if let Some(v) = line.strip_prefix("x=") {
                x = v.trim().parse::<f32>().ok();
            } else if let Some(v) = line.strip_prefix("y=") {
                y = v.trim().parse::<f32>().ok();
            } else if let Some(v) = line.strip_prefix("width=") {
                width = v.trim().parse::<f32>().ok();
            } else if let Some(v) = line.strip_prefix("height=") {
                height = v.trim().parse::<f32>().ok();
            }
        }

        let state = Self {
            display_uuid,
            mode,
            x: x?,
            y: y?,
            width: width?,
            height: height?,
        };
        state.is_valid().then_some(state)
    }
}

pub fn window_state_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("tmate/window-state.conf"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home).join(".config/tmate/window-state.conf"));
    }
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.is_empty()
    {
        return Some(PathBuf::from(appdata).join("tmate/window-state.conf"));
    }
    None
}

pub fn load_window_state() -> Option<PersistedWindowState> {
    let path = window_state_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    PersistedWindowState::parse(&raw)
}

pub fn save_window_state(state: &PersistedWindowState) {
    if !state.is_valid() {
        return;
    }
    let Some(path) = window_state_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, state.serialize());
}

pub fn capture_window_state(window: &Window, cx: &App) -> Option<PersistedWindowState> {
    let wb = window.window_bounds();
    let (mode, bounds) = match wb {
        WindowBounds::Windowed(b) => (WindowMode::Windowed, b),
        WindowBounds::Maximized(b) => (WindowMode::Maximized, b),
        WindowBounds::Fullscreen(b) => (WindowMode::Fullscreen, b),
    };
    let display_uuid = window
        .display(cx)
        .and_then(|d| d.uuid().ok())
        .map(|u| u.to_string());
    let state = PersistedWindowState {
        display_uuid,
        mode,
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
    };
    state.is_valid().then_some(state)
}

#[derive(Debug, Clone)]
struct DisplayDescriptor {
    id: Option<DisplayId>,
    uuid: Option<String>,
    bounds: Bounds<Pixels>,
    is_primary: bool,
}

fn bounds_centered_on(display_bounds: Bounds<Pixels>, win_size: Size<Pixels>) -> Bounds<Pixels> {
    let max_w = f32::from(display_bounds.size.width).max(MIN_WINDOW_WIDTH);
    let max_h = f32::from(display_bounds.size.height).max(MIN_WINDOW_HEIGHT);
    let w = f32::from(win_size.width).clamp(MIN_WINDOW_WIDTH, max_w);
    let h = f32::from(win_size.height).clamp(MIN_WINDOW_HEIGHT, max_h);
    let x = f32::from(display_bounds.origin.x)
        + ((f32::from(display_bounds.size.width) - w) * 0.5).max(0.0);
    let y = f32::from(display_bounds.origin.y)
        + ((f32::from(display_bounds.size.height) - h) * 0.5).max(0.0);
    Bounds {
        origin: Point::new(px(x), px(y)),
        size: size(px(w), px(h)),
    }
}

fn bounds_intersects_display(win: Bounds<Pixels>, disp: Bounds<Pixels>) -> bool {
    let win_left = f32::from(win.origin.x);
    let win_top = f32::from(win.origin.y);
    let win_right = win_left + f32::from(win.size.width);
    let win_bottom = win_top + f32::from(win.size.height);

    let disp_left = f32::from(disp.origin.x);
    let disp_top = f32::from(disp.origin.y);
    let disp_right = disp_left + f32::from(disp.size.width);
    let disp_bottom = disp_top + f32::from(disp.size.height);

    let overlap_w = win_right.min(disp_right) - win_left.max(disp_left);
    let overlap_h = win_bottom.min(disp_bottom) - win_top.max(disp_top);
    overlap_w >= 80.0 && overlap_h >= 60.0
}

fn wrap_mode(mode: WindowMode, bounds: Bounds<Pixels>) -> WindowBounds {
    match mode {
        WindowMode::Windowed => WindowBounds::Windowed(bounds),
        WindowMode::Maximized => WindowBounds::Maximized(bounds),
        WindowMode::Fullscreen => WindowBounds::Fullscreen(bounds),
    }
}

fn resolve_placement_from_displays(
    saved: Option<&PersistedWindowState>,
    displays: &[DisplayDescriptor],
) -> (Option<DisplayId>, WindowBounds) {
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first());

    if let Some(st) = saved.filter(|s| s.is_valid()) {
        let saved_bounds = Bounds {
            origin: point(px(st.x), px(st.y)),
            size: size(
                px(st.width.max(MIN_WINDOW_WIDTH)),
                px(st.height.max(MIN_WINDOW_HEIGHT)),
            ),
        };

        // 1. Prefer exact display match by persistent UUID.
        if let Some(saved_uuid) = st.display_uuid.as_deref()
            && let Some(matched) = displays
                .iter()
                .find(|d| d.uuid.as_deref() == Some(saved_uuid))
        {
            let target_bounds = if bounds_intersects_display(saved_bounds, matched.bounds) {
                saved_bounds
            } else {
                bounds_centered_on(matched.bounds, saved_bounds.size)
            };
            return (matched.id, wrap_mode(st.mode, target_bounds));
        }

        // 2. Fallback: match whichever display currently contains the saved bounds
        //    (covers displays whose OS UUID is unavailable).
        if st.display_uuid.is_none()
            && let Some(matched) = displays
                .iter()
                .find(|d| bounds_intersects_display(saved_bounds, d.bounds))
        {
            return (matched.id, wrap_mode(st.mode, saved_bounds));
        }

        // 3. Saved display was disconnected: reopen safely centered on primary display,
        //    preserving saved size (clamped to primary) and maximized/windowed mode.
        if let Some(prim) = primary {
            let max_w = f32::from(prim.bounds.size.width) * 0.9;
            let max_h = f32::from(prim.bounds.size.height) * 0.9;
            let clamped_size = size(
                px(st
                    .width
                    .clamp(MIN_WINDOW_WIDTH, max_w.max(MIN_WINDOW_WIDTH))),
                px(st
                    .height
                    .clamp(MIN_WINDOW_HEIGHT, max_h.max(MIN_WINDOW_HEIGHT))),
            );
            return (
                prim.id,
                wrap_mode(st.mode, bounds_centered_on(prim.bounds, clamped_size)),
            );
        }
    }

    // Default first-run placement: centered on primary display at 1360x860 (clamped to 85%).
    let mut default_size = size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT));
    if let Some(prim) = primary {
        default_size.width = default_size.width.min(prim.bounds.size.width * 0.85);
        default_size.height = default_size.height.min(prim.bounds.size.height * 0.85);
        return (
            prim.id,
            WindowBounds::Windowed(bounds_centered_on(prim.bounds, default_size)),
        );
    }

    (
        None,
        WindowBounds::Windowed(Bounds {
            origin: point(px(80.0), px(60.0)),
            size: default_size,
        }),
    )
}

pub fn resolve_initial_window_placement(cx: &App) -> (Option<DisplayId>, WindowBounds) {
    let primary_id = cx.primary_display().map(|d| d.id());
    let displays: Vec<DisplayDescriptor> = cx
        .displays()
        .into_iter()
        .map(|d| {
            let id = d.id();
            DisplayDescriptor {
                id: Some(id),
                uuid: d.uuid().ok().map(|u| u.to_string()),
                bounds: d.bounds(),
                is_primary: primary_id == Some(id),
            }
        })
        .collect();
    let saved = load_window_state();
    resolve_placement_from_displays(saved.as_ref(), &displays)
}

fn needs_size_reconcile(expected: Size<Pixels>, actual: Size<Pixels>) -> bool {
    (f32::from(actual.width) - f32::from(expected.width)).abs() > 2.0
        || (f32::from(actual.height) - f32::from(expected.height)).abs() > 2.0
}

#[cfg(target_os = "windows")]
fn resize_hwnd_sync(window: &Window, expected_size: Size<Pixels>) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;

    unsafe extern "system" {
        fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
        fn GetClientRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
        fn SetWindowPos(
            hwnd: *mut c_void,
            hwnd_insert_after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return false;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return false;
    };
    let hwnd = win32.hwnd.get() as *mut c_void;
    let mut wr = Rect::default();
    let mut cr = Rect::default();
    let scale = window.scale_factor();
    if scale <= 0.0 || !scale.is_finite() {
        return false;
    }
    unsafe {
        if GetWindowRect(hwnd, &mut wr) == 0 || GetClientRect(hwnd, &mut cr) == 0 {
            return false;
        }
        let frame_w = (wr.right - wr.left) - (cr.right - cr.left);
        let frame_h = (wr.bottom - wr.top) - (cr.bottom - cr.top);
        let target_w = (f32::from(expected_size.width) * scale).round() as i32 + frame_w;
        let target_h = (f32::from(expected_size.height) * scale).round() as i32 + frame_h;
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            target_w,
            target_h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        ) != 0
    }
}

/// Guards against Windows mixed-DPI initial placement where `CreateWindowExW` or
/// `ShowWindow` fires `WM_DPICHANGED` on a secondary monitor and scales the
/// requested logical size a second time by `target_dpi / primary_dpi`.
pub fn schedule_initial_size_reconcile(expected: WindowBounds, window: &mut Window, cx: &mut App) {
    let WindowBounds::Windowed(expected_bounds) = expected else {
        return;
    };
    let expected_size = expected_bounds.size;

    if let WindowBounds::Windowed(actual) = window.window_bounds()
        && needs_size_reconcile(expected_size, actual.size)
    {
        // Resize synchronously before `show_initially()` paints and calls `ShowWindow`
        // so the window never visibly flashes at the double-scaled size.
        #[cfg(target_os = "windows")]
        let synced = resize_hwnd_sync(window, expected_size);
        #[cfg(not(target_os = "windows"))]
        let synced = false;
        if !synced {
            window.resize(expected_size);
        }
    }

    let bg = cx.background_executor().clone();
    window
        .spawn(cx, async move |cx| {
            bg.timer(std::time::Duration::from_millis(120)).await;
            let _ = cx.update(|window, _| {
                if let WindowBounds::Windowed(actual) = window.window_bounds()
                    && needs_size_reconcile(expected_size, actual.size)
                {
                    window.resize(expected_size);
                }
            });
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_disp(uuid: &str, x: f32, y: f32, w: f32, h: f32, is_primary: bool) -> DisplayDescriptor {
        DisplayDescriptor {
            id: None,
            uuid: Some(uuid.to_string()),
            bounds: Bounds {
                origin: point(px(x), px(y)),
                size: size(px(w), px(h)),
            },
            is_primary,
        }
    }

    #[test]
    fn round_trips_window_state_conf() {
        let st = PersistedWindowState {
            display_uuid: Some("disp-secondary-uuid".into()),
            mode: WindowMode::Maximized,
            x: -1720.0,
            y: 120.0,
            width: 1440.0,
            height: 900.0,
        };
        let parsed = PersistedWindowState::parse(&st.serialize()).expect("parse window state");
        assert_eq!(parsed, st);
    }

    #[test]
    fn restores_exact_bounds_on_secondary_monitor_with_negative_coords() {
        let displays = vec![
            mk_disp("primary", 0.0, 0.0, 2560.0, 1440.0, true),
            mk_disp("left-monitor", -1920.0, 0.0, 1920.0, 1080.0, false),
        ];
        let saved = PersistedWindowState {
            display_uuid: Some("left-monitor".into()),
            mode: WindowMode::Windowed,
            x: -1800.0,
            y: 80.0,
            width: 1400.0,
            height: 900.0,
        };
        let (_, wb) = resolve_placement_from_displays(Some(&saved), &displays);
        match wb {
            WindowBounds::Windowed(b) => {
                assert_eq!(f32::from(b.origin.x), -1800.0);
                assert_eq!(f32::from(b.origin.y), 80.0);
                assert_eq!(f32::from(b.size.width), 1400.0);
                assert_eq!(f32::from(b.size.height), 900.0);
            }
            other => panic!("expected Windowed, got {other:?}"),
        }
    }

    #[test]
    fn falls_back_to_primary_display_when_saved_monitor_disconnected() {
        let displays = vec![mk_disp("primary", 0.0, 0.0, 1920.0, 1080.0, true)];
        let saved = PersistedWindowState {
            display_uuid: Some("unplugged-4k".into()),
            mode: WindowMode::Maximized,
            x: 2600.0,
            y: 100.0,
            width: 2400.0,
            height: 1400.0,
        };
        let (_, wb) = resolve_placement_from_displays(Some(&saved), &displays);
        match wb {
            WindowBounds::Maximized(b) => {
                assert!(f32::from(b.origin.x) >= 0.0);
                assert!(f32::from(b.origin.y) >= 0.0);
                assert!(f32::from(b.size.width) <= 1920.0);
                assert!(f32::from(b.size.height) <= 1080.0);
            }
            other => panic!("expected Maximized on primary, got {other:?}"),
        }
    }

    #[test]
    fn detects_mixed_dpi_window_size_drift() {
        let expected = size(px(1442.4), px(988.0));
        assert!(!needs_size_reconcile(expected, size(px(1443.0), px(988.5))));
        assert!(needs_size_reconcile(expected, size(px(1804.8), px(1236.0))));
    }
}
