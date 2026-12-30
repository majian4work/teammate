//! Multi-Repo Workspaces, Server-Local Path Aliases & Venvs (no FUSE/VFS),
//! and on-demand Structured Workspace Delta packaging/restoration for fast server switching.
//!
//! Background auto-checkpointing is strictly OFF by default and preserved only as an opt-in hook.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;
use tmate_domain::{LocalVenv, PathAlias, RepoMember, WorkspaceOwnership, WorkspaceRecord, new_id};

/// Default excluded directories when packaging a Workspace Delta for fast server switching.
pub const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    ".tm",
    "target",
    "build",
    "dist",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
];

/// Max individual loose/untracked file size (2 MiB) copied into an on-demand Workspace Delta.
pub const MAX_DELTA_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum WorkspaceSyncError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("workspace root does not exist: {0}")]
    MissingRoot(String),
    #[error("path escapes workspace root: {0}")]
    PathTraversal(String),
    #[error("git command failed in {repo}: {message}")]
    Git { repo: String, message: String },
}

/// Scan a real directory on disk (may be a single Git repo OR a plain non-Git directory
/// containing multiple cloned Git repositories + loose root files such as `AGENTS.md`).
pub fn scan_workspace(
    server_id: &str,
    root_path: impl AsRef<Path>,
    name_override: Option<String>,
) -> Result<WorkspaceRecord, WorkspaceSyncError> {
    let root = root_path.as_ref();
    if !root.exists() || !root.is_dir() {
        return Err(WorkspaceSyncError::MissingRoot(
            root.to_string_lossy().to_string(),
        ));
    }

    let mut repos = Vec::new();
    let mut root_files = Vec::new();

    if root.join(".git").exists() {
        repos.push(probe_git_repo(root, "."));
    }

    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let file_name = entry.file_name().to_string_lossy().to_string();
        if EXCLUDED_DIRS.contains(&file_name.as_str()) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            if path.join(".git").exists() {
                repos.push(probe_git_repo(&path, &file_name));
            }
        } else if path.is_file() {
            root_files.push(file_name);
        }
    }

    repos.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    root_files.sort();

    let root_str = root.to_string_lossy().to_string();
    let explicit_name = name_override
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(ToString::to_string);
    let name_pinned = explicit_name.is_some();
    let name =
        explicit_name.unwrap_or_else(|| tmate_domain::compute_local_workspace_auto_name(&root_str));

    Ok(WorkspaceRecord {
        id: new_id("ws"),
        workspace_num: 0,
        name,
        name_pinned,
        primary_server_id: server_id.to_string(),
        root_path: root_str,
        lead_pane_id: None,
        ownership: WorkspaceOwnership::Active,
        repos,
        root_files,
        auto_checkpoint_enabled: false, // Strictly OFF by default.
        tab_layouts: std::collections::BTreeMap::new(),
        updated_at: Utc::now(),
        extra: Default::default(),
    })
}

fn probe_git_repo(repo_dir: &Path, relative_path: &str) -> RepoMember {
    let name = if relative_path == "." {
        repo_dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "root".to_string())
    } else {
        relative_path.to_string()
    };

    let branch = git_stdout(repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let head_commit = git_stdout(repo_dir, &["rev-parse", "--short", "HEAD"]);
    let remote_url = git_stdout(repo_dir, &["config", "--get", "remote.origin.url"]);
    let dirty_files = git_stdout(repo_dir, &["status", "--porcelain"])
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);

    RepoMember {
        name,
        relative_path: relative_path.to_string(),
        branch,
        head_commit,
        remote_url,
        dirty_files,
        extra: Default::default(),
    }
}

fn hidden_command<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let out = hidden_command("git")
        .current_dir(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

/// Environment & mount projection generated from a server's own local Path Aliases & Local Venv.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalProjection {
    pub env_vars: BTreeMap<String, String>,
    pub container_ro_mounts: Vec<(String, String)>,
    pub linked_paths: Vec<PathBuf>,
}

/// Materialize server-local Path Aliases into `<working_dir>/.tm/<alias>` (Linux symlink /
/// Windows NTFS Directory Junction) + `$TM_<ALIAS>` env vars, and prepare selected venv activation.
/// Never syncs weights or venvs across servers.
pub fn project_server_local_environment(
    working_dir: &Path,
    aliases: &[PathAlias],
    selected_venv: Option<&LocalVenv>,
) -> Result<LocalProjection, WorkspaceSyncError> {
    let mut projection = LocalProjection::default();

    if !aliases.is_empty() {
        let tm_dir = working_dir.join(".tm");
        std::fs::create_dir_all(&tm_dir)?;
        for alias in aliases {
            let link_path = tm_dir.join(&alias.name);
            let target = Path::new(&alias.local_path);
            if link_path.exists() || link_path.symlink_metadata().is_ok() {
                let _ = remove_link_or_dir(&link_path);
            }
            if target.exists() {
                create_dir_link(target, &link_path)?;
                projection.linked_paths.push(link_path);
            }
            projection
                .env_vars
                .insert(alias.env_var_name(), alias.local_path.clone());
            projection
                .container_ro_mounts
                .push((alias.local_path.clone(), format!("/tm/{}", alias.name)));
        }
    }

    if let Some(venv) = selected_venv {
        projection
            .env_vars
            .insert("VIRTUAL_ENV".to_string(), venv.local_path.clone());
        let bin_dir = if cfg!(windows) {
            Path::new(&venv.local_path).join("Scripts")
        } else {
            Path::new(&venv.local_path).join("bin")
        };
        let sep = if cfg!(windows) { ";" } else { ":" };
        let existing_path = std::env::var("PATH").unwrap_or_default();
        projection.env_vars.insert(
            "PATH".to_string(),
            format!("{}{sep}{existing_path}", bin_dir.to_string_lossy()),
        );
    }

    Ok(projection)
}

fn remove_link_or_dir(path: &Path) -> std::io::Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.file_type().is_symlink() || meta.is_file() {
        std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
    } else {
        std::fs::remove_dir(path)
    }
}

#[cfg(unix)]
fn create_dir_link(target: &Path, link_path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link_path)
}

#[cfg(windows)]
fn create_dir_link(target: &Path, link_path: &Path) -> std::io::Result<()> {
    // Prefer NTFS Directory Junction via `mklink /J` so non-admin Windows users succeed cleanly.
    let status = hidden_command("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link_path.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        std::os::windows::fs::symlink_dir(target, link_path)
    }
}

/// Compact on-demand Structured Workspace Delta for fast server switching (Handoff / Remote Verify).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceDelta {
    pub workspace_name: String,
    pub source_server_id: String,
    pub created_at: String,
    pub repos: Vec<RepoDelta>,
    pub root_files: Vec<InlineFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoDelta {
    pub relative_path: String,
    pub branch: Option<String>,
    pub head_commit: Option<String>,
    pub remote_url: Option<String>,
    pub uncommitted_diff: String,
    pub untracked_files: Vec<InlineFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlineFile {
    pub relative_path: String,
    pub content: Vec<u8>,
}

/// Package an on-demand Workspace Delta (member Git uncommitted diffs, small untracked files,
/// and non-ignored top-level workspace files). Strictly excludes `target/`, `node_modules/`,
/// model weights, and Python venvs.
pub fn package_workspace_delta(
    workspace: &WorkspaceRecord,
) -> Result<WorkspaceDelta, WorkspaceSyncError> {
    let root = Path::new(&workspace.root_path);
    if !root.exists() {
        return Err(WorkspaceSyncError::MissingRoot(workspace.root_path.clone()));
    }

    let mut repo_deltas = Vec::new();
    for repo in &workspace.repos {
        let repo_dir = if repo.relative_path == "." {
            root.to_path_buf()
        } else {
            root.join(&repo.relative_path)
        };
        let uncommitted_diff = hidden_command("git")
            .current_dir(&repo_dir)
            .args(["diff", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();

        let untracked_list = hidden_command("git")
            .current_dir(&repo_dir)
            .args(["ls-files", "--others", "--exclude-standard"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();

        let mut untracked_files = Vec::new();
        for rel in untracked_list
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        {
            let full = repo_dir.join(rel);
            if let Ok(meta) = full.metadata()
                && meta.is_file()
                && meta.len() <= MAX_DELTA_FILE_BYTES
                && let Ok(bytes) = std::fs::read(&full)
            {
                untracked_files.push(InlineFile {
                    relative_path: rel.to_string(),
                    content: bytes,
                });
            }
        }

        repo_deltas.push(RepoDelta {
            relative_path: repo.relative_path.clone(),
            branch: repo.branch.clone(),
            head_commit: repo.head_commit.clone(),
            remote_url: repo.remote_url.clone(),
            uncommitted_diff,
            untracked_files,
        });
    }

    let mut root_files = Vec::new();
    for file_name in &workspace.root_files {
        let full = root.join(file_name);
        if let Ok(meta) = full.metadata()
            && meta.is_file()
            && meta.len() <= MAX_DELTA_FILE_BYTES
            && let Ok(bytes) = std::fs::read(&full)
        {
            root_files.push(InlineFile {
                relative_path: file_name.clone(),
                content: bytes,
            });
        }
    }

    Ok(WorkspaceDelta {
        workspace_name: workspace.name.clone(),
        source_server_id: workspace.primary_server_id.clone(),
        created_at: Utc::now().to_rfc3339(),
        repos: repo_deltas,
        root_files,
    })
}

/// Outcome returned by [`resolve_and_apply_workspace_delta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedDeltaOutcome {
    /// Final directory where the workspace delta was materialized (or reused).
    pub target_path: PathBuf,
    /// Number of patches applied.
    pub patches_applied: usize,
    /// True when a hard conflict (e.g. different Git repo or missing path outside `$HOME`)
    /// forced falling back to the isolated workspace directory.
    pub fell_back_to_isolated: bool,
}

fn normalize_git_remote(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    if let Some(rest) = trimmed.strip_prefix("git@")
        && let Some((host, path)) = rest.split_once(':')
    {
        return format!("{}/{}", host.to_ascii_lowercase(), path);
    }
    trimmed
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("ssh://")
        .to_ascii_lowercase()
}

fn git_remote_origin(dir: &Path) -> Option<String> {
    let out = hidden_command("git")
        .current_dir(dir)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn is_same_git_repo(
    repo_dir: &Path,
    expected_remote: Option<&str>,
    expected_head: Option<&str>,
) -> bool {
    if !repo_dir.join(".git").exists() {
        return false;
    }
    if let (Some(actual), Some(expected)) = (git_remote_origin(repo_dir), expected_remote) {
        return normalize_git_remote(&actual) == normalize_git_remote(expected);
    }
    if let Some(head) = expected_head
        && !head.trim().is_empty()
        && let Ok(out) = hidden_command("git")
            .current_dir(repo_dir)
            .args(["rev-parse", "--verify", &format!("{head}^{{commit}}")])
            .output()
        && out.status.success()
    {
        return true;
    }
    false
}

fn auto_stash_if_dirty(repo_dir: &Path) {
    let Ok(out) = hidden_command("git")
        .current_dir(repo_dir)
        .args(["status", "--porcelain"])
        .output()
    else {
        return;
    };
    if out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
        let _ = hidden_command("git")
            .current_dir(repo_dir)
            .args(["stash", "push", "-u", "-m", "teammate-handoff-pre-apply"])
            .status();
    }
}

fn dir_is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut it| it.next().is_none())
        .unwrap_or(false)
}

fn is_teammate_managed_dir(dir: &Path) -> bool {
    dir.join(".tm").exists()
}

fn write_tm_marker(dir: &Path, workspace_name: &str) {
    let tm_dir = dir.join(".tm");
    if std::fs::create_dir_all(&tm_dir).is_ok() {
        let escaped_name = workspace_name.replace('\\', "\\\\").replace('"', "\\\"");
        let marker = format!(
            "{{\"workspace\":\"{escaped_name}\",\"updated_at\":\"{}\"}}\n",
            Utc::now().to_rfc3339()
        );
        let _ = std::fs::write(tm_dir.join("workspace.json"), marker);
    }
}

fn path_is_inside_home(path: &Path, home_dir: Option<&Path>) -> bool {
    let Some(home) = home_dir else {
        return false;
    };
    let norm_home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    // Walk up to the nearest existing ancestor so non-existent paths under `$HOME` still match.
    let mut cur = path;
    while !cur.exists() {
        let Some(parent) = cur.parent() else {
            return path.starts_with(home) || path.starts_with(&norm_home);
        };
        cur = parent;
    }
    let norm_cur = cur.canonicalize().unwrap_or_else(|_| cur.to_path_buf());
    norm_cur.starts_with(&norm_home)
}

fn apply_repo_delta_into(
    repo: &RepoDelta,
    repo_dir: &Path,
    preserve_existing_files: bool,
) -> Result<usize, WorkspaceSyncError> {
    std::fs::create_dir_all(repo_dir)?;

    if repo_dir.join(".git").exists() {
        auto_stash_if_dirty(repo_dir);
    }

    for uf in &repo.untracked_files {
        let dest = repo_dir.join(&uf.relative_path);
        if preserve_existing_files && dest.exists() {
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, &uf.content)?;
    }

    if !repo.uncommitted_diff.trim().is_empty() {
        let patch_file = repo_dir.join(".tmate-handoff.patch");
        std::fs::write(&patch_file, &repo.uncommitted_diff)?;
        if repo_dir.join(".git").exists() {
            let status = hidden_command("git")
                .current_dir(repo_dir)
                .args(["apply", "--3way", ".tmate-handoff.patch"])
                .status();
            if let Ok(s) = status
                && s.success()
            {
                let _ = std::fs::remove_file(&patch_file);
            }
        }
        return Ok(1);
    }
    Ok(0)
}

/// Resolve the target directory for an incoming Handoff delta using Teammate's safe home-dir
/// creation & same-name directory rules, then materialize the delta:
///
/// 1. Missing directory inside `$HOME` -> auto-create + mark `.tm/workspace.json` + apply.
/// 2. Missing directory outside `$HOME` -> never create; fall back to `isolated_fallback`.
/// 3. Existing directory with top-level `.git`:
///    - Same Git repo -> auto-stash if dirty + apply in place.
///    - Different Git repo -> never touch; fall back to `isolated_fallback`.
/// 4. Existing directory without top-level `.git`:
///    - Multi-repo workspace (sub-repos in `delta.repos`) -> reuse top-level dir; per-subrepo apply
///      (same-repo stash+apply, missing subrepo create, conflicting subrepo untouched).
///    - Empty or Teammate-managed (`.tm/`) dir -> reuse and apply directly.
///    - Plain non-empty dir -> reuse as CWD without overwriting existing files.
pub fn resolve_and_apply_workspace_delta(
    delta: &WorkspaceDelta,
    requested_target: Option<&Path>,
    isolated_fallback: &Path,
    home_dir: Option<&Path>,
) -> Result<AppliedDeltaOutcome, WorkspaceSyncError> {
    let Some(requested) = requested_target else {
        let patches = apply_workspace_delta(delta, isolated_fallback)?;
        return Ok(AppliedDeltaOutcome {
            target_path: isolated_fallback.to_path_buf(),
            patches_applied: patches,
            fell_back_to_isolated: false,
        });
    };

    // Case 1 & 2: requested path does not exist yet.
    if !requested.exists() {
        if path_is_inside_home(requested, home_dir) {
            let patches = apply_workspace_delta(delta, requested)?;
            write_tm_marker(requested, &delta.workspace_name);
            return Ok(AppliedDeltaOutcome {
                target_path: requested.to_path_buf(),
                patches_applied: patches,
                fell_back_to_isolated: false,
            });
        }
        let patches = apply_workspace_delta(delta, isolated_fallback)?;
        return Ok(AppliedDeltaOutcome {
            target_path: isolated_fallback.to_path_buf(),
            patches_applied: patches,
            fell_back_to_isolated: true,
        });
    }

    if !requested.is_dir() {
        let patches = apply_workspace_delta(delta, isolated_fallback)?;
        return Ok(AppliedDeltaOutcome {
            target_path: isolated_fallback.to_path_buf(),
            patches_applied: patches,
            fell_back_to_isolated: true,
        });
    }

    // Case 3: existing directory with a top-level `.git` repo.
    if requested.join(".git").exists() {
        let top_repo = delta.repos.iter().find(|r| r.relative_path == ".");
        let same_repo = top_repo.is_some_and(|r| {
            is_same_git_repo(requested, r.remote_url.as_deref(), r.head_commit.as_deref())
        });
        if !same_repo {
            let patches = apply_workspace_delta(delta, isolated_fallback)?;
            return Ok(AppliedDeltaOutcome {
                target_path: isolated_fallback.to_path_buf(),
                patches_applied: patches,
                fell_back_to_isolated: true,
            });
        }
        let patches = apply_workspace_delta(delta, requested)?;
        return Ok(AppliedDeltaOutcome {
            target_path: requested.to_path_buf(),
            patches_applied: patches,
            fell_back_to_isolated: false,
        });
    }

    // Case 4: existing directory WITHOUT a top-level `.git`.
    let has_sub_repos = delta.repos.iter().any(|r| r.relative_path != ".");
    let empty_or_managed = dir_is_empty(requested) || is_teammate_managed_dir(requested);
    let preserve_existing = !empty_or_managed;

    for rf in &delta.root_files {
        let dest = requested.join(&rf.relative_path);
        if preserve_existing && dest.exists() {
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, &rf.content)?;
    }

    let mut patches_applied = 0usize;
    if has_sub_repos {
        for repo in &delta.repos {
            if repo.relative_path == "." {
                continue;
            }
            let repo_dir = requested.join(&repo.relative_path);
            if repo_dir.join(".git").exists()
                && !is_same_git_repo(
                    &repo_dir,
                    repo.remote_url.as_deref(),
                    repo.head_commit.as_deref(),
                )
            {
                // Conflicting sub-repo: leave it untouched.
                continue;
            }
            let sub_preserve = repo_dir.exists()
                && !dir_is_empty(&repo_dir)
                && !is_teammate_managed_dir(&repo_dir)
                && !repo_dir.join(".git").exists();
            patches_applied += apply_repo_delta_into(repo, &repo_dir, sub_preserve)?;
        }
    } else if empty_or_managed {
        for repo in &delta.repos {
            let repo_dir = if repo.relative_path == "." {
                requested.to_path_buf()
            } else {
                requested.join(&repo.relative_path)
            };
            patches_applied += apply_repo_delta_into(repo, &repo_dir, false)?;
        }
        write_tm_marker(requested, &delta.workspace_name);
    }

    Ok(AppliedDeltaOutcome {
        target_path: requested.to_path_buf(),
        patches_applied,
        fell_back_to_isolated: false,
    })
}

/// Materialize a Workspace Delta onto a target server's directory (creates workspace folder if needed,
/// writes root files and untracked files, and applies uncommitted patches where matching repos exist).
pub fn apply_workspace_delta(
    delta: &WorkspaceDelta,
    target_root: &Path,
) -> Result<usize, WorkspaceSyncError> {
    std::fs::create_dir_all(target_root)?;

    for rf in &delta.root_files {
        let dest = target_root.join(&rf.relative_path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, &rf.content)?;
    }

    let mut applied_patches = 0usize;
    for repo in &delta.repos {
        let repo_dir = if repo.relative_path == "." {
            target_root.to_path_buf()
        } else {
            target_root.join(&repo.relative_path)
        };
        applied_patches += apply_repo_delta_into(repo, &repo_dir, false)?;
    }

    Ok(applied_patches)
}

/// Default maximum bytes read for a single workspace file preview (256 KiB).
pub const MAX_PREVIEW_FILE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFile {
    pub relative_path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewFile {
    pub relative_path: String,
    pub content: String,
    pub truncated: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub repo: String,
    pub relative_path: String,
    pub status: String,
    pub diff_text: String,
}

/// List ONLY the direct children (single level, folders first then files) inside `root/subpath`.
/// Safely rejects any path traversal outside `root`.
pub fn list_workspace_dir(
    root: &Path,
    subpath: &str,
    max_entries: usize,
) -> Result<Vec<ListedFile>, WorkspaceSyncError> {
    if !root.exists() || !root.is_dir() {
        return Err(WorkspaceSyncError::MissingRoot(
            root.to_string_lossy().to_string(),
        ));
    }
    let canonical_root = root.canonicalize()?;
    let trimmed = subpath.trim().trim_matches('/').trim_matches('\\');
    let target_dir = if trimmed.is_empty() || trimmed == "." {
        canonical_root.clone()
    } else {
        let joined = root.join(trimmed).canonicalize()?;
        if !joined.starts_with(&canonical_root) {
            return Err(WorkspaceSyncError::PathTraversal(subpath.to_string()));
        }
        joined
    };

    if !target_dir.is_dir() {
        return Err(WorkspaceSyncError::MissingRoot(
            target_dir.to_string_lossy().to_string(),
        ));
    }

    let cap = max_entries.clamp(1, 2000);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&target_dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if EXCLUDED_DIRS.contains(&name.as_str()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let rel = entry
            .path()
            .strip_prefix(&canonical_root)
            .unwrap_or(&entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        if meta.is_dir() {
            out.push(ListedFile {
                relative_path: rel,
                is_dir: true,
                size_bytes: 0,
            });
        } else if meta.is_file() {
            out.push(ListedFile {
                relative_path: rel,
                is_dir: false,
                size_bytes: meta.len(),
            });
        }
    }

    // Folders first, then files; alphabetical within each group.
    out.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            a.relative_path
                .to_ascii_lowercase()
                .cmp(&b.relative_path.to_ascii_lowercase())
        })
    });
    out.truncate(cap);
    Ok(out)
}

/// Recursively list workspace files (up to `max_entries`, skipping heavy/ignored directories like
/// `.git`, `target`, `node_modules`, and `.venv`) for the unified right-hand `Files` inspector.
pub fn list_workspace_files(
    root: &Path,
    max_entries: usize,
) -> Result<Vec<ListedFile>, WorkspaceSyncError> {
    if !root.exists() || !root.is_dir() {
        return Err(WorkspaceSyncError::MissingRoot(
            root.to_string_lossy().to_string(),
        ));
    }
    let cap = max_entries.clamp(1, 2000);
    let mut out = Vec::new();
    walk_workspace_files(root, root, 0, cap, &mut out)?;
    out.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(out)
}

fn walk_workspace_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    cap: usize,
    out: &mut Vec<ListedFile>,
) -> Result<(), WorkspaceSyncError> {
    if depth > 5 || out.len() >= cap {
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        if out.len() >= cap {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if EXCLUDED_DIRS.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");

        if meta.is_dir() {
            out.push(ListedFile {
                relative_path: rel,
                is_dir: true,
                size_bytes: 0,
            });
            walk_workspace_files(root, &path, depth + 1, cap, out)?;
        } else if meta.is_file() {
            out.push(ListedFile {
                relative_path: rel,
                is_dir: false,
                size_bytes: meta.len(),
            });
        }
    }
    Ok(())
}

/// Safely read a UTF-8 (lossy) preview of a file inside `root`, rejecting any path traversal
/// outside the workspace root and bounding memory reads to `MAX_PREVIEW_FILE_BYTES`.
pub fn read_workspace_file_safe(
    root: &Path,
    relative_path: &str,
) -> Result<PreviewFile, WorkspaceSyncError> {
    use std::io::Read;

    if !root.exists() || !root.is_dir() {
        return Err(WorkspaceSyncError::MissingRoot(
            root.to_string_lossy().to_string(),
        ));
    }
    let canonical_root = root.canonicalize()?;
    let target = root.join(relative_path);
    let canonical_target = target.canonicalize()?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err(WorkspaceSyncError::PathTraversal(relative_path.to_string()));
    }

    let meta = std::fs::metadata(&canonical_target)?;
    let size_bytes = meta.len();
    let mut file = std::fs::File::open(&canonical_target)?;
    let mut buf = Vec::with_capacity((size_bytes as usize).min(MAX_PREVIEW_FILE_BYTES));
    file.by_ref()
        .take((MAX_PREVIEW_FILE_BYTES as u64) + 1)
        .read_to_end(&mut buf)?;

    let truncated = buf.len() > MAX_PREVIEW_FILE_BYTES;
    if truncated {
        buf.truncate(MAX_PREVIEW_FILE_BYTES);
    }

    Ok(PreviewFile {
        relative_path: relative_path.replace('\\', "/"),
        content: String::from_utf8_lossy(&buf).into_owned(),
        truncated,
        size_bytes,
    })
}

/// Collect uncommitted unified diffs across a single-repo or non-Git Multi-Repo Workspace.
pub fn collect_workspace_diffs(root: &Path) -> Result<Vec<DiffEntry>, WorkspaceSyncError> {
    if !root.exists() || !root.is_dir() {
        return Err(WorkspaceSyncError::MissingRoot(
            root.to_string_lossy().to_string(),
        ));
    }

    let mut repo_dirs: Vec<(String, PathBuf)> = Vec::new();
    if root.join(".git").exists() {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "root".to_string());
        repo_dirs.push((name, root.to_path_buf()));
    } else if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if !EXCLUDED_DIRS.contains(&name.as_str()) && p.is_dir() && p.join(".git").exists() {
                repo_dirs.push((name, p));
            }
        }
    }
    repo_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (repo_name, repo_dir) in repo_dirs {
        let status_out = hidden_command("git")
            .current_dir(&repo_dir)
            .args(["status", "--porcelain"])
            .output();
        let Ok(status_out) = status_out else {
            continue;
        };
        if !status_out.status.success() {
            continue;
        }
        let status_text = String::from_utf8_lossy(&status_out.stdout);
        for line in status_text.lines() {
            if line.len() < 4 {
                continue;
            }
            let code = line[..2].trim().to_string();
            let rel_file = line[3..].trim().trim_matches('"').to_string();
            if rel_file.is_empty() {
                continue;
            }

            let diff_text = if code == "??" {
                // Render untracked file preview as added diff lines (bounded)
                match read_workspace_file_safe(&repo_dir, &rel_file) {
                    Ok(pf) => {
                        let mut s = format!("--- /dev/null\n+++ b/{rel_file}\n@@ -0,0 +1 @@\n");
                        for l in pf.content.lines().take(200) {
                            s.push('+');
                            s.push_str(l);
                            s.push('\n');
                        }
                        s
                    }
                    Err(_) => String::new(),
                }
            } else {
                hidden_command("git")
                    .current_dir(&repo_dir)
                    .args(["diff", "HEAD", "--", &rel_file])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                    .unwrap_or_default()
            };

            out.push(DiffEntry {
                repo: repo_name.clone(),
                relative_path: rel_file,
                status: if code.is_empty() { "M".into() } else { code },
                diff_text,
            });
        }
    }

    Ok(out)
}

/// Optional opt-in checkpoint policy (disabled by default across Teammate).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointPolicy {
    pub enabled: bool,
    pub debounce_secs: u64,
    pub max_delta_mb: u64,
}

impl Default for CheckpointPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            debounce_secs: 60,
            max_delta_mb: 10,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn scans_non_git_multi_repo_workspace_and_projects_local_aliases() {
        let root = tempdir().unwrap();
        let weights = tempdir().unwrap();
        std::fs::write(weights.path().join("qwen.safetensors"), b"weights").unwrap();

        // Plain non-Git workspace parent with loose AGENTS.md + two cloned git repos
        std::fs::write(root.path().join("AGENTS.md"), "# Workspace rules").unwrap();
        for name in ["api-service", "inference-engine"] {
            let r = root.path().join(name);
            std::fs::create_dir_all(&r).unwrap();
            Command::new("git")
                .current_dir(&r)
                .args(["init", "-q"])
                .status()
                .unwrap();
            Command::new("git")
                .current_dir(&r)
                .args(["config", "user.email", "t@t"])
                .status()
                .unwrap();
            Command::new("git")
                .current_dir(&r)
                .args(["config", "user.name", "T"])
                .status()
                .unwrap();
            std::fs::write(r.join("README.md"), "init\n").unwrap();
            Command::new("git")
                .current_dir(&r)
                .args(["add", "."])
                .status()
                .unwrap();
            Command::new("git")
                .current_dir(&r)
                .args(["commit", "-qm", "init"])
                .status()
                .unwrap();
        }
        // Create an uncommitted modification + untracked file in inference-engine
        std::fs::write(
            root.path().join("inference-engine/README.md"),
            "init\npatched\n",
        )
        .unwrap();
        std::fs::write(root.path().join("inference-engine/new_note.txt"), "wip").unwrap();

        let ws = scan_workspace("gpu-01", root.path(), None).unwrap();
        assert_eq!(ws.repos.len(), 2);
        assert_eq!(ws.root_files, vec!["AGENTS.md".to_string()]);
        assert!(!ws.auto_checkpoint_enabled);

        // Project server-local alias
        let alias = PathAlias {
            name: "models".into(),
            local_path: weights.path().to_string_lossy().to_string(),
            read_only: true,
            description: "Local weights".into(),
            ..Default::default()
        };
        let proj = project_server_local_environment(root.path(), &[alias], None).unwrap();
        assert!(root.path().join(".tm/models/qwen.safetensors").exists());
        assert_eq!(
            proj.env_vars.get("TM_MODELS").map(String::as_str),
            Some(weights.path().to_string_lossy().as_ref())
        );

        // Package & restore delta onto a simulated second server directory
        let delta = package_workspace_delta(&ws).unwrap();
        let target = tempdir().unwrap();
        let patches = apply_workspace_delta(&delta, target.path()).unwrap();
        assert_eq!(patches, 1);
        assert!(target.path().join("AGENTS.md").exists());
        assert!(target.path().join("inference-engine/new_note.txt").exists());

        // Verify workspace file listing, safe preview read, traversal guard, and multi-repo diffs
        let files = list_workspace_files(root.path(), 100).unwrap();
        assert!(
            files
                .iter()
                .any(|f| f.relative_path == "AGENTS.md" && !f.is_dir)
        );
        assert!(!files.iter().any(|f| f.relative_path.contains(".git")));

        // Verify single-level directory listing (folders first, no deep flattening)
        let top_level = list_workspace_dir(root.path(), "", 100).unwrap();
        assert!(
            top_level
                .iter()
                .any(|f| f.relative_path == "api-service" && f.is_dir)
        );
        assert!(
            top_level
                .iter()
                .any(|f| f.relative_path == "AGENTS.md" && !f.is_dir)
        );
        assert!(!top_level.iter().any(|f| f.relative_path.contains('/')));
        assert!(top_level[0].is_dir);

        let sub = list_workspace_dir(root.path(), "inference-engine", 100).unwrap();
        assert!(
            sub.iter()
                .any(|f| f.relative_path == "inference-engine/README.md" && !f.is_dir)
        );

        let preview = read_workspace_file_safe(root.path(), "AGENTS.md").unwrap();
        assert_eq!(preview.content, "# Workspace rules");
        assert!(!preview.truncated);

        assert!(matches!(
            read_workspace_file_safe(root.path(), "../outside.txt"),
            Err(WorkspaceSyncError::PathTraversal(_)) | Err(WorkspaceSyncError::Io(_))
        ));

        let diffs = collect_workspace_diffs(root.path()).unwrap();
        assert!(diffs.iter().any(|d| d.repo == "inference-engine"
            && d.relative_path == "README.md"
            && d.diff_text.contains("+patched")));
        assert!(diffs.iter().any(|d| d.repo == "inference-engine"
            && d.relative_path == "new_note.txt"
            && d.status == "??"));
    }

    #[test]
    fn resolve_and_apply_enforces_home_creation_and_conflict_rules() {
        let fake_home = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let isolated = tempdir().unwrap();

        let make_delta = |remote: Option<&str>, root_content: &[u8]| WorkspaceDelta {
            workspace_name: "proj".into(),
            source_server_id: "local".into(),
            created_at: Utc::now().to_rfc3339(),
            repos: remote
                .map(|u| {
                    vec![RepoDelta {
                        relative_path: ".".into(),
                        branch: Some("main".into()),
                        head_commit: None,
                        remote_url: Some(u.into()),
                        uncommitted_diff: String::new(),
                        untracked_files: Vec::new(),
                    }]
                })
                .unwrap_or_default(),
            root_files: vec![InlineFile {
                relative_path: "note.txt".into(),
                content: root_content.to_vec(),
            }],
        };

        // 1. Missing directory inside $HOME -> auto-created with .tm marker.
        let missing_in_home = fake_home.path().join("new-proj");
        let out1 = resolve_and_apply_workspace_delta(
            &make_delta(None, b"hello"),
            Some(&missing_in_home),
            isolated.path(),
            Some(fake_home.path()),
        )
        .unwrap();
        assert_eq!(out1.target_path, missing_in_home);
        assert!(!out1.fell_back_to_isolated);
        assert!(missing_in_home.join(".tm/workspace.json").exists());
        assert_eq!(
            std::fs::read(missing_in_home.join("note.txt")).unwrap(),
            b"hello"
        );

        // 2. Missing directory outside $HOME -> never created; falls back to isolated.
        let missing_outside = outside.path().join("no-create");
        let iso2 = isolated.path().join("iso2");
        let out2 = resolve_and_apply_workspace_delta(
            &make_delta(None, b"outside"),
            Some(&missing_outside),
            &iso2,
            Some(fake_home.path()),
        )
        .unwrap();
        assert!(!missing_outside.exists());
        assert_eq!(out2.target_path, iso2);
        assert!(out2.fell_back_to_isolated);

        // 3. Existing plain non-empty directory -> reused as CWD without overwriting existing files.
        let plain_dir = fake_home.path().join("plain-ws");
        std::fs::create_dir_all(&plain_dir).unwrap();
        std::fs::write(plain_dir.join("note.txt"), b"keep-local").unwrap();
        let out3 = resolve_and_apply_workspace_delta(
            &make_delta(None, b"incoming"),
            Some(&plain_dir),
            isolated.path(),
            Some(fake_home.path()),
        )
        .unwrap();
        assert_eq!(out3.target_path, plain_dir);
        assert!(!out3.fell_back_to_isolated);
        assert_eq!(
            std::fs::read(plain_dir.join("note.txt")).unwrap(),
            b"keep-local"
        );

        // 4. Existing top-level different Git repo -> untouched, falls back to isolated.
        let diff_repo = fake_home.path().join("other-repo");
        std::fs::create_dir_all(&diff_repo).unwrap();
        Command::new("git")
            .current_dir(&diff_repo)
            .args(["init", "-q"])
            .status()
            .unwrap();
        Command::new("git")
            .current_dir(&diff_repo)
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/org/other.git",
            ])
            .status()
            .unwrap();
        let iso4 = isolated.path().join("iso4");
        let out4 = resolve_and_apply_workspace_delta(
            &make_delta(Some("git@github.com:org/teammate.git"), b"from-teammate"),
            Some(&diff_repo),
            &iso4,
            Some(fake_home.path()),
        )
        .unwrap();
        assert_eq!(out4.target_path, iso4);
        assert!(out4.fell_back_to_isolated);
        assert!(!diff_repo.join("note.txt").exists());

        // 5. Same Git repo (SSH vs HTTPS remote equivalence) -> reused in place.
        let out5 = resolve_and_apply_workspace_delta(
            &make_delta(Some("git@github.com:org/other"), b"matched"),
            Some(&diff_repo),
            isolated.path(),
            Some(fake_home.path()),
        )
        .unwrap();
        assert_eq!(out5.target_path, diff_repo);
        assert!(!out5.fell_back_to_isolated);
        assert_eq!(
            std::fs::read(diff_repo.join("note.txt")).unwrap(),
            b"matched"
        );
    }
}
