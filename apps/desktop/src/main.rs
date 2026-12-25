#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::component::TitleBar;
use gpui_kit::*;
use tmate_client::TmateClient;
use tmate_desktop::TmateApp;

icon_assets!(ExtraIcons, [Laptop, Server, Terminal, Link2]);

const TEAMMATE_APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/teammate-128.png");

struct TmateAssets;

impl AssetSource for TmateAssets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if path == "icons/teammate.png" {
            return Ok(Some(std::borrow::Cow::Borrowed(TEAMMATE_APP_ICON_PNG)));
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
        Ok(items)
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(TmateAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            tmate_desktop::theme::init_tmate_theme(cx);
            cx.set_app_identity("dev.tmate.desktop", "Teammate");
            cx.activate(true);

            let mut window_size = size(px(1360.0), px(860.0));
            if let Some(display) = cx.primary_display() {
                let display_size = display.bounds().size;
                window_size.width = window_size.width.min(display_size.width * 0.85);
                window_size.height = window_size.height.min(display_size.height * 0.85);
            }

            let mut titlebar = TitleBar::title_bar_options();
            titlebar.title = Some("Teammate".into());

            #[cfg(target_os = "linux")]
            let linux_decorations = match std::env::var("TMATE_DECORATIONS").ok().as_deref() {
                Some("server") => WindowDecorations::Server,
                _ => WindowDecorations::Client,
            };

            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    window_size,
                    cx,
                ))),
                window_min_size: Some(size(px(760.0), px(480.0))),
                titlebar: Some(titlebar),
                is_resizable: true,
                is_minimizable: true,
                kind: WindowKind::Normal,
                #[cfg(target_os = "linux")]
                window_background: WindowBackgroundAppearance::Opaque,
                #[cfg(target_os = "linux")]
                window_decorations: Some(linux_decorations),
                ..TitleBar::window_options()
            };

            gpui_kit::open_window(opts, cx, |window, cx| {
                window.set_window_title("Teammate");
                cx.new(|cx| TmateApp::new(TmateClient::connect_default(), window, cx))
            })
            .detach_and_log_err(cx);
        });
}
