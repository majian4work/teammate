extern crate gpui_kit as gpui;

use gpui_kit::assets::Assets;
use gpui_kit::*;
use teammate_client::TeammateClient;
use teammate_ui::TeammateApp;

fn main() {
    gpui_kit::application()
        .with_assets(Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.activate(true);

            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1360.0), px(860.0)),
                    cx,
                ))),
                ..Default::default()
            };

            gpui_kit::open_window(opts, cx, |window, cx| {
                cx.new(|cx| TeammateApp::new(TeammateClient::connect_default(), window, cx))
            })
            .detach_and_log_err(cx);
        });
}
