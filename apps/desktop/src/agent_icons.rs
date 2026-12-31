//! Monochrome brand SVG icons for recognized coding agents.
//!
//! Sourced from LobeHub Icons (MIT License; see `THIRD_PARTY_NOTICES.md`).
//! Unrecognized agents fall back to the generic `IconName::Bot` icon.

use gpui_kit::component::{Icon, IconName};

const GITHUB_COPILOT_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/githubcopilot.svg");
const CLAUDE_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/claude.svg");
const OPENAI_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/openai.svg");
const GEMINI_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/gemini.svg");
const OPENCODE_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/opencode.svg");
const CURSOR_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/cursor.svg");
const CLINE_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/cline.svg");
const GOOSE_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/goose.svg");
const KIRO_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/kiro.svg");
const AMP_SVG: &[u8] = include_bytes!("../../../assets/icons/agents/amp.svg");

pub const AGENT_ICON_PATHS: &[&str] = &[
    "icons/agents/githubcopilot.svg",
    "icons/agents/claude.svg",
    "icons/agents/openai.svg",
    "icons/agents/gemini.svg",
    "icons/agents/opencode.svg",
    "icons/agents/cursor.svg",
    "icons/agents/cline.svg",
    "icons/agents/goose.svg",
    "icons/agents/kiro.svg",
    "icons/agents/amp.svg",
];

/// Look up embedded monochrome agent brand SVG bytes by asset path for `AssetSource::load`.
pub fn load_agent_icon_asset(path: &str) -> Option<&'static [u8]> {
    match path {
        "icons/agents/githubcopilot.svg" => Some(GITHUB_COPILOT_SVG),
        "icons/agents/claude.svg" => Some(CLAUDE_SVG),
        "icons/agents/openai.svg" => Some(OPENAI_SVG),
        "icons/agents/gemini.svg" => Some(GEMINI_SVG),
        "icons/agents/opencode.svg" => Some(OPENCODE_SVG),
        "icons/agents/cursor.svg" => Some(CURSOR_SVG),
        "icons/agents/cline.svg" => Some(CLINE_SVG),
        "icons/agents/goose.svg" => Some(GOOSE_SVG),
        "icons/agents/kiro.svg" => Some(KIRO_SVG),
        "icons/agents/amp.svg" => Some(AMP_SVG),
        _ => None,
    }
}

/// Map a detected coding-agent name (canonical or CLI label) to its embedded SVG asset path.
pub(crate) fn agent_icon_asset_path(agent: &str) -> Option<&'static str> {
    let lower = agent.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("copilot") {
        Some("icons/agents/githubcopilot.svg")
    } else if lower.contains("claude") {
        Some("icons/agents/claude.svg")
    } else if lower.contains("codex") || lower.contains("openai") {
        Some("icons/agents/openai.svg")
    } else if lower.contains("gemini") {
        Some("icons/agents/gemini.svg")
    } else if lower.contains("opencode") || lower.contains("open-code") {
        Some("icons/agents/opencode.svg")
    } else if lower.contains("cursor") {
        Some("icons/agents/cursor.svg")
    } else if lower.contains("cline") {
        Some("icons/agents/cline.svg")
    } else if lower.contains("goose") {
        Some("icons/agents/goose.svg")
    } else if lower.contains("kiro") {
        Some("icons/agents/kiro.svg")
    } else if lower == "amp" || lower.starts_with("amp ") || lower.starts_with("amp-") {
        Some("icons/agents/amp.svg")
    } else {
        None
    }
}

/// Return the monochrome brand `Icon` for a recognized coding agent, falling back to
/// `IconName::Bot` when `agent` is `None` or unrecognized.
pub(crate) fn agent_icon(agent: Option<&str>) -> Icon {
    match agent.and_then(agent_icon_asset_path) {
        Some(path) => Icon::default().path(path),
        None => Icon::new(IconName::Bot),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_registered_agent_icon_assets_are_non_empty_valid_svgs() {
        for &path in AGENT_ICON_PATHS {
            let bytes = load_agent_icon_asset(path)
                .unwrap_or_else(|| panic!("missing embedded agent icon asset: {path}"));
            let text = std::str::from_utf8(bytes)
                .unwrap_or_else(|e| panic!("asset {path} is not valid UTF-8: {e}"));
            assert!(
                text.contains("<svg") && text.contains("viewBox=\"0 0 24 24\""),
                "asset {path} should be a 24x24 SVG"
            );
            assert!(
                text.contains("fill=\"currentColor\""),
                "asset {path} must be monochrome currentColor for GPUI mask tinting"
            );
        }
    }

    #[test]
    fn known_agents_resolve_to_expected_brand_svgs_and_unknown_falls_back() {
        assert_eq!(
            agent_icon_asset_path("Copilot"),
            Some("icons/agents/githubcopilot.svg")
        );
        assert_eq!(
            agent_icon_asset_path("copilot-cli"),
            Some("icons/agents/githubcopilot.svg")
        );
        assert_eq!(
            agent_icon_asset_path("Claude"),
            Some("icons/agents/claude.svg")
        );
        assert_eq!(
            agent_icon_asset_path("Codex"),
            Some("icons/agents/openai.svg")
        );
        assert_eq!(
            agent_icon_asset_path("Gemini"),
            Some("icons/agents/gemini.svg")
        );
        assert_eq!(
            agent_icon_asset_path("OpenCode"),
            Some("icons/agents/opencode.svg")
        );
        assert_eq!(agent_icon_asset_path("Aider"), None);
        assert_eq!(agent_icon_asset_path("UnknownAgent"), None);
        assert_eq!(agent_icon_asset_path(""), None);
    }
}
