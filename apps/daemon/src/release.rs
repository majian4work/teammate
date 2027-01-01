use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use tmate_protocol::UpdateCheckReport;

use crate::platform::hidden_command;

static ATOMIC_INSTALL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Hard timeout for pre-install candidate `--version` exec probes so a hanging binary
/// (e.g. one that ignores argv) can never block an upgrade indefinitely.
pub(crate) const CANDIDATE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Spawn and collect `cmd` output with `ETXTBSY` retries and a hard timeout.
///
/// If the child does not exit within `timeout`, the child (and its process group on Unix) is
/// forcibly killed and reaped, and `Ok(None)` is returned immediately without blocking on
/// reader threads (so grandchildren that inherited stdout/stderr pipes cannot defeat the timeout).
pub(crate) fn output_with_timeout_retry_etxtbsy(
    cmd: &mut Command,
    timeout: Duration,
) -> io::Result<Option<Output>> {
    const MAX_ATTEMPTS: u32 = 10;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Put the probe in its own process group so timeout cleanup can SIGKILL the entire tree.
        cmd.process_group(0);
    }

    let mut child = {
        let mut spawned = None;
        for attempt in 0..MAX_ATTEMPTS {
            match cmd.spawn() {
                Ok(c) => {
                    spawned = Some(c);
                    break;
                }
                Err(e)
                    if e.kind() == io::ErrorKind::ExecutableFileBusy
                        && attempt + 1 < MAX_ATTEMPTS =>
                {
                    std::thread::sleep(Duration::from_millis(10 * u64::from(attempt + 1)));
                }
                Err(e) => return Err(e),
            }
        }
        spawned.expect("spawn loop either broke with child or returned Err")
    };

    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    if let Some(mut pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = stdout_tx.send(buf);
        });
    } else {
        drop(stdout_tx);
    }

    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    if let Some(mut pipe) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = stderr_tx.send(buf);
        });
    } else {
        drop(stderr_tx);
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                #[cfg(unix)]
                {
                    unsafe extern "C" {
                        fn kill(pid: i32, sig: i32) -> i32;
                    }
                    let pid = child.id();
                    if pid > 0 && pid <= i32::MAX as u32 {
                        // SIGKILL (9) to the negative pgid kills the child and any grandchildren.
                        unsafe {
                            let _ = kill(-(pid as i32), 9);
                        }
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                // Do NOT join the pipe reader threads on timeout: a grandchild (e.g. ping.exe
                // spawned by cmd.exe on Windows) may still hold the write end of stdout/stderr.
                return Ok(None);
            }
            None => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(remaining.min(Duration::from_millis(20)));
            }
        }
    };

    // Bounded drain after normal exit so an unexpected grandchild holding a pipe cannot hang us.
    let drain_budget = Duration::from_millis(500);
    let stdout = stdout_rx.recv_timeout(drain_budget).unwrap_or_default();
    let stderr = stderr_rx.recv_timeout(drain_budget).unwrap_or_default();

    Ok(Some(Output {
        status,
        stdout,
        stderr,
    }))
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
    if let Some(install_dir) = tmate_protocol::platform::standard_install_dir()
        && !search_dirs.iter().any(|d| d == &install_dir)
    {
        search_dirs.push(install_dir);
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
    /// A different node answered at the target's Mesh address: never fall back to another route.
    IdentityMismatch(String),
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

/// Copies `src` into a new file at `dst` and flushes it through the handle that wrote it.
/// Windows rejects `sync_all` (FlushFileBuffers) on a read-only handle with OS error 5, so the
/// copy must never be reopened read-only just to sync it.
fn copy_synced(src: &Path, dst: &Path) -> io::Result<()> {
    let mut reader = std::fs::File::open(src)?;
    let mut writer = std::fs::File::create(dst)?;
    io::copy(&mut reader, &mut writer)?;
    writer.sync_all()
}

pub(crate) fn atomic_install_binary(src: &Path, dst: &Path) -> std::io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("binary");
    let seq = ATOMIC_INSTALL_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.new.{}.{seq}", std::process::id()));
    if let Err(e) = copy_synced(src, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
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

/// Before an upgrade installs `names` into `install_dir` while the running binaries live in
/// another directory (the upgrade moves the install, e.g. into the standard install directory),
/// put each running binary into `install_dir` first. The install that follows then keeps exactly
/// that version as `<name>.prev`, so a failed health check restores the version that was actually
/// running (and wrote the DB backup) — never an empty slot or a stale copy that happened to sit in
/// `install_dir`. Names missing from `running_dir` are left alone. `self_image` names this
/// process's own binary and where to read its running image from (`/proc/self/exe` on Linux, which
/// stays readable even after a rebuild overwrote the file on disk).
pub(crate) fn seed_install_dir_with_running_binaries<'a>(
    running_dir: Option<&Path>,
    self_image: Option<(&str, &Path)>,
    install_dir: &Path,
    names: impl IntoIterator<Item = &'a str>,
) -> std::io::Result<()> {
    let Some(running_dir) = running_dir else {
        return Ok(());
    };
    if tmate_protocol::platform::same_dir(running_dir, install_dir) {
        return Ok(());
    }
    for name in names {
        let src = match self_image {
            Some((own_name, image)) if own_name.eq_ignore_ascii_case(name) => image.to_path_buf(),
            _ => running_dir.join(name),
        };
        let dst = install_dir.join(name);
        if !src.is_file() {
            continue;
        }
        let same_file = std::fs::canonicalize(&src)
            .ok()
            .zip(std::fs::canonicalize(&dst).ok())
            .is_some_and(|(a, b)| a == b);
        if same_file {
            continue;
        }
        std::fs::create_dir_all(install_dir)?;
        let seq = ATOMIC_INSTALL_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = install_dir.join(format!(".{name}.seed.{}.{seq}", std::process::id()));
        let copied = copy_synced(&src, &tmp).and_then(|_| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
            }
            std::fs::rename(&tmp, &dst)
        });
        if let Err(e) = copied {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    Ok(())
}

/// Sources to install from, plus the stage directory to remove afterwards.
pub(crate) type StagedCandidates = (Vec<(String, PathBuf)>, Option<PathBuf>);

/// Copies every candidate that is the same file as its install target (the source directory is
/// the install directory itself, or an alias of it) into a fresh directory under `stage_root`.
/// Seeding the install directory with the running binaries would otherwise overwrite the
/// verified candidate before it is installed. Returns the sources to install from and the stage
/// directory to remove afterwards, if one was created.
pub(crate) fn stage_candidates_aliasing_install_dir(
    bins: &[(String, PathBuf)],
    install_dir: &Path,
    stage_root: &Path,
) -> io::Result<StagedCandidates> {
    let mut stage_dir: Option<PathBuf> = None;
    let mut out = Vec::with_capacity(bins.len());
    for (name, src) in bins {
        let aliased = std::fs::canonicalize(src)
            .ok()
            .zip(std::fs::canonicalize(install_dir.join(name)).ok())
            .is_some_and(|(a, b)| a == b);
        if !aliased {
            out.push((name.clone(), src.clone()));
            continue;
        }
        let dir = match &stage_dir {
            Some(dir) => dir.clone(),
            None => {
                let seq = ATOMIC_INSTALL_SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = stage_root.join(format!("local-{}-{seq}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir)?;
                stage_dir = Some(dir.clone());
                dir
            }
        };
        let staged = dir.join(name);
        if let Err(e) = copy_synced(src, &staged) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        out.push((name.clone(), staged));
    }
    Ok((out, stage_dir))
}

pub(crate) fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    // Build versions carry `+<sha>` and/or a ` (<build time>)` suffix; only the leading
    // `MAJOR.MINOR.PATCH` is compared.
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split([' ', '-', '+']).next()?;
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
    cmd.arg("--version");
    let out = output_with_timeout_retry_etxtbsy(&mut cmd, CANDIDATE_PROBE_TIMEOUT)
        .ok()
        .flatten()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_binary_version_output(&text)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_version_pair(ver: &str) -> Option<(u64, u64)> {
    let mut parts = ver.trim().split('.');
    let maj = parts.next()?.parse::<u64>().ok()?;
    let min = parts.next()?.parse::<u64>().ok()?;
    Some((maj, min))
}

/// Returns true if `name` refers to the GUI desktop binary (`tmate-desktop` / `tmate-desktop.exe`).
///
/// Older `tmate-desktop` releases ignore `--version` and attempt to open a GPUI window directly,
/// so desktop candidates MUST be validated without executing them.
pub(crate) fn is_desktop_binary_name(name: &str) -> bool {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let trimmed = base.strip_suffix(".part").unwrap_or(base);
    let stem = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed);
    stem.eq_ignore_ascii_case("tmate-desktop")
}

/// Parse the highest `GLIBC_X.Y` version requirement recorded in an ELF64 `.gnu.version_r`
/// (`SHT_GNU_VERNEED`) section without invoking external tools or executing the binary.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_elf_max_glibc_version(bytes: &[u8]) -> Option<(u64, u64)> {
    const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
    const ELFCLASS64: u8 = 2;
    const ELFDATA2LSB: u8 = 1;
    const SHT_GNU_VERNEED: u32 = 0x6fff_fffe;

    if bytes.len() < 64
        || &bytes[0..4] != ELF_MAGIC
        || bytes[4] != ELFCLASS64
        || bytes[5] != ELFDATA2LSB
    {
        return None;
    }

    let read_u16 = |off: usize| -> Option<u16> {
        Some(u16::from_le_bytes(
            bytes.get(off..off + 2)?.try_into().ok()?,
        ))
    };
    let read_u32 = |off: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            bytes.get(off..off + 4)?.try_into().ok()?,
        ))
    };
    let read_u64 = |off: usize| -> Option<u64> {
        Some(u64::from_le_bytes(
            bytes.get(off..off + 8)?.try_into().ok()?,
        ))
    };

    let e_shoff = usize::try_from(read_u64(40)?).ok()?;
    let e_shentsize = usize::from(read_u16(58)?);
    let e_shnum = usize::from(read_u16(60)?);
    if e_shoff == 0 || e_shentsize < 64 || e_shnum == 0 {
        return None;
    }

    let mut best: Option<(u64, u64)> = None;
    for idx in 0..e_shnum {
        let sh = e_shoff.checked_add(idx.checked_mul(e_shentsize)?)?;
        if sh.checked_add(64)? > bytes.len() {
            break;
        }
        let sh_type = read_u32(sh + 4)?;
        if sh_type != SHT_GNU_VERNEED {
            continue;
        }
        let vn_offset = usize::try_from(read_u64(sh + 24)?).ok()?;
        let vn_size = usize::try_from(read_u64(sh + 32)?).ok()?;
        let strtab_idx = usize::try_from(read_u32(sh + 40)?).ok()?;
        let vn_num = usize::try_from(read_u32(sh + 44)?).ok()?;
        if strtab_idx >= e_shnum {
            continue;
        }
        let str_sh = e_shoff.checked_add(strtab_idx.checked_mul(e_shentsize)?)?;
        let str_offset = usize::try_from(read_u64(str_sh + 24)?).ok()?;
        let str_size = usize::try_from(read_u64(str_sh + 32)?).ok()?;
        let strtab = bytes.get(str_offset..str_offset.checked_add(str_size)?)?;
        let vn_end = vn_offset.checked_add(vn_size)?;
        if vn_end > bytes.len() {
            continue;
        }

        let mut cur = vn_offset;
        // Guard against corrupt self-referential offsets.
        let max_entries = if vn_num == 0 { 1024 } else { vn_num.min(1024) };
        for _ in 0..max_entries {
            if cur.checked_add(16)? > vn_end {
                break;
            }
            let vn_cnt = usize::from(read_u16(cur + 2)?);
            let vn_aux = usize::try_from(read_u32(cur + 8)?).ok()?;
            let vn_next = usize::try_from(read_u32(cur + 12)?).ok()?;

            let mut aux = cur.checked_add(vn_aux)?;
            for _ in 0..vn_cnt.min(4096) {
                if aux.checked_add(16)? > vn_end {
                    break;
                }
                let vna_name = usize::try_from(read_u32(aux + 8)?).ok()?;
                let vna_next = usize::try_from(read_u32(aux + 12)?).ok()?;
                if let Some(tail) = strtab.get(vna_name..) {
                    let nul = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
                    if let Ok(sym) = std::str::from_utf8(&tail[..nul])
                        && let Some(ver_str) = sym.strip_prefix("GLIBC_")
                        && let Some(pair) = parse_version_pair(ver_str)
                        && best.is_none_or(|b| pair > b)
                    {
                        best = Some(pair);
                    }
                }
                if vna_next == 0 {
                    break;
                }
                aux = aux.checked_add(vna_next)?;
            }

            if vn_next == 0 {
                break;
            }
            cur = cur.checked_add(vn_next)?;
        }
    }
    best
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn check_desktop_glibc_compat(
    name: &str,
    required: (u64, u64),
    local_glibc: Option<&str>,
) -> Result<(), String> {
    if let Some(local_str) = local_glibc
        && let Some(local) = parse_version_pair(local_str)
        && required > local
    {
        return Err(format!(
            "refusing to install '{name}': target glibc {local_str} < required {}.{}",
            required.0, required.1
        ));
    }
    Ok(())
}

/// Non-executing candidate validation for `tmate-desktop` binaries.
///
/// Validates executable format (ELF/PE/Mach-O) and CPU architecture without spawning the binary,
/// and on Linux compares the highest `GLIBC_X.Y` version node in `.gnu.version_r` against the
/// host glibc version.
pub(crate) fn verify_desktop_candidate_non_executing(
    name: &str,
    path: &Path,
) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("refusing to install '{name}': failed to read candidate: {e}"))?;

    #[cfg(windows)]
    {
        if bytes.len() < 64 || &bytes[0..2] != b"MZ" {
            return Err(format!(
                "refusing to install '{name}': invalid PE executable header"
            ));
        }
        let e_lfanew = u32::from_le_bytes(bytes[60..64].try_into().unwrap_or_default()) as usize;
        if e_lfanew.checked_add(6).is_none_or(|end| end > bytes.len())
            || &bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0"
        {
            return Err(format!(
                "refusing to install '{name}': missing PE signature"
            ));
        }
        let machine = u16::from_le_bytes([bytes[e_lfanew + 4], bytes[e_lfanew + 5]]);
        let expected_machine: Option<u16> = if cfg!(target_arch = "x86_64") {
            Some(0x8664)
        } else if cfg!(target_arch = "aarch64") {
            Some(0xAA64)
        } else {
            None
        };
        if let Some(expected) = expected_machine
            && machine != expected
        {
            return Err(format!(
                "refusing to install '{name}': PE architecture mismatch (expected 0x{expected:04x}, got 0x{machine:04x})"
            ));
        }
    }

    #[cfg(target_os = "macos")]
    {
        if bytes.len() < 4 {
            return Err(format!(
                "refusing to install '{name}': invalid Mach-O executable header"
            ));
        }
        let magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if !matches!(magic, 0xfeed_facf | 0xcffa_edfe | 0xcafe_babe | 0xbeba_feca) {
            return Err(format!(
                "refusing to install '{name}': invalid Mach-O executable header"
            ));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if bytes.len() < 64 || &bytes[0..4] != b"\x7fELF" {
            return Err(format!(
                "refusing to install '{name}': invalid ELF executable header"
            ));
        }
        if bytes[4] != 2 || bytes[5] != 1 {
            return Err(format!(
                "refusing to install '{name}': unsupported ELF class/endianness (class={}, data={})",
                bytes[4], bytes[5]
            ));
        }
        let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
        let expected_machine: Option<u16> = if cfg!(target_arch = "x86_64") {
            Some(62)
        } else if cfg!(target_arch = "aarch64") {
            Some(183)
        } else {
            None
        };
        if let Some(expected) = expected_machine
            && e_machine != expected
        {
            return Err(format!(
                "refusing to install '{name}': ELF architecture mismatch (expected {expected}, got {e_machine})"
            ));
        }
        #[cfg(target_os = "linux")]
        if let Some(required) = parse_elf_max_glibc_version(&bytes) {
            check_desktop_glibc_compat(name, required, detect_local_glibc_version().as_deref())?;
        }
    }

    Ok(format!("{name} (header verified, non-executing)"))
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
/// - For `tmate-desktop` (GUI binary), performs a non-executing header/architecture (and on
///   Linux, `.gnu.version_r` GLIBC version) check because older desktop releases ignore
///   `--version` and open a window directly.
/// - For server/CLI binaries (`tmated`, `tmate-runner`, `tmate`), runs `<path> --version` with
///   a hard timeout (`CANDIDATE_PROBE_TIMEOUT`) and kills the child if it hangs.
pub fn verify_candidate_binary(name: &str, path: &Path) -> Result<String, String> {
    verify_candidate_binary_with_timeout(name, path, CANDIDATE_PROBE_TIMEOUT)
}

pub(crate) fn verify_candidate_binary_with_timeout(
    name: &str,
    path: &Path,
    timeout: Duration,
) -> Result<String, String> {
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

    if is_desktop_binary_name(name) {
        return verify_desktop_candidate_non_executing(name, path);
    }

    let mut cmd = hidden_command(path);
    cmd.arg("--version");
    match output_with_timeout_retry_etxtbsy(&mut cmd, timeout) {
        Ok(Some(out)) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Ok(Some(out)) => {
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
        Ok(None) => Err(format!(
            "refusing to install '{name}': candidate binary timed out after {:.1}s during --version probe",
            timeout.as_secs_f64()
        )),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal valid ELF64 little-endian image with `.dynstr` and a `SHT_GNU_VERNEED`
    /// section containing the requested `GLIBC_X.Y` version strings.
    fn build_minimal_elf64_with_glibc_verneed(machine: u16, glibc_versions: &[&str]) -> Vec<u8> {
        let mut dynstr = vec![0u8];
        let libc_name_off = dynstr.len() as u32;
        dynstr.extend_from_slice(b"libc.so.6\0");
        let mut ver_offsets = Vec::with_capacity(glibc_versions.len());
        for ver in glibc_versions {
            ver_offsets.push(dynstr.len() as u32);
            dynstr.extend_from_slice(ver.as_bytes());
            dynstr.push(0);
        }

        // Layout:
        // [0..64)      ELF64 header
        // [64..64+N)   .dynstr
        // [ver_off..)  .gnu.version_r (1 Verneed + len(glibc_versions) Vernaux, 16 bytes each)
        // [sh_off..)   3 Section Headers (NULL, .dynstr, .gnu.version_r), 64 bytes each
        let mut buf = vec![0u8; 64];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // ELFCLASS64
        buf[5] = 1; // ELFDATA2LSB
        buf[6] = 1; // EV_CURRENT
        buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        buf[18..20].copy_from_slice(&machine.to_le_bytes());
        buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        buf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        buf[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
        buf[60..62].copy_from_slice(&3u16.to_le_bytes()); // e_shnum

        let dynstr_off = buf.len() as u64;
        buf.extend_from_slice(&dynstr);
        let dynstr_len = dynstr.len() as u64;
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }

        let verneed_off = buf.len() as u64;
        // Elf64_Verneed (16 bytes)
        buf.extend_from_slice(&1u16.to_le_bytes()); // vn_version
        buf.extend_from_slice(&(ver_offsets.len() as u16).to_le_bytes()); // vn_cnt
        buf.extend_from_slice(&libc_name_off.to_le_bytes()); // vn_file
        buf.extend_from_slice(&16u32.to_le_bytes()); // vn_aux (immediately follows Verneed)
        buf.extend_from_slice(&0u32.to_le_bytes()); // vn_next
        for (i, &name_off) in ver_offsets.iter().enumerate() {
            let vna_next: u32 = if i + 1 < ver_offsets.len() { 16 } else { 0 };
            buf.extend_from_slice(&0u32.to_le_bytes()); // vna_hash
            buf.extend_from_slice(&0u16.to_le_bytes()); // vna_flags
            buf.extend_from_slice(&((i + 2) as u16).to_le_bytes()); // vna_other
            buf.extend_from_slice(&name_off.to_le_bytes()); // vna_name
            buf.extend_from_slice(&vna_next.to_le_bytes()); // vna_next
        }
        let verneed_len = (buf.len() as u64) - verneed_off;

        let sh_off = buf.len() as u64;
        buf[40..48].copy_from_slice(&sh_off.to_le_bytes());

        // Section 0: SHT_NULL
        buf.extend_from_slice(&[0u8; 64]);

        // Section 1: .dynstr (SHT_STRTAB = 3)
        let mut sh1 = [0u8; 64];
        sh1[4..8].copy_from_slice(&3u32.to_le_bytes());
        sh1[24..32].copy_from_slice(&dynstr_off.to_le_bytes());
        sh1[32..40].copy_from_slice(&dynstr_len.to_le_bytes());
        buf.extend_from_slice(&sh1);

        // Section 2: .gnu.version_r (SHT_GNU_VERNEED = 0x6ffffffe, sh_link = 1, sh_info = 1)
        let mut sh2 = [0u8; 64];
        sh2[4..8].copy_from_slice(&0x6fff_fffeu32.to_le_bytes());
        sh2[24..32].copy_from_slice(&verneed_off.to_le_bytes());
        sh2[32..40].copy_from_slice(&verneed_len.to_le_bytes());
        sh2[40..44].copy_from_slice(&1u32.to_le_bytes()); // sh_link -> .dynstr
        sh2[44..48].copy_from_slice(&1u32.to_le_bytes()); // sh_info -> 1 Verneed entry
        buf.extend_from_slice(&sh2);

        buf
    }

    fn write_bin(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// Installs `candidate` into `install_dir` the way an upgrade does (seed, then atomic swap)
    /// and returns what `.prev` holds afterwards.
    fn upgrade_into(running: &Path, install: &Path, candidate: &Path) -> Option<Vec<u8>> {
        seed_install_dir_with_running_binaries(Some(running), None, install, ["tmated"])
            .expect("seed");
        atomic_install_binary(candidate, &install.join("tmated")).expect("install");
        assert_eq!(
            std::fs::read(install.join("tmated")).unwrap(),
            std::fs::read(candidate).unwrap()
        );
        std::fs::read(binary_prev_path(&install.join("tmated"))).ok()
    }

    #[test]
    fn migrating_upgrade_keeps_the_running_binary_as_prev() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let running = tmp.path().join("build");
        let candidate = tmp.path().join("cand/tmated");
        write_bin(&running.join("tmated"), b"running-v1");
        write_bin(&running.join("tmate-runner"), b"runner-v1");
        write_bin(&candidate, b"candidate-v2");

        // Empty target: without seeding there would be nothing to roll back to.
        let empty = tmp.path().join("empty");
        assert_eq!(
            upgrade_into(&running, &empty, &candidate).as_deref(),
            Some(&b"running-v1"[..])
        );

        // Stale leftover in the target: rollback must not restore it.
        let stale = tmp.path().join("stale");
        write_bin(&stale.join("tmated"), b"stale-v0");
        assert_eq!(
            upgrade_into(&running, &stale, &candidate).as_deref(),
            Some(&b"running-v1"[..])
        );

        // Only the names being installed are touched; the running copy is left as it was.
        assert!(!empty.join("tmate-runner").exists());
        assert_eq!(
            std::fs::read(running.join("tmated")).unwrap(),
            b"running-v1"
        );
    }

    #[test]
    fn install_copies_are_synced_through_their_writable_handle() {
        // Windows fails `sync_all` on a read-only handle (OS error 5), which aborted migrating
        // upgrades while seeding the install dir.
        let src = include_str!("release.rs");
        let prod = &src[..src.find("#[cfg(test)]").expect("test module")];
        for line in prod.lines().filter(|l| l.contains("sync_all")) {
            assert!(
                !line.contains("File::open") && !line.contains("OpenOptions"),
                "sync through a reopened handle: {line}"
            );
        }
        let seed = &prod[prod
            .find("fn seed_install_dir_with_running_binaries")
            .expect("seed fn")..];
        let seed = &seed[..seed.find("\n}\n").expect("seed fn end")];
        assert!(seed.contains("copy_synced(&src, &tmp)"));

        // A read-only running copy (as installed binaries often are) still seeds.
        let tmp = tempfile::tempdir().expect("tempdir");
        let running = tmp.path().join("run");
        write_bin(&running.join("tmated"), b"running-v1");
        let mut perms = std::fs::metadata(running.join("tmated"))
            .unwrap()
            .permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(running.join("tmated"), perms).unwrap();
        let install = tmp.path().join("inst");
        seed_install_dir_with_running_binaries(Some(&running), None, &install, ["tmated"])
            .expect("seed");
        assert_eq!(
            std::fs::read(install.join("tmated")).unwrap(),
            b"running-v1"
        );
    }

    /// Runs the local-copy install sequence (stage aliases, seed, swap) the way
    /// `install_local_binaries_atomic` does.
    fn upgrade_from_source_dir(running: &Path, install: &Path, source_dir: &Path, stage: &Path) {
        let bins = vec![("tmated".to_string(), source_dir.join("tmated"))];
        let (bins, stage_dir) =
            stage_candidates_aliasing_install_dir(&bins, install, stage).expect("stage");
        seed_install_dir_with_running_binaries(Some(running), None, install, ["tmated"])
            .expect("seed");
        for (name, src) in &bins {
            atomic_install_binary(src, &install.join(name)).expect("install");
        }
        if let Some(dir) = stage_dir {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn candidate_already_in_the_install_dir_survives_seeding() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let running = tmp.path().join("build");
        write_bin(&running.join("tmated"), b"running-v1");
        let stage = tmp.path().join("stage");

        // The explicit source directory is the install directory itself.
        let install = tmp.path().join("inst");
        write_bin(&install.join("tmated"), b"candidate-v2");
        upgrade_from_source_dir(&running, &install, &install, &stage);
        assert_eq!(
            std::fs::read(install.join("tmated")).unwrap(),
            b"candidate-v2"
        );
        assert_eq!(
            std::fs::read(binary_prev_path(&install.join("tmated"))).unwrap(),
            b"running-v1"
        );
        assert_eq!(
            std::fs::read_dir(&stage).unwrap().count(),
            0,
            "stage removed"
        );

        // A distinct source directory is installed from directly, without staging.
        let other = tmp.path().join("other");
        write_bin(&other.join("tmated"), b"candidate-v3");
        let bins = vec![("tmated".to_string(), other.join("tmated"))];
        let (same, dir) = stage_candidates_aliasing_install_dir(&bins, &install, &stage).unwrap();
        assert_eq!(same, bins);
        assert!(dir.is_none());

        // The source directory is an alias (symlink) of the install directory.
        #[cfg(unix)]
        {
            let install = tmp.path().join("inst2");
            write_bin(&install.join("tmated"), b"candidate-v4");
            let alias = tmp.path().join("alias");
            std::os::unix::fs::symlink(&install, &alias).unwrap();
            upgrade_from_source_dir(&running, &install, &alias, &stage);
            assert_eq!(
                std::fs::read(install.join("tmated")).unwrap(),
                b"candidate-v4"
            );
            assert_eq!(
                std::fs::read(binary_prev_path(&install.join("tmated"))).unwrap(),
                b"running-v1"
            );
        }
    }

    #[test]
    fn seeding_reads_the_running_image_and_skips_same_dir_or_missing_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let running = tmp.path().join("run");
        write_bin(&running.join("tmated"), b"rebuilt-on-disk");
        write_bin(&running.join("tmate-runner"), b"runner-v1");
        let image = tmp.path().join("image");
        write_bin(&image, b"actually-running");
        let install = tmp.path().join("inst");
        seed_install_dir_with_running_binaries(
            Some(&running),
            Some(("tmated", &image)),
            &install,
            ["tmated", "tmate-runner", "tmate"],
        )
        .expect("seed");
        assert_eq!(
            std::fs::read(install.join("tmated")).unwrap(),
            b"actually-running"
        );
        assert_eq!(
            std::fs::read(install.join("tmate-runner")).unwrap(),
            b"runner-v1"
        );
        assert!(
            !install.join("tmate").exists(),
            "absent in running dir: left alone"
        );

        // In-place upgrade (same directory) and unknown running dir: nothing changes.
        seed_install_dir_with_running_binaries(
            Some(&running),
            Some(("tmated", &image)),
            &running,
            ["tmated"],
        )
        .expect("same dir");
        assert_eq!(
            std::fs::read(running.join("tmated")).unwrap(),
            b"rebuilt-on-disk"
        );
        let other = tmp.path().join("other");
        seed_install_dir_with_running_binaries(None, None, &other, ["tmated"]).expect("none");
        assert!(!other.exists());
    }

    #[test]
    fn fu106_exec_probe_times_out_and_kills_hanging_candidate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Intentionally spawn a grandchild (`sleep` / `ping`) that inherits stdout/stderr
        // pipes so the test also proves timeout cleanup does not block waiting on grandchildren.
        #[cfg(unix)]
        let cand = {
            let p = tmp.path().join("tmated");
            std::fs::write(&p, b"#!/bin/sh\nsleep 30\n").expect("write hanging script");
            p
        };
        #[cfg(windows)]
        let cand = {
            let p = tmp.path().join("tmated.cmd");
            std::fs::write(&p, b"@echo off\r\nping -n 30 127.0.0.1 >nul\r\n")
                .expect("write hanging cmd");
            p
        };

        let started = Instant::now();
        let err = verify_candidate_binary_with_timeout("tmated", &cand, Duration::from_millis(400))
            .expect_err("hanging candidate must be rejected on timeout");
        let elapsed = started.elapsed();

        assert!(
            err.contains("timed out"),
            "expected timeout error, got: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "timeout probe took too long ({elapsed:?}), child may not have been killed"
        );
    }

    #[test]
    fn fu106_desktop_candidate_is_never_executed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("desktop-was-executed.marker");

        // A runnable script that would touch `marker` if executed; named `tmate-desktop` so
        // `verify_candidate_binary` MUST validate it non-executingly and never spawn it.
        #[cfg(unix)]
        let (desktop_name, fake_desktop) = {
            let p = tmp.path().join("tmate-desktop");
            let body = format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display());
            std::fs::write(&p, body).expect("write script");
            ("tmate-desktop", p)
        };
        #[cfg(windows)]
        let (desktop_name, fake_desktop) = {
            let p = tmp.path().join("tmate-desktop.cmd");
            let body = format!("@echo off\r\necho ran > \"{}\"\r\n", marker.display());
            std::fs::write(&p, body).expect("write cmd");
            ("tmate-desktop.exe", p)
        };

        let err = verify_candidate_binary(desktop_name, &fake_desktop)
            .expect_err("script masquerading as tmate-desktop must fail header validation");
        assert!(
            !marker.exists(),
            "tmate-desktop candidate MUST NOT be executed during pre-install verification"
        );
        assert!(
            err.contains("header"),
            "expected header validation error, got: {err}"
        );

        // A real native executable copied as `tmate-desktop` must pass header + arch check
        // without being executed.
        let current = std::env::current_exe().expect("current_exe");
        let valid_desktop = tmp.path().join(desktop_name);
        std::fs::copy(&current, &valid_desktop).expect("copy current exe");
        let ok = verify_candidate_binary(desktop_name, &valid_desktop)
            .expect("valid native executable must pass non-executing desktop verification");
        assert!(
            ok.contains("non-executing"),
            "expected non-executing verification message, got: {ok}"
        );

        // Flipping the ELF/PE architecture field must be rejected without executing.
        // Mach-O candidates are only header-checked, so macOS has no architecture case.
        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        {
            let mut wrong_arch_bytes = std::fs::read(&valid_desktop).expect("read desktop bytes");
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                // Flip e_machine (offset 18..20) to an incompatible architecture (EM_SPARC = 2).
                wrong_arch_bytes[18..20].copy_from_slice(&2u16.to_le_bytes());
            }
            #[cfg(windows)]
            {
                let e_lfanew =
                    u32::from_le_bytes(wrong_arch_bytes[60..64].try_into().unwrap()) as usize;
                wrong_arch_bytes[e_lfanew + 4..e_lfanew + 6]
                    .copy_from_slice(&0x014cu16.to_le_bytes());
            }
            let wrong_arch = tmp.path().join("wrong-arch-desktop");
            std::fs::write(&wrong_arch, &wrong_arch_bytes).expect("write wrong arch");
            let err = verify_candidate_binary(desktop_name, &wrong_arch)
                .expect_err("wrong-architecture desktop binary must be rejected");
            assert!(
                err.contains("architecture mismatch"),
                "expected architecture mismatch error, got: {err}"
            );
        }
    }

    #[test]
    fn fu106_parse_elf_gnu_version_r_and_rejects_newer_glibc() {
        let elf = build_minimal_elf64_with_glibc_verneed(
            62, // EM_X86_64
            &["GLIBC_2.17", "GLIBC_2.39", "GLIBC_2.31"],
        );
        assert_eq!(parse_elf_max_glibc_version(&elf), Some((2, 39)));

        let err = check_desktop_glibc_compat("tmate-desktop", (2, 39), Some("2.31"))
            .expect_err("older host glibc must reject newer desktop binary");
        assert!(
            err.contains("target glibc 2.31 < required 2.39"),
            "unexpected error: {err}"
        );
        assert!(check_desktop_glibc_compat("tmate-desktop", (2, 39), Some("2.39")).is_ok());
        assert!(check_desktop_glibc_compat("tmate-desktop", (2, 39), Some("2.42")).is_ok());
        assert!(check_desktop_glibc_compat("tmate-desktop", (2, 39), None).is_ok());
    }
}
