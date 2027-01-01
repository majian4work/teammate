#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::component::TitleBar;
use gpui_kit::*;
use tmate_client::TmateClient;
use tmate_desktop::TmateApp;

icon_assets!(
    ExtraIcons,
    [
        House,
        Laptop,
        Lock,
        RotateCcw,
        Server,
        SquareSplitHorizontal,
        SquareSplitVertical,
        Terminal
    ]
);

#[cfg(target_os = "linux")]
const TEAMMATE_APP_ID: &str = "teammate";
#[cfg(not(target_os = "linux"))]
const TEAMMATE_APP_ID: &str = "dev.tmate.desktop";
const TEAMMATE_APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/teammate-128.png");
#[cfg(target_os = "macos")]
const TEAMMATE_MACOS_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/teammate.png");

#[cfg(target_os = "linux")]
fn load_linux_window_icon() -> Option<std::sync::Arc<image::RgbaImage>> {
    image::load_from_memory_with_format(TEAMMATE_APP_ICON_PNG, image::ImageFormat::Png)
        .ok()
        .map(|img| std::sync::Arc::new(img.to_rgba8()))
}

#[cfg(target_os = "macos")]
fn set_macos_dock_icon(png_bytes: &[u8]) {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    if let Some(mtm) = MainThreadMarker::new() {
        let data = NSData::with_bytes(png_bytes);
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            let app = NSApplication::sharedApplication(mtm);
            // SAFETY: `image` is a valid retained `NSImage` decoded from embedded PNG bytes,
            // and `MainThreadMarker` guarantees execution on the AppKit main thread.
            unsafe {
                app.setApplicationIconImage(Some(&image));
            }
        }
    }
}

struct TmateAssets;

impl AssetSource for TmateAssets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if path == "icons/teammate.png" {
            return Ok(Some(std::borrow::Cow::Borrowed(TEAMMATE_APP_ICON_PNG)));
        }
        if let Some(data) = tmate_desktop::load_agent_icon_asset(path) {
            return Ok(Some(std::borrow::Cow::Borrowed(data)));
        }
        if let Some(data) = ExtraIcons.load(path)? {
            return Ok(Some(data));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut items = Assets.list(path)?;
        items.extend(ExtraIcons.list(path)?);
        if path.is_empty() || path == "icons" {
            items.push("icons/teammate.png".into());
        }
        if path.is_empty() || path == "icons" || path == "icons/agents" {
            items.extend(
                tmate_desktop::AGENT_ICON_PATHS
                    .iter()
                    .map(|&p| SharedString::from(p)),
            );
        }
        Ok(items)
    }
}

/// How long a normal exit waits for the newest UI prefs snapshot to reach disk.
const PREFS_EXIT_FLUSH: std::time::Duration = std::time::Duration::from_millis(800);

fn main() {
    if let Some(arg) = std::env::args().nth(1)
        && (arg == "--version" || arg == "-V")
    {
        println!("tmate-desktop {}", tmate_domain::FULL_VERSION);
        return;
    }

    gpui_kit::application()
        .with_assets(TmateAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            tmate_desktop::theme::init_tmate_theme(cx);
            cx.set_app_identity(TEAMMATE_APP_ID, "Teammate");
            #[cfg(target_os = "macos")]
            set_macos_dock_icon(TEAMMATE_MACOS_ICON_PNG);
            cx.activate(true);
            // Runs synchronously on quit, before GPUI's own short shutdown wait.
            cx.on_app_quit(|_| {
                tmate_desktop::flush_ui_prefs(PREFS_EXIT_FLUSH);
                async {}
            })
            .detach();

            let (display_id, window_bounds) =
                tmate_desktop::window_state::resolve_initial_window_placement(cx);

            let mut titlebar = TitleBar::title_bar_options();
            titlebar.title = Some("Teammate".into());

            #[cfg(target_os = "linux")]
            let linux_decorations = match std::env::var("TMATE_DECORATIONS").ok().as_deref() {
                Some("server") => WindowDecorations::Server,
                _ => WindowDecorations::Client,
            };

            let opts = WindowOptions {
                display_id,
                app_id: Some(TEAMMATE_APP_ID.to_string()),
                window_bounds: Some(window_bounds),
                window_min_size: Some(size(
                    px(tmate_desktop::window_state::MIN_WINDOW_WIDTH),
                    px(tmate_desktop::window_state::MIN_WINDOW_HEIGHT),
                )),
                titlebar: Some(titlebar),
                is_resizable: true,
                is_minimizable: true,
                kind: WindowKind::Normal,
                #[cfg(target_os = "linux")]
                window_background: WindowBackgroundAppearance::Opaque,
                #[cfg(target_os = "linux")]
                window_decorations: Some(linux_decorations),
                #[cfg(target_os = "linux")]
                icon: load_linux_window_icon(),
                ..TitleBar::window_options()
            };

            gpui_kit::open_window(opts, cx, move |window, cx| {
                window.set_window_title("Teammate");
                tmate_desktop::window_state::schedule_initial_size_reconcile(
                    window_bounds,
                    window,
                    cx,
                );
                window.on_window_should_close(cx, |window, cx| {
                    if let Some(st) = tmate_desktop::window_state::capture_window_state(window, cx)
                    {
                        tmate_desktop::window_state::save_window_state(&st);
                    }
                    true
                });
                cx.new(|cx| TmateApp::new(TmateClient::connect_default(), window, cx))
            })
            .detach_and_log_err(cx);
        });
    // Platforms whose event loop returns without running quit handlers.
    tmate_desktop::flush_ui_prefs(PREFS_EXIT_FLUSH);
}
