use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git_stdout(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn emit_git_rerun_hints() {
    println!("cargo:rerun-if-env-changed=TMATE_GIT_SHA");
    println!("cargo:rerun-if-env-changed=TMATE_BUILD_PROFILE");

    let Some(head_rel) = git_stdout(&["rev-parse", "--git-path", "HEAD"]) else {
        return;
    };
    let head_path = PathBuf::from(&head_rel);
    if head_path.exists() {
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Ok(head_contents) = fs::read_to_string(&head_path)
            && let Some(ref_name) = head_contents.trim().strip_prefix("ref: ")
            && let Some(ref_rel) = git_stdout(&["rev-parse", "--git-path", ref_name.trim()])
        {
            let ref_path = Path::new(&ref_rel);
            if ref_path.exists() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
        }
    }
}

fn main() {
    emit_git_rerun_hints();

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let profile = env::var("TMATE_BUILD_PROFILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("PROFILE").ok())
        .unwrap_or_else(|| "unknown".to_string());

    let git_sha = match env::var("TMATE_GIT_SHA")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        Some(explicit) => explicit,
        None => {
            let mut sha =
                git_stdout(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".into());
            let dirty = git_stdout(&["status", "--porcelain"]).is_some();
            if dirty && sha != "unknown" {
                sha.push_str("-dirty");
            }
            sha
        }
    };

    let build_version = if git_sha == "unknown" {
        pkg_version.clone()
    } else {
        format!("{pkg_version}+{git_sha}")
    };
    let full_version = format!("{build_version} ({profile})");

    println!("cargo:rustc-env=TMATE_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=TMATE_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=TMATE_BUILD_VERSION={build_version}");
    println!("cargo:rustc-env=TMATE_FULL_VERSION={full_version}");
}
