//! Built-in Self-Evolve orchestrator ("Improve Teammate…").
//!
//! Creates isolated `self-evolve/<slug>` worktree plans, loads root `AGENTS.md` +
//! `.agents/skills/self-evolve/SKILL.md`, classifies whether a change can trial safely
//! as a UI Preview Build or requires an Isolated Sandbox `teammated`, and packages crash feedback.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SelfEvolveError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("source path {0} is not a git repository")]
    NotAGitRepo(String),
    #[error("git command failed: {0}")]
    GitFailed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeProvisionResult {
    pub worktree_path: PathBuf,
    pub branch: String,
    pub brief_path: PathBuf,
    pub created_new: bool,
}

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

/// Materialize an isolated `git worktree` on branch `self-evolve/<slug>` without ever touching the
/// user's primary working tree, and write `.tm/self-evolve-brief.md` inside the new worktree.
pub fn materialize_worktree(
    repo_root: &Path,
    plan: &SelfEvolvePlan,
) -> Result<WorktreeProvisionResult, SelfEvolveError> {
    let top_out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !top_out.status.success() {
        return Err(SelfEvolveError::NotAGitRepo(
            repo_root.to_string_lossy().to_string(),
        ));
    }
    let git_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());

    if let Some(parent) = plan.worktree_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let created_new = if plan.worktree_path.join(".git").exists() {
        false
    } else {
        // Check if branch `self-evolve/<slug>` already exists locally.
        let branch_exists = Command::new("git")
            .arg("-C")
            .arg(&git_root)
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", plan.branch),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&git_root).arg("worktree").arg("add");
        if branch_exists {
            cmd.arg(&plan.worktree_path).arg(&plan.branch);
        } else {
            cmd.arg("-b")
                .arg(&plan.branch)
                .arg(&plan.worktree_path)
                .arg("HEAD");
        }
        let out = cmd.output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(SelfEvolveError::GitFailed(if stderr.is_empty() {
                format!("git worktree add exited with {}", out.status)
            } else {
                stderr
            }));
        }
        true
    };

    // Write the Self-Evolve brief inside `.tm/` so agents/users can read it immediately.
    let tm_dir = plan.worktree_path.join(".tm");
    std::fs::create_dir_all(&tm_dir)?;
    let brief_path = tm_dir.join("self-evolve-brief.md");
    std::fs::write(&brief_path, &plan.bootstrap_prompt)?;

    Ok(WorktreeProvisionResult {
        worktree_path: plan.worktree_path.clone(),
        branch: plan.branch.clone(),
        brief_path,
        created_new,
    })
}

/// Inspect actual modified/untracked files inside a Self-Evolve worktree to determine the
/// verified trial mode (`PreviewBuild` for UI/CLI-only vs `IsolatedSandboxDaemon` otherwise).
pub fn classify_worktree_trial_mode(worktree_path: &Path) -> Result<TrialMode, SelfEvolveError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(["status", "--porcelain"])
        .output()?;
    if !out.status.success() {
        return Err(SelfEvolveError::GitFailed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let paths: Vec<String> = stdout
        .lines()
        .filter_map(|line| {
            let p = line.get(3..)?.trim();
            if p.is_empty() || p.starts_with(".tm/") || p == ".tm" {
                None
            } else {
                Some(p.to_string())
            }
        })
        .collect();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    Ok(classify_trial_mode(&refs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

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

    #[test]
    fn materializes_isolated_git_worktree_and_classifies_real_diff() {
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let worktrees = tmp.path().join("worktrees");
        std::fs::create_dir_all(repo.join("crates/ui/src")).unwrap();
        std::fs::create_dir_all(repo.join("crates/protocol/src")).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "# AGENTS rules\n").unwrap();
        std::fs::write(repo.join("crates/ui/src/lib.rs"), "// ui\n").unwrap();
        std::fs::write(repo.join("crates/protocol/src/lib.rs"), "// proto\n").unwrap();

        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@teammate.local"]);
        git(&["config", "user.name", "Teammate Test"]);
        git(&["add", "."]);
        git(&["commit", "-m", "initial"]);

        let plan = build_self_evolve_plan(&repo, "Polish sidebar badges", &worktrees);
        let provisioned = materialize_worktree(&repo, &plan).unwrap();
        assert!(provisioned.created_new);
        assert!(provisioned.worktree_path.join(".git").exists());
        assert!(provisioned.brief_path.is_file());

        // Second call reuses existing worktree idempotently
        let reused = materialize_worktree(&repo, &plan).unwrap();
        assert!(!reused.created_new);

        // UI-only change -> PreviewBuild
        std::fs::write(
            provisioned.worktree_path.join("crates/ui/src/lib.rs"),
            "// ui updated\n",
        )
        .unwrap();
        assert_eq!(
            classify_worktree_trial_mode(&provisioned.worktree_path).unwrap(),
            TrialMode::PreviewBuild
        );

        // Protocol change -> IsolatedSandboxDaemon
        std::fs::write(
            provisioned.worktree_path.join("crates/protocol/src/lib.rs"),
            "// proto updated\n",
        )
        .unwrap();
        assert_eq!(
            classify_worktree_trial_mode(&provisioned.worktree_path).unwrap(),
            TrialMode::IsolatedSandboxDaemon
        );

        // Original repo must remain cleanly on `main` untouched!
        let main_branch = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["branch", "--show-current"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&main_branch.stdout).trim(), "main");
    }
}
