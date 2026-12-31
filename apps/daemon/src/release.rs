use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use tmate_protocol::UpdateCheckReport;

use crate::platform::hidden_command;

static ATOMIC_INSTALL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Run `Command::output()` with bounded retries on Linux `ETXTBSY` (`ExecutableFileBusy`).
///
/// In a multithreaded process, another thread calling `fork()` while a binary is being copied
/// or written can briefly inherit the `O_CLOEXEC` write fd until `execve()` completes, causing
/// an immediate `exec` of that binary to fail with `ETXTBSY`. Retrying briefly lets the forked
/// child finish `execve()` and release the inode write reference.
pub(crate) fn output_retry_etxtbsy(cmd: &mut Command) -> io::Result<Output> {
    const MAX_ATTEMPTS: u32 = 10;
    for attempt in 0..MAX_ATTEMPTS {
        match cmd.output() {
            Ok(out) => return Ok(out),
            Err(e)
                if e.kind() == io::ErrorKind::ExecutableFileBusy && attempt + 1 < MAX_ATTEMPTS =>
            {
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt + 1)));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

pub(crate) fn find_local_server_binaries() -> Vec<PathBuf> {
    let names = if cfg!(windows) {
        ["tmated.exe", "tmate-runner.exe", "tmate.exe"]
    } else {
        ["tmated", "tmate-runner", "tmate"]
    };
    let mut search_dirs = Vec::new();
    if let Some(dir) = initial_current_exe().and_then(Path::parent) {
        search_dirs.push(dir.to_path_buf());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && !search_dirs.iter().any(|d| d == dir)
    {
        search_dirs.push(dir.to_path_buf());
    }
    if let Some(home) = dirs::home_dir() {
        let local_bin = home.join(".local").join("bin");
        if !search_dirs.iter().any(|d| d == &local_bin) {
            search_dirs.push(local_bin);
        }
    }

    let mut found = Vec::new();
    for name in names {
        for dir in &search_dirs {
            let p = dir.join(name);
            if p.is_file() {
                found.push(p);
                break;
            }
        }
    }
    found
}

pub(crate) enum MeshOtaError {
    UnsupportedByPeer(String),
    Failed(String),
}

pub(crate) fn is_allowed_upgrade_binary(name: &str) -> bool {
    matches!(
        name,
        "tmated"
            | "tmate-runner"
            | "tmate"
            | "tmate-ctl"
            | "tmate-desktop"
            | "tmated.exe"
            | "tmate-runner.exe"
            | "tmate.exe"
            | "tmate-ctl.exe"
            | "tmate-desktop.exe"
    )
}

pub(crate) fn validate_transfer_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub(crate) fn binary_prev_path(dst: &Path) -> PathBuf {
    let mut os = dst.as_os_str().to_os_string();
    os.push(".prev");
    PathBuf::from(os)
}

/// Capture `std::env::current_exe()` once before any in-place binary upgrade can rename the
/// running executable. On Linux, `/proc/self/exe` dynamically follows `rename("tmated", "tmated.prev")`,
/// which would otherwise make post-swap `is_real_daemon` and `resolve_install_bin_dir` checks fail
/// (whereas Windows' `GetModuleFileNameW` keeps the original launch path).
pub(crate) fn initial_current_exe() -> Option<&'static Path> {
    static INITIAL_EXE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    INITIAL_EXE
        .get_or_init(|| std::env::current_exe().ok())
        .as_deref()
}

pub(crate) fn is_real_daemon_process() -> bool {
    let daemon_name = if cfg!(windows) {
        "tmated.exe"
    } else {
        "tmated"
    };
    initial_current_exe()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()))
        .is_some_and(|n| n.eq_ignore_ascii_case(daemon_name))
}

/// Probe a candidate `tmated` binary's `storage_schema` via `--build-info`.
/// Returns `None` if the binary cannot be executed or predates `--build-info`.
pub(crate) fn probe_binary_storage_schema(bin: &Path) -> Option<i64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(bin) {
            let mode = meta.permissions().mode();
            if mode & 0o111 == 0 {
                let _ =
                    std::fs::set_permissions(bin, std::fs::Permissions::from_mode(mode | 0o755));
            }
        }
    }
    let mut cmd = hidden_command(bin);
    cmd.arg("--build-info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = output_retry_etxtbsy(&mut cmd).ok()?;
    if !output.status.success() {
        return None;
    }
    let info: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    info.get("storage_schema").and_then(|v| v.as_i64())
}

/// Guard against downgrading `tmated` to a binary whose `storage_schema` is lower than the
/// current live SQLite database schema without a matching pre-upgrade backup.
///
/// Returns `Ok(Some(matching_backup))` when a valid downgrade backup exists, `Ok(None)` when
/// no downgrade is occurring, or `Err(reason)` when the downgrade must be rejected.
pub fn check_storage_schema_downgrade(
    data_dir: &Path,
    candidate_tmated: &Path,
) -> Result<Option<PathBuf>, String> {
    let db_path = data_dir.join("tmated.db");
    if !db_path.is_file() {
        return Ok(None);
    }
    let Some(target_schema) = probe_binary_storage_schema(candidate_tmated) else {
        return Ok(None);
    };
    let backups_dir = data_dir.join("backups");
    tmate_storage::Store::validate_downgrade_backup(&db_path, target_schema, &backups_dir, None)
}

pub(crate) fn atomic_install_binary(src: &Path, dst: &Path) -> std::io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("binary");
    let seq = ATOMIC_INSTALL_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.new.{}.{seq}", std::process::id()));
    {
        let mut reader = std::fs::File::open(src)?;
        let mut writer = std::fs::File::create(&tmp)?;
        if let Err(e) = io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
            drop(writer);
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        if dst.exists() {
            let prev = binary_prev_path(dst);
            let _ = std::fs::remove_file(&prev);
            std::fs::rename(dst, &prev)?;
        }
    }
    #[cfg(windows)]
    {
        // Best-effort cleanup of stale `.old` backups from earlier upgrades.
        let old_prefix = format!(".{file_name}.old");
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && name.starts_with(&old_prefix)
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        if dst.exists() {
            let prev = binary_prev_path(dst);
            if prev.exists() && std::fs::remove_file(&prev).is_err() {
                // Previous `.prev` may still be mapped by a recently exiting process;
                // park it out of the way so `dst -> dst.prev` succeeds deterministically.
                let old = parent.join(format!(".{file_name}.old.{}", std::process::id()));
                let _ = std::fs::remove_file(&old);
                let _ = std::fs::rename(&prev, &old);
            }
            std::fs::rename(dst, &prev)?;
        }
    }
    if let Err(e) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub(crate) fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UpgradeResultRecord {
    pub target: String,
    pub phase: String,
    pub result: String,
    #[serde(default)]
    pub rolled_back: bool,
    #[serde(default)]
    pub previous_version: Option<String>,
    #[serde(default)]
    pub target_version: Option<String>,
    pub message: String,
    pub started_at: String,
    #[serde(default)]
    pub completed_at: Option<String>,
    /// Exact pre-upgrade SQLite WAL backup path tied to this upgrade (never guessed via `.max()`).
    #[serde(default)]
    pub db_backup_path: Option<String>,
    /// Exact list of binaries swapped during this upgrade.
    #[serde(default)]
    pub swapped_binaries: Vec<String>,
    /// SHA-256 hex digest of each `<binary>.prev` captured at upgrade time, used by rollback to
    /// refuse restoring a stale DB backup if an external installer (`install.sh`, manual copy)
    /// later overwrote `*.prev`.
    #[serde(default)]
    pub prev_binary_sha256: std::collections::BTreeMap<String, String>,
}

/// Compute lowercase hex SHA-256 of a file on disk, returning `None` on I/O error.
pub(crate) fn sha256_file_hex(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).ok()?;
    let digest = Sha256::digest(&bytes);
    Some(format!("{digest:x}"))
}

/// Capture SHA-256 hex digests for every `<name>.prev` binary present in `install_dir`.
pub(crate) fn compute_prev_binary_sha256(
    install_dir: &Path,
    swapped_bins: &[String],
) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for name in swapped_bins {
        let prev = install_dir.join(format!("{name}.prev"));
        if let Some(hex) = sha256_file_hex(&prev) {
            map.insert(name.clone(), hex);
        }
    }
    map
}

/// Parse the stdout of `<binary> --version` into a canonical version string matching
/// `DAEMON_VERSION` (`TMATE_BUILD_VERSION`, e.g. `0.4.0+abcdef1 (2026-12-28 15:46Z)`).
///
/// Handles:
/// - `tmated 0.4.0+abcdef1 (debug, 2026-12-28 15:46Z)` -> `0.4.0+abcdef1 (2026-12-28 15:46Z)`
/// - `tmated 0.4.0+abcdef1 (2026-12-28 15:46Z)` -> `0.4.0+abcdef1 (2026-12-28 15:46Z)`
/// - `tmated 0.3.1` -> `0.3.1`
/// - `tmated.exe v0.3.1+abcdef1` -> `0.3.1+abcdef1`
/// - `0.4.0` -> `0.4.0`
pub(crate) fn parse_binary_version_output(stdout: &str) -> Option<String> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut rest = line;
    if let Some((first, after)) = line.split_once(char::is_whitespace) {
        let starts_like_version = first.as_bytes().first().is_some_and(u8::is_ascii_digit)
            || (first.starts_with('v') && first.as_bytes().get(1).is_some_and(u8::is_ascii_digit));
        if !starts_like_version {
            rest = after.trim_start();
        }
    }
    if rest.is_empty() {
        return None;
    }
    if rest.starts_with('v') && rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
        rest = &rest[1..];
    }
    // Strip the optional build profile inside the trailing metadata paren
    // (`0.4.0+abc (debug, 2026-12-28 15:46Z)` -> `0.4.0+abc (2026-12-28 15:46Z)`)
    // so equality comparisons against `DAEMON_VERSION` (`TMATE_BUILD_VERSION`) match.
    if let Some(open) = rest.rfind(" (")
        && rest.ends_with(')')
    {
        let inner = &rest[open + 2..rest.len() - 1];
        if let Some((_profile, date)) = inner.split_once(", ") {
            let date = date.trim();
            if !date.is_empty() {
                return Some(format!("{} ({date})", &rest[..open]));
            }
        }
    }
    Some(rest.to_string())
}

pub(crate) fn probe_binary_version(bin: &Path) -> Option<String> {
    let mut cmd = hidden_command(bin);
    cmd.arg("--version").stdin(Stdio::null());
    let out = output_retry_etxtbsy(&mut cmd).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_binary_version_output(&text)
}

/// Extract the highest `GLIBC_X.Y` version token mentioned in a dynamic linker error message.
pub(crate) fn parse_required_glibc_from_stderr(stderr: &str) -> Option<String> {
    let mut best: Option<((u64, u64), String)> = None;
    let bytes = stderr.as_bytes();
    let needle = b"GLIBC_";
    let mut i = 0;
    while i + needle.len() < bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let start = i + needle.len();
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
                end += 1;
            }
            let ver = &stderr[start..end];
            let mut parts = ver.split('.');
            if let (Some(maj), Some(min)) = (
                parts.next().and_then(|s| s.parse::<u64>().ok()),
                parts.next().and_then(|s| s.parse::<u64>().ok()),
            ) {
                let key = (maj, min);
                if best.as_ref().is_none_or(|(b, _)| key > *b) {
                    best = Some((key, format!("{maj}.{min}")));
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    best.map(|(_, s)| s)
}

/// Best-effort detection of the host's installed glibc version (e.g. `"2.35"`), returning
/// `None` on non-Linux hosts or musl-based distributions (like Alpine).
#[cfg(target_os = "linux")]
pub(crate) fn detect_local_glibc_version() -> Option<String> {
    let out = hidden_command("ldd")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let first_line = combined.lines().next().unwrap_or("");
    if first_line.to_ascii_lowercase().contains("musl") {
        return None;
    }
    // GNU ldd prints e.g. "ldd (Ubuntu GLIBC 2.39-0ubuntu8.14) 2.39" or "ldd (GNU libc) 2.35".
    first_line
        .split_whitespace()
        .last()
        .map(str::trim)
        .filter(|tok| {
            let mut p = tok.split('.');
            p.next().and_then(|s| s.parse::<u64>().ok()).is_some()
                && p.next().and_then(|s| s.parse::<u64>().ok()).is_some()
        })
        .map(ToString::to_string)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn detect_local_glibc_version() -> Option<String> {
    None
}

pub(crate) fn format_candidate_probe_failure(
    name: &str,
    status_desc: &str,
    stderr: &str,
    local_glibc: Option<&str>,
) -> String {
    let trimmed = stderr.trim();
    if let Some(required) = parse_required_glibc_from_stderr(trimmed) {
        return match local_glibc {
            Some(local) => format!(
                "refusing to install '{name}': target glibc {local} < required {required} ({trimmed})"
            ),
            None => format!(
                "refusing to install '{name}': requires glibc {required} which is unavailable on this host ({trimmed})"
            ),
        };
    }
    if trimmed.is_empty() {
        format!("refusing to install '{name}': binary failed to execute ({status_desc})")
    } else {
        format!("refusing to install '{name}': binary failed to execute ({status_desc}): {trimmed}")
    }
}

/// Probe a candidate binary on the target machine before swapping it into the live install dir.
///
/// Runs `<path> --version` (which never opens a GUI window, including for `tmate-desktop`).
/// Rejects incompatible binaries (glibc mismatch, wrong architecture, missing dynamic loader)
/// with a clear diagnostic message so an upgrade can never leave a broken installation behind.
pub fn verify_candidate_binary(name: &str, path: &Path) -> Result<String, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mode = meta.permissions().mode();
            if mode & 0o111 == 0 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
            }
        }
    }

    let mut cmd = hidden_command(path);
    cmd.arg("--version").stdin(Stdio::null());
    match output_retry_etxtbsy(&mut cmd) {
        Ok(out) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let status_desc = out
                .status
                .code()
                .map(|c| format!("exit code {c}"))
                .unwrap_or_else(|| "terminated by signal".to_string());
            Err(format_candidate_probe_failure(
                name,
                &status_desc,
                &stderr,
                detect_local_glibc_version().as_deref(),
            ))
        }
        Err(e) => Err(format_candidate_probe_failure(
            name,
            "spawn error",
            &e.to_string(),
            detect_local_glibc_version().as_deref(),
        )),
    }
}

/// Verify every candidate binary in `bins` before touching any live binary on disk.
pub fn verify_candidate_binaries(bins: &[(String, PathBuf)]) -> Result<(), String> {
    for (name, path) in bins {
        verify_candidate_binary(name, path)?;
    }
    Ok(())
}

#[cfg(windows)]
fn download_url_via_powershell(url: &str, dest: &Path) -> Result<(), String> {
    let ps_cmd = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Uri '{}' -OutFile '{}'",
        url.replace('\'', "''"),
        dest.to_string_lossy().replace('\'', "''"),
    );
    let ps_out = hidden_command("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_cmd])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to download {url} (ps: {e})"))?;
    if ps_out.status.success() {
        return Ok(());
    }
    Err(format!(
        "Failed to download {url} (ps: {})",
        String::from_utf8_lossy(&ps_out.stderr).trim()
    ))
}

pub(crate) fn download_url_to_file(url: &str, dest: &Path) -> Result<(), String> {
    #[cfg(windows)]
    if windows_should_prefer_system_proxy() {
        return download_url_via_powershell(url, dest);
    }

    let curl_res = hidden_command("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "15",
            "--max-time",
            "180",
            url,
            "-o",
        ])
        .arg(dest)
        .stdin(Stdio::null())
        .output();
    match curl_res {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let curl_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let is_explicit_404 = curl_err.contains("404");
            #[cfg(windows)]
            if !is_explicit_404 {
                // Fall back to PowerShell Invoke-WebRequest which honors Windows WPAD/PAC system proxy.
                // Skip fallback on explicit HTTP 404 to avoid burning 15-30s launching PowerShell for a missing asset.
                return download_url_via_powershell(url, dest)
                    .map_err(|ps_err| format!("{ps_err}; curl: {curl_err}"));
            }
            let _ = is_explicit_404;
            Err(format!("Failed to download {url}: {curl_err}"))
        }
        Err(e) => {
            #[cfg(windows)]
            {
                download_url_via_powershell(url, dest)
                    .map_err(|ps_err| format!("curl failed ({e}); {ps_err}"))
            }
            #[cfg(not(windows))]
            Err(format!("curl failed for {url}: {e}"))
        }
    }
}

pub(crate) fn percent_decode_tag(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn parse_github_release_redirect_url(raw: &str) -> Result<(String, String), String> {
    let candidate = raw
        .lines()
        .map(str::trim)
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("location:") {
                Some(line[9..].trim())
            } else if line.starts_with("https://") || line.starts_with("http://") {
                Some(line)
            } else {
                None
            }
        })
        .unwrap_or_else(|| raw.trim());

    let clean_url = candidate
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/');

    let marker = "/releases/tag/";
    let (_, after_marker) = clean_url
        .split_once(marker)
        .ok_or_else(|| format!("redirect URL missing '{marker}': {clean_url}"))?;
    let raw_tag = after_marker
        .split('/')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("redirect URL missing release tag: {clean_url}"))?;
    let tag = percent_decode_tag(raw_tag);
    if tag.trim().is_empty() {
        return Err(format!("decoded release tag is empty: {clean_url}"));
    }
    Ok((tag, clean_url.to_string()))
}

pub(crate) fn fetch_latest_github_release_via_redirect() -> Result<(String, Option<String>), String>
{
    const LATEST_URL: &str = "https://github.com/majian4work/teammate/releases/latest";
    #[cfg(windows)]
    let null_dev = "NUL";
    #[cfg(not(windows))]
    let null_dev = "/dev/null";

    let curl_res = hidden_command("curl")
        .args([
            "-sS",
            "--connect-timeout",
            "10",
            "--max-time",
            "15",
            "-o",
            null_dev,
            "-w",
            "%{redirect_url}",
            "-H",
            "User-Agent: tmated",
            LATEST_URL,
        ])
        .stdin(Stdio::null())
        .output();

    if let Ok(out) = &curl_res
        && out.status.success()
    {
        let redirect_url = String::from_utf8_lossy(&out.stdout);
        if let Ok((tag, html_url)) = parse_github_release_redirect_url(&redirect_url) {
            return Ok((tag, Some(html_url)));
        }
    }

    #[cfg(windows)]
    {
        let ps_cmd = format!(
            "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
             $req = [System.Net.HttpWebRequest]::Create('{LATEST_URL}'); \
             $req.AllowAutoRedirect = $false; \
             $req.Timeout = 15000; \
             $req.UserAgent = 'tmated'; \
             try {{ $resp = $req.GetResponse(); $resp.Headers['Location']; $resp.Close() }} \
             catch [System.Net.WebException] {{ if ($_.Exception.Response) {{ $_.Exception.Response.Headers['Location'] }} else {{ throw }} }}"
        );
        let ps_out = hidden_command("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_cmd])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to check GitHub Releases redirect: {e}"))?;
        if ps_out.status.success() {
            let loc = String::from_utf8_lossy(&ps_out.stdout);
            let (tag, html_url) = parse_github_release_redirect_url(&loc)?;
            return Ok((tag, Some(html_url)));
        }
        let err = String::from_utf8_lossy(&ps_out.stderr).trim().to_string();
        Err(format!("Failed to check GitHub Releases redirect: {err}"))
    }

    #[cfg(not(windows))]
    {
        let msg = match curl_res {
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if stderr.is_empty() {
                    format!(
                        "unexpected redirect response: {}",
                        String::from_utf8_lossy(&out.stdout).trim()
                    )
                } else {
                    stderr
                }
            }
            Err(e) => e.to_string(),
        };
        Err(format!("Failed to check GitHub Releases redirect: {msg}"))
    }
}

pub(crate) fn fetch_latest_github_release_via_rest() -> Result<(String, Option<String>), String> {
    const API_URL: &str = "https://api.github.com/repos/majian4work/teammate/releases/latest";
    let curl_res = hidden_command("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "15",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: tmated",
            API_URL,
        ])
        .stdin(Stdio::null())
        .output();

    let body = match curl_res {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _curl_fail => {
            #[cfg(windows)]
            {
                let ps_cmd = format!(
                    "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
                     (Invoke-WebRequest -UseBasicParsing -TimeoutSec 15 -Headers @{{'User-Agent'='tmated';'Accept'='application/vnd.github+json'}} -Uri '{API_URL}').Content"
                );
                let ps_out = hidden_command("powershell")
                    .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_cmd])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to check GitHub Releases: {e}"))?;
                if !ps_out.status.success() {
                    let err = String::from_utf8_lossy(&ps_out.stderr).trim().to_string();
                    return Err(format!("Failed to check GitHub Releases: {err}"));
                }
                String::from_utf8_lossy(&ps_out.stdout).into_owned()
            }
            #[cfg(not(windows))]
            {
                let msg = match _curl_fail {
                    Ok(out) => String::from_utf8_lossy(&out.stderr).trim().to_string(),
                    Err(e) => e.to_string(),
                };
                return Err(format!("Failed to check GitHub Releases: {msg}"));
            }
        }
    };

    let json: serde_json::Value = serde_json::from_str(&body)
        .map_err(|e| format!("Invalid GitHub Releases API response: {e}"))?;
    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub Releases response missing tag_name".to_string())?
        .to_string();
    let html_url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Ok((tag, html_url))
}

pub(crate) fn parse_gh_release_jq_output(raw: &str) -> Result<(String, Option<String>), String> {
    let mut lines = raw.lines().map(str::trim).filter(|s| !s.is_empty());
    let tag = lines
        .next()
        .filter(|s| *s != "null")
        .ok_or_else(|| "gh api output missing tag_name".to_string())?
        .to_string();
    let html_url = lines
        .next()
        .filter(|s| *s != "null" && (s.starts_with("https://") || s.starts_with("http://")))
        .map(str::to_string);
    Ok((tag, html_url))
}

pub(crate) fn fetch_latest_github_release_via_gh() -> Result<(String, Option<String>), String> {
    let mut child = hidden_command("gh")
        .args([
            "api",
            "repos/majian4work/teammate/releases/latest",
            "--jq",
            ".tag_name,.html_url",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn gh api: {e}"))?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("gh api timed out after 15s".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed waiting for gh api: {e}"));
            }
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("Failed to collect gh api output: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("gh api failed: {err}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_gh_release_jq_output(&stdout)
}

pub(crate) fn fetch_latest_github_release_with_providers<FRedirect, FGh, FRest>(
    allow_gh: bool,
    redirect: FRedirect,
    gh_api: FGh,
    rest: FRest,
) -> Result<(String, Option<String>), String>
where
    FRedirect: FnOnce() -> Result<(String, Option<String>), String>,
    FGh: FnOnce() -> Result<(String, Option<String>), String>,
    FRest: FnOnce() -> Result<(String, Option<String>), String>,
{
    if let Ok(res) = redirect() {
        return Ok(res);
    }
    if allow_gh && let Ok(res) = gh_api() {
        return Ok(res);
    }
    rest()
}

pub(crate) const RELEASE_CACHE_TTL_SECS: u64 = 600;

#[derive(Clone, Debug, Default)]
pub(crate) struct ReleaseCheckCache {
    last_ok: Option<(std::time::Instant, UpdateCheckReport)>,
    rate_limited: Option<(std::time::Instant, String)>,
}

pub(crate) fn is_release_check_rate_limited(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("403")
        || lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("forbidden")
}

impl ReleaseCheckCache {
    pub(crate) fn cached_response(
        &self,
        now: std::time::Instant,
        force_refresh: bool,
    ) -> Option<UpdateCheckReport> {
        if let Some((ts, err)) = &self.rate_limited
            && now.saturating_duration_since(*ts).as_secs() < RELEASE_CACHE_TTL_SECS
        {
            let mut rep = self
                .last_ok
                .as_ref()
                .map(|(_, r)| r.clone())
                .unwrap_or_default();
            rep.error = Some(err.clone());
            return Some(rep);
        }
        if !force_refresh
            && let Some((ts, rep)) = &self.last_ok
            && now.saturating_duration_since(*ts).as_secs() < RELEASE_CACHE_TTL_SECS
        {
            return Some(rep.clone());
        }
        None
    }

    pub(crate) fn record_fetch_result(
        &mut self,
        now_inst: std::time::Instant,
        now_utc: DateTime<Utc>,
        fetched: Result<(String, Option<String>), String>,
    ) -> UpdateCheckReport {
        match fetched {
            Ok((tag, html_url)) => {
                let norm_ver = tag.trim().trim_start_matches(['v', 'V']).to_string();
                let rep = UpdateCheckReport {
                    latest_release_tag: Some(tag),
                    latest_release_version: Some(norm_ver),
                    latest_release_url: html_url,
                    checked_at: Some(now_utc),
                    error: None,
                    ..Default::default()
                };
                self.last_ok = Some((now_inst, rep.clone()));
                self.rate_limited = None;
                rep
            }
            Err(err) if is_release_check_rate_limited(&err) => {
                let msg = format!(
                    "GitHub release check rate limited (403/429); retrying after cooldown: {err}"
                );
                self.rate_limited = Some((now_inst, msg.clone()));
                let mut rep = self
                    .last_ok
                    .as_ref()
                    .map(|(_, r)| r.clone())
                    .unwrap_or_default();
                if rep.checked_at.is_none() {
                    rep.checked_at = Some(now_utc);
                }
                rep.error = Some(msg);
                rep
            }
            Err(err) => UpdateCheckReport {
                checked_at: Some(now_utc),
                error: Some(err),
                ..Default::default()
            },
        }
    }
}

pub(crate) fn fetch_latest_github_release(
    allow_gh: bool,
) -> Result<(String, Option<String>), String> {
    fetch_latest_github_release_with_providers(
        allow_gh,
        fetch_latest_github_release_via_redirect,
        fetch_latest_github_release_via_gh,
        fetch_latest_github_release_via_rest,
    )
}

/// Resolve the GitHub release tag used by remote SSH bootstrap.
///
/// When no explicit tag is pinned (or `"latest"` is passed), pin to the local daemon's
/// own SemVer tag (`v<CARGO_PKG_VERSION>`) instead of `"latest"`. Using `"latest"` risks
/// downloading an older pre-Epoch-1 release (e.g. `v0.2.4`) and silently reinstalling the
/// same incompatible daemon onto a Foreign peer.
pub(crate) fn resolve_bootstrap_release_tag(
    release_tag: Option<String>,
    current_version: &str,
) -> String {
    match release_tag {
        Some(t) if !t.trim().is_empty() && !t.trim().eq_ignore_ascii_case("latest") => {
            t.trim().to_string()
        }
        _ => {
            let trimmed = current_version.trim();
            if trimmed.starts_with('v') {
                trimmed.to_string()
            } else {
                format!("v{trimmed}")
            }
        }
    }
}

/// Result of a fast HTTP HEAD preflight for a GitHub Release archive URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseAssetProbe {
    Available,
    NotFound,
    Unreachable,
}

pub(crate) fn classify_http_head_status(status_text: &str) -> ReleaseAssetProbe {
    match status_text.trim().parse::<u16>() {
        Ok(200..=299) => ReleaseAssetProbe::Available,
        Ok(404) => ReleaseAssetProbe::NotFound,
        _ => ReleaseAssetProbe::Unreachable,
    }
}

/// Returns `true` when any explicit HTTPS/ALL proxy environment variable is set.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn has_explicit_proxy_env(lookup: impl Fn(&str) -> Option<String>) -> bool {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|key| lookup(key).is_some_and(|v| !v.trim().is_empty()))
}

/// Parses `reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings"` output
/// to detect whether Windows has a manual proxy (`ProxyEnable` != 0) or WPAD/PAC `AutoConfigURL`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_windows_inet_settings_has_proxy(output: &str) -> bool {
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(_reg_type) = parts.next() else {
            continue;
        };
        let value = parts.collect::<Vec<_>>().join(" ");
        let trimmed = value.trim();
        if name.eq_ignore_ascii_case("ProxyEnable") {
            let enabled = if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u32::from_str_radix(hex, 16).unwrap_or(0) != 0
            } else {
                trimmed.parse::<u32>().unwrap_or(0) != 0
            };
            if enabled {
                return true;
            }
        } else if name.eq_ignore_ascii_case("AutoConfigURL") && !trimmed.is_empty() {
            return true;
        }
    }
    false
}

/// Selects between `curl` and the OS system-proxy probe (Windows WPAD/PAC via PowerShell).
/// When `prefer_system_proxy` is true, skips `curl` to avoid burning its connect timeout on
/// corporate networks that require WPAD/PAC; otherwise tries `curl` first and falls back only
/// on `Unreachable`.
pub(crate) fn probe_release_asset_with_strategy(
    prefer_system_proxy: bool,
    run_curl: impl FnOnce() -> ReleaseAssetProbe,
    run_system_proxy: impl FnOnce() -> ReleaseAssetProbe,
) -> ReleaseAssetProbe {
    if prefer_system_proxy {
        return run_system_proxy();
    }
    let res = run_curl();
    if res == ReleaseAssetProbe::Unreachable {
        run_system_proxy()
    } else {
        res
    }
}

#[cfg(windows)]
fn windows_should_prefer_system_proxy() -> bool {
    if has_explicit_proxy_env(|k| std::env::var(k).ok()) {
        return false;
    }
    let Ok(out) = hidden_command("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        ])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    parse_windows_inet_settings_has_proxy(&String::from_utf8_lossy(&out.stdout))
}

fn probe_github_release_asset_via_curl(archive_url: &str) -> ReleaseAssetProbe {
    let Ok(out) = hidden_command("curl")
        .args([
            "-sSLI",
            "--connect-timeout",
            "3",
            "--max-time",
            "4",
            "-o",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
            "-w",
            "%{http_code}",
            archive_url,
        ])
        .stdin(Stdio::null())
        .output()
    else {
        return ReleaseAssetProbe::Unreachable;
    };
    classify_http_head_status(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(windows)]
fn probe_github_release_asset_via_powershell(archive_url: &str) -> ReleaseAssetProbe {
    let ps_cmd = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         try {{ $r = Invoke-WebRequest -UseBasicParsing -Method Head -TimeoutSec 4 -Uri '{}'; [int]$r.StatusCode }} \
         catch {{ if ($_.Exception.Response) {{ [int]$_.Exception.Response.StatusCode }} else {{ 0 }} }}",
        archive_url.replace('\'', "''"),
    );
    let Ok(out) = hidden_command("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &ps_cmd,
        ])
        .stdin(Stdio::null())
        .output()
    else {
        return ReleaseAssetProbe::Unreachable;
    };
    classify_http_head_status(&String::from_utf8_lossy(&out.stdout))
}

/// Fast (<4s) HTTP HEAD check for a GitHub Release asset so missing release tags (404)
/// fail immediately before opening SSH connections or running remote/local downloads.
pub(crate) fn probe_github_release_asset_status(archive_url: &str) -> ReleaseAssetProbe {
    let started = std::time::Instant::now();
    #[cfg(windows)]
    let prefer_system_proxy = windows_should_prefer_system_proxy();
    #[cfg(not(windows))]
    let prefer_system_proxy = false;

    let result = probe_release_asset_with_strategy(
        prefer_system_proxy,
        || probe_github_release_asset_via_curl(archive_url),
        || {
            #[cfg(windows)]
            {
                probe_github_release_asset_via_powershell(archive_url)
            }
            #[cfg(not(windows))]
            {
                ReleaseAssetProbe::Unreachable
            }
        },
    );
    tracing::info!(
        url = %archive_url,
        prefer_system_proxy,
        result = ?result,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "release preflight HEAD completed"
    );
    result
}

/// Returns `true` when we already know the target OS/arch differs from the local daemon and
/// the bootstrap/reinstall must fetch a GitHub Release archive (so we can preflight the URL
/// before opening any SSH connection).
pub(crate) fn should_preflight_release_before_ssh(
    target_os: &str,
    target_arch: &str,
    local_os: &str,
    local_arch: &str,
    is_foreign_peer: bool,
    explicit_version_pin: bool,
) -> bool {
    let known_os = !target_os.is_empty() && target_os != "unknown";
    let known_arch = !target_arch.is_empty() && target_arch != "unknown";
    known_os
        && known_arch
        && (target_os != local_os || target_arch != local_arch)
        && (is_foreign_peer || explicit_version_pin)
}

/// Produce a concise, user-actionable error when both remote GitHub pull and local relay
/// download fail during SSH bootstrap/reinstall.
pub(crate) fn format_bootstrap_download_failure(
    tag: &str,
    target_os: &str,
    target_arch: &str,
    remote_err: &str,
    local_err: &str,
) -> String {
    let combined = format!("{remote_err} {local_err}").to_ascii_lowercase();
    let is_missing_release = combined.contains("404")
        || combined.contains("not found")
        || combined.contains("returned error: 404")
        || combined.contains("http status 404");
    if is_missing_release {
        format!(
            "No {tag} build for {target_os}/{target_arch} available — publish a {tag} release or provide a local artifact."
        )
    } else {
        format!(
            "Remote GitHub pull failed: {remote_err}\nLocal download relay also failed: {local_err}"
        )
    }
}

pub(crate) fn download_and_extract_github_release(
    archive_url: &str,
    checksums_url: Option<&str>,
    expected_sha256: Option<&str>,
    tmp_dir: &Path,
) -> Result<Vec<(String, PathBuf)>, String> {
    std::fs::create_dir_all(tmp_dir).map_err(|e| format!("create tmp dir: {e}"))?;
    let archive_name = archive_url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("release.tar.gz");
    let archive_path = tmp_dir.join(archive_name);

    download_url_to_file(archive_url, &archive_path)?;

    let expected = if let Some(explicit) = expected_sha256.map(str::trim).filter(|s| !s.is_empty())
    {
        explicit.to_string()
    } else {
        let sums_url = checksums_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| match archive_url.rsplit_once('/') {
                Some((base, _)) => format!("{base}/SHA256SUMS.txt"),
                None => "SHA256SUMS.txt".to_string(),
            });
        let checksums_path = tmp_dir.join("SHA256SUMS.txt");
        download_url_to_file(&sums_url, &checksums_path)?;
        let sums_text =
            std::fs::read_to_string(&checksums_path).map_err(|e| format!("read checksums: {e}"))?;
        sums_text
            .lines()
            .find_map(|line| {
                let mut parts = line.trim().splitn(2, char::is_whitespace);
                let digest = parts.next()?.trim();
                let rest = parts.next()?.trim().trim_start_matches('*');
                let base = Path::new(rest).file_name()?.to_str()?;
                (base == archive_name).then(|| digest.to_string())
            })
            .ok_or_else(|| format!("'{archive_name}' not found in SHA256SUMS.txt"))?
    };
    let actual = sha256_file(&archive_path).map_err(|e| format!("hash archive: {e}"))?;
    if !actual.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "SHA-256 mismatch for {archive_name}: got {actual}, expected {expected}"
        ));
    }

    let extract_dir = tmp_dir.join("extracted");
    std::fs::create_dir_all(&extract_dir).map_err(|e| format!("create extract dir: {e}"))?;
    if archive_name.ends_with(".zip") {
        #[cfg(windows)]
        {
            // Stock Windows 10/11 ships bsdtar (`tar -xf` handles `.zip`); fall back to PowerShell.
            let tar_ok = hidden_command("tar")
                .arg("-xf")
                .arg(&archive_path)
                .arg("-C")
                .arg(&extract_dir)
                .stdin(Stdio::null())
                .output()
                .is_ok_and(|o| o.status.success());
            if !tar_ok {
                let ps_cmd = format!(
                    "Expand-Archive -Force -LiteralPath '{}' -DestinationPath '{}'",
                    archive_path.to_string_lossy().replace('\'', "''"),
                    extract_dir.to_string_lossy().replace('\'', "''"),
                );
                let out = hidden_command("powershell")
                    .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_cmd])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Expand-Archive failed: {e}"))?;
                if !out.status.success() {
                    return Err(format!(
                        "Expand-Archive failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
            }
        }
        #[cfg(not(windows))]
        {
            let out = hidden_command("unzip")
                .arg("-o")
                .arg(&archive_path)
                .arg("-d")
                .arg(&extract_dir)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("unzip failed: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "unzip failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
    } else {
        let out = hidden_command("tar")
            .arg("-xzf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&extract_dir)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("tar failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "tar extract failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }

    let mut found = Vec::new();
    let mut stack = vec![extract_dir];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file()
                    && let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && is_allowed_upgrade_binary(name)
                {
                    found.push((name.to_string(), p));
                }
            }
        }
    }
    if found.is_empty() {
        return Err(format!(
            "No Teammate binaries found inside release archive {archive_name}"
        ));
    }
    Ok(found)
}
