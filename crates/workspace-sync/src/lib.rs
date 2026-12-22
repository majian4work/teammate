//! Multi-Repo Workspaces, Server-Local Path Aliases & Venvs (no FUSE/VFS),
//! and on-demand Structured Workspace Delta packaging/restoration for fast server switching.
//!
//! Background auto-checkpointing is strictly OFF by default and preserved only as an opt-in hook.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use teammate_domain::{
    LocalVenv, PathAlias, RepoMember, WorkspaceOwnership, WorkspaceRecord, new_id,
};
use thiserror::Error;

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

    let name = name_override.unwrap_or_else(|| {
        root.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "workspace".to_string())
    });

    Ok(WorkspaceRecord {
        id: new_id("ws"),
        name,
        primary_server_id: server_id.to_string(),
        root_path: root.to_string_lossy().to_string(),
        ownership: WorkspaceOwnership::Active,
        repos,
        root_files,
        auto_checkpoint_enabled: false, // Strictly OFF by default.
        updated_at: Utc::now(),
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
    }
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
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
    let status = Command::new("cmd")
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
        let uncommitted_diff = Command::new("git")
            .current_dir(&repo_dir)
            .args(["diff", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();

        let untracked_list = Command::new("git")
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
        std::fs::create_dir_all(&repo_dir)?;

        for uf in &repo.untracked_files {
            let dest = repo_dir.join(&uf.relative_path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&dest, &uf.content)?;
        }

        if !repo.uncommitted_diff.trim().is_empty() {
            let patch_file = repo_dir.join(".teammate-handoff.patch");
            std::fs::write(&patch_file, &repo.uncommitted_diff)?;
            if repo_dir.join(".git").exists() {
                let status = Command::new("git")
                    .current_dir(&repo_dir)
                    .args(["apply", "--3way", ".teammate-handoff.patch"])
                    .status();
                if let Ok(s) = status
                    && s.success()
                {
                    let _ = std::fs::remove_file(&patch_file);
                }
            }
            applied_patches += 1;
        }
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
        let status_out = Command::new("git")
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
                Command::new("git")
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
}
