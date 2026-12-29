//! Built-in Self-Evolve orchestrator ("Improve Teammate…").
//!
//! Creates isolated `self-evolve/<slug>` worktree plans, loads root `AGENTS.md` +
//! `.agents/skills/self-evolve/SKILL.md`, classifies whether a change can trial safely
//! as a UI Preview Build or requires an Isolated Sandbox `tmated`, and packages crash feedback.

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
    #[error("refusing to touch path outside self-evolve worktrees root: {0}")]
    InvalidWorktreePath(String),
    #[error("refusing to delete non-self-evolve branch: {0}")]
    InvalidBranch(String),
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
    /// UI / CLI-only change: candidate desktop binary connects to the live local `tmated`.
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
        let is_ui_or_cli = norm.starts_with("apps/desktop/")
            || norm.starts_with("crates/i18n/")
            || norm.starts_with("apps/cli/")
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
    let worktree_path = worktrees_root.join(format!("tmate--{slug}"));

    let agents_md = std::fs::read_to_string(repo_root.join("AGENTS.md"))
        .unwrap_or_else(|_| "(AGENTS.md not found in workspace root)".to_string());
    let skill_md = std::fs::read_to_string(repo_root.join(".agents/skills/self-evolve/SKILL.md"))
        .unwrap_or_else(|_| "(self-evolve skill not found)".to_string());

    // Heuristic initial trial mode before diff exists: mention of protocol/daemon/storage triggers sandbox.
    let lower = idea.to_ascii_lowercase();
    let trial_mode = if lower.contains("protocol")
        || lower.contains("tmated")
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

/// Validate that `branch` is strictly a `self-evolve/<slug>` branch name.
pub fn validate_self_evolve_branch(branch: &str) -> Result<(), SelfEvolveError> {
    let Some(slug) = branch.strip_prefix("self-evolve/") else {
        return Err(SelfEvolveError::InvalidBranch(branch.to_string()));
    };
    if slug.is_empty()
        || slug.contains("..")
        || slug.contains('/')
        || slug.contains('\\')
        || slug.chars().any(char::is_whitespace)
    {
        return Err(SelfEvolveError::InvalidBranch(branch.to_string()));
    }
    Ok(())
}

/// Validate that `candidate` resolves strictly to a direct child inside `worktrees_root`
/// (never `worktrees_root` itself, any parent/sibling directory, or an unrelated repo).
pub fn validate_self_evolve_worktree_path(
    worktrees_root: &Path,
    candidate: &Path,
) -> Result<PathBuf, SelfEvolveError> {
    let canon_root = std::fs::canonicalize(worktrees_root).map_err(|_| {
        SelfEvolveError::InvalidWorktreePath(format!(
            "worktrees root does not exist: {}",
            worktrees_root.display()
        ))
    })?;

    if candidate.exists() {
        let canon_candidate = std::fs::canonicalize(candidate)
            .map_err(|_| SelfEvolveError::InvalidWorktreePath(candidate.display().to_string()))?;
        if canon_candidate == canon_root
            || !canon_candidate.starts_with(&canon_root)
            || canon_candidate.parent() != Some(canon_root.as_path())
        {
            return Err(SelfEvolveError::InvalidWorktreePath(
                candidate.display().to_string(),
            ));
        }
        return Ok(canon_candidate);
    }

    // If the directory was already removed on disk, still require its parent to be
    // `canon_root`, reject any `..` traversal, and require the `tmate--` naming convention.
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(SelfEvolveError::InvalidWorktreePath(
            candidate.display().to_string(),
        ));
    }
    let Some(parent) = candidate.parent() else {
        return Err(SelfEvolveError::InvalidWorktreePath(
            candidate.display().to_string(),
        ));
    };
    let canon_parent = std::fs::canonicalize(parent)
        .map_err(|_| SelfEvolveError::InvalidWorktreePath(candidate.display().to_string()))?;
    if canon_parent != canon_root {
        return Err(SelfEvolveError::InvalidWorktreePath(
            candidate.display().to_string(),
        ));
    }
    let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
        return Err(SelfEvolveError::InvalidWorktreePath(
            candidate.display().to_string(),
        ));
    };
    if !name.starts_with("tmate--") {
        return Err(SelfEvolveError::InvalidWorktreePath(
            candidate.display().to_string(),
        ));
    }
    Ok(canon_parent.join(name))
}

fn git_cmd() -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("git");
        cmd.creation_flags(0x0800_0000);
        cmd
    }
    #[cfg(not(windows))]
    {
        Command::new("git")
    }
}

/// Safely remove a Self-Evolve worktree and its `self-evolve/<slug>` git branch.
///
/// Enforces both [`validate_self_evolve_branch`] and [`validate_self_evolve_worktree_path`]
/// and additionally verifies that the target path is neither the main repository root nor
/// an ancestor of it before invoking `git worktree remove --force` and `git branch -D`.
pub fn remove_worktree_and_branch(
    repo_root: &Path,
    worktrees_root: &Path,
    worktree_path: &Path,
    branch: &str,
) -> Result<(), SelfEvolveError> {
    validate_self_evolve_branch(branch)?;
    let validated_path = validate_self_evolve_worktree_path(worktrees_root, worktree_path)?;

    let top = git_cmd()
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !top.status.success() {
        return Err(SelfEvolveError::NotAGitRepo(
            repo_root.display().to_string(),
        ));
    }
    let git_root_raw = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    let canon_git_root = std::fs::canonicalize(&git_root_raw).unwrap_or(git_root_raw);
    if validated_path == canon_git_root || canon_git_root.starts_with(&validated_path) {
        return Err(SelfEvolveError::InvalidWorktreePath(format!(
            "refusing to delete main repository root {}",
            validated_path.display()
        )));
    }

    if validated_path.exists() {
        let rm = git_cmd()
            .arg("-C")
            .arg(&canon_git_root)
            .args(["worktree", "remove", "--force"])
            .arg(&validated_path)
            .output()?;
        if !rm.status.success() {
            return Err(SelfEvolveError::GitFailed(
                String::from_utf8_lossy(&rm.stderr).trim().to_string(),
            ));
        }
    }

    let _ = git_cmd()
        .arg("-C")
        .arg(&canon_git_root)
        .args(["worktree", "prune"])
        .output();

    let branch_ref = format!("refs/heads/{branch}");
    let has_branch = git_cmd()
        .arg("-C")
        .arg(&canon_git_root)
        .args(["show-ref", "--verify", "--quiet", &branch_ref])
        .status()?
        .success();
    if has_branch {
        let del = git_cmd()
            .arg("-C")
            .arg(&canon_git_root)
            .args(["branch", "-D", branch])
            .output()?;
        if !del.status.success() {
            return Err(SelfEvolveError::GitFailed(
                String::from_utf8_lossy(&del.stderr).trim().to_string(),
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn classifies_ui_only_vs_daemon_changes_safely() {
        assert_eq!(
            classify_trial_mode(&["apps/desktop/src/lib.rs", "crates/i18n/src/lib.rs"]),
            TrialMode::PreviewBuild
        );
        assert_eq!(
            classify_trial_mode(&["apps/desktop/src/lib.rs", "crates/protocol/src/lib.rs"]),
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
        std::fs::create_dir_all(repo.join("apps/desktop/src")).unwrap();
        std::fs::create_dir_all(repo.join("crates/protocol/src")).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "# AGENTS rules\n").unwrap();
        std::fs::write(repo.join("apps/desktop/src/lib.rs"), "// ui\n").unwrap();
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
            provisioned.worktree_path.join("apps/desktop/src/lib.rs"),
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

        // Remove the isolated worktree and its self-evolve/* branch cleanly.
        remove_worktree_and_branch(&repo, &worktrees, &provisioned.worktree_path, &plan.branch)
            .unwrap();
        assert!(!provisioned.worktree_path.exists());
        let branch_exists = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", plan.branch),
            ])
            .status()
            .unwrap()
            .success();
        assert!(!branch_exists, "self-evolve branch should be deleted");
        assert!(repo.join(".git").exists(), "main repo must remain intact");
    }

    #[test]
    fn path_guard_rejects_outside_root_and_main_repo() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("self-evolve-worktrees");
        let outside = tmp.path().join("other-repo");
        let valid_child = root.join("tmate--polish-ui");
        let nested_child = valid_child.join("nested");
        std::fs::create_dir_all(&nested_child).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        assert!(validate_self_evolve_worktree_path(&root, &valid_child).is_ok());
        assert!(validate_self_evolve_worktree_path(&root, &root).is_err());
        assert!(validate_self_evolve_worktree_path(&root, &outside).is_err());
        assert!(validate_self_evolve_worktree_path(&root, tmp.path()).is_err());
        assert!(validate_self_evolve_worktree_path(&root, &nested_child).is_err());

        // Non-existent child under root with `tmate--` prefix is allowed (for cleanup after manual rm),
        // while traversal or arbitrary names are rejected.
        assert!(validate_self_evolve_worktree_path(&root, &root.join("tmate--gone")).is_ok());
        assert!(validate_self_evolve_worktree_path(&root, &root.join("not-tmate")).is_err());
        assert!(
            validate_self_evolve_worktree_path(&root, &root.join("..").join("other-repo")).is_err()
        );
    }

    #[test]
    fn branch_guard_accepts_only_self_evolve_prefix() {
        assert!(validate_self_evolve_branch("self-evolve/fix-1").is_ok());
        assert!(validate_self_evolve_branch("main").is_err());
        assert!(validate_self_evolve_branch("feat/foo").is_err());
        assert!(validate_self_evolve_branch("self-evolve/").is_err());
        assert!(validate_self_evolve_branch("self-evolve/a/b").is_err());
        assert!(validate_self_evolve_branch("self-evolve/..").is_err());
        assert!(validate_self_evolve_branch("self-evolve/has space").is_err());
    }
}
