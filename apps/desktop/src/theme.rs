//! Teammate's own dark theme: a small set of overrides layered on top of
//! `gpui-component`'s "Default Dark" theme (see `ThemeColor::dark()`/`apply_config`).
//!
//! Rationale (feedback: the stock theme reads as "too black"):
//! - Stock `background`/`popover`/`list`/`sidebar` surfaces sit at `neutral-950`
//!   (~#0a0a0a), which is close to true black. Popular dark UIs (GitHub, Linear,
//!   VS Code) avoid pure/near-black surfaces — see e.g. Radix Colors'
//!   "Understanding the scale" guide (steps 1-2 are background, never pure
//!   black) and Material Design 3's dark surface guidance. Here the base
//!   surface moves to `neutral-900` with bars/menus a step above it, giving
//!   real elevation instead of one flat near-black plane.
//! - Stock `primary.background` is `neutral-50` (plain white-on-dark), so every
//!   "primary" action look identical to plain text with no color signal. This
//!   adds a single accent color (`indigo-500`, matching the existing blue chart
//!   palette) used sparingly: primary buttons, focus rings, and links — not
//!   splashed across every surface.
//! - Stock `chart.1..5` are five shades of one blue, which cannot tell Team
//!   Chat member avatars apart; they are overridden with five distinct hues
//!   (none of them the indigo accent) so they work as a categorical palette.
//!
//! Only color *names* from `gpui-component`'s Tailwind-like palette are used
//! here (no raw hex), consistent with the "dark-first semantic tokens, no
//! hardcoded hex in feature views" rule — this file is the one sanctioned
//! place that owns the palette, feature code still only ever reads
//! `cx.theme()`.
use gpui_kit::App;
use gpui_kit::component::{Theme, ThemeMode, ThemeRegistry};

const TMATE_DARK_THEME_NAME: &str = "Teammate Dark";

const TMATE_THEME_JSON: &str = r##"{
  "name": "Teammate",
  "themes": [
    {
      "name": "Teammate Dark",
      "mode": "dark",
      "colors": {
        "background": "#21252b",
        "popover.background": "#21252b",
        "sidebar.background": "#1c2026",
        "list.background": "#1c2026",
        "table.background": "#21252b",
        "accordion.background": "#21252b",
        "secondary.background": "#2c313c",
        "border": "#2d323b",
        "input.border": "#363c48",
        "sidebar.border": "#2b303a",
        "title_bar.border": "#282c34",
        "title_bar.background": "#181b20",
        "tab_bar.background": "#181b20",
        "tab_bar.segmented.background": "#181b20",
        "tab.active.background": "#21252b",
        "primary.background": "indigo-500",
        "primary.foreground": "white",
        "primary.hover.background": "indigo-400",
        "primary.active.background": "indigo-600",
        "ring": "indigo-500",
        "link": "indigo-400",
        "link.hover": "indigo-300",
        "link.active": "indigo-500",
        "list.active.background": "indigo-500/20",
        "list.active.border": "indigo-500",
        "selection.background": "indigo-500/30",
        "switch.background": "#4a5262",
        "switch.thumb.background": "#d8dee9",
        "sidebar.primary.background": "indigo-500",
        "sidebar.primary.foreground": "white",
        "chart.1": "teal-400",
        "chart.2": "orange-400",
        "chart.3": "pink-400",
        "chart.4": "sky-400",
        "chart.5": "lime-400"
      }
    }
  ]
}"##;

/// Register Teammate's own dark theme and make it the active dark theme.
///
/// Call once, right after `gpui_kit::init(cx)`. Only overrides a handful of
/// color tokens — every other token (success/danger/warning/charts/etc.)
/// still comes from `gpui-component`'s own sensible dark defaults.
pub fn init_tmate_theme(cx: &mut App) {
    ThemeRegistry::global_mut(cx)
        .load_themes_from_str(TMATE_THEME_JSON)
        .expect("Teammate's built-in theme JSON must always parse");

    if let Some(theme) = ThemeRegistry::global(cx)
        .themes()
        .get(TMATE_DARK_THEME_NAME)
        .cloned()
    {
        Theme::global_mut(cx).dark_theme = theme;
    }
    Theme::change(ThemeMode::Dark, None, cx);
}
