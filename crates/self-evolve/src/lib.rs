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
    /// Canonical top-level directory of the repository the worktree was added to.
    #[serde(default)]
    pub repo_root: PathBuf,
    /// Random identity stored in that repository's git common dir (see
    /// [`ensure_repo_identity`]); proves at deletion time that `repo_root` is still the same
    /// repository and not an independent one that took over its path. Empty when unavailable.
    #[serde(default)]
    pub repo_id: String,
    /// Random identity of this worktree instance, stored in its private git dir
    /// (`<common-dir>/worktrees/<name>`, see [`ensure_worktree_identity`]); a worktree later
    /// re-created at the same path — even on the same branch — has no token or another one.
    /// Empty when unavailable.
    #[serde(default)]
    pub worktree_id: String,
}

/// Outcome of [`remove_worktree_and_branch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeRemoval {
    /// The worktree (if present) and the branch were removed.
    Removed,
    /// Nothing destructive ran: the recorded repository or worktree no longer matches what
    /// Self-Evolve created, so user files and branches are left untouched.
    Skipped(String),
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
        repo_id: ensure_repo_identity(&git_root).unwrap_or_default(),
        worktree_id: ensure_worktree_identity(&plan.worktree_path).unwrap_or_default(),
        repo_root: std::fs::canonicalize(&git_root).unwrap_or(git_root),
    })
}

const REPO_IDENTITY_FILE: &str = "tmate-self-evolve-repo-id";
const WORKTREE_IDENTITY_FILE: &str = "tmate-self-evolve-wt-id";

/// Absolute git common dir (shared by all worktrees) of the repository at `repo_root`.
fn git_common_dir(repo_root: &Path) -> Option<PathBuf> {
    let out = git_cmd()
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let abs = if raw.is_absolute() {
        raw
    } else {
        repo_root.join(raw)
    };
    Some(std::fs::canonicalize(&abs).unwrap_or(abs))
}

fn new_repo_identity() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (0..2u8)
        .map(|salt| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u8(salt);
            h.write_u128(nanos);
            h.write_u32(std::process::id());
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// Identity of the repository at `repo_root`: a random token kept in its git common dir
/// (never in the working tree or git config), created on first use. A different repository
/// later placed at the same path has no token or another one.
pub fn ensure_repo_identity(repo_root: &Path) -> Result<String, SelfEvolveError> {
    let common = git_common_dir(repo_root)
        .ok_or_else(|| SelfEvolveError::NotAGitRepo(repo_root.display().to_string()))?;
    ensure_identity_file(&common.join(REPO_IDENTITY_FILE))
}

/// Identity of the worktree instance at `worktree_path`: a random token kept in its private
/// git dir (`git rev-parse --absolute-git-dir`; never in the working tree or git config),
/// created on first use. Removing the worktree drops that dir, so a worktree re-created at
/// the same path on the same branch gets a different identity.
pub fn ensure_worktree_identity(worktree_path: &Path) -> Result<String, SelfEvolveError> {
    let out = git_cmd()
        .arg("-C")
        .arg(worktree_path)
        .args(["rev-parse", "--absolute-git-dir"])
        .output()?;
    if !out.status.success() {
        return Err(SelfEvolveError::NotAGitRepo(
            worktree_path.display().to_string(),
        ));
    }
    let git_dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    ensure_identity_file(&git_dir.join(WORKTREE_IDENTITY_FILE))
}

fn ensure_identity_file(file: &Path) -> Result<String, SelfEvolveError> {
    if let Some(id) = read_identity_file(file) {
        return Ok(id);
    }
    let id = new_repo_identity();
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
    {
        Ok(mut f) => {
            use std::io::Write;
            f.write_all(id.as_bytes())?;
            Ok(id)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_identity_file(file)
            .ok_or_else(|| SelfEvolveError::GitFailed("empty repository identity".into())),
        Err(e) => Err(e.into()),
    }
}

/// Existing identity of the repository at `repo_root`; never creates one.
pub fn read_repo_identity(repo_root: &Path) -> Option<String> {
    read_identity_file(&git_common_dir(repo_root)?.join(REPO_IDENTITY_FILE))
}

fn read_identity_file(file: &Path) -> Option<String> {
    let id = std::fs::read_to_string(file).ok()?.trim().to_string();
    (!id.is_empty()).then_some(id)
}

/// `path` canonicalized, or — when it no longer exists — its nearest existing ancestor
/// canonicalized and joined with the vanished rest, so a vanished worktree (even under a
/// vanished worktrees root) still compares equal to its recorded location whatever spelling
/// (Windows 8.3 short names, case, `/` vs `\`) either side used.
fn canonical_lossy(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(canon) = std::fs::canonicalize(ancestor) {
            return match path.strip_prefix(ancestor) {
                Ok(rest) if rest.as_os_str().is_empty() => canon,
                Ok(rest) => canon.join(rest),
                Err(_) => path.to_path_buf(),
            };
        }
    }
    path.to_path_buf()
}

/// Private git dir (`<common-dir>/worktrees/<name>`) registering a worktree at `path`, found
/// through its `gitdir` back-pointer so it resolves even when the worktree directory is gone.
fn worktree_admin_dir(common_dir: &Path, path: &Path) -> Option<PathBuf> {
    let target = canonical_lossy(path);
    std::fs::read_dir(common_dir.join("worktrees"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|admin| {
            // `worktree.useRelativePaths` stores this pointer relative to the admin dir.
            std::fs::read_to_string(admin.join("gitdir")).is_ok_and(|raw| {
                admin
                    .join(raw.trim())
                    .parent()
                    .is_some_and(|wt| canonical_lossy(wt) == target)
            })
        })
}

/// Whether `dir` is a linked worktree whose `.git` file points at exactly `admin`
/// (a relative pointer resolves against `dir`).
fn worktree_dir_points_to(dir: &Path, admin: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(dir.join(".git")) else {
        return false;
    };
    let Some(target) = raw.trim().strip_prefix("gitdir:") else {
        return false;
    };
    let resolved = dir.join(target.trim());
    matches!(
        (std::fs::canonicalize(resolved), std::fs::canonicalize(admin)),
        (Ok(a), Ok(b)) if a == b
    )
}
/// Canonical top-level directory of the git repository containing `repo_root`.
fn canonical_git_root(repo_root: &Path) -> Result<PathBuf, SelfEvolveError> {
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
    let raw = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    Ok(std::fs::canonicalize(&raw).unwrap_or(raw))
}

/// Whether `recorded_root` (a repository root recorded at launch) is still the top level of
/// a git repository. Deletion only ever touches a verified recorded root.
pub fn is_verified_git_root(recorded_root: &Path) -> bool {
    let Ok(canon_recorded) = std::fs::canonicalize(recorded_root) else {
        return false;
    };
    canonical_git_root(&canon_recorded).is_ok_and(|root| root == canon_recorded)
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
    if !is_valid_ref_component(slug) {
        return Err(SelfEvolveError::InvalidBranch(branch.to_string()));
    }
    Ok(())
}

/// `slug` is a single ref component that `git check-ref-format --branch` accepts: non-empty,
/// no `/`, `\`, whitespace, control characters, `~ ^ : ? * [`, `..` or `@{`, not starting or
/// ending with `.`, and not ending with `.lock`.
fn is_valid_ref_component(slug: &str) -> bool {
    !slug.is_empty()
        && !slug.starts_with('.')
        && !slug.ends_with('.')
        && !slug.ends_with(".lock")
        && !slug.contains("..")
        && !slug.contains("@{")
        && !slug.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '/' | '\\' | '~' | '^' | ':' | '?' | '*' | '[')
        })
}

/// Validate that `candidate` is an absolute, `.`/`..`-free `tmate--<slug>` path that resolves
/// strictly to a direct child inside `worktrees_root` (never `worktrees_root` itself, any
/// parent/sibling directory, or an unrelated repo), whether or not the root still exists.
pub fn validate_self_evolve_worktree_path(
    worktrees_root: &Path,
    candidate: &Path,
) -> Result<PathBuf, SelfEvolveError> {
    // Same input rules whether or not the root still exists; containment is checked below.
    let Some(name) = plain_worktree_dir_name(candidate) else {
        return Err(SelfEvolveError::InvalidWorktreePath(
            candidate.display().to_string(),
        ));
    };
    let canon_root = match std::fs::canonicalize(worktrees_root) {
        Ok(root) => root,
        // The whole worktrees root was removed from disk, so nothing under it can be deleted
        // any more: accept only a lexically direct `tmate--*` child that is gone as well, and
        // let the caller clear what is left (git registration, branch, records).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return validate_gone_worktree_path(worktrees_root, candidate);
        }
        Err(_) => {
            return Err(SelfEvolveError::InvalidWorktreePath(format!(
                "worktrees root is not accessible: {}",
                worktrees_root.display()
            )));
        }
    };

    if candidate.exists() {
        let canon_candidate = std::fs::canonicalize(candidate)
            .map_err(|_| SelfEvolveError::InvalidWorktreePath(candidate.display().to_string()))?;
        if canon_candidate == canon_root
            || !canon_candidate.starts_with(&canon_root)
            || canon_candidate.parent() != Some(canon_root.as_path())
            || canon_candidate.file_name() != Some(std::ffi::OsStr::new(name))
        {
            return Err(SelfEvolveError::InvalidWorktreePath(
                candidate.display().to_string(),
            ));
        }
        return Ok(canon_candidate);
    }

    // The directory was already removed on disk: its parent must still be `canon_root`.
    let canon_parent = candidate
        .parent()
        .and_then(|parent| std::fs::canonicalize(parent).ok())
        .filter(|parent| *parent == canon_root)
        .ok_or_else(|| SelfEvolveError::InvalidWorktreePath(candidate.display().to_string()))?;
    Ok(canon_parent.join(name))
}

/// The `tmate--<slug>` directory name of `candidate` when it is an absolute path without `.`
/// or `..` components whose slug is non-empty and follows the branch slug rules.
fn plain_worktree_dir_name(candidate: &Path) -> Option<&str> {
    // On the raw text: `Path::components` silently drops interior `.` segments.
    let plain = candidate.is_absolute()
        && candidate
            .to_str()?
            .split(['/', '\\'])
            .all(|segment| segment != "." && segment != "..");
    let name = candidate.file_name()?.to_str()?;
    let slug = name.strip_prefix("tmate--")?;
    (plain && validate_self_evolve_branch(&format!("self-evolve/{slug}")).is_ok()).then_some(name)
}

/// [`validate_self_evolve_worktree_path`] when `worktrees_root` itself no longer exists.
fn validate_gone_worktree_path(
    worktrees_root: &Path,
    candidate: &Path,
) -> Result<PathBuf, SelfEvolveError> {
    // Under a root that is gone, nothing can exist either: no existence check is needed. The
    // candidate is plain, so a parent equal to the root also rules out a non-plain root.
    if candidate
        .parent()
        .map(Path::components)
        .is_none_or(|parent| !parent.eq(worktrees_root.components()))
    {
        return Err(SelfEvolveError::InvalidWorktreePath(
            candidate.display().to_string(),
        ));
    }
    Ok(candidate.to_path_buf())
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
/// and verifies that the target path is neither the repository root nor an ancestor of it.
/// Destructive git commands run only when `repo_root` (recorded at launch — never a
/// re-resolved guess) is still a repository top level carrying the recorded `repo_id`, and
/// the worktree registered at the path is the instance recorded as `worktree_id` on exactly
/// `branch`. An existing directory is first moved aside atomically and re-verified, so a
/// concurrent re-creation at the same path is never deleted;
/// otherwise nothing is touched and [`WorktreeRemoval::Skipped`] is returned.
pub fn remove_worktree_and_branch(
    repo_root: &Path,
    repo_id: &str,
    worktree_id: &str,
    worktrees_root: &Path,
    worktree_path: &Path,
    branch: &str,
) -> Result<WorktreeRemoval, SelfEvolveError> {
    remove_worktree_and_branch_with(
        repo_root,
        repo_id,
        worktree_id,
        worktrees_root,
        worktree_path,
        branch,
        |_, _| {},
    )
}

/// Points inside [`remove_worktree_and_branch_with`] where tests race concurrent git runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovalStep {
    /// Identity verified; the worktree lock is not claimed yet.
    BeforeClaim,
    /// Lock claimed and the directory moved aside; nothing deleted yet.
    Claimed,
}

/// The `admin/locked` file this removal created with `create_new`. While it exists,
/// `git worktree lock`, `remove` and `prune` leave the worktree alone. Dropping it removes the
/// file only if it still holds this removal's token, so a lock someone else wrote is kept.
struct ClaimedWorktreeLock {
    path: PathBuf,
    token: String,
}

impl ClaimedWorktreeLock {
    /// `Ok(None)` when the worktree is already locked (by the user or git).
    fn claim(admin: &Path) -> std::io::Result<Option<Self>> {
        use std::io::Write as _;
        let path = admin.join("locked");
        let token = format!("tmate-deleting {}\n", new_repo_identity());
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                let lock = Self { path, token };
                if let Err(e) = file.write_all(lock.token.as_bytes()) {
                    drop(file);
                    let _ = std::fs::remove_file(&lock.path);
                    return Err(e);
                }
                Ok(Some(lock))
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn still_ours(&self) -> bool {
        std::fs::read_to_string(&self.path).is_ok_and(|content| content == self.token)
    }
}

impl Drop for ClaimedWorktreeLock {
    fn drop(&mut self) {
        if self.still_ours() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// [`remove_worktree_and_branch`] with a hook run at each [`RemovalStep`] (tests use it to
/// race concurrent re-creation and locking).
fn remove_worktree_and_branch_with(
    repo_root: &Path,
    repo_id: &str,
    worktree_id: &str,
    worktrees_root: &Path,
    worktree_path: &Path,
    branch: &str,
    mut at_step: impl FnMut(RemovalStep, &Path),
) -> Result<WorktreeRemoval, SelfEvolveError> {
    validate_self_evolve_branch(branch)?;
    let validated_path = validate_self_evolve_worktree_path(worktrees_root, worktree_path)?;

    if !is_verified_git_root(repo_root) {
        return Ok(WorktreeRemoval::Skipped(format!(
            "recorded repository {} is no longer a git repository root",
            repo_root.display()
        )));
    }
    let canon_git_root = canonical_git_root(repo_root)?;
    if repo_id.is_empty() || read_repo_identity(&canon_git_root).as_deref() != Some(repo_id) {
        return Ok(WorktreeRemoval::Skipped(format!(
            "repository at {} is not the one recorded at launch",
            canon_git_root.display()
        )));
    }
    if validated_path == canon_git_root || canon_git_root.starts_with(&validated_path) {
        return Err(SelfEvolveError::InvalidWorktreePath(format!(
            "refusing to delete main repository root {}",
            validated_path.display()
        )));
    }

    // Only the worktree instance created at launch may be removed: one re-created at the same
    // path (even on the same branch), an ordinary directory now sitting there, or an already
    // pruned registration carries no matching token, and is left alone with its branch.
    let Some(admin) = git_common_dir(&canon_git_root)
        .and_then(|common| worktree_admin_dir(&common, &validated_path))
    else {
        return Ok(WorktreeRemoval::Skipped(format!(
            "{} is no longer registered in {}",
            validated_path.display(),
            canon_git_root.display()
        )));
    };
    let expected_head = format!("ref: refs/heads/{branch}");
    let admin_is_ours = || {
        !worktree_id.is_empty()
            && read_identity_file(&admin.join(WORKTREE_IDENTITY_FILE)).as_deref()
                == Some(worktree_id)
            && std::fs::read_to_string(admin.join("HEAD"))
                .is_ok_and(|head| head.trim() == expected_head)
    };
    let not_ours = || {
        Ok(WorktreeRemoval::Skipped(format!(
            "{} is not the worktree instance created at launch on {branch}",
            validated_path.display()
        )))
    };
    if !admin_is_ours() {
        return not_ours();
    }
    // `git worktree lock` protects a worktree from removal; honour it like git does. The lock
    // is claimed with an atomic `create_new` on the same `admin/locked` file git uses, so from
    // here on a concurrent `git worktree lock` is refused by git ("already locked") instead of
    // racing the irreversible delete below.
    let locked_error = || {
        SelfEvolveError::GitFailed(format!(
            "{} is locked (git worktree lock); unlock it before deleting",
            validated_path.display()
        ))
    };
    at_step(RemovalStep::BeforeClaim, &validated_path);
    let claimed = match ClaimedWorktreeLock::claim(&admin) {
        Ok(Some(claimed)) => claimed,
        Ok(None) => return Err(locked_error()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return not_ours(),
        Err(e) => return Err(e.into()),
    };
    if !admin_is_ours() {
        return not_ours();
    }

    if std::fs::symlink_metadata(&validated_path).is_ok() {
        if !worktree_dir_points_to(&validated_path, &admin) {
            return not_ours();
        }
        // Move the directory aside atomically, then re-verify what was actually moved: a
        // concurrent git run may have re-created the worktree at this path between the check
        // above and the rename. Anything that fails the re-check is moved back untouched.
        let quarantine =
            validated_path.with_file_name(format!(".tmate-deleting-{}", new_repo_identity()));
        std::fs::rename(&validated_path, &quarantine)?;
        at_step(RemovalStep::Claimed, &validated_path);
        let move_back = |reason: &str| match std::fs::rename(&quarantine, &validated_path) {
            Ok(()) => format!("{} {reason}; left in place", validated_path.display()),
            Err(e) => format!(
                "{} {reason}; kept at {} ({e})",
                validated_path.display(),
                quarantine.display()
            ),
        };
        // git itself checks for `locked` before writing it, so a lock that slipped in between
        // that check and our claim shows up as a foreign token.
        if !claimed.still_ours() {
            return Err(SelfEvolveError::GitFailed(move_back(
                "was locked while being removed",
            )));
        }
        if !(worktree_dir_points_to(&quarantine, &admin) && admin_is_ours()) {
            return Ok(WorktreeRemoval::Skipped(move_back(
                "changed while being removed",
            )));
        }
        std::fs::remove_dir_all(&quarantine)?;
    }
    drop(claimed);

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

    Ok(WorktreeRemoval::Removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Windows CI regression: with the whole worktrees root gone, a worktree path spelled
    /// differently from git's record (8.3 short name / case / `..`) still resolves to the
    /// same location, so its registration and branch are found and cleaned up.
    #[test]
    fn canonical_lossy_matches_differently_spelled_paths_below_vanished_dirs() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let plain = dir.path().join("gone-root").join("tmate--x");
        let dotted = dir
            .path()
            .join("sub")
            .join("..")
            .join("gone-root")
            .join("tmate--x");
        assert_eq!(canonical_lossy(&dotted), canonical_lossy(&plain));
        #[cfg(windows)]
        {
            let upper = PathBuf::from(dir.path().to_string_lossy().to_uppercase())
                .join("gone-root")
                .join("tmate--x");
            assert_eq!(canonical_lossy(&upper), canonical_lossy(&plain));
        }
    }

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
        assert!(!provisioned.repo_id.is_empty());
        assert_eq!(
            remove_worktree_and_branch(
                &repo,
                &provisioned.repo_id,
                &provisioned.worktree_id,
                &worktrees,
                &provisioned.worktree_path,
                &plan.branch
            )
            .unwrap(),
            WorktreeRemoval::Removed
        );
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

    fn git_ok(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    }

    fn has_branch(repo: &Path, branch: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["show-ref", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .status()
            .unwrap()
            .success()
    }

    /// A repository with one launched Self-Evolve worktree:
    /// `(repo, worktrees_root, provisioned)`.
    fn launched_worktree(tmp: &Path, slug: &str) -> (PathBuf, PathBuf, WorktreeProvisionResult) {
        let repo = tmp.join("repo");
        let worktrees = tmp.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "x").unwrap();
        git_ok(&repo, &["init", "-q", "-b", "main"]);
        git_ok(&repo, &["config", "user.email", "t@example.com"]);
        git_ok(&repo, &["config", "user.name", "t"]);
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-qm", "init"]);
        let plan = build_self_evolve_plan(&repo, slug, &worktrees);
        let prov = materialize_worktree(&repo, &plan).unwrap();
        assert!(!prov.worktree_id.is_empty());
        (repo, worktrees, prov)
    }

    /// Review P1: git re-creates the worktree at the same path on the same branch right
    /// before it is moved aside; the re-check after the atomic move sees the new instance,
    /// moves it back and skips — its untracked files and the branch survive.
    #[test]
    fn concurrent_recreation_before_the_move_is_moved_back_untouched() {
        let tmp = tempdir().unwrap();
        let (repo, worktrees, prov) = launched_worktree(tmp.path(), "race");
        let wt = prov.worktree_path.clone();
        let wt_s = wt.to_string_lossy().into_owned();
        let untracked = wt.join("notes.txt");
        let out = remove_worktree_and_branch_with(
            &repo,
            &prov.repo_id,
            &prov.worktree_id,
            &worktrees,
            &wt,
            &prov.branch,
            |step, _| {
                if step == RemovalStep::BeforeClaim {
                    git_ok(&repo, &["worktree", "remove", "--force", &wt_s]);
                    git_ok(&repo, &["worktree", "add", "-q", &wt_s, &prov.branch]);
                    std::fs::write(&untracked, "new instance work").unwrap();
                }
            },
        )
        .unwrap();
        assert!(matches!(out, WorktreeRemoval::Skipped(_)), "{out:?}");
        assert!(untracked.is_file(), "the new instance stays at its path");
        assert!(has_branch(&repo, &prov.branch));
        let leftovers = std::fs::read_dir(&worktrees)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".tmate-deleting-")
            })
            .count();
        assert_eq!(leftovers, 0, "nothing is left in quarantine");
    }

    /// Review P2: with `worktree.useRelativePaths` (newer Git) both pointers are relative —
    /// the registration's `gitdir` to its admin dir, the worktree's `.git` to the worktree —
    /// not to the daemon's cwd; the launched worktree is still found and removed. The
    /// pointers are written by hand so older Git (which ignores that setting) covers it too.
    #[test]
    fn relative_path_worktrees_are_still_removed() {
        let tmp = tempdir().unwrap();
        let (repo, worktrees, prov) = launched_worktree(tmp.path(), "relative");
        let wt_name = prov.worktree_path.file_name().unwrap().to_string_lossy();
        let admins: Vec<PathBuf> = std::fs::read_dir(repo.join(".git").join("worktrees"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        let [admin] = admins.as_slice() else {
            panic!("expected one registration: {admins:?}");
        };
        let admin_name = admin.file_name().unwrap().to_string_lossy();
        // tmp/repo/.git/worktrees/<admin> <-> tmp/worktrees/<wt>
        std::fs::write(
            admin.join("gitdir"),
            format!("../../../../worktrees/{wt_name}/.git\n"),
        )
        .unwrap();
        std::fs::write(
            prov.worktree_path.join(".git"),
            format!("gitdir: ../../repo/.git/worktrees/{admin_name}\n"),
        )
        .unwrap();
        assert_eq!(
            remove_worktree_and_branch(
                &repo,
                &prov.repo_id,
                &prov.worktree_id,
                &worktrees,
                &prov.worktree_path,
                &prov.branch,
            )
            .unwrap(),
            WorktreeRemoval::Removed
        );
        assert!(!prov.worktree_path.exists());
        assert!(!has_branch(&repo, &prov.branch));
    }

    /// Review P1: a worktree locked with `git worktree lock` — before the check, or right
    /// before this removal claims the lock — is never deleted: removal fails and the directory, its
    /// untracked files and the branch stay in place.
    #[test]
    fn locked_worktree_is_refused_and_kept() {
        for lock_during_move in [false, true] {
            let tmp = tempdir().unwrap();
            let (repo, worktrees, prov) = launched_worktree(tmp.path(), "locked");
            let wt = prov.worktree_path.clone();
            let wt_s = wt.to_string_lossy().into_owned();
            let keep = wt.join("keep.txt");
            std::fs::write(&keep, "untracked work").unwrap();
            if !lock_during_move {
                git_ok(&repo, &["worktree", "lock", &wt_s]);
            }
            let out = remove_worktree_and_branch_with(
                &repo,
                &prov.repo_id,
                &prov.worktree_id,
                &worktrees,
                &wt,
                &prov.branch,
                |step, _| {
                    if lock_during_move && step == RemovalStep::BeforeClaim {
                        git_ok(&repo, &["worktree", "lock", &wt_s]);
                    }
                },
            );
            assert!(
                matches!(out, Err(SelfEvolveError::GitFailed(_))),
                "lock_during_move={lock_during_move}: {out:?}"
            );
            assert!(keep.is_file(), "untracked files survive");
            assert!(has_branch(&repo, &prov.branch));
            let leftovers = std::fs::read_dir(&worktrees)
                .unwrap()
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".tmate-deleting-")
                })
                .count();
            assert_eq!(leftovers, 0, "nothing is left in quarantine");
        }
    }

    fn quarantine_leftovers(worktrees: &Path) -> usize {
        std::fs::read_dir(worktrees)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".tmate-deleting-")
            })
            .count()
    }

    /// Review P1: once the removal holds the worktree lock, a concurrent `git worktree lock`
    /// is refused by git itself, the removal completes, and no registration, lock or branch
    /// is left behind.
    #[test]
    fn git_lock_after_the_claim_is_refused_and_removal_completes() {
        let tmp = tempdir().unwrap();
        let (repo, worktrees, prov) = launched_worktree(tmp.path(), "claimed");
        let wt = prov.worktree_path.clone();
        let wt_s = wt.to_string_lossy().into_owned();
        let mut external_lock_ok = None;
        let out = remove_worktree_and_branch_with(
            &repo,
            &prov.repo_id,
            &prov.worktree_id,
            &worktrees,
            &wt,
            &prov.branch,
            |step, _| {
                if step == RemovalStep::Claimed {
                    external_lock_ok = Some(
                        Command::new("git")
                            .arg("-C")
                            .arg(&repo)
                            .args(["worktree", "lock", "--reason", "user", &wt_s])
                            .output()
                            .unwrap()
                            .status
                            .success(),
                    );
                }
            },
        )
        .unwrap();
        assert_eq!(external_lock_ok, Some(false), "git must refuse the lock");
        assert_eq!(out, WorktreeRemoval::Removed);
        assert!(!wt.exists());
        assert!(!has_branch(&repo, &prov.branch));
        let registrations = std::fs::read_dir(repo.join(".git").join("worktrees"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(registrations, 0, "no stale registration or lock remains");
        assert_eq!(quarantine_leftovers(&worktrees), 0);
    }

    /// git checks for `admin/locked` before writing it, so its write can land just after our
    /// claim and overwrite it; the foreign lock is detected before deleting, the directory
    /// and its untracked files are moved back, and the user's lock is kept.
    #[test]
    fn lock_overwritten_after_the_claim_aborts_and_keeps_everything() {
        let tmp = tempdir().unwrap();
        let (repo, worktrees, prov) = launched_worktree(tmp.path(), "overwrite");
        let wt = prov.worktree_path.clone();
        let keep = wt.join("keep.txt");
        std::fs::write(&keep, "untracked work").unwrap();
        let mut lock_file = None;
        let out = remove_worktree_and_branch_with(
            &repo,
            &prov.repo_id,
            &prov.worktree_id,
            &worktrees,
            &wt,
            &prov.branch,
            |step, _| {
                if step == RemovalStep::Claimed {
                    let admin = git_common_dir(&repo)
                        .and_then(|common| {
                            std::fs::read_dir(common.join("worktrees"))
                                .ok()?
                                .flatten()
                                .next()
                        })
                        .unwrap()
                        .path();
                    let path = admin.join("locked");
                    std::fs::write(&path, "user reason\n").unwrap();
                    lock_file = Some(path);
                }
            },
        );
        assert!(matches!(out, Err(SelfEvolveError::GitFailed(_))), "{out:?}");
        assert!(keep.is_file(), "untracked files survive");
        assert!(has_branch(&repo, &prov.branch));
        let lock_file = lock_file.expect("hook ran");
        assert_eq!(
            std::fs::read_to_string(&lock_file).unwrap(),
            "user reason\n",
            "the user's lock is kept"
        );
        assert_eq!(quarantine_leftovers(&worktrees), 0);
    }

    /// Review P2: the launched worktree's directory was replaced by an ordinary directory
    /// while its registration survived; removal skips (no git failure) and keeps both the
    /// directory and the branch.
    #[test]
    fn ordinary_directory_at_the_recorded_path_is_skipped_and_kept() {
        let tmp = tempdir().unwrap();
        let (repo, worktrees, prov) = launched_worktree(tmp.path(), "plain");
        let wt = prov.worktree_path.clone();
        std::fs::remove_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        let file = wt.join("keep.txt");
        std::fs::write(&file, "ordinary").unwrap();
        let out = remove_worktree_and_branch(
            &repo,
            &prov.repo_id,
            &prov.worktree_id,
            &worktrees,
            &wt,
            &prov.branch,
        )
        .unwrap();
        assert!(matches!(out, WorktreeRemoval::Skipped(_)), "{out:?}");
        assert!(file.is_file());
        assert!(has_branch(&repo, &prov.branch));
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

    /// The whole worktrees root was removed from disk: a recorded `tmate--*` child is still a
    /// valid (already gone) target, but traversal, nesting, other names or paths outside the
    /// root stay rejected.
    #[test]
    fn path_guard_accepts_a_gone_child_when_the_whole_root_is_gone() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("self-evolve-worktrees");
        assert!(!root.exists());
        let gone = root.join("tmate--gone");
        assert_eq!(
            validate_self_evolve_worktree_path(&root, &gone).unwrap(),
            gone
        );
        for bad in [
            root.clone(),
            root.join("tmate--"),
            root.join("not-tmate"),
            root.join("tmate--a").join("nested"),
            root.join("..").join("tmate--x"),
            tmp.path().join("tmate--outside"),
            PathBuf::from("tmate--relative"),
        ] {
            assert!(
                validate_self_evolve_worktree_path(&root, &bad).is_err(),
                "{}",
                bad.display()
            );
        }
        // A root that is not a plain absolute path is never trusted lexically.
        for odd_root in [
            tmp.path()
                .join("missing")
                .join("..")
                .join("self-evolve-worktrees"),
            PathBuf::from("relative-worktrees"),
        ] {
            assert!(
                validate_self_evolve_worktree_path(&odd_root, &odd_root.join("tmate--x")).is_err(),
                "{}",
                odd_root.display()
            );
        }
        // Something still sits outside the gone root: never accepted.
        let outside = tmp.path().join("tmate--live");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(validate_self_evolve_worktree_path(&root, &outside).is_err());
    }

    /// One input rule set for both branches (root present or gone): absolute, no `.`/`..`,
    /// a `tmate--<slug>` name with a valid non-empty slug. An existing directory under an
    /// existing root is no exception, and neither is a `tmate--*` link to a sibling.
    #[test]
    fn path_guard_applies_the_same_input_rules_whether_or_not_the_root_exists() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("self-evolve-worktrees");
        let bad = |root: &Path| {
            vec![
                root.join("plain-dir"),
                root.join("tmate--"),
                root.join("tmate--a b"),
                root.join("tmate--a..b"),
                root.join("tmate--fix~1"),
                root.join("tmate--a^b"),
                root.join("tmate--a:b"),
                root.join("tmate--a?b"),
                root.join("tmate--a*b"),
                root.join("tmate--a[b"),
                root.join("tmate--a\tb"),
                root.join("tmate--a\u{1}b"),
                root.join("tmate--a@{b"),
                root.join("tmate--.hidden"),
                root.join("tmate--trail."),
                root.join("tmate--x.lock"),
                root.join("sub").join("..").join("tmate--dots"),
                root.join(".").join("tmate--cur"),
                PathBuf::from("tmate--relative"),
            ]
        };
        for gone_root in [true, false] {
            if !gone_root {
                for p in bad(&root).iter().chain([&root.join("sub")]) {
                    if p.is_absolute() {
                        let _ = std::fs::create_dir_all(p);
                    }
                }
                std::fs::create_dir_all(root.join("tmate--dots")).unwrap();
            }
            for candidate in bad(&root) {
                assert!(
                    validate_self_evolve_worktree_path(&root, &candidate).is_err(),
                    "root gone={gone_root}: {}",
                    candidate.display()
                );
            }
            assert!(validate_self_evolve_worktree_path(&root, &root.join("tmate--ok")).is_ok());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("plain-dir"), root.join("tmate--link")).unwrap();
            assert!(validate_self_evolve_worktree_path(&root, &root.join("tmate--link")).is_err());
        }
    }

    /// Slug rules match `git check-ref-format --branch` for every single-component slug.
    #[test]
    fn branch_guard_matches_git_check_ref_format() {
        let slugs = [
            "fix-1",
            "fix~1",
            "a^b",
            "a:b",
            "a?b",
            "a*b",
            "a[b",
            "a\\b",
            "a b",
            "a\tb",
            "a\u{1}b",
            "a\u{7f}b",
            "a..b",
            "a@{b",
            "a@b",
            "@",
            ".hidden",
            "trail.",
            "x.lock",
            "x.lockx",
            "a.b",
            "-lead",
            "ok_1",
            "caf\u{e9}",
        ];
        for slug in slugs {
            let branch = format!("self-evolve/{slug}");
            let Ok(out) = Command::new("git")
                .args(["check-ref-format", "--branch", &branch])
                .output()
            else {
                return; // git unavailable
            };
            assert_eq!(
                validate_self_evolve_branch(&branch).is_ok(),
                out.status.success(),
                "{slug:?}"
            );
        }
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
