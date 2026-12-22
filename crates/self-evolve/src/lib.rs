//! Built-in Self-Evolve orchestrator ("Improve Teammate…").
//!
//! Creates isolated `self-evolve/<slug>` worktree plans, loads root `AGENTS.md` +
//! `.agents/skills/self-evolve/SKILL.md`, classifies whether a change can trial safely
//! as a UI Preview Build or requires an Isolated Sandbox `teammated`, and packages crash feedback.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialMode {
    /// UI / CLI-only change: candidate desktop binary connects to the live local `teammated`.
    PreviewBuild,
    /// Protocol / daemon / storage change: candidate runs against an isolated `--sandbox` daemon.
    IsolatedSandboxDaemon,
}

impl TrialMode {
    pub fn as_label(self) -> &'static str {
        match self {
            TrialMode::PreviewBuild => "preview_build",
            TrialMode::IsolatedSandboxDaemon => "isolated_sandbox_daemon",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfEvolvePlan {
    pub idea: String,
    pub slug: String,
    pub branch: String,
    pub worktree_path: PathBuf,
    pub trial_mode: TrialMode,
    pub bootstrap_prompt: String,
}

pub fn slugify_idea(idea: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in idea.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 28 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "custom-improvement".to_string()
    } else {
        trimmed
    }
}

/// Classify changed repository paths to choose the safest trial mode.
pub fn classify_trial_mode(changed_paths: &[&str]) -> TrialMode {
    for p in changed_paths {
        let norm = p.replace('\\', "/");
        let is_ui_or_cli = norm.starts_with("crates/ui/")
            || norm.starts_with("apps/desktop/")
            || norm.starts_with("crates/i18n/")
            || norm.starts_with("apps/tmate/")
            || norm.starts_with("docs/");
        if !is_ui_or_cli {
            return TrialMode::IsolatedSandboxDaemon;
        }
    }
    TrialMode::PreviewBuild
}

pub fn build_self_evolve_plan(
    repo_root: &Path,
    idea: &str,
    worktrees_root: &Path,
) -> SelfEvolvePlan {
    let slug = slugify_idea(idea);
    let branch = format!("self-evolve/{slug}");
    let worktree_path = worktrees_root.join(format!("teammate--{slug}"));

    let agents_md = std::fs::read_to_string(repo_root.join("AGENTS.md"))
        .unwrap_or_else(|_| "(AGENTS.md not found in workspace root)".to_string());
    let skill_md = std::fs::read_to_string(repo_root.join(".agents/skills/self-evolve/SKILL.md"))
        .unwrap_or_else(|_| "(self-evolve skill not found)".to_string());

    // Heuristic initial trial mode before diff exists: mention of protocol/daemon/storage triggers sandbox.
    let lower = idea.to_ascii_lowercase();
    let trial_mode = if lower.contains("protocol")
        || lower.contains("teammated")
        || lower.contains("daemon")
        || lower.contains("sqlite")
        || lower.contains("mesh")
        || lower.contains("storage")
    {
        TrialMode::IsolatedSandboxDaemon
    } else {
        TrialMode::PreviewBuild
    };

    let bootstrap_prompt = format!(
        "You are improving Teammate inside isolated branch `{branch}` at `{}`.\n\n\
         User improvement idea:\n{idea}\n\n\
         Mandatory rules from AGENTS.md:\n{agents_md}\n\n\
         Built-in Self-Evolve Skill:\n{skill_md}\n\n\
         Expected trial mode: `{}`.\n\
         Verify with `cargo fmt`, `cargo test`, and `cargo clippy` before launching trial or proposing a PR.",
        worktree_path.display(),
        trial_mode.as_label()
    );

    SelfEvolvePlan {
        idea: idea.to_string(),
        slug,
        branch,
        worktree_path,
        trial_mode,
        bootstrap_prompt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_ui_only_vs_daemon_changes_safely() {
        assert_eq!(
            classify_trial_mode(&["crates/ui/src/lib.rs", "crates/i18n/src/lib.rs"]),
            TrialMode::PreviewBuild
        );
        assert_eq!(
            classify_trial_mode(&["crates/ui/src/lib.rs", "crates/protocol/src/lib.rs"]),
            TrialMode::IsolatedSandboxDaemon
        );
    }

    #[test]
    fn slugifies_human_ideas_cleanly() {
        assert_eq!(
            slugify_idea("Hide Draft PRs in PR panel!"),
            "hide-draft-prs-in-pr-panel"
        );
    }
}
