use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn utc_build_time_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}Z")
}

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
    println!("cargo:rerun-if-env-changed=TMATE_BUILD_TIME");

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

    let build_time = env::var("TMATE_BUILD_TIME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(utc_build_time_now);

    let semver_sha = if git_sha == "unknown" {
        pkg_version.clone()
    } else {
        format!("{pkg_version}+{git_sha}")
    };
    let build_version = format!("{semver_sha} ({build_time})");
    let full_version = format!("{semver_sha} ({profile}, {build_time})");

    println!("cargo:rustc-env=TMATE_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=TMATE_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=TMATE_BUILD_TIME={build_time}");
    println!("cargo:rustc-env=TMATE_BUILD_VERSION={build_version}");
    println!("cargo:rustc-env=TMATE_FULL_VERSION={full_version}");
}
