//! Core engine for `tmated`:
//! - Local IPC gateway (Linux UDS / Windows Named Pipe)
//! - Peer-to-peer Mesh listener & anti-entropy sync
//! - Read-only `~/.ssh/config` discovery + `servers.toml` custom servers
//! - Detached `tmate-runner` lifecycle & zero-loss re-attach across restarts/upgrades
//! - Multi-Repo Workspaces, Server-Local Path Aliases/Venvs, on-demand Handoff & Remote Verify
//! - Two-Zone Credentials metadata, Repo-grouped PRs, Bots, Approvals CAS, Self-Evolve, Event Bus

pub mod agent_control;
pub mod team;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use thiserror::Error;
use tmate_agent_adapters::resolve_launch_command;
use tmate_automation::{build_approval_for_bot_run, cron_slot_for_time, evaluate_bot_rule};
use tmate_credentials::{
    CredentialForwardingProxy, CredentialProxyStore, detect_default_dynamic_credentials,
    merge_peer_env_vars, read_ephemeral_gh_token,
};
use tmate_devcontainer::inspect_workspace_devcontainer;
use tmate_domain::{
    ApprovalStatus, AuditEntry, BotRule, BotRun, BotRunStatus, BotTrigger, HindsightConfig,
    LocalVenv, MemoryKind, PaneRecord, PaneStatus, PathAlias, ServerRecord, ServerSource,
    ServerStatus, SshEndpoint, WorkspaceOwnership, new_id,
};
use tmate_forge::{
    ForgeAdapter, GitHubForgeAdapter, infer_github_repo_from_git_remote, make_linked_pr,
    sync_repo_prs_via_gh,
};
use tmate_memory::{HandoffDossier, HindsightProvider, LocalMemoryStore, MemoryProvider};
use tmate_mesh_sync::MeshSyncEngine;
use tmate_mesh_transport::{NodeIdentity, bind_tls_mesh_listener};
use tmate_protocol::{
    BootstrapPlanSummary, ClientEnvelope, ClientRequest, ClientResponse, CredentialCatalogView,
    DaemonEvent, DaemonStatus, DataDirKind, DevContainerInfoView, EPOCH, HandoffReport,
    IncompatibleControlRow, IncompatibleEntitiesReport, IncompatibleRunnerInfo,
    IncompatibleRunnerRow, L0_PLANE_TAG, L0_STRATEGY_DRY_RUN, L0_STRATEGY_IN_PLACE_RELEASE,
    L0_STRATEGY_REJECTED, L0_STRATEGY_RESTART_UNAVAILABLE, L0_STRATEGY_SELF_RESTART,
    L0_STRATEGY_UPGRADE_FAILED, L0_SUPPORTED, L0_VERSION, L0Envelope, L0Request, L0Response,
    MIN_COMPAT_PROTOCOL_VERSION, MIN_COMPAT_VERSION, MemoryConfigView, MeshFrame, MeshSyncReport,
    NodeUpgradeOutcome, PROTOCOL_VERSION, PrSyncReport, RemoteBootstrapOutcome,
    RemoteSshProbeResult, RepoDiffFile, RunnerDescriptor, RunnerRequest, RunnerResponse,
    SelfEvolveLaunchView, SelfEvolvePlanView, StagedBinaryDigest, TerminalChunk, UpdateCheckReport,
    UpdateSource, WorkspaceFileContent, WorkspaceFileEntry, default_control_capabilities,
    is_compatible_version, is_version_newer, negotiate_l0_version, read_frame, read_raw_frame,
    send_runner_request, write_frame,
};
use tmate_self_evolve::{
    build_self_evolve_plan, materialize_worktree, remove_worktree_and_branch,
    validate_self_evolve_branch, validate_self_evolve_worktree_path,
};
use tmate_ssh_bootstrap::{
    CustomServerEntry, build_github_release_plan, discover_ssh_config_hosts,
    execute_remote_existing_join, execute_remote_github_bootstrap,
    execute_remote_local_binary_bootstrap, load_custom_servers, probe_local_capabilities,
    probe_remote_ssh_host, quick_local_capabilities, save_custom_servers,
};
use tmate_storage::Store;
use tmate_workspace_sync::{
    InlineFile, WorkspaceDelta, apply_workspace_delta, collect_workspace_diffs, list_workspace_dir,
    list_workspace_files, package_workspace_delta, project_server_local_environment,
    read_workspace_file_safe, resolve_and_apply_workspace_delta, scan_workspace,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, watch};

pub const DAEMON_VERSION: &str = tmate_domain::BUILD_VERSION;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] tmate_storage::StorageError),
    #[error("memory store error: {0}")]
    Memory(#[from] tmate_memory::MemoryError),
    #[error("mesh transport error: {0}")]
    MeshTransport(#[from] tmate_mesh_transport::MeshTransportError),
    #[error("mesh sync error: {0}")]
    MeshSync(#[from] tmate_mesh_sync::MeshSyncError),
    #[error("protocol error: {0}")]
    Protocol(#[from] tmate_protocol::ProtocolError),
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub ipc_endpoint: String,
    pub mesh_listen_addr: String,
    pub sandbox_mode: bool,
    pub node_name: Option<String>,
    pub runner_binary: Option<PathBuf>,
    pub repo_root_hint: Option<PathBuf>,
}

impl DaemonConfig {
    pub fn default_paths(sandbox_mode: bool) -> Self {
        let base_data = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(if sandbox_mode {
                "tmate-sandbox"
            } else {
                "tmate"
            });
        let base_cfg =
            dirs::config_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(if sandbox_mode {
                    "tmate-sandbox"
                } else {
                    "tmate"
                });

        let ipc_endpoint = default_ipc_endpoint(&base_data, sandbox_mode);
        let mesh_listen_addr = if sandbox_mode {
            "127.0.0.1:0".to_string()
        } else {
            "0.0.0.0:9876".to_string()
        };

        Self {
            data_dir: base_data,
            config_dir: base_cfg,
            ipc_endpoint,
            mesh_listen_addr,
            sandbox_mode,
            node_name: None,
            runner_binary: find_sibling_runner_binary(),
            repo_root_hint: std::env::current_dir().ok(),
        }
    }
}

/// When any proxy environment variable (`HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`, either case)
/// is active in `env_vars` or `inherited_env`, merge `localhost,127.0.0.1,::1` into both
/// `NO_PROXY` and `no_proxy` (preserving existing entries without duplicates) so agent MCP
/// and hook HTTP clients never route runner loopback traffic through a corporate proxy.
pub fn merge_loopback_no_proxy(
    env_vars: &mut BTreeMap<String, String>,
    inherited_env: &BTreeMap<String, String>,
) {
    const PROXY_KEYS: [&str; 6] = [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    let has_proxy = PROXY_KEYS.iter().any(|k| {
        env_vars
            .get(*k)
            .or_else(|| inherited_env.get(*k))
            .is_some_and(|v| !v.trim().is_empty())
    });
    if !has_proxy {
        return;
    }

    let mut merged: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push_list = |raw: &str| {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if seen.insert(key) {
                merged.push(trimmed.to_string());
            }
        }
    };

    for key in ["NO_PROXY", "no_proxy"] {
        if let Some(v) = inherited_env.get(key) {
            push_list(v);
        }
        if let Some(v) = env_vars.get(key) {
            push_list(v);
        }
    }
    for required in ["localhost", "127.0.0.1", "::1"] {
        push_list(required);
    }

    let value = merged.join(",");
    env_vars.insert("NO_PROXY".to_string(), value.clone());
    env_vars.insert("no_proxy".to_string(), value);
}

pub fn default_ipc_endpoint(data_dir: &Path, sandbox_mode: bool) -> String {
    #[cfg(unix)]
    {
        let _ = sandbox_mode;
        data_dir.join("tmated.sock").to_string_lossy().to_string()
    }
    #[cfg(windows)]
    {
        if sandbox_mode {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in data_dir.to_string_lossy().as_bytes() {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            format!(r"\\.\pipe\tmated-sandbox-{h:016x}")
        } else {
            let _ = data_dir;
            r"\\.\pipe\tmated".to_string()
        }
    }
}

pub fn find_sibling_runner_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let name = if cfg!(windows) {
        "tmate-runner.exe"
    } else {
        "tmate-runner"
    };
    // Check next to `current_exe()`, plus up to 4 ancestor directories to locate
    // `target/<profile>/tmate-runner` when invoked from Cargo test executables
    // (`target/<profile>/deps/` or `target/<profile>/build/<pkg>/<hash>/out/`).
    for dir in exe.ancestors().skip(1).take(5) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_local_server_binaries() -> Vec<PathBuf> {
    let names = if cfg!(windows) {
        ["tmated.exe", "tmate-runner.exe", "tmate.exe"]
    } else {
        ["tmated", "tmate-runner", "tmate"]
    };
    let mut search_dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        search_dirs.push(dir.to_path_buf());
    }
    if let Some(home) = dirs::home_dir() {
        search_dirs.push(home.join(".local").join("bin"));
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

enum MeshOtaError {
    UnsupportedByPeer(String),
    Failed(String),
}

fn is_allowed_upgrade_binary(name: &str) -> bool {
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

fn validate_transfer_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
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

fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn binary_prev_path(dst: &Path) -> PathBuf {
    let mut os = dst.as_os_str().to_os_string();
    os.push(".prev");
    PathBuf::from(os)
}

/// Capture `std::env::current_exe()` once before any in-place binary upgrade can rename the
/// running executable. On Linux, `/proc/self/exe` dynamically follows `rename("tmated", "tmated.prev")`,
/// which would otherwise make post-swap `is_real_daemon` and `resolve_install_bin_dir` checks fail
/// (whereas Windows' `GetModuleFileNameW` keeps the original launch path).
fn initial_current_exe() -> Option<&'static Path> {
    static INITIAL_EXE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    INITIAL_EXE
        .get_or_init(|| std::env::current_exe().ok())
        .as_deref()
}

fn is_real_daemon_process() -> bool {
    let daemon_name = if cfg!(windows) {
        "tmated.exe"
    } else {
        "tmated"
    };
    initial_current_exe()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()))
        .is_some_and(|n| n.eq_ignore_ascii_case(daemon_name))
}

fn atomic_install_binary(src: &Path, dst: &Path) -> std::io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("binary");
    let tmp = parent.join(format!(".{file_name}.new.{}", std::process::id()));
    std::fs::copy(src, &tmp)?;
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

fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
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
fn parse_binary_version_output(stdout: &str) -> Option<String> {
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

fn probe_binary_version(bin: &Path) -> Option<String> {
    let out = hidden_command(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_binary_version_output(&text)
}

/// Quote a single command-line argument according to Microsoft's `CommandLineToArgvW`
/// rules so Windows `CreateProcessW` / `ProcessStartInfo.Arguments` preserves paths
/// containing spaces, embedded quotes, and trailing backslashes verbatim.
pub fn quote_windows_cmdline_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quotes = arg.chars().any(|c| c == ' ' || c == '\t' || c == '"');
    if !needs_quotes {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            // Double all preceding backslashes, then emit an escaped quote.
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    // Double any trailing backslashes so they don't escape the closing quote.
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Join a slice of OS arguments into a single Windows command-line string safe for
/// `ProcessStartInfo.Arguments` / `CreateProcessW`.
pub fn join_windows_cmdline_args(args: &[std::ffi::OsString]) -> String {
    args.iter()
        .map(|a| quote_windows_cmdline_arg(&a.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn download_url_to_file(url: &str, dest: &Path) -> Result<(), String> {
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
                    .map_err(|e| format!("Failed to download {url} (curl: {curl_err}; ps: {e})"))?;
                if ps_out.status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "Failed to download {url} (curl: {curl_err}; ps: {})",
                    String::from_utf8_lossy(&ps_out.stderr).trim()
                ));
            }
            let _ = is_explicit_404;
            Err(format!("Failed to download {url}: {curl_err}"))
        }
        Err(e) => {
            #[cfg(windows)]
            {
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
                    .map_err(|pe| format!("curl failed ({e}); powershell failed ({pe})"))?;
                if ps_out.status.success() {
                    return Ok(());
                }
                Err(format!(
                    "Failed to download {url}: {}",
                    String::from_utf8_lossy(&ps_out.stderr).trim()
                ))
            }
            #[cfg(not(windows))]
            Err(format!("curl failed for {url}: {e}"))
        }
    }
}

fn percent_decode_tag(raw: &str) -> String {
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

fn parse_github_release_redirect_url(raw: &str) -> Result<(String, String), String> {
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

fn fetch_latest_github_release_via_redirect() -> Result<(String, Option<String>), String> {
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

fn fetch_latest_github_release_via_rest() -> Result<(String, Option<String>), String> {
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

fn parse_gh_release_jq_output(raw: &str) -> Result<(String, Option<String>), String> {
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

fn fetch_latest_github_release_via_gh() -> Result<(String, Option<String>), String> {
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

fn fetch_latest_github_release_with_providers<FRedirect, FGh, FRest>(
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

const RELEASE_CACHE_TTL_SECS: u64 = 600;

#[derive(Clone, Debug, Default)]
struct ReleaseCheckCache {
    last_ok: Option<(std::time::Instant, UpdateCheckReport)>,
    rate_limited: Option<(std::time::Instant, String)>,
}

fn is_release_check_rate_limited(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("403")
        || lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("forbidden")
}

impl ReleaseCheckCache {
    fn cached_response(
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

    fn record_fetch_result(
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

fn fetch_latest_github_release(allow_gh: bool) -> Result<(String, Option<String>), String> {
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
fn resolve_bootstrap_release_tag(release_tag: Option<String>, current_version: &str) -> String {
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
enum ReleaseAssetProbe {
    Available,
    NotFound,
    Unreachable,
}

fn classify_http_head_status(status_text: &str) -> ReleaseAssetProbe {
    match status_text.trim().parse::<u16>() {
        Ok(200..=299) => ReleaseAssetProbe::Available,
        Ok(404) => ReleaseAssetProbe::NotFound,
        _ => ReleaseAssetProbe::Unreachable,
    }
}

/// Fast (<4s) HTTP HEAD check for a GitHub Release asset so missing release tags (404)
/// fail immediately before opening SSH connections or running remote/local downloads.
fn probe_github_release_asset_status(archive_url: &str) -> ReleaseAssetProbe {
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

/// Returns `true` when we already know the target OS/arch differs from the local daemon and
/// the bootstrap/reinstall must fetch a GitHub Release archive (so we can preflight the URL
/// before opening any SSH connection).
fn should_preflight_release_before_ssh(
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
fn format_bootstrap_download_failure(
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

fn download_and_extract_github_release(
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

fn detect_primary_lan_ipv4() -> Option<std::net::IpAddr> {
    for target in ["10.255.255.255:80", "8.8.8.8:80"] {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
            && sock.connect(target).is_ok()
            && let Ok(local) = sock.local_addr()
            && !local.ip().is_loopback()
            && !local.ip().is_unspecified()
        {
            return Some(local.ip());
        }
    }
    None
}

fn extract_mesh_host(mesh_addr: &str) -> Option<String> {
    let trimmed = mesh_addr.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(sock) = trimmed.parse::<std::net::SocketAddr>() {
        return Some(sock.ip().to_string());
    }
    trimmed
        .rsplit_once(':')
        .map(|(host, _)| host.trim_matches(['[', ']']).to_string())
        .filter(|h| !h.is_empty())
}

fn ssh_matches_peer(
    ep: &tmate_domain::SshEndpoint,
    peer_host: Option<&str>,
    peer_hostname: &str,
) -> bool {
    let ssh_host = ep.hostname.trim();
    if ssh_host.is_empty() {
        return false;
    }
    if let Some(ph) = peer_host
        && ssh_host.eq_ignore_ascii_case(ph)
    {
        return true;
    }
    if !peer_hostname.is_empty() {
        if ssh_host.eq_ignore_ascii_case(peer_hostname) {
            return true;
        }
        let ssh_short = ssh_host.split('.').next().unwrap_or(ssh_host);
        let peer_short = peer_hostname.split('.').next().unwrap_or(peer_hostname);
        if !ssh_short.is_empty() && ssh_short.eq_ignore_ascii_case(peer_short) {
            return true;
        }
    }
    false
}

/// Link paired `MeshPeer` records with matching `~/.ssh/config` or custom SSH entries:
/// - Prefer the SSH alias (e.g. `aifw02`) as `display_name` when an alias exists.
/// - For direct `ssh user@ip` custom entries (where `host_alias == hostname`), default to the
///   remote machine's `hostname` (e.g. `JFCRIx8SMCAIFW0`).
/// - Hide duplicate non-online `SshConfig`/`Custom` rows already represented by the `MeshPeer`.
fn link_mesh_peer_aliases(mut servers: Vec<ServerRecord>) -> Vec<ServerRecord> {
    let candidates: Vec<(String, ServerSource, tmate_domain::SshEndpoint)> = servers
        .iter()
        .filter(|s| {
            matches!(s.source, ServerSource::SshConfig | ServerSource::Custom)
                && s.status != ServerStatus::Online
        })
        .filter_map(|s| s.ssh.clone().map(|ep| (s.id.clone(), s.source, ep)))
        .collect();

    if candidates.is_empty() {
        return servers;
    }

    let mut hidden_ids = std::collections::HashSet::new();

    for srv in &mut servers {
        if srv.source != ServerSource::MeshPeer {
            continue;
        }
        let peer_host = srv.mesh_addr.as_deref().and_then(extract_mesh_host);
        let peer_hostname = if !srv.capabilities.hostname.trim().is_empty() {
            srv.capabilities.hostname.trim().to_string()
        } else {
            srv.id.clone()
        };

        let mut matched: Vec<&(String, ServerSource, tmate_domain::SshEndpoint)> = candidates
            .iter()
            .filter(|(_, _, ep)| ssh_matches_peer(ep, peer_host.as_deref(), &peer_hostname))
            .collect();

        if matched.is_empty() {
            continue;
        }

        // Prefer SshConfig aliases over Custom entries, then deterministic by id.
        matched.sort_by(|a, b| {
            let rank = |src: ServerSource| match src {
                ServerSource::SshConfig => 0u8,
                _ => 1u8,
            };
            rank(a.1).cmp(&rank(b.1)).then_with(|| a.0.cmp(&b.0))
        });

        for (id, _, _) in &matched {
            hidden_ids.insert(id.clone());
        }

        let (_, best_src, best_ep) = matched[0];
        let has_explicit_alias = !best_ep.host_alias.trim().is_empty()
            && (*best_src == ServerSource::SshConfig
                || !best_ep.host_alias.eq_ignore_ascii_case(&best_ep.hostname));

        if has_explicit_alias {
            srv.display_name = best_ep.host_alias.clone();
        } else {
            srv.display_name = peer_hostname;
        }
        if srv.ssh.is_none() {
            srv.ssh = Some(best_ep.clone());
        }
    }

    if !hidden_ids.is_empty() {
        servers.retain(|s| {
            !(matches!(s.source, ServerSource::SshConfig | ServerSource::Custom)
                && s.status != ServerStatus::Online
                && hidden_ids.contains(&s.id))
        });
    }

    servers
}

pub struct TmatedEngine {
    pub config: DaemonConfig,
    pub node_id: String,
    pub store: Store,
    pub memory: LocalMemoryStore,
    pub mesh: MeshSyncEngine,
    pub cred_proxy_state: Arc<RwLock<CredentialProxyStore>>,
    pub cred_proxy: Option<CredentialForwardingProxy>,
    /// Ephemeral dynamic credential vars (e.g. `GH_TOKEN` from `gh auth token`) forwarded
    /// strictly in memory to remote Mesh peers. Never written to SQLite/disk or logged.
    forwarded_dynamic_vars: Arc<RwLock<BTreeMap<String, String>>>,
    /// Last synced remote env generation per online peer `server_id` (cleared when offline).
    peer_env_sync_gen: Arc<Mutex<std::collections::HashMap<String, u64>>>,
    /// Monotonic generation bumped on `.env` save or forwarded dynamic credential change.
    remote_env_generation: AtomicU64,
    pub started_at: DateTime<Utc>,
    /// Ephemeral random ID generated per `tmated` process start for L1 Subscribe restart detection.
    pub instance_id: String,
    events_tx: broadcast::Sender<DaemonEvent>,
    event_history: Arc<Mutex<Vec<DaemonEvent>>>,
    event_history_capacity: std::sync::atomic::AtomicUsize,
    event_seq: AtomicU64,
    /// Shared PTY output fanout for active L1 subscribers (visible panes get bytes, hidden get dirty flags).
    pane_output_tx: broadcast::Sender<TerminalChunk>,
    active_l1_subscribers: Arc<std::sync::atomic::AtomicUsize>,
    next_l1_subscriber_id: AtomicU64,
    l1_subscriber_visible:
        Arc<Mutex<std::collections::HashMap<u64, std::collections::HashSet<String>>>>,
    pane_output_pumps: Arc<Mutex<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>>,
    /// Active interactive approval waiters.
    pending_approval_waiters: Arc<Mutex<BTreeMap<String, tokio::sync::oneshot::Sender<bool>>>>,
    /// Per-pane FIFO Team Chat dispatch runtime.
    pub(crate) team_dispatch_runtime: Arc<Mutex<team::TeamDispatchRuntime>>,
    /// Layer 1/2 Agent Control runtime (pending `additionalContext` queue & turn completion bus).
    pub(crate) agent_control: agent_control::AgentControlRuntime,
    /// Active L2 Agent Bridge tasks keyed by `runner_id` (MCP HTTP forwarding + hook queue drain).
    runner_agent_bridges:
        Arc<Mutex<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>>,
    /// Locally detected incompatible `tmate-runner` processes isolated from normal views.
    incompatible_runners: Arc<Mutex<Vec<IncompatibleRunnerInfo>>>,
    /// Whether the user chose "Ignore Incompatible & Continue" for this daemon lifetime.
    ignore_incompatible_policy: Arc<std::sync::atomic::AtomicBool>,
    /// Per-peer cooldown timestamps for rolling auto-upgrade attempts (prevents upgrade loops).
    auto_upgrade_last_attempt: Arc<Mutex<std::collections::HashMap<String, std::time::Instant>>>,
    /// Per-session auto-restore timestamps (60s sliding window) to prevent crash-loops.
    session_restore_history: Arc<Mutex<std::collections::HashMap<String, Vec<std::time::Instant>>>>,
    /// Sessions currently being restored so concurrent probes never spawn duplicate runners.
    restoring_sessions: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Cached GitHub Releases latest version check (10-minute TTL, includes 403/429 backoff).
    cached_release_check: Arc<Mutex<ReleaseCheckCache>>,
    self_weak: std::sync::OnceLock<std::sync::Weak<Self>>,
    shutdown_tx: watch::Sender<bool>,
}

struct SpawnedRunner {
    runner_id: String,
    runner_endpoint: String,
    agent_label: String,
}

impl TmatedEngine {
    pub async fn initialize(config: DaemonConfig) -> Result<Arc<Self>, ServerError> {
        std::fs::create_dir_all(&config.data_dir)?;
        std::fs::create_dir_all(&config.config_dir)?;
        std::fs::create_dir_all(config.data_dir.join("runners"))?;

        let identity = NodeIdentity::load_or_generate(&config.data_dir.join("identity"))?;
        let store = Store::open(config.data_dir.join("tmated.db"))?;
        let memory = LocalMemoryStore::open(config.data_dir.join("memory.db"))?;
        store.set_meta("node_id", &identity.node_id)?;

        let caps = quick_local_capabilities();
        let persisted_local = store.get_server("local").ok().flatten();
        let (initial_slug, initial_claimed) = if let Some(ref loc) = persisted_local
            && loc.server_slug_claimed
            && let Some(ref slug) = loc.server_slug
            && !slug.trim().is_empty()
        {
            (slug.clone(), true)
        } else if let Some(ref node_name) = config.node_name
            && !node_name.trim().is_empty()
        {
            (tmate_domain::default_local_server_slug(node_name), true)
        } else {
            (
                tmate_domain::default_local_server_slug(&caps.hostname),
                false,
            )
        };
        let mesh = MeshSyncEngine::new(
            identity.clone(),
            initial_slug.clone(),
            DAEMON_VERSION.to_string(),
            store.clone(),
        )?;
        if initial_claimed {
            mesh.set_local_server_slug(initial_slug, true);
        }

        // Loopback HTTP server for live Login Shell `.env` hook refresh (`GET /_tmate/env.sh`).
        let initial_dotenv: tmate_domain::DotenvConfig = store
            .get_meta("dotenv_config")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let mut initial_proxy_store = CredentialProxyStore {
            dotenv_enabled: initial_dotenv.is_enabled_for_server("local"),
            ..CredentialProxyStore::default()
        };
        if initial_proxy_store.dotenv_enabled {
            initial_proxy_store.set_dotenv_vars(
                initial_dotenv.effective_vars_for("local"),
                initial_dotenv.generation,
            );
        }
        let _ = write_dotenv_gen_file(&config.data_dir, initial_dotenv.generation);
        let _ = ensure_shell_env_hooks(&config.data_dir);
        let cred_proxy_state = Arc::new(RwLock::new(initial_proxy_store));
        let cred_proxy = match CredentialForwardingProxy::start(Arc::clone(&cred_proxy_state)).await
        {
            Ok(proxy) => {
                tracing::info!("dotenv hook server listening at {}", proxy.proxy_url());
                Some(proxy)
            }
            Err(e) => {
                tracing::warn!("dotenv hook server unavailable: {e}");
                None
            }
        };

        let (events_tx, _) = broadcast::channel(512);
        let (pane_output_tx, _) = broadcast::channel(512);
        let (shutdown_tx, _) = watch::channel(false);
        // Eagerly capture the original executable path before any in-place upgrade renames it.
        let _ = initial_current_exe();

        let engine = Arc::new(Self {
            config,
            node_id: identity.node_id.clone(),
            store,
            memory,
            mesh,
            cred_proxy_state,
            cred_proxy,
            forwarded_dynamic_vars: Arc::new(RwLock::new(BTreeMap::new())),
            peer_env_sync_gen: Arc::new(Mutex::new(std::collections::HashMap::new())),
            remote_env_generation: AtomicU64::new(initial_dotenv.generation.max(1)),
            started_at: Utc::now(),
            instance_id: new_id("inst"),
            events_tx,
            event_history: Arc::new(Mutex::new(Vec::new())),
            event_history_capacity: std::sync::atomic::AtomicUsize::new(1000),
            event_seq: AtomicU64::new(0),
            pane_output_tx,
            active_l1_subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            next_l1_subscriber_id: AtomicU64::new(1),
            l1_subscriber_visible: Arc::new(Mutex::new(std::collections::HashMap::new())),
            pane_output_pumps: Arc::new(Mutex::new(std::collections::HashMap::new())),
            pending_approval_waiters: Arc::new(Mutex::new(BTreeMap::new())),
            team_dispatch_runtime: Arc::new(Mutex::new(team::TeamDispatchRuntime::default())),
            agent_control: agent_control::AgentControlRuntime::default(),
            runner_agent_bridges: Arc::new(Mutex::new(std::collections::HashMap::new())),
            incompatible_runners: Arc::new(Mutex::new(Vec::new())),
            ignore_incompatible_policy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            auto_upgrade_last_attempt: Arc::new(Mutex::new(std::collections::HashMap::new())),
            session_restore_history: Arc::new(Mutex::new(std::collections::HashMap::new())),
            restoring_sessions: Arc::new(Mutex::new(std::collections::HashSet::new())),
            cached_release_check: Arc::new(Mutex::new(ReleaseCheckCache::default())),
            self_weak: std::sync::OnceLock::new(),
            shutdown_tx,
        });
        let _ = engine.self_weak.set(Arc::downgrade(&engine));

        engine.seed_local_and_discovered_servers(caps)?;
        engine.seed_dynamic_credentials()?;
        engine.reattach_existing_runners().await;
        engine.ensure_pane_output_pumps();

        Ok(engine)
    }

    /// Attach a long-lived L2 Agent Bridge task to a live `tmate-runner` so its loopback
    /// `/hook` queue drains into `tmated` and `/mcp` HTTP requests forward transparently.
    pub fn attach_runner_agent_bridge(&self, runner_id: String, pane_id: String, endpoint: String) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let bridges = Arc::clone(&self.runner_agent_bridges);
        let rid_for_task = runner_id.clone();
        let handle = tokio::spawn(async move {
            agent_control::run_runner_agent_bridge(engine, rid_for_task.clone(), pane_id, endpoint)
                .await;
            if let Ok(mut map) = bridges.lock() {
                map.remove(&rid_for_task);
            }
        });
        let mut map = self
            .runner_agent_bridges
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = map.insert(runner_id, handle) {
            prev.abort();
        }
    }

    /// Abort all active L2 runner agent bridge tasks (e.g. during daemon shutdown/restart).
    pub fn shutdown_runner_bridges(&self) {
        let mut map = self
            .runner_agent_bridges
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, handle) in map.drain() {
            handle.abort();
        }
        self.shutdown_subscription_pumps();
    }

    /// Abort all active L1 subscription PTY output pumps.
    pub fn shutdown_subscription_pumps(&self) {
        let mut pumps = self
            .pane_output_pumps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, handle) in pumps.drain() {
            handle.abort();
        }
    }

    pub fn current_revision(&self) -> u64 {
        self.event_seq.load(Ordering::SeqCst)
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    #[cfg(test)]
    pub fn set_event_history_capacity_for_test(&self, capacity: usize) {
        self.event_history_capacity
            .store(capacity.max(1), Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn broadcast_pane_output_for_test(&self, chunk: TerminalChunk) {
        let _ = self.pane_output_tx.send(chunk);
    }

    fn is_pane_viewed_by_any_subscriber(&self, pane_id: &str) -> bool {
        let map = self
            .l1_subscriber_visible
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.values().any(|set| set.contains(pane_id))
    }

    /// Ensure event-driven L2 PTY/metadata pumps are running for every live local pane
    /// (always, regardless of `active_l1_subscribers`) and for visible remote panes while
    /// at least one L1 subscriber is connected.
    pub fn ensure_pane_output_pumps(&self) {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let Ok(panes) = self.store.list_panes() else {
            return;
        };
        let has_subscribers = self.active_l1_subscribers.load(Ordering::SeqCst) > 0;
        for pane in panes {
            if !matches!(pane.status, PaneStatus::Running | PaneStatus::Starting) {
                continue;
            }
            let is_local =
                pane.runner_socket.is_some() && self.peer_mesh_addr(&pane.server_id).is_none();
            let is_visible_remote = !is_local
                && has_subscribers
                && self.peer_mesh_addr(&pane.server_id).is_some()
                && self.is_pane_viewed_by_any_subscriber(&pane.id);
            if is_local || is_visible_remote {
                engine.spawn_pane_output_pump(pane.id);
            }
        }
    }

    fn spawn_pane_output_pump(self: &Arc<Self>, pane_id: String) {
        let mut pumps = self
            .pane_output_pumps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = pumps.get(&pane_id) {
            if !existing.is_finished() {
                return;
            }
            pumps.remove(&pane_id);
        }
        let engine = Arc::clone(self);
        let pid_key = pane_id.clone();
        let handle = tokio::spawn(async move {
            let mut shutdown_rx = engine.subscribe_shutdown();
            let mut cursor: u64 = 0;
            // Seed initial cursor to the runner's current ring end so attaching a pump
            // does not flood subscribers with historical scrollback (initial viewport replay
            // is handled by Desktop's one-shot ReadTerminal once viewport dimensions are known).
            if let Ok(Some(sess)) = engine.store.get_pane(&pane_id) {
                let is_remote = engine.peer_mesh_addr(&sess.server_id).is_some();
                if !is_remote
                    && let Some(endpoint) = sess.runner_socket.as_deref()
                    && let Ok(RunnerResponse::Info(info)) =
                        send_runner_request(endpoint, &RunnerRequest::GetInfo).await
                {
                    cursor = info.total_bytes_written;
                    if !info.running {
                        engine.apply_runner_output_metadata(
                            &pane_id,
                            (!info.working_dir.is_empty()).then_some(info.working_dir),
                            info.detected_agent,
                            true,
                            true,
                            info.exit_code,
                        );
                        let mut map = engine
                            .pane_output_pumps
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        map.remove(&pane_id);
                        return;
                    }
                } else if is_remote
                    && let ClientResponse::Terminal(chunk) = engine
                        .handle_read_terminal(pane_id.clone(), 0, Some(0), false)
                        .await
                {
                    cursor = chunk.next_offset;
                }
            }

            let mut backoff_ms: u64 = 100;
            let mut consecutive_unreachable: u32 = 0;
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                let Ok(Some(sess)) = engine.store.get_pane(&pane_id) else {
                    break;
                };
                if !matches!(sess.status, PaneStatus::Running | PaneStatus::Starting) {
                    break;
                }
                let is_remote = engine.peer_mesh_addr(&sess.server_id).is_some();
                let has_subscribers = engine.active_l1_subscribers.load(Ordering::SeqCst) > 0;
                // Stop remote Mesh pumps immediately once no subscriber is viewing the pane.
                if is_remote
                    && (!has_subscribers || !engine.is_pane_viewed_by_any_subscriber(&pane_id))
                {
                    break;
                }
                // Local panes without any L1 subscriber use a 30s idle long-poll so there is
                // no 1Hz wake loop while still receiving instant exit / CWD / agent updates.
                let wait_ms = if is_remote || has_subscribers {
                    1000
                } else {
                    30_000
                };
                let observed_socket = sess.runner_socket.clone();

                let read_fut =
                    engine.handle_read_terminal(pane_id.clone(), cursor, Some(wait_ms), false);
                let resp = tokio::select! {
                    r = read_fut => r,
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                };

                match resp {
                    ClientResponse::Terminal(chunk) => {
                        backoff_ms = 100;
                        consecutive_unreachable = 0;
                        let progressed =
                            !chunk.data.is_empty() || chunk.next_offset != cursor || chunk.exited;
                        cursor = chunk.next_offset;
                        let exited = chunk.exited;
                        // Only broadcast raw terminal chunks when at least one L1 subscriber is
                        // connected; otherwise drop the bytes after metadata has been applied.
                        if progressed && engine.active_l1_subscribers.load(Ordering::SeqCst) > 0 {
                            let _ = engine.pane_output_tx.send(chunk);
                        }
                        if exited {
                            break;
                        }
                    }
                    ClientResponse::Error { code, .. }
                        if code == "not_found" || code == "pane_inactive" =>
                    {
                        break;
                    }
                    ClientResponse::Error { code, .. }
                        if !is_remote && code == "runner_unreachable" =>
                    {
                        // Do not mark the pane failed while `restore_orphaned_pane` is
                        // concurrently spawning a replacement runner for it.
                        let restoring = engine
                            .restoring_sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .contains(&pane_id);
                        if restoring {
                            consecutive_unreachable = 0;
                            backoff_ms = 100;
                            tokio::select! {
                                _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
                                _ = shutdown_rx.changed() => {
                                    if *shutdown_rx.borrow() {
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                        consecutive_unreachable += 1;
                        if consecutive_unreachable >= 3 {
                            if let Ok(Some(cur)) = engine.store.get_pane(&pane_id)
                                && matches!(cur.status, PaneStatus::Running | PaneStatus::Starting)
                            {
                                if cur.runner_socket != observed_socket
                                    && let Some(new_ep) = cur.runner_socket.as_deref()
                                {
                                    // A replacement runner was concurrently bound while we were
                                    // failing on the old socket; seamlessly take over watching it
                                    // instead of exiting and leaving the pane unwatched.
                                    consecutive_unreachable = 0;
                                    backoff_ms = 100;
                                    cursor =
                                        match send_runner_request(new_ep, &RunnerRequest::GetInfo)
                                            .await
                                        {
                                            Ok(RunnerResponse::Info(info)) => {
                                                info.total_bytes_written
                                            }
                                            _ => 0,
                                        };
                                    continue;
                                }
                                let still_restoring = engine
                                    .restoring_sessions
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .contains(&pane_id);
                                if still_restoring {
                                    consecutive_unreachable = 0;
                                    continue;
                                }
                                if cur.runner_socket == observed_socket {
                                    if *shutdown_rx.borrow() {
                                        break;
                                    }
                                    if engine.config.runner_binary.is_some()
                                        && !engine.is_pane_isolated(&cur)
                                    {
                                        // Unexpected runner crash (OOM/SIGKILL/vanished socket) is
                                        // distinct from normal shell exit (which reports
                                        // exited=true on ReadOutput). Auto-restore with built-in
                                        // rate limiting; only transition to Failed + pane.exited
                                        // when restore fails or hits the crash-loop cap.
                                        let restored =
                                            engine.restore_orphaned_pane(cur, "runner_crash").await;
                                        if restored {
                                            consecutive_unreachable = 0;
                                            backoff_ms = 100;
                                            cursor = match engine
                                                .store
                                                .get_pane(&pane_id)
                                                .ok()
                                                .flatten()
                                                .and_then(|p| p.runner_socket)
                                            {
                                                Some(new_ep) => match send_runner_request(
                                                    &new_ep,
                                                    &RunnerRequest::GetInfo,
                                                )
                                                .await
                                                {
                                                    Ok(RunnerResponse::Info(info)) => {
                                                        info.total_bytes_written
                                                    }
                                                    _ => 0,
                                                },
                                                None => 0,
                                            };
                                            continue;
                                        }
                                        // `restore_orphaned_pane` returns false either because a
                                        // concurrent caller already holds the restore lock (keep
                                        // watching) or because restore gave up and already marked
                                        // the pane Failed/Completed + emitted `pane.exited`.
                                        let in_flight = engine
                                            .restoring_sessions
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .contains(&pane_id);
                                        if in_flight {
                                            consecutive_unreachable = 0;
                                            backoff_ms = 100;
                                            continue;
                                        }
                                        if let Ok(Some(after)) = engine.store.get_pane(&pane_id)
                                            && matches!(
                                                after.status,
                                                PaneStatus::Running | PaneStatus::Starting
                                            )
                                            && after.runner_socket != observed_socket
                                            && let Some(new_ep) = after.runner_socket.as_deref()
                                        {
                                            consecutive_unreachable = 0;
                                            backoff_ms = 100;
                                            cursor = match send_runner_request(
                                                new_ep,
                                                &RunnerRequest::GetInfo,
                                            )
                                            .await
                                            {
                                                Ok(RunnerResponse::Info(info)) => {
                                                    info.total_bytes_written
                                                }
                                                _ => 0,
                                            };
                                            continue;
                                        }
                                    } else {
                                        engine.apply_runner_output_metadata(
                                            &pane_id, None, None, false, true, None,
                                        );
                                    }
                                }
                            }
                            break;
                        }
                        let sleep_ms = backoff_ms;
                        backoff_ms = (backoff_ms * 2).min(500);
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)) => {}
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                    _ => {
                        // Keep retrying transient runner/Mesh errors with capped exponential
                        // backoff while the pane remains live and (for remote panes) viewed.
                        let sleep_ms = backoff_ms;
                        backoff_ms = (backoff_ms * 2).min(2000);
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)) => {}
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let mut map = engine
                .pane_output_pumps
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&pane_id);
        });
        pumps.insert(pid_key, handle);
    }

    /// Apply live metadata piggybacked on an L2 `RunnerResponse::Output` frame (CWD, child
    /// agent, exit status) and emit `pane.updated` / `pane.exited` directly without polling.
    fn apply_runner_output_metadata(
        &self,
        pane_id: &str,
        working_dir: Option<String>,
        detected_agent: Option<String>,
        detected_agent_checked: bool,
        exited: bool,
        exit_code: Option<i32>,
    ) {
        let Ok(Some(mut sess)) = self.store.get_pane(pane_id) else {
            return;
        };
        let mut dirty = false;
        let mut exited_now = false;
        if let Some(dir) = working_dir
            && !dir.is_empty()
            && dir != sess.working_dir
        {
            sess.working_dir = dir;
            dirty = true;
        }
        if detected_agent_checked && detected_agent != sess.detected_agent {
            sess.detected_agent = detected_agent;
            dirty = true;
        }
        if exited && matches!(sess.status, PaneStatus::Running | PaneStatus::Starting) {
            sess.status = if exit_code == Some(0) {
                PaneStatus::Completed
            } else {
                PaneStatus::Failed
            };
            sess.active_tool = None;
            sess.detected_agent = None;
            sess.updated_at = Utc::now();
            dirty = true;
            exited_now = true;
            self.prune_closed_pane_from_teams(&sess.id);
        }
        if dirty {
            sess.updated_at = Utc::now();
            sess.version = sess.version.saturating_add(1);
            let _ = self.store.upsert_pane(&sess);
            let _ = self.store.append_local_causal_event(
                &self.node_id,
                "pane",
                &sess.id,
                &serde_json::to_string(&sess).unwrap_or_default(),
            );
            self.emit_event(
                if exited_now {
                    "pane.exited"
                } else {
                    "pane.updated"
                },
                &sess.id,
                format!("Pane {} updated", sess.title),
                serde_json::json!({
                    "working_dir": sess.working_dir,
                    "detected_agent": sess.detected_agent,
                    "status": sess.status,
                    "exit_code": exit_code,
                }),
            );
        }
    }

    pub fn has_active_runner_bridge(&self) -> bool {
        !self
            .runner_agent_bridges
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub fn mark_hook_seen(&self, runner_id: &str, seq: u64) -> bool {
        self.agent_control.mark_hook_seen(runner_id, seq)
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn subscribe_internal_events(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }
}

impl Drop for TmatedEngine {
    fn drop(&mut self) {
        self.shutdown_runner_bridges();
    }
}

impl TmatedEngine {
    fn emit_event(
        &self,
        event_type: &str,
        entity_id: &str,
        summary: impl Into<String>,
        payload: serde_json::Value,
    ) {
        // Hold `event_history` across seq allocation, history append, and non-blocking broadcast
        // so concurrent callers never observe or deliver out-of-order revisions.
        let cap = self.event_history_capacity.load(Ordering::SeqCst).max(1);
        let mut hist = self.event_history.lock().expect("event_history lock");
        let seq = self.event_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ev = DaemonEvent {
            seq,
            timestamp: Utc::now(),
            event_type: event_type.to_string(),
            entity_id: entity_id.to_string(),
            summary: summary.into(),
            payload,
        };
        hist.push(ev.clone());
        if hist.len() > cap {
            let overflow = hist.len() - cap;
            hist.drain(0..overflow);
        }
        let _ = self.events_tx.send(ev);
    }

    fn record_audit(&self, actor: &str, action: &str, target: &str, detail: &str) {
        let entry = AuditEntry {
            id: new_id("aud"),
            timestamp: Utc::now(),
            actor: actor.to_string(),
            action: action.to_string(),
            target: target.to_string(),
            detail: detail.to_string(),
        };
        let _ = self.store.append_audit(&entry);
    }

    fn seed_local_and_discovered_servers(
        &self,
        caps: tmate_domain::ServerCapabilities,
    ) -> Result<(), ServerError> {
        let existing_local = self.store.get_server("local")?;
        let effective_caps = match existing_local.as_ref() {
            Some(prev) if prev.capabilities.probed_at.is_some() && caps.probed_at.is_none() => {
                let mut merged = prev.capabilities.clone();
                if !caps.hostname.is_empty() {
                    merged.hostname = caps.hostname.clone();
                }
                merged
            }
            _ => caps,
        };
        let (local_slug, local_claimed, name_updated_at_ms) = if let Some(ref loc) = existing_local
            && loc.server_slug_claimed
            && let Some(ref slug) = loc.server_slug
            && !slug.trim().is_empty()
        {
            (slug.clone(), true, loc.name_updated_at_ms)
        } else if let Some(ref node_name) = self.config.node_name
            && !node_name.trim().is_empty()
        {
            (
                tmate_domain::default_local_server_slug(node_name),
                true,
                existing_local
                    .as_ref()
                    .map(|s| s.name_updated_at_ms)
                    .unwrap_or(0),
            )
        } else {
            (
                tmate_domain::default_local_server_slug(&effective_caps.hostname),
                false,
                existing_local
                    .as_ref()
                    .map(|s| s.name_updated_at_ms)
                    .unwrap_or(0),
            )
        };
        self.mesh
            .set_local_server_slug(local_slug.clone(), local_claimed);
        let local_server = ServerRecord {
            id: "local".to_string(),
            node_id: Some(self.node_id.clone()),
            server_slug: Some(local_slug.clone()),
            server_slug_claimed: local_claimed,
            name_updated_at_ms,
            display_name: local_slug,
            source: ServerSource::Local,
            status: ServerStatus::Online,
            ssh: None,
            mesh_addr: self.mesh.advertised_mesh_addr(),
            daemon_version: Some(DAEMON_VERSION.to_string()),
            default_workspace_root: existing_local
                .as_ref()
                .and_then(|s| s.default_workspace_root.clone())
                .or_else(|| {
                    dirs::home_dir().map(|h| h.join("workspaces").to_string_lossy().to_string())
                }),
            capabilities: effective_caps,
            path_aliases: existing_local
                .as_ref()
                .map(|s| s.path_aliases.clone())
                .unwrap_or_default(),
            local_venvs: existing_local
                .as_ref()
                .map(|s| s.local_venvs.clone())
                .unwrap_or_default(),
            last_seen_at: Some(Utc::now()),
            is_local_alias: false,
        };
        self.store.upsert_server(&local_server)?;
        if let Ok((ws_migrated, sess_migrated)) = self.store.migrate_local_server_id(&self.node_id)
            && (ws_migrated > 0 || sess_migrated > 0)
        {
            tracing::info!(
                node_id = %self.node_id,
                ws_migrated,
                sess_migrated,
                "migrated legacy 'local' server_id records to canonical node_id"
            );
        }

        // Read-only discovery from ~/.ssh/config (never overwrites online Mesh peers).
        self.sync_ssh_config_servers()?;

        // Load Teammate-owned custom servers.toml
        let servers_toml = self.config.config_dir.join("servers.toml");
        if let Ok(custom) = load_custom_servers(&servers_toml) {
            for entry in custom.servers {
                let mut rec = entry.into_server_record();
                if let Some(prev) = self.store.get_server(&rec.id)? {
                    rec.status = prev.status;
                    rec.node_id = prev.node_id;
                    rec.capabilities = prev.capabilities;
                    rec.mesh_addr = prev.mesh_addr;
                    rec.daemon_version = prev.daemon_version;
                    rec.last_seen_at = prev.last_seen_at;
                }
                self.store.upsert_server(&rec)?;
            }
        }
        Ok(())
    }

    /// Re-sync read-only `~/.ssh/config` hosts into SQLite without touching Online, Local,
    /// MeshPeer, or Custom server records. Newly added hosts are inserted, modified SSH
    /// endpoints are refreshed, and removed non-online `SshConfig` entries are pruned.
    fn sync_ssh_config_servers(&self) -> Result<(), ServerError> {
        let discovered = discover_ssh_config_hosts();
        self.reconcile_ssh_config_servers(discovered)?;
        self.reconcile_server_ids_and_mesh_aliases()?;
        Ok(())
    }

    /// Persist canonical lowercase `server_id`s and merge any `MeshPeer` (e.g. `jf-aifw2`)
    /// that matches an `~/.ssh/config` or Custom SSH alias (e.g. `dvt02`) into that canonical
    /// alias `server_id` in SQLite (migrating workspaces, sessions, and `wX` counters).
    fn reconcile_server_ids_and_mesh_aliases(&self) -> Result<(), ServerError> {
        let servers = self.store.list_servers()?;

        // 1. Ensure every existing server_id is canonical lowercase.
        for mut srv in servers {
            let canonical = tmate_domain::normalize_server_id(&srv.id);
            if !canonical.is_empty() && canonical != srv.id {
                let old_id = srv.id.clone();
                srv.id = canonical.clone();
                self.store.rename_server_id(&old_id, &canonical, &srv)?;
            }
        }

        // 2. Merge MeshPeer entries into matching SshConfig/Custom aliases so their canonical
        //    `server_id` is the SSH alias (lowercase) and `display_name` preserves original case.
        let servers = self.store.list_servers()?;
        let candidates: Vec<(String, ServerSource, tmate_domain::SshEndpoint)> = servers
            .iter()
            .filter(|s| {
                matches!(s.source, ServerSource::SshConfig | ServerSource::Custom)
                    && s.status != ServerStatus::Online
            })
            .filter_map(|s| s.ssh.clone().map(|ep| (s.id.clone(), s.source, ep)))
            .collect();

        if candidates.is_empty() {
            return Ok(());
        }

        for mut srv in servers {
            if srv.source != ServerSource::MeshPeer || srv.mesh_addr.is_none() {
                continue;
            }
            let peer_host = srv
                .mesh_addr
                .as_deref()
                .and_then(extract_mesh_host)
                .filter(|h| {
                    !matches!(
                        h.trim().to_ascii_lowercase().as_str(),
                        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
                    )
                });
            if peer_host.is_none() {
                continue;
            }
            let peer_hostname = if !srv.capabilities.hostname.trim().is_empty() {
                srv.capabilities.hostname.trim().to_string()
            } else {
                srv.id.clone()
            };

            let mut matched: Vec<&(String, ServerSource, tmate_domain::SshEndpoint)> = candidates
                .iter()
                .filter(|(_, _, ep)| ssh_matches_peer(ep, peer_host.as_deref(), &peer_hostname))
                .collect();
            if matched.is_empty() {
                continue;
            }

            matched.sort_by(|a, b| {
                let rank = |src: ServerSource| match src {
                    ServerSource::SshConfig => 0u8,
                    _ => 1u8,
                };
                rank(a.1).cmp(&rank(b.1)).then_with(|| a.0.cmp(&b.0))
            });

            let (_, best_src, best_ep) = matched[0];
            let has_explicit_alias = !best_ep.host_alias.trim().is_empty()
                && (*best_src == ServerSource::SshConfig
                    || !best_ep.host_alias.eq_ignore_ascii_case(&best_ep.hostname));
            if !has_explicit_alias {
                continue;
            }

            let canonical_id = tmate_domain::normalize_server_id(&best_ep.host_alias);
            if canonical_id.is_empty() || canonical_id == "local" {
                continue;
            }

            let old_id = srv.id.clone();
            srv.id = canonical_id.clone();
            srv.display_name = best_ep.host_alias.clone();
            if srv.ssh.is_none() {
                srv.ssh = Some(best_ep.clone());
            }
            if old_id != canonical_id {
                self.store.rename_server_id(&old_id, &canonical_id, &srv)?;
            } else {
                self.store.upsert_server(&srv)?;
            }
        }
        Ok(())
    }

    fn reconcile_ssh_config_servers(
        &self,
        discovered: Vec<ServerRecord>,
    ) -> Result<(), ServerError> {
        let mut live_ids = std::collections::HashSet::with_capacity(discovered.len());
        for mut ssh_srv in discovered {
            live_ids.insert(ssh_srv.id.clone());
            match self.store.get_server(&ssh_srv.id)? {
                None => {
                    self.store.upsert_server(&ssh_srv)?;
                }
                Some(prev)
                    if prev.source == ServerSource::SshConfig
                        && prev.status != ServerStatus::Online =>
                {
                    ssh_srv.node_id = prev.node_id;
                    ssh_srv.mesh_addr = prev.mesh_addr;
                    ssh_srv.daemon_version = prev.daemon_version;
                    ssh_srv.server_slug = prev.server_slug;
                    ssh_srv.server_slug_claimed = prev.server_slug_claimed;
                    ssh_srv.name_updated_at_ms = prev.name_updated_at_ms;
                    ssh_srv.default_workspace_root = prev.default_workspace_root;
                    ssh_srv.path_aliases = prev.path_aliases;
                    ssh_srv.local_venvs = prev.local_venvs;
                    ssh_srv.capabilities = prev.capabilities;
                    ssh_srv.last_seen_at = prev.last_seen_at;
                    ssh_srv.status = prev.status;
                    self.store.upsert_server(&ssh_srv)?;
                }
                Some(_) => {}
            }
        }

        for existing in self.store.list_servers()? {
            if existing.source == ServerSource::SshConfig
                && existing.status != ServerStatus::Online
                && !live_ids.contains(&existing.id)
            {
                let _ = self.store.remove_server(&existing.id);
            }
        }
        Ok(())
    }

    fn seed_dynamic_credentials(&self) -> Result<(), ServerError> {
        let existing_list = self.store.list_dynamic_credentials().unwrap_or_default();
        let detected = detect_default_dynamic_credentials(&self.node_id);
        for mut dyn_cred in detected {
            if let Some(prev) = existing_list.iter().find(|c| c.id == dyn_cred.id) {
                // Preserve an explicit user toggle; only auto-enable when transitioning from
                // not-detected -> detected (e.g. user just ran `gh auth login`).
                if prev.detected_locally || !dyn_cred.detected_locally {
                    dyn_cred.enabled = prev.enabled;
                }
            }
            self.store.upsert_dynamic_credential(&dyn_cred)?;
        }
        Ok(())
    }

    /// Re-attach every live detached `tmate-runner` discovered under `<data_dir>/runners/*.json`
    /// and reconcile any orphaned local `Running` sessions that no longer have a live runner.
    /// This guarantees zero-loss online `tmated` restarts & upgrades without leaving blank
    /// zombie tabs behind!
    pub async fn reattach_existing_runners(&self) {
        let mut live_pane_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let runners_dir = self.config.data_dir.join("runners");
        if let Ok(entries) = std::fs::read_dir(&runners_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Ok(raw) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(desc) = serde_json::from_str::<RunnerDescriptor>(&raw) else {
                    continue;
                };

                // L0 long-compat gate before re-attaching a live runner.
                match send_runner_request(
                    &desc.endpoint,
                    &RunnerRequest::Hello {
                        epoch: EPOCH,
                        l0_supported: L0_SUPPORTED,
                        protocol_version: PROTOCOL_VERSION,
                        min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                        app_version: DAEMON_VERSION.to_string(),
                        control_capabilities: default_control_capabilities(),
                    },
                )
                .await
                {
                    Ok(RunnerResponse::HelloAck {
                        epoch,
                        l0_supported,
                        protocol_version,
                        app_version,
                        ..
                    }) => {
                        if epoch != EPOCH
                            || negotiate_l0_version(L0_SUPPORTED, l0_supported).is_none()
                        {
                            let reason = if epoch != EPOCH {
                                format!(
                                    "foreign runner epoch (runner={epoch}, daemon={EPOCH}; reinstall required)"
                                )
                            } else {
                                format!(
                                    "incompatible runner L0 version (runner={l0_supported:?}, daemon={L0_SUPPORTED:?}; upgrade to {MIN_COMPAT_VERSION} required)"
                                )
                            };
                            tracing::warn!(
                                runner_id = %desc.runner_id,
                                pane_id = %desc.pane_id,
                                %reason,
                                "isolating incompatible tmate-runner instead of re-attaching"
                            );
                            self.record_incompatible_runner(IncompatibleRunnerInfo {
                                runner_id: desc.runner_id.clone(),
                                pane_id: desc.pane_id.clone(),
                                pid: desc.pid,
                                endpoint: desc.endpoint.clone(),
                                protocol_version,
                                app_version,
                                reason,
                                detected_at_ms: Utc::now().timestamp_millis(),
                            });
                            continue;
                        }
                    }
                    Ok(RunnerResponse::Error { message }) => {
                        tracing::warn!(
                            runner_id = %desc.runner_id,
                            pane_id = %desc.pane_id,
                            reason = %message,
                            "isolating incompatible/foreign tmate-runner rejected during Hello"
                        );
                        self.record_incompatible_runner(IncompatibleRunnerInfo {
                            runner_id: desc.runner_id.clone(),
                            pane_id: desc.pane_id.clone(),
                            pid: desc.pid,
                            endpoint: desc.endpoint.clone(),
                            protocol_version: 0,
                            app_version: String::new(),
                            reason: message,
                            detected_at_ms: Utc::now().timestamp_millis(),
                        });
                        continue;
                    }
                    Err(_) => {
                        // Stale descriptor from a dead process (e.g. OS reboot or runner crash):
                        // remove the stale file and let the orphan-restore pass below respawn the
                        // session in place so non-user-closed Workspaces/Tabs/Panes auto-recover.
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    Ok(other) => {
                        let reason = format!("unexpected runner Hello response: {other:?}");
                        tracing::warn!(
                            runner_id = %desc.runner_id,
                            pane_id = %desc.pane_id,
                            %reason,
                            "isolating tmate-runner with unexpected Hello response"
                        );
                        self.record_incompatible_runner(IncompatibleRunnerInfo {
                            runner_id: desc.runner_id.clone(),
                            pane_id: desc.pane_id.clone(),
                            pid: desc.pid,
                            endpoint: desc.endpoint.clone(),
                            protocol_version: 0,
                            app_version: String::new(),
                            reason,
                            detected_at_ms: Utc::now().timestamp_millis(),
                        });
                        continue;
                    }
                }

                match send_runner_request(&desc.endpoint, &RunnerRequest::GetInfo).await {
                    Ok(RunnerResponse::Info(info)) => {
                        tracing::info!(
                            runner_id = %desc.runner_id,
                            pane_id = %desc.pane_id,
                            running = info.running,
                            bytes = info.total_bytes_written,
                            "re-attached live tmate-runner after daemon startup/upgrade"
                        );
                        if info.running {
                            live_pane_ids.insert(desc.pane_id.clone());
                            self.attach_runner_agent_bridge(
                                desc.runner_id.clone(),
                                desc.pane_id.clone(),
                                desc.endpoint.clone(),
                            );
                        }
                        if let Ok(Some(mut session)) = self.store.get_pane(&desc.pane_id) {
                            session.status = if info.running {
                                PaneStatus::Running
                            } else if info.exit_code == Some(0) {
                                PaneStatus::Completed
                            } else {
                                PaneStatus::Failed
                            };
                            session.runner_id = Some(desc.runner_id.clone());
                            session.runner_socket = Some(desc.endpoint.clone());
                            session.updated_at = Utc::now();
                            let _ = self.store.upsert_pane(&session);
                            if !info.running {
                                self.prune_closed_pane_from_teams(&session.id);
                            }
                        }
                        self.emit_event(
                            "runner.reattached",
                            &desc.pane_id,
                            format!(
                                "Re-attached live runner {} ({} bytes retained)",
                                desc.runner_id, info.total_bytes_written
                            ),
                            serde_json::json!({ "runner_id": desc.runner_id, "bytes": info.total_bytes_written }),
                        );
                    }
                    Err(_) => {
                        // Stale descriptor from a dead process: remove it so orphan-restore
                        // respawns the session below.
                        let _ = std::fs::remove_file(&path);
                    }
                    Ok(_) => {}
                }
            }
        }

        // Automatically restore all orphaned local panes that were still Running/Starting
        // (i.e. NOT explicitly closed by the user or exited normally with `exit`) after an OS
        // reboot, power loss, or runner crash. Restores run concurrently so startup stays fast.
        if let Ok(sessions) = self.store.list_panes() {
            let orphaned: Vec<PaneRecord> = sessions
                .into_iter()
                .filter(|sess| {
                    self.is_local_server_id(&sess.server_id)
                        && matches!(sess.status, PaneStatus::Running | PaneStatus::Starting)
                        && !live_pane_ids.contains(&sess.id)
                        && !self.is_pane_isolated(sess)
                })
                .collect();

            if !orphaned.is_empty() {
                if let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) {
                    let mut restore_set = tokio::task::JoinSet::new();
                    for sess in orphaned {
                        let eng = engine.clone();
                        restore_set.spawn(async move {
                            eng.restore_orphaned_pane(sess, "daemon_startup").await;
                        });
                    }
                    while restore_set.join_next().await.is_some() {}
                } else {
                    for sess in orphaned {
                        self.restore_orphaned_pane(sess, "daemon_startup").await;
                    }
                }
            }
        }
    }

    fn finalize_failed_restore(
        &self,
        sess: &mut PaneRecord,
        expected_socket: &Option<String>,
        status: PaneStatus,
        reason: &str,
        summary: String,
    ) {
        // Re-verify the pane wasn't already closed by the user or restored by another task.
        let Ok(Some(current)) = self.store.get_pane(&sess.id) else {
            return;
        };
        if !matches!(current.status, PaneStatus::Running | PaneStatus::Starting)
            || &current.runner_socket != expected_socket
        {
            return;
        }
        *sess = current;
        sess.status = status;
        sess.runner_socket = None;
        sess.updated_at = Utc::now();
        sess.version += 1;
        let _ = self.store.upsert_pane(sess);
        if let Ok(payload) = serde_json::to_string(&*sess) {
            let _ = self
                .store
                .append_local_causal_event(&self.node_id, "pane", &sess.id, &payload);
        }
        self.prune_closed_pane_from_teams(&sess.id);
        self.emit_event(
            "pane.exited",
            &sess.id,
            summary,
            serde_json::json!({
                "pane_id": sess.id,
                "status": status,
                "reason": reason,
            }),
        );
    }

    /// Automatically respawn a detached `tmate-runner` for an unexpectedly terminated local
    /// session (OS reboot, crash, OOM/SIGKILL) while preserving its exact `session.id`,
    /// `workspace_id`, `wX/tY/pZ` address, title, runtime, aliases, and venv.
    ///
    /// Sessions explicitly closed by the user (`StopSession`) or exited normally (`exit` /
    /// `Ctrl-D`) already have `status = Completed/Failed` and are never passed here.
    pub async fn restore_orphaned_pane(&self, mut sess: PaneRecord, reason: &str) -> bool {
        let expected_socket = sess.runner_socket.clone();
        // Deduplicate concurrent restore attempts for the same session.
        {
            let mut in_flight = self
                .restoring_sessions
                .lock()
                .expect("restoring_sessions lock");
            if !in_flight.insert(sess.id.clone()) {
                return false;
            }
        }
        struct RestoreGuard<'a> {
            set: &'a Mutex<std::collections::HashSet<String>>,
            id: String,
        }
        impl Drop for RestoreGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.set.lock() {
                    guard.remove(&self.id);
                }
            }
        }
        let _guard = RestoreGuard {
            set: &self.restoring_sessions,
            id: sess.id.clone(),
        };

        // Re-read the authoritative store record after acquiring the per-pane restore lock so a
        // stale caller snapshot (e.g. concurrent `ListPanes` + L2 pump, or concurrent `StopPane`)
        // cannot double-restore, leak a runner, or overwrite a user-closed pane.
        let Ok(Some(current)) = self.store.get_pane(&sess.id) else {
            return false;
        };
        if !matches!(current.status, PaneStatus::Running | PaneStatus::Starting)
            || current.runner_socket != expected_socket
        {
            return false;
        }
        sess = current;

        // Guard against infinite crash-loops (max 3 automatic respawns within 60 seconds).
        const MAX_RESTORES_PER_WINDOW: usize = 3;
        const RESTORE_WINDOW_SECS: u64 = 60;
        let now_instant = std::time::Instant::now();
        let rate_limited = {
            let mut hist = self
                .session_restore_history
                .lock()
                .expect("session_restore_history lock");
            let entry = hist.entry(sess.id.clone()).or_default();
            entry.retain(|t| now_instant.duration_since(*t).as_secs() < RESTORE_WINDOW_SECS);
            if entry.len() >= MAX_RESTORES_PER_WINDOW {
                true
            } else {
                entry.push(now_instant);
                false
            }
        };
        if rate_limited {
            tracing::warn!(
                pane_id = %sess.id,
                reason,
                "skipping auto-restore after repeated runner crashes within 60s"
            );
            let title = sess.title.clone();
            self.finalize_failed_restore(
                &mut sess,
                &expected_socket,
                PaneStatus::Failed,
                "restore_rate_limited",
                format!("Pane {title} failed after repeated runner crashes"),
            );
            return false;
        }

        // Headless unit tests without a built `tmate-runner` binary fall back cleanly to Completed.
        if self.config.runner_binary.is_none() {
            tracing::info!(
                pane_id = %sess.id,
                reason,
                "no runner binary configured; marking orphaned local pane completed"
            );
            let title = sess.title.clone();
            self.finalize_failed_restore(
                &mut sess,
                &expected_socket,
                PaneStatus::Completed,
                "no_runner_binary",
                format!("Pane {title} exited (no runner binary configured)"),
            );
            return false;
        }

        // Verify the working directory still exists (never resurrect deleted worktrees/folders);
        // if the tab's cwd vanished, fall back to its parent workspace root when still present.
        let mut work_path = PathBuf::from(&sess.working_dir);
        if !work_path.is_dir() {
            let fallback = self
                .store
                .get_workspace(&sess.workspace_id)
                .ok()
                .flatten()
                .map(|ws| PathBuf::from(ws.root_path))
                .filter(|p| p.is_dir());
            if let Some(ws_root) = fallback {
                sess.working_dir = ws_root.to_string_lossy().to_string();
                work_path = ws_root;
            } else {
                tracing::info!(
                    pane_id = %sess.id,
                    working_dir = %sess.working_dir,
                    "orphaned pane directory no longer exists; marking completed"
                );
                let title = sess.title.clone();
                self.finalize_failed_restore(
                    &mut sess,
                    &expected_socket,
                    PaneStatus::Completed,
                    "working_dir_missing",
                    format!("Pane {title} exited (working directory removed)"),
                );
                return false;
            }
        }

        let srv = self
            .store
            .get_server(&sess.server_id)
            .ok()
            .flatten()
            .or_else(|| self.store.get_server("local").ok().flatten());
        let Some(srv) = srv else {
            let title = sess.title.clone();
            self.finalize_failed_restore(
                &mut sess,
                &expected_socket,
                PaneStatus::Failed,
                "server_missing",
                format!("Pane {title} failed to restore (server record missing)"),
            );
            return false;
        };

        let selected_aliases: Vec<PathAlias> = srv
            .path_aliases
            .iter()
            .filter(|a| sess.attached_aliases.contains(&a.name))
            .cloned()
            .collect();
        let selected_venv: Option<LocalVenv> = sess
            .selected_venv
            .as_deref()
            .and_then(|vname| srv.local_venvs.iter().find(|v| v.name == vname).cloned());

        let display_server = self.display_server_slug(&sess.server_id);
        let tmate_addr = format!(
            "{}/w{}/t{}/p{}",
            display_server, sess.workspace_num, sess.tab_num, sess.pane_num
        );

        let spawned = match self
            .spawn_runner_for_pane(
                &sess.id,
                &sess.server_id,
                &sess.workspace_id,
                &sess.workspace_name,
                &tmate_addr,
                &work_path,
                sess.runtime,
                sess.use_devcontainer,
                &srv.capabilities,
                &selected_aliases,
                selected_venv.as_ref(),
                &[],
                120,
                32,
            )
            .await
        {
            Ok(s) => s,
            Err((code, msg)) => {
                tracing::warn!(
                    pane_id = %sess.id,
                    reason,
                    code,
                    error = %msg,
                    "failed to auto-restore orphaned pane"
                );
                let title = sess.title.clone();
                self.finalize_failed_restore(
                    &mut sess,
                    &expected_socket,
                    PaneStatus::Failed,
                    "restore_spawn_failed",
                    format!("Pane {title} failed to auto-restore ({code})"),
                );
                return false;
            }
        };

        // Guard against race: if the user explicitly closed this pane, another task already
        // replaced the runner socket, or the daemon is shutting down while we were respawning,
        // terminate the freshly spawned runner cleanly.
        let still_valid = !*self.shutdown_tx.borrow()
            && self
                .store
                .get_pane(&sess.id)
                .ok()
                .flatten()
                .is_some_and(|current| {
                    matches!(current.status, PaneStatus::Running | PaneStatus::Starting)
                        && current.runner_socket == expected_socket
                });
        if !still_valid {
            let _ = send_runner_request(&spawned.runner_endpoint, &RunnerRequest::Terminate).await;
            return false;
        }

        sess.status = PaneStatus::Running;
        sess.runner_id = Some(spawned.runner_id.clone());
        sess.runner_socket = Some(spawned.runner_endpoint.clone());
        sess.detected_agent = None;
        sess.active_tool = None;
        sess.updated_at = Utc::now();
        sess.version += 1;
        let _ = self.store.upsert_pane(&sess);
        if let Ok(payload) = serde_json::to_string(&sess) {
            let _ = self
                .store
                .append_local_causal_event(&self.node_id, "pane", &sess.id, &payload);
        }

        tracing::info!(
            pane_id = %sess.id,
            addr = %tmate_addr,
            runner_id = %spawned.runner_id,
            reason,
            "auto-restored orphaned local pane"
        );
        self.emit_event(
            "pane.restored",
            &sess.id,
            format!(
                "Restored {} ({}) on {} after {}",
                sess.title, tmate_addr, display_server, reason
            ),
            serde_json::json!({
                "runner_id": spawned.runner_id,
                "addr": tmate_addr,
                "reason": reason,
            }),
        );
        self.ensure_pane_output_pumps();
        true
    }

    /// Collapse `ServerRecord`s that all refer to this same physical machine into a tidy
    /// presentation for `ListServers`.
    /// - **Ghost self-records**: a Mesh peer whose `node_id` equals this daemon's own identity
    ///   (i.e. this node joined its own Mesh). This is the only fully unambiguous signal — it
    ///   carries no information beyond what `local` already shows, so it is dropped entirely.
    ///   (Hostname alone is deliberately NOT used to detect ghosts: multiple distinct `tmated`
    ///   instances — e.g. two dev/test peers on the same box — can legitimately share an OS
    ///   hostname while still being different machines/identities worth keeping visible, even
    ///   while Offline. Use `RemoveServer` to explicitly forget a genuinely stale record.)
    /// - **Loopback aliases**: a `~/.ssh/config`/Custom entry whose configured host is literally
    ///   `localhost`/`127.0.0.1`/`::1`, or whose probed hostname already matches this machine's —
    ///   these keep the user's friendly id/config but are merged with `local`'s live
    ///   status/capabilities and flagged `is_local_alias` so the UI can label it "(local)".
    ///
    /// An alias that merely *used* to point at this machine (e.g. a stale LAN IP that no longer
    /// resolves here) is left untouched — there is no reliable way to confirm identity for an
    /// unreachable/never-probed target, so it must not be auto-merged.
    ///
    /// Purely a presentation transform: the underlying stored records are left untouched.
    fn dedupe_local_servers(&self, servers: Vec<ServerRecord>) -> Vec<ServerRecord> {
        let local_hostname = servers
            .iter()
            .find(|s| s.source == ServerSource::Local)
            .map(|s| s.capabilities.hostname.clone())
            .unwrap_or_default();

        let is_self_ghost = |srv: &ServerRecord| -> bool {
            if srv.source == ServerSource::Local {
                return false;
            }
            srv.node_id.as_deref() == Some(self.node_id.as_str())
        };

        let is_loopback_alias = |srv: &ServerRecord| -> bool {
            if !matches!(srv.source, ServerSource::SshConfig | ServerSource::Custom) {
                return false;
            }
            if !local_hostname.is_empty()
                && srv
                    .capabilities
                    .hostname
                    .eq_ignore_ascii_case(&local_hostname)
            {
                return true;
            }
            if let Some(ep) = &srv.ssh {
                let h = ep.hostname.trim().to_ascii_lowercase();
                if h == "localhost" || h == "127.0.0.1" || h == "::1" {
                    return true;
                }
                if !local_hostname.is_empty() && h == local_hostname.to_ascii_lowercase() {
                    return true;
                }
            }
            false
        };

        let mut alias_dups: Vec<ServerRecord> = Vec::new();
        let mut rest: Vec<ServerRecord> = Vec::new();
        for srv in servers {
            if is_self_ghost(&srv) {
                continue; // pure noise — `local` already represents this machine faithfully
            }
            if is_loopback_alias(&srv) {
                alias_dups.push(srv);
            } else {
                rest.push(srv);
            }
        }

        if alias_dups.is_empty() {
            return link_mesh_peer_aliases(rest);
        }

        // Deterministic pick when multiple aliases all resolve to this machine.
        alias_dups.sort_by(|a, b| a.id.cmp(&b.id));
        let mut survivor = alias_dups.remove(0);

        if let Some(canon) = rest.iter().find(|s| s.source == ServerSource::Local) {
            survivor.status = canon.status;
            survivor.capabilities = canon.capabilities.clone();
            survivor.daemon_version = canon
                .daemon_version
                .clone()
                .or(survivor.daemon_version.clone());
            survivor.last_seen_at = canon.last_seen_at.or(survivor.last_seen_at);
        }
        survivor.is_local_alias = true;

        // Drop the canonical `local` row and any remaining alias duplicates — the surviving row
        // now represents this physical machine.
        rest.retain(|s| s.source != ServerSource::Local);
        rest.push(survivor);
        link_mesh_peer_aliases(rest)
    }

    /// Returns true if `server_id` refers to this daemon (`""`, `"local"`, or `self.node_id`).
    pub(crate) fn is_local_server_id(&self, server_id: &str) -> bool {
        let trimmed = server_id.trim();
        trimmed.is_empty() || trimmed == "local" || trimmed == self.node_id
    }

    /// Canonicalize `"local"` (or empty) to this daemon's `node_id` for persisted records.
    pub(crate) fn canonical_server_id(&self, server_id: &str) -> String {
        if self.is_local_server_id(server_id) {
            self.node_id.clone()
        } else {
            server_id.to_string()
        }
    }

    /// Look up a `ServerRecord` by stored `id` (SSH / `servers.toml` alias), canonical peer
    /// `server_slug`, or internal `node_id`.
    pub(crate) fn resolve_server(&self, server_ref: &str) -> Option<ServerRecord> {
        if self.is_local_server_id(server_ref) {
            return self.store.get_server("local").ok().flatten();
        }
        if let Some(exact) = self.store.get_server(server_ref).ok().flatten() {
            return Some(exact);
        }
        let norm = tmate_domain::normalize_server_id(server_ref);
        self.store.list_servers().ok()?.into_iter().find(|s| {
            tmate_domain::normalize_server_id(&s.id) == norm
                || s.server_slug
                    .as_deref()
                    .is_some_and(|slug| tmate_domain::normalize_server_id(slug) == norm)
                || s.node_id
                    .as_deref()
                    .is_some_and(|nid| tmate_domain::normalize_server_id(nid) == norm)
        })
    }

    /// Resolve an online remote Mesh peer's TCP address when `server_id` refers to another node.
    fn peer_mesh_addr(&self, server_id: &str) -> Option<String> {
        if self.is_local_server_id(server_id) {
            return None;
        }
        let srv = self.resolve_server(server_id)?;
        if srv.node_id.as_deref() == Some(self.node_id.as_str()) {
            return None;
        }
        if srv.status != ServerStatus::Online {
            return None;
        }
        srv.mesh_addr.filter(|a| !a.is_empty())
    }

    async fn forward_request_to_peer(
        &self,
        peer_addr: &str,
        request: ClientRequest,
    ) -> ClientResponse {
        let frame = MeshFrame::ForwardRequest {
            origin_node_id: self.node_id.clone(),
            request: Box::new(request),
        };
        match self.mesh.send_frame(peer_addr, &frame).await {
            Ok(MeshFrame::ForwardResponse { response }) => *response,
            Ok(MeshFrame::Reject { reason }) => ClientResponse::Error {
                code: "mesh_rejected".into(),
                message: reason,
            },
            Ok(other) => ClientResponse::Error {
                code: "mesh_protocol".into(),
                message: format!("unexpected peer response frame: {other:?}"),
            },
            Err(e) => err_resp("mesh_forward", e),
        }
    }

    /// Handle an incoming Mesh frame authenticated by Mutual TLS (`peer_node_id` derived directly
    /// from the verified X.509 client certificate), enforcing identity binding & paired-peer trust
    /// on privileged cross-node requests (`ForwardRequest`, `ApplyWorkspaceDelta`, `CredentialProxyRelay`).
    pub async fn handle_mesh_frame(
        &self,
        frame: MeshFrame,
        authenticated_peer_node_id: Option<&str>,
    ) -> MeshFrame {
        // F7: Enforce pairing & per-identity `control_only` across ALL connections (new or pooled).
        if let Some(auth_id) = authenticated_peer_node_id
            && !frame.is_l0_control_frame()
        {
            if !self.mesh.is_paired_peer_node(auth_id) {
                return MeshFrame::Reject {
                    reason: format!("unpaired mTLS peer '{auth_id}' rejected"),
                };
            }
            if !self.mesh.is_peer_business_allowed(auth_id) {
                return MeshFrame::Unsupported {
                    message: "peer is in L0 control-only mode or has not completed a compatible Hello handshake; upgrade or reconnect required".into(),
                };
            }
        }
        match frame {
            MeshFrame::ForwardRequest {
                origin_node_id,
                request,
            } => {
                if let Some(auth_id) = authenticated_peer_node_id {
                    if auth_id != origin_node_id {
                        return MeshFrame::Reject {
                            reason: format!(
                                "mTLS peer '{auth_id}' cannot spoof origin_node_id '{origin_node_id}'"
                            ),
                        };
                    }
                    if !self.mesh.is_paired_peer_node(auth_id) {
                        return MeshFrame::Reject {
                            reason: format!("unpaired mTLS peer '{auth_id}' rejected"),
                        };
                    }
                }
                let env = ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: new_id("fwd"),
                    idempotency_key: None,
                    request: *request,
                };
                let response = self.handle_request_inner(env, true).await;
                MeshFrame::ForwardResponse {
                    response: Box::new(response),
                }
            }
            MeshFrame::ApplyWorkspaceDelta {
                workspace_name,
                target_root,
                delta_json,
                read_only_slot,
            } => {
                if let Some(auth_id) = authenticated_peer_node_id
                    && !self.mesh.is_paired_peer_node(auth_id)
                {
                    return MeshFrame::Reject {
                        reason: format!("unpaired mTLS peer '{auth_id}' rejected for delta push"),
                    };
                }
                self.handle_apply_incoming_delta(
                    workspace_name,
                    target_root,
                    delta_json,
                    read_only_slot,
                )
            }
            MeshFrame::ControlUpgrade {
                target_version,
                artifact_url,
                sha256,
                dry_run,
            } => {
                // C5 security: L0 control upgrade over Mesh is strictly limited to
                // cryptographically verified mTLS + paired peers.
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlUpgradeAck {
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        message: "unauthenticated peer cannot trigger ControlUpgrade".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlUpgradeAck {
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlUpgrade"
                        ),
                    };
                }
                let ver = target_version
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("latest")
                    .to_string();
                if dry_run {
                    return MeshFrame::ControlUpgradeAck {
                        accepted: true,
                        strategy: L0_STRATEGY_DRY_RUN.to_string(),
                        message: format!(
                            "dry-run ControlUpgrade validated for {}/{} -> {ver}",
                            std::env::consts::OS,
                            std::env::consts::ARCH
                        ),
                    };
                }
                let outcome = self
                    .handle_local_release_upgrade(Some(ver), artifact_url, sha256)
                    .await;
                if outcome.succeeded {
                    self.record_audit(auth_id, "daemon.control_upgrade", "local", &outcome.message);
                    MeshFrame::ControlUpgradeAck {
                        accepted: true,
                        strategy: L0_STRATEGY_IN_PLACE_RELEASE.to_string(),
                        message: outcome.message,
                    }
                } else {
                    MeshFrame::ControlUpgradeAck {
                        accepted: false,
                        strategy: L0_STRATEGY_UPGRADE_FAILED.to_string(),
                        message: outcome.message,
                    }
                }
            }
            MeshFrame::ControlRestart { request_id } => {
                // R3 security: L0 remote restart over Mesh is strictly limited to
                // cryptographically verified mTLS + paired peers (allowed in control_only).
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlRestartAck {
                        request_id,
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        pid: None,
                        app_version: None,
                        message: "unauthenticated peer cannot trigger ControlRestart".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlRestartAck {
                        request_id,
                        accepted: false,
                        strategy: L0_STRATEGY_REJECTED.to_string(),
                        pid: None,
                        app_version: None,
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlRestart"
                        ),
                    };
                }
                match self.resolve_self_daemon_binary() {
                    Ok(bin) => {
                        let msg = format!(
                            "Scheduled detached self-restart of {} (detached runners remain alive)",
                            bin.display()
                        );
                        self.record_audit(auth_id, "daemon.control_restart", "local", &msg);
                        self.schedule_detached_self_restart(bin);
                        MeshFrame::ControlRestartAck {
                            request_id,
                            accepted: true,
                            strategy: L0_STRATEGY_SELF_RESTART.to_string(),
                            pid: Some(std::process::id()),
                            app_version: Some(DAEMON_VERSION.to_string()),
                            message: msg,
                        }
                    }
                    Err(err) => MeshFrame::ControlRestartAck {
                        request_id,
                        accepted: false,
                        strategy: L0_STRATEGY_RESTART_UNAVAILABLE.to_string(),
                        pid: Some(std::process::id()),
                        app_version: Some(DAEMON_VERSION.to_string()),
                        message: err,
                    },
                }
            }
            MeshFrame::ControlUpgradeStatus { request_id } => {
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: false,
                        has_record: false,
                        phase: String::new(),
                        result: String::new(),
                        rolled_back: false,
                        previous_version: None,
                        target_version: None,
                        message: "unauthenticated peer cannot query ControlUpgradeStatus"
                            .to_string(),
                        started_at: None,
                        completed_at: None,
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: false,
                        has_record: false,
                        phase: String::new(),
                        result: String::new(),
                        rolled_back: false,
                        previous_version: None,
                        target_version: None,
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlUpgradeStatus"
                        ),
                        started_at: None,
                        completed_at: None,
                    };
                }
                match self.read_upgrade_result() {
                    Some(rec) => MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: true,
                        has_record: true,
                        phase: rec.phase,
                        result: rec.result,
                        rolled_back: rec.rolled_back,
                        previous_version: rec.previous_version,
                        target_version: rec.target_version,
                        message: rec.message,
                        started_at: Some(rec.started_at),
                        completed_at: rec.completed_at,
                    },
                    None => MeshFrame::ControlUpgradeStatusAck {
                        request_id,
                        accepted: true,
                        has_record: false,
                        phase: "idle".to_string(),
                        result: "none".to_string(),
                        rolled_back: false,
                        previous_version: None,
                        target_version: None,
                        message: "no upgrade recorded on this node".to_string(),
                        started_at: None,
                        completed_at: None,
                    },
                }
            }
            MeshFrame::ControlRollback { request_id } => {
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlRollbackAck {
                        request_id,
                        accepted: false,
                        restored_binaries: Vec::new(),
                        message: "unauthenticated peer cannot trigger ControlRollback".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlRollbackAck {
                        request_id,
                        accepted: false,
                        restored_binaries: Vec::new(),
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlRollback"
                        ),
                    };
                }
                match self.perform_local_rollback() {
                    Ok((restored, msg)) => {
                        self.record_audit(auth_id, "daemon.control_rollback", "local", &msg);
                        MeshFrame::ControlRollbackAck {
                            request_id,
                            accepted: true,
                            restored_binaries: restored,
                            message: msg,
                        }
                    }
                    Err(err) => MeshFrame::ControlRollbackAck {
                        request_id,
                        accepted: false,
                        restored_binaries: Vec::new(),
                        message: err,
                    },
                }
            }
            MeshFrame::ControlDiagnostics {
                request_id,
                tail_lines,
            } => {
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::ControlDiagnosticsAck {
                        request_id,
                        accepted: false,
                        app_version: String::new(),
                        pid: 0,
                        uptime_secs: 0,
                        last_upgrade_result: None,
                        log_tail: Vec::new(),
                        message: "unauthenticated peer cannot query ControlDiagnostics".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::ControlDiagnosticsAck {
                        request_id,
                        accepted: false,
                        app_version: String::new(),
                        pid: 0,
                        uptime_secs: 0,
                        last_upgrade_result: None,
                        log_tail: Vec::new(),
                        message: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for ControlDiagnostics"
                        ),
                    };
                }
                let (uptime_secs, last_upgrade_result, log_tail) =
                    self.collect_local_diagnostics(tail_lines);
                MeshFrame::ControlDiagnosticsAck {
                    request_id,
                    accepted: true,
                    app_version: DAEMON_VERSION.to_string(),
                    pid: std::process::id(),
                    uptime_secs,
                    last_upgrade_result,
                    log_tail,
                    message: "ok".to_string(),
                }
            }
            MeshFrame::StageBinaryChunk {
                transfer_id,
                binary_name,
                offset,
                total_size,
                data,
            } => {
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::Reject {
                        reason: "unauthenticated peer rejected for binary stage".to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::Reject {
                        reason: format!("unpaired mTLS peer '{auth_id}' rejected for binary stage"),
                    };
                }
                self.handle_stage_binary_chunk(transfer_id, binary_name, offset, total_size, data)
            }
            MeshFrame::CommitBinaryUpgrade {
                transfer_id,
                files,
                restart_daemon,
            } => {
                let Some(auth_id) = authenticated_peer_node_id else {
                    return MeshFrame::Reject {
                        reason: "unauthenticated peer rejected for binary upgrade commit"
                            .to_string(),
                    };
                };
                if !self.mesh.is_paired_peer_node(auth_id) {
                    return MeshFrame::Reject {
                        reason: format!(
                            "unpaired mTLS peer '{auth_id}' rejected for binary upgrade commit"
                        ),
                    };
                }
                self.handle_commit_binary_upgrade(transfer_id, files, restart_daemon)
            }
            other => match self
                .mesh
                .handle_incoming_authenticated_with_applied(other, authenticated_peer_node_id)
            {
                Ok((reply, applied)) => {
                    if applied > 0 {
                        let peer_id = authenticated_peer_node_id.unwrap_or("mesh");
                        self.emit_event(
                            "mesh.synced",
                            peer_id,
                            format!("Applied {applied} inbound Mesh update(s)"),
                            serde_json::json!({ "applied": applied }),
                        );
                    }
                    reply
                }
                Err(e) => MeshFrame::Reject {
                    reason: e.to_string(),
                },
            },
        }
    }

    pub async fn sync_mesh_and_refresh_caches(&self) -> Result<MeshSyncReport, String> {
        self.sync_mesh_inner(true).await
    }

    pub async fn sync_mesh_background(&self) -> Result<MeshSyncReport, String> {
        self.sync_mesh_inner(false).await
    }

    async fn sync_mesh_inner(&self, force_all: bool) -> Result<MeshSyncReport, String> {
        let sum = if force_all {
            self.mesh.sync_all_peers_force().await
        } else {
            self.mesh.sync_all_peers().await
        }
        .map_err(|e| e.to_string())?;
        let report = MeshSyncReport {
            peers_checked: sum.peers_checked,
            peers_online: sum.peers_online,
            peers_offline: sum.peers_offline,
            events_pulled: sum.events_pulled,
            events_pushed: sum.events_pushed,
        };
        if report.events_pulled > 0
            || report.events_pushed > 0
            || report.peers_offline > 0
            || sum.peers_foreign > 0
            || sum.status_changed
        {
            self.emit_event(
                "mesh.synced",
                &self.node_id,
                format!(
                    "Mesh sync: {}/{} online (foreign {}, pulled {}, pushed {})",
                    report.peers_online,
                    report.peers_checked,
                    sum.peers_foreign,
                    report.events_pulled,
                    report.events_pushed
                ),
                serde_json::json!({
                    "online": report.peers_online,
                    "offline": report.peers_offline,
                    "foreign": sum.peers_foreign,
                    "pulled": report.events_pulled,
                    "pushed": report.events_pushed
                }),
            );
        }
        self.trigger_pending_peer_auto_upgrades();
        self.sync_peer_envs(false).await;
        Ok(report)
    }

    pub fn is_runner_incompatible(&self, pane_id: &str) -> bool {
        self.incompatible_runners
            .lock()
            .expect("incompatible_runners lock")
            .iter()
            .any(|r| r.pane_id == pane_id || r.runner_id == pane_id)
    }

    pub fn is_server_isolated(&self, server_id: &str, node_id: Option<&str>) -> bool {
        if self.mesh.is_peer_incompatible(server_id, node_id) {
            return true;
        }
        // Persisted `ServerRecord.status == Foreign` is the single source of truth across
        // daemon restarts (in-memory `incompatible_peers` starts empty after restart).
        self.store.list_servers().ok().is_some_and(|servers| {
            servers.iter().any(|s| {
                s.status == ServerStatus::Foreign
                    && (s.id == server_id
                        || s.node_id.as_deref() == Some(server_id)
                        || s.server_slug.as_deref() == Some(server_id)
                        || node_id.is_some_and(|nid| s.node_id.as_deref() == Some(nid)))
            })
        })
    }

    pub fn is_pane_isolated(&self, sess: &PaneRecord) -> bool {
        self.is_runner_incompatible(&sess.id) || self.is_server_isolated(&sess.server_id, None)
    }

    pub fn record_incompatible_runner(&self, info: IncompatibleRunnerInfo) {
        let mut guard = self
            .incompatible_runners
            .lock()
            .expect("incompatible_runners lock");
        if let Some(existing) = guard
            .iter_mut()
            .find(|r| r.pane_id == info.pane_id || r.runner_id == info.runner_id)
        {
            *existing = info;
        } else {
            guard.push(info);
        }
    }

    pub fn incompatible_report(&self) -> IncompatibleEntitiesReport {
        let stored_servers = self.store.list_servers().unwrap_or_default();
        let mut peers = self.mesh.list_incompatible_peers();

        // Backfill empty app_version from persisted ServerRecord.daemon_version so
        // `tmate compat ls` shows `v0.2.4+hash` instead of `unknown` when known.
        for peer in &mut peers {
            if peer.app_version.trim().is_empty()
                && let Some(ver) = stored_servers
                    .iter()
                    .find(|s| {
                        s.id == peer.server_id
                            || s.node_id.as_deref() == Some(peer.node_id.as_str())
                            || (!peer.mesh_addr.is_empty()
                                && s.mesh_addr.as_deref() == Some(peer.mesh_addr.as_str()))
                    })
                    .and_then(|s| s.daemon_version.as_deref())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            {
                peer.app_version = ver.to_string();
            }
        }

        // Synthesize entries for persisted Foreign servers that have not yet been probed
        // in-memory after a daemon restart so `tmate status` / `tmate compat ls` stay
        // consistent with `ServerRecord.status == Foreign`.
        for srv in &stored_servers {
            if srv.status != ServerStatus::Foreign {
                continue;
            }
            let already_listed = peers.iter().any(|p| {
                p.server_id == srv.id
                    || srv.node_id.as_deref() == Some(p.node_id.as_str())
                    || (srv.mesh_addr.is_some()
                        && srv.mesh_addr.as_deref() == Some(p.mesh_addr.as_str()))
            });
            if !already_listed {
                peers.push(tmate_protocol::IncompatiblePeerInfo {
                    server_id: srv.id.clone(),
                    display_name: srv.display_name.clone(),
                    node_id: srv.node_id.clone().unwrap_or_else(|| srv.id.clone()),
                    mesh_addr: srv.mesh_addr.clone().unwrap_or_default(),
                    protocol_version: 0,
                    min_supported_protocol: 0,
                    app_version: srv.daemon_version.clone().unwrap_or_default(),
                    reason:
                        "unrecognized / foreign peer (pre-Epoch-1 daemon); SSH reinstall required"
                            .to_string(),
                    detected_at_ms: srv.name_updated_at_ms,
                    foreign: true,
                });
            }
        }

        IncompatibleEntitiesReport {
            peers,
            runners: self
                .incompatible_runners
                .lock()
                .expect("incompatible_runners lock")
                .clone(),
            ignore_incompatible: self.ignore_incompatible_policy.load(Ordering::Relaxed),
            local_protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            local_app_version: DAEMON_VERSION.to_string(),
        }
    }

    /// Drain compatible-older peer candidates queued during Mesh handshakes and trigger
    /// debounced background rolling auto-upgrade (15-minute per-peer cooldown).
    pub fn trigger_pending_peer_auto_upgrades(&self) {
        const AUTO_UPGRADE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(15 * 60);
        let candidates = self.mesh.take_upgrade_candidates();
        if candidates.is_empty() {
            return;
        }
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let now = std::time::Instant::now();
        for peer_id in candidates {
            {
                let mut attempts = self
                    .auto_upgrade_last_attempt
                    .lock()
                    .expect("auto_upgrade_last_attempt lock");
                if let Some(last) = attempts.get(&peer_id)
                    && now.duration_since(*last) < AUTO_UPGRADE_BACKOFF
                {
                    continue;
                }
                attempts.insert(peer_id.clone(), now);
            }
            let eng = Arc::clone(&engine);
            tokio::spawn(async move {
                tracing::info!(
                    peer_id = %peer_id,
                    "triggering automatic rolling upgrade for compatible older peer"
                );
                let resp = eng
                    .handle_upgrade_node(peer_id.clone(), UpdateSource::Auto, None, None)
                    .await;
                match resp {
                    Ok(outcome) => {
                        tracing::info!(
                            peer_id = %peer_id,
                            succeeded = outcome.succeeded,
                            method = %outcome.method,
                            "automatic peer rolling upgrade completed"
                        );
                    }
                    Err((code, message)) => {
                        tracing::warn!(
                            peer_id = %peer_id,
                            %code,
                            %message,
                            "automatic peer rolling upgrade skipped/failed (will respect backoff)"
                        );
                    }
                }
            });
        }
    }

    async fn handle_cleanup_incompatible_runner(&self, pane_id: String) -> ClientResponse {
        let removed = {
            let mut guard = self
                .incompatible_runners
                .lock()
                .expect("incompatible_runners lock");
            let idx = guard
                .iter()
                .position(|r| r.pane_id == pane_id || r.runner_id == pane_id);
            idx.map(|i| guard.remove(i))
        };
        let Some(info) = removed else {
            return err_resp(
                "not_found",
                format!("incompatible runner '{pane_id}' not found"),
            );
        };

        // Best-effort graceful terminate over runner IPC, then OS kill by PID.
        let _ = send_runner_request(&info.endpoint, &RunnerRequest::Terminate).await;
        if info.pid > 0 {
            #[cfg(windows)]
            {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &info.pid.to_string(), "/F"])
                    .output();
            }
            #[cfg(unix)]
            {
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &info.pid.to_string()])
                    .output();
            }
        }

        // Remove stale descriptor file and mark stored session completed.
        let desc_path = self
            .config
            .data_dir
            .join("runners")
            .join(format!("{}.json", info.runner_id));
        let _ = std::fs::remove_file(&desc_path);
        if let Ok(Some(mut session)) = self.store.get_pane(&info.pane_id) {
            session.status = PaneStatus::Completed;
            session.runner_socket = None;
            session.updated_at = Utc::now();
            let _ = self.store.upsert_pane(&session);
            self.prune_closed_pane_from_teams(&session.id);
        }

        ClientResponse::Ok {
            message: format!(
                "Terminated and cleaned up incompatible runner {} (pane {})",
                info.runner_id, info.pane_id
            ),
        }
    }

    fn handle_forget_incompatible_peer(&self, node_id: String) -> ClientResponse {
        let peer_label = self
            .mesh
            .list_incompatible_peers()
            .into_iter()
            .find(|p| p.node_id == node_id)
            .map(|p| p.display_name)
            .filter(|n| !n.trim().is_empty() && !n.to_ascii_lowercase().starts_with("node-"))
            .unwrap_or_else(|| self.display_server_slug(&node_id));
        let mut removed = self.mesh.forget_incompatible_peer(&node_id);
        // Also tombstone and remove any stale server record matching this node_id.
        if let Ok(servers) = self.store.list_servers() {
            for srv in servers {
                if srv.node_id.as_deref() == Some(node_id.as_str()) || srv.id == node_id {
                    self.mesh.forget_peer(
                        &srv.id,
                        srv.node_id.as_deref(),
                        srv.mesh_addr.as_deref(),
                    );
                    if self.store.remove_server(&srv.id).is_ok()
                        && srv.status == ServerStatus::Foreign
                    {
                        removed = true;
                    }
                }
            }
        }
        if removed {
            ClientResponse::Ok {
                message: format!("Forgot incompatible peer '{peer_label}'"),
            }
        } else {
            err_resp(
                "not_found",
                format!("incompatible peer '{peer_label}' not found"),
            )
        }
    }

    fn handle_apply_incoming_delta(
        &self,
        workspace_name: String,
        target_root: Option<String>,
        delta_json: String,
        read_only_slot: bool,
    ) -> MeshFrame {
        let delta: WorkspaceDelta = match serde_json::from_str(&delta_json) {
            Ok(d) => d,
            Err(e) => {
                return MeshFrame::Reject {
                    reason: format!("invalid workspace delta json: {e}"),
                };
            }
        };
        let expand_tilde = |raw: String| -> PathBuf {
            let trimmed = raw.trim();
            if trimmed == "~" {
                dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
            } else if let Some(rest) = trimmed.strip_prefix("~/") {
                dirs::home_dir()
                    .map(|h| h.join(rest))
                    .unwrap_or_else(|| PathBuf::from(trimmed))
            } else {
                PathBuf::from(trimmed)
            }
        };

        let (target_dir, patches_applied) = if read_only_slot {
            let slot_dir = target_root.map(expand_tilde).unwrap_or_else(|| {
                self.config
                    .data_dir
                    .join("remote-verify-slots")
                    .join(format!("{workspace_name}--ro"))
            });
            let patches = match apply_workspace_delta(&delta, &slot_dir) {
                Ok(n) => n,
                Err(e) => {
                    return MeshFrame::Reject {
                        reason: format!("failed to apply workspace delta: {e}"),
                    };
                }
            };
            (slot_dir, patches)
        } else {
            let isolated_fallback = self
                .config
                .data_dir
                .join("workspaces")
                .join(&workspace_name);
            let requested = target_root.map(expand_tilde);
            let home_dir = dirs::home_dir();
            match resolve_and_apply_workspace_delta(
                &delta,
                requested.as_deref(),
                &isolated_fallback,
                home_dir.as_deref(),
            ) {
                Ok(outcome) => (outcome.target_path, outcome.patches_applied),
                Err(e) => {
                    return MeshFrame::Reject {
                        reason: format!("failed to apply workspace delta: {e}"),
                    };
                }
            }
        };
        let workspace = if read_only_slot {
            None
        } else {
            scan_workspace(&self.node_id, &target_dir, Some(workspace_name.clone()))
                .ok()
                .inspect(|ws| {
                    let _ = self.store.upsert_workspace(ws);
                })
        };
        self.emit_event(
            if read_only_slot {
                "workspace.remote_verify_received"
            } else {
                "workspace.handoff_received"
            },
            &workspace_name,
            format!(
                "Materialized workspace delta '{}' at {} ({} patches)",
                workspace_name,
                target_dir.display(),
                patches_applied
            ),
            serde_json::json!({ "patches": patches_applied, "read_only_slot": read_only_slot }),
        );
        MeshFrame::ApplyWorkspaceDeltaAck {
            target_path: target_dir.to_string_lossy().to_string(),
            patches_applied,
            workspace,
        }
    }

    /// Handle an L0 Bootstrap / Upgrade Plane request.
    /// MUST always answer regardless of the caller's L1/L2 `PROTOCOL_VERSION`.
    pub async fn handle_l0_request(&self, env: L0Envelope) -> L0Response {
        if env.epoch != EPOCH {
            return L0Response::Unsupported {
                message: format!(
                    "foreign protocol epoch {} (expected {EPOCH}); reinstall required",
                    env.epoch
                ),
            };
        }
        match env.request {
            L0Request::ControlHello { l0_supported, .. } => {
                let negotiated =
                    negotiate_l0_version(L0_SUPPORTED, l0_supported).unwrap_or(L0_VERSION);
                L0Response::ControlHelloAck {
                    epoch: EPOCH,
                    l0_version: negotiated,
                    l0_supported: L0_SUPPORTED,
                    app_version: DAEMON_VERSION.to_string(),
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    control_capabilities: default_control_capabilities(),
                    pid: std::process::id(),
                    data_dir_kind: if self.config.sandbox_mode {
                        DataDirKind::Sandbox
                    } else {
                        DataDirKind::Prod
                    },
                }
            }
            L0Request::ControlRestart { server_id } => {
                let target = server_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
                if let Some(remote_target) = target {
                    return self.handle_remote_control_restart(remote_target).await;
                }
                // R3: True self-restart via detached helper (not just exit).
                if let Ok(bin) = self.resolve_self_daemon_binary() {
                    self.schedule_detached_self_restart(bin);
                    L0Response::RestartResult {
                        target: "local".to_string(),
                        restarted: true,
                        method: "local".to_string(),
                        mode: "graceful".to_string(),
                        pid: Some(std::process::id()),
                        app_version: Some(DAEMON_VERSION.to_string()),
                        message: "tmated restarting cleanly (detached runners remain alive)".into(),
                    }
                } else {
                    // Fallback for in-process test harnesses where `current_exe()` is not `tmated`.
                    if let Some(proxy) = &self.cred_proxy {
                        proxy.shutdown();
                    }
                    self.shutdown_runner_bridges();
                    let _ = self.shutdown_tx.send(true);
                    L0Response::Ok {
                        message: "tmated restarting cleanly (detached runners remain alive)".into(),
                    }
                }
            }
            L0Request::ControlShutdown { server_id } => {
                let target = server_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
                if let Some(remote_target) = target {
                    return L0Response::Error {
                        code: "unsupported_remote_shutdown".to_string(),
                        message: format!(
                            "remote shutdown for '{remote_target}' is disabled; use ControlRestart instead"
                        ),
                    };
                }
                if let Some(proxy) = &self.cred_proxy {
                    proxy.shutdown();
                }
                self.shutdown_runner_bridges();
                let _ = self.shutdown_tx.send(true);
                L0Response::Ok {
                    message: "tmated shutting down cleanly (detached runners remain alive)".into(),
                }
            }
            L0Request::ControlUpgrade {
                server_id,
                target_version,
                artifact_url,
                sha256,
                source,
                local_bin_dir,
                dry_run,
            } => {
                let target = server_id.unwrap_or_else(|| "local".to_string());
                if dry_run {
                    return L0Response::UpgradeResult {
                        target,
                        upgraded: false,
                        strategy: L0_STRATEGY_DRY_RUN.to_string(),
                        previous_version: Some(DAEMON_VERSION.to_string()),
                        new_version: target_version,
                        dry_run: true,
                        message: "dry-run upgrade plan validated".to_string(),
                    };
                }
                let parsed_source = match source.as_deref() {
                    Some("github_release") => UpdateSource::GithubRelease,
                    Some("local_copy") | Some("local_build") => UpdateSource::LocalCopy,
                    _ => UpdateSource::Auto,
                };
                // C5: For remote peers with a Mesh address (including incompatible peers in
                // L0 control-only sessions), try L0 `MeshFrame::ControlUpgrade` first so the
                // target's own `tmated` downloads its native OS/arch artifact.
                if target != "local"
                    && target != self.node_id
                    && matches!(
                        parsed_source,
                        UpdateSource::Auto | UpdateSource::GithubRelease
                    )
                {
                    let incomp = self.mesh.list_incompatible_peers().into_iter().find(|p| {
                        p.server_id == target || p.display_name == target || p.node_id == target
                    });
                    // Foreign peers do not speak Epoch 1 L0; skip Mesh ControlUpgrade and go
                    // straight to SSH reinstall via `handle_upgrade_node`.
                    let peer_mesh_addr = if incomp.as_ref().is_some_and(|p| p.foreign) {
                        None
                    } else {
                        incomp
                            .map(|p| (p.mesh_addr, Some(p.app_version)))
                            .or_else(|| {
                                self.store.list_servers().ok().and_then(|list| {
                                    list.into_iter()
                                        .find(|s| {
                                            s.id == target
                                                || s.server_slug.as_deref() == Some(target.as_str())
                                                || s.node_id.as_deref() == Some(target.as_str())
                                        })
                                        .and_then(|s| s.mesh_addr.map(|a| (a, s.daemon_version)))
                                })
                            })
                    };
                    if let Some((mesh_addr, prev_ver)) = peer_mesh_addr {
                        let frame = MeshFrame::ControlUpgrade {
                            target_version: target_version.clone(),
                            artifact_url: artifact_url.clone(),
                            sha256: sha256.clone(),
                            dry_run: false,
                        };
                        if let Ok(MeshFrame::ControlUpgradeAck {
                            accepted: true,
                            strategy,
                            message,
                        }) = self.mesh.send_frame(&mesh_addr, &frame).await
                        {
                            return L0Response::UpgradeResult {
                                target,
                                upgraded: true,
                                strategy,
                                previous_version: prev_ver,
                                new_version: target_version,
                                dry_run: false,
                                message,
                            };
                        }
                    }
                }
                // R1: Local L0 release upgrades are owned directly by `tmated` (in-place swap
                // in install dir with `*.prev` + DB WAL backup + detached restart/rollback helper).
                if (target == "local" || target == self.node_id)
                    && (parsed_source == UpdateSource::GithubRelease
                        || artifact_url
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty()))
                {
                    let outcome = self
                        .handle_local_release_upgrade(target_version, artifact_url, sha256)
                        .await;
                    return L0Response::UpgradeResult {
                        target: outcome.server_id,
                        upgraded: outcome.succeeded,
                        strategy: if outcome.succeeded {
                            L0_STRATEGY_IN_PLACE_RELEASE.to_string()
                        } else {
                            L0_STRATEGY_UPGRADE_FAILED.to_string()
                        },
                        previous_version: outcome.previous_version,
                        new_version: outcome.new_version,
                        dry_run: false,
                        message: outcome.message,
                    };
                }
                match self
                    .handle_upgrade_node(target, parsed_source, local_bin_dir, target_version)
                    .await
                {
                    Ok(outcome) => L0Response::UpgradeResult {
                        target: outcome.server_id,
                        upgraded: outcome.succeeded,
                        strategy: outcome.method,
                        previous_version: outcome.previous_version,
                        new_version: outcome.new_version,
                        dry_run: false,
                        message: outcome.message,
                    },
                    Err((code, message)) => L0Response::Error { code, message },
                }
            }
            L0Request::ControlListIncompatible => {
                let report = self.incompatible_report();
                let items = report
                    .peers
                    .into_iter()
                    .map(|p| IncompatibleControlRow {
                        server_slug: if !p.display_name.is_empty() {
                            p.display_name
                        } else {
                            p.server_id
                        },
                        node_id: p.node_id,
                        app_version: p.app_version,
                        protocol_version: p.protocol_version,
                        min_supported_protocol: p.min_supported_protocol,
                        l0_supported: [0, 0],
                        mesh_addr: p.mesh_addr,
                        reason: p.reason,
                        detected_at_ms: p.detected_at_ms,
                        foreign: p.foreign,
                    })
                    .collect();
                let runners = report
                    .runners
                    .into_iter()
                    .map(|r| IncompatibleRunnerRow {
                        runner_id: r.runner_id,
                        pane_id: r.pane_id,
                        pid: r.pid,
                        endpoint: r.endpoint,
                        app_version: r.app_version,
                        protocol_version: r.protocol_version,
                        reason: r.reason,
                        detected_at_ms: r.detected_at_ms,
                    })
                    .collect();
                L0Response::IncompatibleList {
                    items,
                    runners,
                    ignore_incompatible: report.ignore_incompatible,
                    local_protocol_version: report.local_protocol_version,
                    min_supported_protocol: report.min_supported_protocol,
                    local_app_version: report.local_app_version,
                }
            }
            L0Request::ControlUpgradeStatus { server_id } => {
                self.handle_l0_upgrade_status(server_id.as_deref()).await
            }
            L0Request::ControlRollback { server_id } => {
                self.handle_l0_rollback(server_id.as_deref()).await
            }
            L0Request::ControlDiagnostics {
                server_id,
                tail_lines,
            } => {
                self.handle_l0_diagnostics(server_id.as_deref(), tail_lines)
                    .await
            }
            L0Request::Unknown => L0Response::Unsupported {
                message: "unsupported L0 control request".into(),
            },
        }
    }

    pub async fn handle_request(&self, env: ClientEnvelope) -> ClientResponse {
        self.handle_request_inner(env, false).await
    }

    fn handle_request_inner<'a>(
        &'a self,
        env: ClientEnvelope,
        is_forwarded: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ClientResponse> + Send + 'a>> {
        Box::pin(async move {
            if !is_compatible_version(env.protocol_version) {
                return ClientResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!(
                        "Client protocol {} incompatible with daemon protocol {} (peer needs upgrade to {})",
                        env.protocol_version, PROTOCOL_VERSION, MIN_COMPAT_VERSION
                    ),
                };
            }

            match env.request {
                ClientRequest::GetStatus => self.handle_get_status(),
                ClientRequest::ListServers => {
                    let _ = self.sync_ssh_config_servers();
                    match self.store.list_servers() {
                        Ok(servers) => {
                            let filtered = self
                                .dedupe_local_servers(servers)
                                .into_iter()
                                .filter(|s| {
                                    s.status == ServerStatus::Foreign
                                        || self.mesh.is_peer_foreign(
                                            &s.id,
                                            s.node_id.as_deref(),
                                            s.mesh_addr.as_deref(),
                                        )
                                        || !self.is_server_isolated(&s.id, s.node_id.as_deref())
                                })
                                .map(|mut s| {
                                    if self.mesh.is_peer_foreign(
                                        &s.id,
                                        s.node_id.as_deref(),
                                        s.mesh_addr.as_deref(),
                                    ) {
                                        s.status = ServerStatus::Foreign;
                                    }
                                    s
                                })
                                .collect();
                            ClientResponse::Servers(filtered)
                        }
                        Err(e) => err_resp("storage", e),
                    }
                }
                ClientRequest::RemoveServer { server_id } => {
                    self.handle_remove_server(server_id).await
                }
                ClientRequest::TeardownNode => self.handle_teardown_node().await,
                ClientRequest::AddCustomServer {
                    id,
                    display_name,
                    hostname,
                    user,
                    port,
                    identity_file,
                    default_workspace_root,
                } => self.handle_add_custom_server(
                    id,
                    display_name,
                    hostname,
                    user,
                    port,
                    identity_file,
                    default_workspace_root,
                ),
                ClientRequest::SetServerAliases {
                    server_id,
                    path_aliases,
                    local_venvs,
                } => self.handle_set_server_aliases(server_id, path_aliases, local_venvs),
                ClientRequest::ProbeLocalServer => self.handle_probe_local(),
                ClientRequest::ProbeRemoteSsh { server_id } => {
                    self.handle_probe_remote_ssh(server_id).await
                }
                ClientRequest::BuildBootstrapPlan {
                    server_id,
                    target_os,
                    target_arch,
                    release_tag,
                } => {
                    self.handle_build_bootstrap_plan(server_id, target_os, target_arch, release_tag)
                }
                ClientRequest::ExecuteRemoteBootstrap {
                    server_id,
                    target_os,
                    target_arch,
                    release_tag,
                } => {
                    self.handle_execute_remote_bootstrap(
                        server_id,
                        target_os,
                        target_arch,
                        release_tag,
                    )
                    .await
                }
                ClientRequest::PushLocalBootstrap { server_id } => {
                    self.handle_push_local_bootstrap(server_id).await
                }
                ClientRequest::CheckUpdates { force_refresh } => {
                    self.handle_check_updates(force_refresh).await
                }
                ClientRequest::ListWorkspaces => match self.store.list_workspaces() {
                    Ok(ws) => {
                        let filtered = ws
                            .into_iter()
                            .filter(|w| !self.is_server_isolated(&w.primary_server_id, None))
                            .collect();
                        ClientResponse::Workspaces(filtered)
                    }
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::ScanWorkspace {
                    server_id,
                    root_path,
                    name,
                } => {
                    if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&server_id) {
                        let resp = self
                            .forward_request_to_peer(
                                &peer_addr,
                                ClientRequest::ScanWorkspace {
                                    server_id: "local".into(),
                                    root_path,
                                    name,
                                },
                            )
                            .await;
                        if let ClientResponse::Workspace(mut ws) = resp {
                            ws.primary_server_id = server_id;
                            let _ = self.store.upsert_workspace(&ws);
                            return ClientResponse::Workspace(ws);
                        }
                        return resp;
                    }
                    self.handle_scan_workspace(server_id, root_path, name)
                }
                ClientRequest::SetWorkspaceAutoCheckpoint {
                    workspace_id,
                    enabled,
                } => self.handle_set_auto_checkpoint(workspace_id, enabled),
                ClientRequest::ListWorkspaceFiles {
                    working_dir,
                    server_id,
                    subpath,
                    max_entries,
                } => {
                    if !is_forwarded
                        && let Some(sid) = server_id.as_deref()
                        && let Some(peer_addr) = self.peer_mesh_addr(sid)
                    {
                        return self
                            .forward_request_to_peer(
                                &peer_addr,
                                ClientRequest::ListWorkspaceFiles {
                                    working_dir,
                                    server_id: Some("local".into()),
                                    subpath,
                                    max_entries,
                                },
                            )
                            .await;
                    }
                    let cap = max_entries.unwrap_or(400);
                    let result = match subpath.as_deref() {
                        Some(sub) => list_workspace_dir(Path::new(&working_dir), sub, cap),
                        None => list_workspace_files(Path::new(&working_dir), cap),
                    };
                    match result {
                        Ok(entries) => ClientResponse::WorkspaceFiles(
                            entries
                                .into_iter()
                                .map(|e| WorkspaceFileEntry {
                                    relative_path: e.relative_path,
                                    is_dir: e.is_dir,
                                    size_bytes: e.size_bytes,
                                })
                                .collect(),
                        ),
                        Err(e) => err_resp("workspace_files", e),
                    }
                }
                ClientRequest::ReadWorkspaceFile {
                    working_dir,
                    server_id,
                    relative_path,
                } => {
                    if !is_forwarded
                        && let Some(sid) = server_id.as_deref()
                        && let Some(peer_addr) = self.peer_mesh_addr(sid)
                    {
                        return self
                            .forward_request_to_peer(
                                &peer_addr,
                                ClientRequest::ReadWorkspaceFile {
                                    working_dir,
                                    server_id: Some("local".into()),
                                    relative_path,
                                },
                            )
                            .await;
                    }
                    match read_workspace_file_safe(Path::new(&working_dir), &relative_path) {
                        Ok(f) => ClientResponse::WorkspaceFileContent(WorkspaceFileContent {
                            relative_path: f.relative_path,
                            content: f.content,
                            truncated: f.truncated,
                            size_bytes: f.size_bytes,
                        }),
                        Err(e) => err_resp("workspace_read", e),
                    }
                }
                ClientRequest::GetWorkspaceDiff {
                    working_dir,
                    server_id,
                } => {
                    if !is_forwarded
                        && let Some(sid) = server_id.as_deref()
                        && let Some(peer_addr) = self.peer_mesh_addr(sid)
                    {
                        return self
                            .forward_request_to_peer(
                                &peer_addr,
                                ClientRequest::GetWorkspaceDiff {
                                    working_dir,
                                    server_id: Some("local".into()),
                                },
                            )
                            .await;
                    }
                    match collect_workspace_diffs(Path::new(&working_dir)) {
                        Ok(diffs) => ClientResponse::WorkspaceDiff(
                            diffs
                                .into_iter()
                                .map(|d| RepoDiffFile {
                                    repo: d.repo,
                                    relative_path: d.relative_path,
                                    status: d.status,
                                    diff_text: d.diff_text,
                                })
                                .collect(),
                        ),
                        Err(e) => err_resp("workspace_diff", e),
                    }
                }
                ClientRequest::InspectDevContainer {
                    working_dir,
                    server_id,
                } => {
                    if !is_forwarded
                        && let Some(sid) = server_id.as_deref()
                        && let Some(peer_addr) = self.peer_mesh_addr(sid)
                    {
                        return self
                            .forward_request_to_peer(
                                &peer_addr,
                                ClientRequest::InspectDevContainer {
                                    working_dir,
                                    server_id: Some("local".into()),
                                },
                            )
                            .await;
                    }
                    let engine = self.store.get_server("local").ok().flatten().and_then(|s| {
                        s.capabilities
                            .preferred_container_engine()
                            .map(str::to_string)
                    });
                    let dir_clone = working_dir.clone();
                    let info = tokio::task::spawn_blocking(move || {
                        inspect_workspace_devcontainer(Path::new(&dir_clone), engine.as_deref())
                    })
                    .await;
                    match info {
                        Ok(i) => ClientResponse::DevContainerInfo(DevContainerInfoView {
                            detected: i.detected,
                            config_path: i.config_path,
                            name: i.name,
                            image: i.image,
                            workspace_folder: i.workspace_folder,
                            remote_user: i.remote_user,
                            forward_ports: i.forward_ports,
                            container_engine: i.container_engine,
                            running_container: i.running_container,
                        }),
                        Err(e) => err_resp("devcontainer_inspect", e),
                    }
                }
                ClientRequest::ListPanes => match self.store.list_panes() {
                    Ok(mut sessions) => {
                        sessions.retain(|sess| !self.is_pane_isolated(sess));
                        // Probe all running local runners concurrently so N sessions finish in ~1 RTT.
                        let mut probe_set = tokio::task::JoinSet::new();
                        for (idx, sess) in sessions.iter().enumerate() {
                            if sess.status == PaneStatus::Running
                                && self.is_local_server_id(&sess.server_id)
                                && let Some(sock) = sess.runner_socket.clone()
                            {
                                probe_set.spawn(async move {
                                    let info =
                                        match send_runner_request(&sock, &RunnerRequest::GetInfo)
                                            .await
                                        {
                                            Ok(RunnerResponse::Info(info)) => Some(info),
                                            _ => None,
                                        };
                                    (idx, info)
                                });
                            }
                        }
                        let mut live_infos: std::collections::HashMap<
                            usize,
                            tmate_protocol::RunnerInfo,
                        > = std::collections::HashMap::new();
                        let mut dead_runner_indices: Vec<usize> = Vec::new();
                        while let Some(res) = probe_set.join_next().await {
                            match res {
                                Ok((idx, Some(info))) => {
                                    live_infos.insert(idx, info);
                                }
                                Ok((idx, None)) => {
                                    dead_runner_indices.push(idx);
                                }
                                Err(_) => {}
                            }
                        }
                        if !dead_runner_indices.is_empty()
                            && self.config.runner_binary.is_some()
                            && let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade())
                        {
                            for idx in dead_runner_indices {
                                if let Some(dead_sess) = sessions.get(idx).cloned() {
                                    let eng = engine.clone();
                                    tokio::spawn(async move {
                                        eng.restore_orphaned_pane(dead_sess, "runner_crash").await;
                                    });
                                }
                            }
                        }
                        for (idx, sess) in sessions.iter_mut().enumerate() {
                            if let Some(info) = live_infos.remove(&idx) {
                                let mut dirty = false;
                                if !info.working_dir.is_empty()
                                    && info.working_dir != sess.working_dir
                                {
                                    sess.working_dir = info.working_dir;
                                    dirty = true;
                                }
                                #[allow(unused_mut)]
                                let mut detected = info.detected_agent;
                                #[cfg(target_os = "windows")]
                                if detected.is_none() && info.running && info.pid > 0 {
                                    detected = detect_live_agent_windows(info.pid);
                                }
                                if detected != sess.detected_agent {
                                    sess.detected_agent = detected;
                                    dirty = true;
                                }
                                if !info.running {
                                    sess.status = if info.exit_code == Some(0) {
                                        PaneStatus::Completed
                                    } else {
                                        PaneStatus::Failed
                                    };
                                    sess.updated_at = Utc::now();
                                    dirty = true;
                                    self.prune_closed_pane_from_teams(&sess.id);
                                }
                                // Populate transient runner diagnostics for the Self-Improve & Debug panel.
                                sess.runner_version = info.runner_version;
                                sess.runner_pid = (info.pid > 0).then_some(info.pid);
                                sess.runner_vt_snapshot = Some(info.vt_snapshot_supported);
                                sess.runner_started_at = info.started_at;
                                sess.runner_build_mtime = info.build_mtime;
                                if dirty {
                                    let _ = self.store.upsert_pane(sess);
                                }
                            }
                        }
                        ClientResponse::Panes(sessions)
                    }
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::CreatePane {
                    server_id,
                    working_dir,
                    workspace_name,
                    title,
                    runtime,
                    use_devcontainer,
                    aliases,
                    venv,
                    extra_args,
                    workspace_id,
                    tab_num,
                    cols,
                    rows,
                } => {
                    self.handle_create_pane(
                        server_id,
                        working_dir,
                        workspace_name,
                        title,
                        runtime,
                        use_devcontainer,
                        aliases,
                        venv,
                        extra_args,
                        workspace_id,
                        tab_num,
                        cols,
                        rows,
                        is_forwarded,
                    )
                    .await
                }
                ClientRequest::StopPane { pane_id } => {
                    self.handle_stop_pane(pane_id, is_forwarded).await
                }
                ClientRequest::ReadTerminal {
                    pane_id,
                    since_offset,
                    wait_ms,
                } => {
                    self.handle_read_terminal(pane_id, since_offset, wait_ms, is_forwarded)
                        .await
                }
                ClientRequest::WriteTerminal { pane_id, data } => {
                    self.handle_write_terminal(pane_id, data, is_forwarded)
                        .await
                }
                ClientRequest::ResizeTerminal {
                    pane_id,
                    cols,
                    rows,
                } => {
                    self.handle_resize_terminal(pane_id, cols, rows, is_forwarded)
                        .await
                }
                ClientRequest::ListPrs => match self.store.list_prs() {
                    Ok(prs) => ClientResponse::Prs(prs),
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::LinkPr {
                    repo,
                    number,
                    title,
                    branch,
                    workspace_id,
                    pane_id,
                } => self.handle_link_pr(repo, number, title, branch, workspace_id, pane_id),
                ClientRequest::SyncPrs { repo } => self.handle_sync_prs(repo).await,
                ClientRequest::ListCredentials => match self.credential_catalog_view() {
                    Ok(view) => {
                        self.refresh_dynamic_gh_token_and_sync(false).await;
                        ClientResponse::Credentials(view)
                    }
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::ToggleDynamicCredential { kind, enabled } => {
                    self.handle_toggle_dynamic_cred(kind, enabled).await
                }
                ClientRequest::RequestDynamicCredentialUse {
                    kind,
                    reason,
                    target_host,
                    timeout_secs,
                } => {
                    self.handle_request_dynamic_cred_use(
                        kind,
                        reason,
                        target_host,
                        timeout_secs.unwrap_or(60),
                    )
                    .await
                }
                ClientRequest::ListBots => {
                    match (self.store.list_bot_rules(), self.store.list_bot_runs(50)) {
                        (Ok(rules), Ok(runs)) => ClientResponse::Bots { rules, runs },
                        (Err(e), _) | (_, Err(e)) => err_resp("storage", e),
                    }
                }
                ClientRequest::UpsertBotRule { rule } => match self.store.upsert_bot_rule(&rule) {
                    Ok(()) => {
                        let _ = self.store.append_local_causal_event(
                            &self.node_id,
                            "bot_rule",
                            &rule.id,
                            &serde_json::to_string(&rule).unwrap_or_default(),
                        );
                        self.emit_event(
                            "bot.updated",
                            &rule.id,
                            format!("Saved bot rule '{}'", rule.name),
                            serde_json::json!({ "enabled": rule.enabled }),
                        );
                        ClientResponse::Ok {
                            message: format!("Saved bot rule {}", rule.id),
                        }
                    }
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::DeleteBotRule { rule_id } => {
                    match self.store.delete_bot_rule(&rule_id) {
                        Ok(removed) => {
                            self.record_audit("client", "bot.delete", &rule_id, "Deleted bot rule");
                            self.emit_event(
                                "bot.deleted",
                                &rule_id,
                                format!("Deleted bot rule {rule_id}"),
                                serde_json::json!({ "removed": removed }),
                            );
                            ClientResponse::Ok {
                                message: if removed {
                                    format!("Deleted bot rule {rule_id}")
                                } else {
                                    format!("Bot rule {rule_id} did not exist")
                                },
                            }
                        }
                        Err(e) => err_resp("storage", e),
                    }
                }
                ClientRequest::TriggerBotNow { rule_id } => self.handle_trigger_bot_now(rule_id),
                ClientRequest::ListApprovals => match self.store.list_approvals() {
                    Ok(items) => ClientResponse::Approvals(items),
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::ResolveApproval {
                    approval_id,
                    approved,
                    expected_version,
                } => match self
                    .store
                    .resolve_approval_cas(&approval_id, approved, expected_version)
                {
                    Ok(item) => {
                        if let Some(run_id) = item.bot_run_id.as_deref()
                            && let Ok(Some(mut run)) = self.store.get_bot_run(run_id)
                        {
                            run.status = if approved {
                                BotRunStatus::Succeeded
                            } else {
                                BotRunStatus::Failed
                            };
                            run.summary = format!(
                                "{} — {} by user",
                                run.summary,
                                if approved { "Approved" } else { "Rejected" }
                            );
                            run.finished_at = Some(Utc::now());
                            let _ = self.store.update_bot_run(&run);
                        }
                        let _ = self.store.append_local_causal_event(
                            &self.node_id,
                            "approval",
                            &item.id,
                            &serde_json::to_string(&item).unwrap_or_default(),
                        );
                        if let Some(tx) = self
                            .pending_approval_waiters
                            .lock()
                            .expect("pending_approval_waiters lock")
                            .remove(&approval_id)
                        {
                            let _ = tx.send(approved);
                        }
                        self.record_audit(
                            "client",
                            "approval.resolve",
                            &approval_id,
                            if approved { "approved" } else { "rejected" },
                        );
                        self.emit_event(
                            "approval.resolved",
                            &approval_id,
                            format!("Approval {approval_id} resolved"),
                            serde_json::json!({ "approved": approved }),
                        );
                        ClientResponse::Approval(item)
                    }
                    Err(e) => err_resp("conflict", e),
                },
                ClientRequest::HandoffWorkspace {
                    workspace_id,
                    target_server_id,
                    target_root_path,
                } => {
                    self.handle_handoff_workspace(workspace_id, target_server_id, target_root_path)
                        .await
                }
                ClientRequest::RemoteVerify {
                    workspace_id,
                    target_server_id,
                    command,
                } => {
                    self.handle_remote_verify(workspace_id, target_server_id, command)
                        .await
                }
                ClientRequest::PlanSelfEvolve {
                    idea,
                    agent: _,
                    target_server_id: _,
                } => self.handle_plan_self_evolve(idea),
                ClientRequest::LaunchSelfEvolve {
                    idea,
                    agent,
                    target_server_id,
                    agent_profile,
                } => {
                    self.handle_launch_self_evolve(idea, agent, target_server_id, agent_profile)
                        .await
                }
                ClientRequest::DeleteSelfEvolveWorktree { workspace_id } => {
                    self.handle_delete_self_evolve_worktree(workspace_id).await
                }
                ClientRequest::RememberNote {
                    workspace_name,
                    kind,
                    content,
                    tags,
                } => {
                    self.handle_remember_note(workspace_name, kind, content, tags)
                        .await
                }
                ClientRequest::RecallMemory {
                    workspace_name,
                    query,
                    limit,
                } => {
                    self.handle_recall_memory(workspace_name, query, limit.unwrap_or(10))
                        .await
                }
                ClientRequest::GetMemoryConfig => self.handle_get_memory_config(),
                ClientRequest::SetMemoryConfig { config } => self.handle_set_memory_config(config),
                ClientRequest::GetDotenvConfig => self.handle_get_dotenv_config(),
                ClientRequest::SaveDotenvConfig { config } => {
                    self.handle_save_dotenv_config(config).await
                }
                ClientRequest::SyncRemoteDotenv {
                    enabled,
                    vars,
                    generation,
                } => self.handle_sync_remote_dotenv(enabled, vars, generation),
                ClientRequest::ListAuditLog { limit } => match self.store.list_audit(limit) {
                    Ok(entries) => ClientResponse::AuditLog(entries),
                    Err(e) => err_resp("storage", e),
                },
                ClientRequest::CreateJoinToken => {
                    let token = self.mesh.create_join_token();
                    let mesh_addr = self.advertise_mesh_addr();
                    self.record_audit(
                        "client",
                        "mesh.join_token",
                        &self.node_id,
                        "Generated short-lived join token",
                    );
                    ClientResponse::JoinToken { token, mesh_addr }
                }
                ClientRequest::JoinPeer { peer_addr, token } => {
                    let caps = self
                        .store
                        .get_server("local")
                        .ok()
                        .flatten()
                        .map(|s| s.capabilities)
                        .unwrap_or_else(probe_local_capabilities);
                    match self.mesh.join_peer(&peer_addr, &token, caps).await {
                        Ok(merged) => {
                            self.trigger_pending_peer_auto_upgrades();
                            self.emit_event(
                                "mesh.peer_joined",
                                &peer_addr,
                                format!("Joined mesh peer {peer_addr} ({merged} peers synced)"),
                                serde_json::json!({ "merged": merged }),
                            );
                            ClientResponse::Ok {
                                message: format!(
                                    "Joined Mesh peer {peer_addr} (synced {merged} peer record(s))"
                                ),
                            }
                        }
                        Err(e) => err_resp("mesh_join", e),
                    }
                }
                ClientRequest::SyncMeshNow => match self.sync_mesh_and_refresh_caches().await {
                    Ok(report) => ClientResponse::MeshSync(report),
                    Err(e) => err_resp("mesh_sync", e),
                },
                ClientRequest::RenameServer {
                    server_id,
                    display_name,
                } => self.handle_rename_server(server_id, display_name),
                ClientRequest::ListTeams => self.handle_list_teams(),
                ClientRequest::CreateTeam {
                    name,
                    description,
                    members,
                } => self.handle_create_team(name, description, members),
                ClientRequest::UpdateTeam {
                    team_id,
                    name,
                    description,
                    handoff_generation,
                    active_group_id,
                    require_chain_approval,
                } => self.handle_update_team(
                    team_id,
                    name,
                    description,
                    handoff_generation,
                    active_group_id,
                    require_chain_approval,
                ),
                ClientRequest::DeleteTeam { team_id } => self.handle_delete_team(team_id),
                ClientRequest::AddTeamMember { team_id, member } => {
                    self.handle_add_team_member(team_id, member)
                }
                ClientRequest::RemoveTeamMember {
                    team_id,
                    workspace_id,
                    pane_id,
                } => self.handle_remove_team_member(team_id, workspace_id, pane_id),
                ClientRequest::ListTeamMessages {
                    team_id,
                    limit,
                    before_ms,
                } => self.handle_list_team_messages(team_id, limit, before_ms),
                ClientRequest::SendTeamMessage {
                    team_id,
                    body,
                    mentions,
                    author,
                    reply_to_message_id,
                    hop_depth,
                } => {
                    self.handle_send_team_message(
                        team_id,
                        body,
                        mentions,
                        author,
                        reply_to_message_id,
                        hop_depth,
                    )
                    .await
                }
                ClientRequest::CancelTeamDispatch {
                    dispatch_id,
                    interrupt_and_send,
                } => {
                    self.handle_cancel_team_dispatch(dispatch_id, interrupt_and_send)
                        .await
                }
                ClientRequest::SetIncompatiblePolicy {
                    ignore_incompatible,
                } => {
                    self.ignore_incompatible_policy
                        .store(ignore_incompatible, Ordering::Relaxed);
                    ClientResponse::IncompatibleEntities(self.incompatible_report())
                }
                ClientRequest::CleanupIncompatibleRunner { pane_id } => {
                    self.handle_cleanup_incompatible_runner(pane_id).await
                }
                ClientRequest::ForgetIncompatiblePeer { node_id } => {
                    self.handle_forget_incompatible_peer(node_id)
                }
                ClientRequest::EnqueuePaneContext {
                    pane_id,
                    context,
                    source,
                } => {
                    if !is_forwarded
                        && let Ok(Some(sess)) = self.store.get_pane(&pane_id)
                        && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id)
                    {
                        return self
                            .forward_request_to_peer(
                                &peer_addr,
                                ClientRequest::EnqueuePaneContext {
                                    pane_id,
                                    context,
                                    source,
                                },
                            )
                            .await;
                    }
                    self.agent_control
                        .enqueue_context(&pane_id, context, source);
                    ClientResponse::Ok {
                        message: format!("queued additionalContext for {pane_id}"),
                    }
                }
                ClientRequest::MarkPaneRead { pane_id } => {
                    if let Ok(Some(mut sess)) = self.store.get_pane(&pane_id) {
                        if !is_forwarded
                            && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id)
                        {
                            return self
                                .forward_request_to_peer(
                                    &peer_addr,
                                    ClientRequest::MarkPaneRead { pane_id },
                                )
                                .await;
                        }
                        if sess.unread_completed {
                            sess.unread_completed = false;
                            sess.updated_at = Utc::now();
                            sess.version = sess.version.saturating_add(1);
                            let _ = self.store.upsert_pane(&sess);
                        }
                    }
                    ClientResponse::Ok {
                        message: format!("marked {pane_id} read"),
                    }
                }
                ClientRequest::GetAgentDiagnostics => {
                    let local_sessions: Vec<PaneRecord> = self
                        .store
                        .list_panes()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|s| {
                            self.is_local_server_id(&s.server_id) && !self.is_pane_isolated(s)
                        })
                        .collect();
                    let endpoint_active = self.has_active_runner_bridge();
                    ClientResponse::AgentDiagnostics(
                        self.agent_control
                            .snapshot_diagnostics(&local_sessions, endpoint_active),
                    )
                }
                ClientRequest::BackupDatabase { destination } => {
                    let dest_path = PathBuf::from(&destination);
                    match self.store.checkpoint_and_backup(&dest_path) {
                        Ok(written) => ClientResponse::DatabaseBackedUp {
                            path: written.to_string_lossy().to_string(),
                        },
                        Err(e) => ClientResponse::Error {
                            code: "backup_failed".into(),
                            message: format!(
                                "failed to checkpoint & back up database to {}: {e}",
                                dest_path.display()
                            ),
                        },
                    }
                }
                ClientRequest::Subscribe { .. } | ClientRequest::UpdateSubscription { .. } => {
                    ClientResponse::Error {
                        code: "streaming_handled_by_transport".into(),
                        message: "Subscribe must be handled at the stream loop".into(),
                    }
                }
            }
        })
    }

    fn handle_get_status(&self) -> ClientResponse {
        let servers: Vec<ServerRecord> = self
            .store
            .list_servers()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !self.is_server_isolated(&s.id, s.node_id.as_deref()))
            .collect();
        let online_servers = servers
            .iter()
            .filter(|s| s.status == ServerStatus::Online)
            .count();
        let sessions: Vec<PaneRecord> = self
            .store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !self.is_pane_isolated(s))
            .collect();
        let active_panes = sessions
            .iter()
            .filter(|s| {
                matches!(
                    s.status,
                    PaneStatus::Running | PaneStatus::Starting | PaneStatus::NeedsApproval
                )
            })
            .count();
        let pending_approvals = self
            .store
            .list_approvals()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.status == ApprovalStatus::Pending)
            .count();

        let (executable_path, build_mtime) = std::env::current_exe()
            .ok()
            .map(|p| {
                let mtime = std::fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .ok()
                    .map(DateTime::<Utc>::from);
                (Some(p.to_string_lossy().to_string()), mtime)
            })
            .unwrap_or((None, None));

        let incompat = self.incompatible_report();
        let server_slug = self.local_server_slug();

        ClientResponse::Status(DaemonStatus {
            node_id: self.node_id.clone(),
            server_slug,
            daemon_version: DAEMON_VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION,
            pid: std::process::id(),
            sandbox_mode: self.config.sandbox_mode,
            ipc_endpoint: self.config.ipc_endpoint.clone(),
            mesh_listen_addr: self.mesh.mesh_addr(),
            mesh_tls: self.mesh.mesh_addr().is_some(),
            online_servers,
            total_servers: servers.len(),
            active_panes,
            pending_approvals,
            started_at: self.started_at,
            executable_path,
            build_mtime,
            incompatible_count: incompat.total_count(),
            ignore_incompatible: incompat.ignore_incompatible,
            instance_id: self.instance_id.clone(),
            current_revision: self.current_revision(),
        })
    }

    /// Readable lowercase canonical slug (`[a-z0-9._-]`) for this local server.
    /// Reflects persisted rename / adder-assigned canonical name, `config.node_name`,
    /// or the local machine's hostname slug. `self.node_id` remains the internal Mesh identity.
    pub(crate) fn local_server_slug(&self) -> String {
        self.mesh.local_server_slug()
    }

    /// Resolve the desired canonical slug to push to a remote server during Setup/Bootstrap.
    fn desired_slug_for_server(&self, server_id: &str) -> Option<String> {
        let srv = self.store.get_server(server_id).ok().flatten();
        let candidate = srv
            .as_ref()
            .and_then(|s| s.server_slug.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(server_id);
        let slug = tmate_domain::normalize_server_id(candidate);
        if slug.is_empty() || tmate_domain::is_reserved_server_name(&slug) {
            None
        } else {
            Some(slug)
        }
    }

    /// Resolve the human-readable `server_slug` for any `server_id` (local `node-*` / `"local"`
    /// -> `local_server_slug()`, remote -> matching `ServerRecord` slug).
    pub(crate) fn display_server_slug(&self, server_id: &str) -> String {
        let servers = self.store.list_servers().unwrap_or_default();
        let local_slug = self.local_server_slug();
        tmate_domain::format_display_server_id(server_id, &local_slug, &self.node_id, &servers)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_add_custom_server(
        &self,
        id: String,
        _display_name: String,
        hostname: String,
        user: Option<String>,
        port: Option<u16>,
        identity_file: Option<String>,
        default_workspace_root: Option<String>,
    ) -> ClientResponse {
        let raw_id = id.trim().to_string();
        let clean_id = tmate_domain::normalize_server_id(&raw_id);
        if clean_id.is_empty() {
            return ClientResponse::Error {
                code: "invalid_arg".into(),
                message: "server id must not be empty".into(),
            };
        }

        // Enforce uniqueness against all other known servers (auto-suffix `-2`, `-3`, ...).
        let occupied: std::collections::HashSet<String> = self
            .store
            .list_servers()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.id != clean_id)
            .flat_map(|s| {
                let mut names = Vec::new();
                if let Some(slug) = s.server_slug.filter(|v| !v.is_empty()) {
                    names.push(slug);
                }
                if s.id != "local" && !s.id.starts_with("node-") {
                    names.push(s.id);
                }
                names
            })
            .chain(std::iter::once(self.local_server_slug()))
            .collect();
        let unique_id = tmate_domain::allocate_unique_server_name(
            &clean_id,
            occupied.iter().map(String::as_str),
        );

        let servers_toml = self.config.config_dir.join("servers.toml");
        let mut file = load_custom_servers(&servers_toml).unwrap_or_default();
        file.servers
            .retain(|s| tmate_domain::normalize_server_id(&s.id) != unique_id);
        let entry = CustomServerEntry {
            id: unique_id.clone(),
            display_name: unique_id.clone(),
            hostname: hostname.clone(),
            user: user.clone(),
            port,
            identity_file: identity_file.clone(),
            default_workspace_root: default_workspace_root.clone(),
            path_aliases: Vec::new(),
            local_venvs: Vec::new(),
        };
        file.servers.push(entry.clone());
        if let Err(e) = save_custom_servers(&servers_toml, &file) {
            return err_resp("config_write", e);
        }

        let rec = ServerRecord {
            id: entry.id.clone(),
            node_id: None,
            server_slug: Some(entry.id.clone()),
            server_slug_claimed: false,
            name_updated_at_ms: 0,
            display_name: entry.id.clone(),
            source: ServerSource::Custom,
            status: ServerStatus::NotInitialized,
            ssh: Some(SshEndpoint {
                host_alias: raw_id,
                hostname,
                user,
                port,
                identity_file,
                proxy_jump: None,
            }),
            mesh_addr: None,
            daemon_version: None,
            default_workspace_root,
            capabilities: Default::default(),
            path_aliases: Vec::new(),
            local_venvs: Vec::new(),
            last_seen_at: None,
            is_local_alias: false,
        };
        if let Err(e) = self.store.upsert_server(&rec) {
            return err_resp("storage", e);
        }
        self.record_audit(
            "client",
            "server.add_custom",
            &rec.id,
            "Saved custom server to Teammate servers.toml",
        );
        self.emit_event(
            "server.added",
            &rec.id,
            format!("Added custom server {}", rec.id),
            serde_json::json!({ "source": "custom" }),
        );
        ClientResponse::Server(Box::new(rec))
    }

    /// Explicitly forget a server record (e.g. a stale self-identity Mesh peer ghost, or a
    /// no-longer-wanted custom/SSH-discovered entry). For a `Custom` record this also removes it
    /// Remove a server: best-effort shut down all Teammate processes & workspace state on the
    /// remote host (via SSH teardown when an SSH endpoint is known, or via Mesh `StopSession`
    /// fallback for pure Mesh peers), purge all local workspace/session records and counters for
    /// that server, and remove it from `servers.toml` if custom. `local` can never be removed.
    async fn handle_remove_server(&self, server_id: String) -> ClientResponse {
        if server_id == "local" {
            return ClientResponse::Error {
                code: "invalid_arg".into(),
                message: "the 'local' server cannot be removed".into(),
            };
        }
        let Some(srv) = self.resolve_server(&server_id) else {
            let label = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("server {label} not found"),
            };
        };
        let server_id = srv.id.clone();

        // Tombstone this peer immediately (before remote teardown) so any in-flight
        // `sync_all_peers()` or incoming `GossipPeers` during the remote daemon's 250ms exit
        // window cannot resurrect `server_id` or materialize its raw hostname alias.
        self.mesh
            .forget_peer(&server_id, srv.node_id.as_deref(), srv.mesh_addr.as_deref());

        // 1. Best-effort remote teardown:
        //    Priority A: Mesh `TeardownNode` (gracefully terminates all remote workspaces/runners,
        //                purges remote workspace/session DB state, and exits remote `tmated`).
        //    Priority B: SSH teardown fallback (when Mesh is unreachable or peer is an N-1 daemon
        //                without `TeardownNode`).
        //    Priority C: Mesh `StopSession` per running session (pure MeshPeer N-1 without SSH).
        let is_self_node = srv.node_id.as_deref() == Some(self.node_id.as_str());
        let mut remote_torn_down = false;
        let mut remote_note = String::new();

        if !is_self_node && let Some(peer_addr) = self.peer_mesh_addr(&server_id) {
            match tokio::time::timeout(
                std::time::Duration::from_secs(6),
                self.forward_request_to_peer(&peer_addr, ClientRequest::TeardownNode),
            )
            .await
            {
                Ok(ClientResponse::Ok { message }) => {
                    remote_torn_down = true;
                    remote_note = format!("mesh teardown ok ({message})");
                }
                Ok(ClientResponse::Error { message, .. }) => {
                    tracing::info!(
                        server_id = %server_id,
                        error = %message,
                        "mesh TeardownNode unsupported/failed, trying fallback"
                    );
                    remote_note = format!("mesh teardown failed ({message})");
                }
                Ok(_) => {
                    remote_note = "mesh teardown unexpected response".to_string();
                }
                Err(_) => {
                    remote_note = "mesh teardown timed out".to_string();
                }
            }
        }

        if !remote_torn_down && let Some(ssh) = srv.ssh.clone() {
            let sid = server_id.clone();
            match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::task::spawn_blocking(move || {
                    tmate_ssh_bootstrap::teardown_remote_server(&sid, &ssh, 8)
                }),
            )
            .await
            {
                Ok(Ok(Ok(_))) => {
                    remote_torn_down = true;
                    remote_note = "ssh fallback: remote processes stopped & state cleared".into();
                }
                Ok(Ok(Err(e))) => {
                    tracing::warn!(server_id = %server_id, error = %e, "remote SSH teardown skipped/failed");
                    remote_note = format!("ssh fallback skipped ({e})");
                }
                Ok(Err(e)) => remote_note = format!("ssh fallback task error ({e})"),
                Err(_) => remote_note = "ssh fallback timed out".to_string(),
            }
        }

        if !remote_torn_down
            && !is_self_node
            && let Some(peer_addr) = self.peer_mesh_addr(&server_id)
        {
            let mut stopped = 0usize;
            if let Ok(sessions) = self.store.list_panes() {
                for sess in sessions.into_iter().filter(|s| {
                    s.server_id == server_id
                        && matches!(s.status, PaneStatus::Running | PaneStatus::Starting)
                }) {
                    if let Ok(ClientResponse::Pane(_) | ClientResponse::Ok { .. }) =
                        tokio::time::timeout(
                            std::time::Duration::from_secs(3),
                            self.forward_request_to_peer(
                                &peer_addr,
                                ClientRequest::StopPane { pane_id: sess.id },
                            ),
                        )
                        .await
                    {
                        stopped += 1;
                    }
                }
            }
            remote_note = format!("mesh N-1 fallback: stopped {stopped} remote pane(s)");
        }

        if remote_note.is_empty() {
            remote_note = "offline/unconfigured (local cleanup only)".to_string();
        }

        if srv.source == ServerSource::Custom {
            let servers_toml = self.config.config_dir.join("servers.toml");
            if let Ok(mut file) = load_custom_servers(&servers_toml) {
                file.servers.retain(|s| s.id != server_id);
                let _ = save_custom_servers(&servers_toml, &file);
            }
        }
        let (mut ws_deleted, mut panes_deleted) = match self.store.purge_server_state(&server_id) {
            Ok(counts) => counts,
            Err(e) => return err_resp("storage", e),
        };
        // Also purge any duplicate sibling MeshPeer rows pointing to the same physical node
        // (e.g. an unlinked hostname alias like `jf-aifw2` alongside SSH alias `dvt02`).
        if let Ok(all_servers) = self.store.list_servers() {
            for dup in all_servers {
                if dup.id == "local" || dup.id == server_id || dup.source != ServerSource::MeshPeer
                {
                    continue;
                }
                let same_node = srv.node_id.is_some() && dup.node_id == srv.node_id;
                let same_addr = srv.mesh_addr.is_some() && dup.mesh_addr == srv.mesh_addr;
                if same_node || same_addr {
                    self.mesh.forget_peer(
                        &dup.id,
                        dup.node_id.as_deref(),
                        dup.mesh_addr.as_deref(),
                    );
                    if let Ok((w, p)) = self.store.purge_server_state(&dup.id) {
                        ws_deleted += w;
                        panes_deleted += p;
                    }
                }
            }
        }
        let server_label = self.display_server_slug(&server_id);
        let summary = format!(
            "Removed server {server_label} (cleaned {ws_deleted} workspaces, {panes_deleted} panes; {remote_note})"
        );
        self.record_audit("client", "server.removed", &server_id, &summary);
        self.emit_event(
            "server.removed",
            &server_id,
            summary.clone(),
            serde_json::json!({
                "workspaces_deleted": ws_deleted,
                "panes_deleted": panes_deleted,
                "remote_note": remote_note,
            }),
        );
        ClientResponse::Ok { message: summary }
    }

    /// Gracefully tear down this daemon when requested by a peer removing this server:
    /// 1) Terminate all local `tmate-runner` processes and inline PTY hosts.
    /// 2) Remove runner descriptor files under `<data_dir>/runners`.
    /// 3) Purge all workspaces, panes, and hierarchy counters from SQLite.
    /// 4) Schedule `tmated` process exit shortly after replying `ClientResponse::Ok`.
    async fn handle_teardown_node(&self) -> ClientResponse {
        let mut stopped_runners = 0usize;
        if let Ok(panes) = self.store.list_panes() {
            for pane in panes {
                if let Some(endpoint) = pane.runner_socket.as_deref()
                    && tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        send_runner_request(endpoint, &RunnerRequest::Terminate),
                    )
                    .await
                    .is_ok()
                {
                    stopped_runners += 1;
                }
            }
        }

        // Remove any lingering runner descriptor files and sockets under <data_dir>/runners.
        let runners_dir = self.config.data_dir.join("runners");
        if runners_dir.exists() {
            let _ = std::fs::remove_dir_all(&runners_dir);
        }

        let (ws_deleted, panes_deleted) = self
            .store
            .purge_all_workspaces_and_panes()
            .unwrap_or((0, 0));

        let msg = format!(
            "stopped {} runner(s), purged {} workspaces & {} panes; exiting",
            stopped_runners, ws_deleted, panes_deleted
        );
        tracing::info!(%msg, "received TeardownNode; scheduling daemon exit");

        let ipc_path = self.config.ipc_endpoint.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            #[cfg(unix)]
            {
                let _ = std::fs::remove_file(&ipc_path);
            }
            let _ = ipc_path;
            std::process::exit(0);
        });

        ClientResponse::Ok { message: msg }
    }

    fn handle_set_server_aliases(
        &self,
        server_id: String,
        path_aliases: Vec<PathAlias>,
        local_venvs: Vec<LocalVenv>,
    ) -> ClientResponse {
        let Some(mut srv) = self.resolve_server(&server_id) else {
            let label = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("server {label} not found"),
            };
        };
        let server_id = srv.id.clone();
        srv.path_aliases = path_aliases.clone();
        srv.local_venvs = local_venvs.clone();
        if let Err(e) = self.store.upsert_server(&srv) {
            return err_resp("storage", e);
        }
        // Mirror aliases into Teammate servers.toml if custom
        let servers_toml = self.config.config_dir.join("servers.toml");
        if let Ok(mut file) = load_custom_servers(&servers_toml)
            && let Some(entry) = file.servers.iter_mut().find(|s| s.id == server_id)
        {
            entry.path_aliases = path_aliases;
            entry.local_venvs = local_venvs;
            let _ = save_custom_servers(&servers_toml, &file);
        }
        self.emit_event(
            "server.aliases_updated",
            &server_id,
            format!("Updated server-local path aliases/venvs for {server_id}"),
            serde_json::json!({}),
        );
        ClientResponse::Server(Box::new(srv))
    }

    fn handle_probe_local(&self) -> ClientResponse {
        let caps = probe_local_capabilities();
        let Ok(Some(mut local)) = self.store.get_server("local") else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: "local server record missing".into(),
            };
        };
        local.capabilities = caps;
        local.last_seen_at = Some(Utc::now());
        if let Err(e) = self.store.upsert_server(&local) {
            return err_resp("storage", e);
        }
        self.emit_event(
            "server.probed",
            "local",
            "Re-probed local server capabilities",
            serde_json::json!({}),
        );
        ClientResponse::Server(Box::new(local))
    }

    async fn handle_probe_remote_ssh(&self, server_id: String) -> ClientResponse {
        let ssh = self
            .store
            .get_server(&server_id)
            .ok()
            .flatten()
            .and_then(|s| s.ssh);
        let sid = server_id.clone();
        let probe =
            tokio::task::spawn_blocking(move || probe_remote_ssh_host(&sid, ssh.as_ref(), 6)).await;
        match probe {
            Ok(p) => {
                self.emit_event(
                    "server.ssh_probed",
                    &p.server_id,
                    p.detail.clone(),
                    serde_json::json!({
                        "reachable": p.reachable,
                        "os": p.detected_os,
                        "arch": p.detected_arch
                    }),
                );
                ClientResponse::RemoteSshProbe(RemoteSshProbeResult {
                    server_id: p.server_id,
                    ssh_target: p.ssh_target,
                    reachable: p.reachable,
                    detected_os: p.detected_os,
                    detected_arch: p.detected_arch,
                    hostname: p.hostname,
                    tmated_installed: p.tmated_installed,
                    tmate_installed: p.tmate_installed,
                    detail: p.detail,
                })
            }
            Err(e) => err_resp("ssh_probe_join", e),
        }
    }

    /// Return a peer-reachable `ip:port` for this daemon's Mesh listener.
    /// When bound to `0.0.0.0` (or loopback outside sandbox), probes the host's primary outbound
    /// LAN IPv4 via a non-sending UDP socket so remote servers can connect back.
    fn advertise_mesh_addr(&self) -> String {
        let raw = self
            .mesh
            .mesh_addr()
            .unwrap_or_else(|| self.config.mesh_listen_addr.clone());
        if self.config.sandbox_mode {
            return raw;
        }
        if let Ok(sock_addr) = raw.parse::<std::net::SocketAddr>()
            && (sock_addr.ip().is_unspecified() || sock_addr.ip().is_loopback())
            && let Some(lan_ip) = detect_primary_lan_ipv4()
        {
            return format!("{lan_ip}:{}", sock_addr.port());
        }
        raw
    }

    async fn handle_push_local_bootstrap(&self, server_id: String) -> ClientResponse {
        let ssh = self
            .store
            .get_server(&server_id)
            .ok()
            .flatten()
            .and_then(|s| s.ssh);
        let token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let peer_addr = self.advertise_mesh_addr();
        let plan = build_github_release_plan(
            &server_id,
            ssh.as_ref(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            "local-dev",
            &peer_addr,
            &token,
        );

        let local_bins = find_local_server_binaries();
        if local_bins.is_empty() {
            return err_resp(
                "missing_binaries",
                "Could not locate local tmated / tmate-runner / tmate binaries to push.",
            );
        }

        let peer_addr_clone = peer_addr.clone();
        let token_clone = token.clone();
        let res = tokio::task::spawn_blocking(move || {
            execute_remote_local_binary_bootstrap(
                ssh.as_ref(),
                plan,
                &local_bins,
                &peer_addr_clone,
                &token_clone,
                15,
            )
        })
        .await;

        match res {
            Ok(outcome) => {
                if outcome.succeeded {
                    let _ = self.sync_mesh_and_refresh_caches().await;
                }
                self.record_audit(
                    "client",
                    "server.bootstrap_local_scp",
                    &outcome.plan.server_id,
                    if outcome.succeeded {
                        "succeeded"
                    } else {
                        "failed"
                    },
                );
                ClientResponse::BootstrapOutcome(RemoteBootstrapOutcome {
                    succeeded: outcome.succeeded,
                    fallback_required: outcome.fallback_required,
                    stdout: outcome.stdout,
                    stderr: outcome.stderr,
                    plan: BootstrapPlanSummary {
                        server_id: outcome.plan.server_id,
                        target_os: outcome.plan.target_os,
                        target_arch: outcome.plan.target_arch,
                        release_tag: outcome.plan.release_tag,
                        archive_url: outcome.plan.archive_url,
                        checksums_url: outcome.plan.checksums_url,
                        auto_ssh_command: outcome.plan.auto_ssh_command,
                        manual_desktop_scp_commands: outcome.plan.manual_desktop_scp_commands,
                        manual_direct_commands: outcome.plan.manual_direct_commands,
                    },
                })
            }
            Err(e) => err_resp("bootstrap_join", e),
        }
    }

    fn resolve_install_bin_dir(&self) -> PathBuf {
        if is_real_daemon_process()
            && let Some(parent) = initial_current_exe().and_then(Path::parent)
        {
            let parent_str = parent.to_string_lossy();
            let is_cargo_target = parent_str.ends_with("/target/debug")
                || parent_str.ends_with("/target/release")
                || parent_str.ends_with("\\target\\debug")
                || parent_str.ends_with("\\target\\release");
            if !is_cargo_target && parent.is_dir() {
                return parent.to_path_buf();
            }
        }
        if self.config.sandbox_mode {
            return self.config.data_dir.join("bin");
        }
        dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(".local")
            .join("bin")
    }

    fn discover_upgrade_source_binaries(
        &self,
        local_bin_dir: Option<&str>,
        include_desktop: bool,
    ) -> Result<(PathBuf, Vec<(String, PathBuf)>), String> {
        let mut names: Vec<&str> = if cfg!(windows) {
            vec!["tmated.exe", "tmate-runner.exe", "tmate.exe"]
        } else {
            vec!["tmated", "tmate-runner", "tmate"]
        };
        if include_desktop {
            names.push(if cfg!(windows) {
                "tmate-desktop.exe"
            } else {
                "tmate-desktop"
            });
        }
        let tmated_name = names[0];

        let chosen_dir = if let Some(explicit) = local_bin_dir.filter(|s| !s.trim().is_empty()) {
            let p = PathBuf::from(explicit.trim());
            if !p.join(tmated_name).is_file() {
                return Err(format!(
                    "No `{tmated_name}` found in specified directory {}",
                    p.display()
                ));
            }
            p
        } else {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(repo) = &self.config.repo_root_hint {
                candidates.push(repo.join("target").join("release"));
            }
            if let Ok(cwd) = std::env::current_dir() {
                candidates.push(cwd.join("target").join("release"));
            }
            if let Ok(exe) = std::env::current_exe()
                && let Some(parent) = exe.parent()
            {
                candidates.push(parent.to_path_buf());
            }
            if let Some(home) = dirs::home_dir() {
                candidates.push(home.join(".local").join("bin"));
            }
            let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
            for dir in candidates {
                let bin = dir.join(tmated_name);
                if let Ok(meta) = std::fs::metadata(&bin)
                    && meta.is_file()
                {
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    if best.as_ref().is_none_or(|(b_t, _)| mtime > *b_t) {
                        best = Some((mtime, dir));
                    }
                }
            }
            match best {
                Some((_, dir)) => dir,
                None => {
                    return Err(format!(
                        "Could not locate local `{tmated_name}` binary in target/release or ~/.local/bin"
                    ));
                }
            }
        };

        let mut found = Vec::new();
        for name in names {
            let p = chosen_dir.join(name);
            if p.is_file() {
                found.push((name.to_string(), p));
            }
        }
        if found.is_empty() {
            return Err(format!(
                "No Teammate binaries found in {}",
                chosen_dir.display()
            ));
        }
        Ok((chosen_dir, found))
    }

    fn backup_db_before_upgrade(&self) -> Option<PathBuf> {
        let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
        let backup_path = self
            .config
            .data_dir
            .join("backups")
            .join(format!("tmated-pre-upgrade-{ts}.db"));
        match self.store.checkpoint_and_backup(&backup_path) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("pre-upgrade SQLite backup skipped: {e}");
                None
            }
        }
    }

    pub fn write_daemon_ready_marker(&self) {
        let ready_path = self.config.data_dir.join("daemon-ready.json");
        let tmp_path = self
            .config
            .data_dir
            .join(format!(".daemon-ready.{}.tmp", std::process::id()));
        let payload = serde_json::json!({
            "pid": std::process::id(),
            "app_version": DAEMON_VERSION,
            "started_at": Utc::now().to_rfc3339(),
        });
        if let Ok(bytes) = serde_json::to_vec(&payload)
            && std::fs::write(&tmp_path, bytes).is_ok()
        {
            let _ = std::fs::rename(&tmp_path, &ready_path);
        }
    }

    fn upgrade_result_path(&self) -> PathBuf {
        self.config.data_dir.join("upgrade-result.json")
    }

    fn write_upgrade_result(&self, rec: &UpgradeResultRecord) {
        let path = self.upgrade_result_path();
        let tmp = self
            .config
            .data_dir
            .join(format!(".upgrade-result.{}.tmp", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec_pretty(rec)
            && std::fs::write(&tmp, bytes).is_ok()
        {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    fn read_upgrade_result(&self) -> Option<UpgradeResultRecord> {
        let bytes = std::fs::read(self.upgrade_result_path()).ok()?;
        let clean = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        serde_json::from_slice(clean).ok()
    }

    fn resolve_peer_mesh_addr(&self, target: &str) -> Option<(String, String)> {
        if let Some(p) = self
            .mesh
            .list_incompatible_peers()
            .into_iter()
            .find(|p| p.server_id == target || p.display_name == target || p.node_id == target)
        {
            return Some((p.display_name, p.mesh_addr));
        }
        self.store.list_servers().ok().and_then(|list| {
            list.into_iter()
                .find(|s| {
                    s.id == target
                        || s.server_slug.as_deref() == Some(target)
                        || s.display_name == target
                        || s.node_id.as_deref() == Some(target)
                })
                .and_then(|s| {
                    let name = s.server_slug.unwrap_or(s.display_name);
                    s.mesh_addr.map(|addr| (name, addr))
                })
        })
    }

    fn perform_local_rollback(&self) -> Result<(Vec<String>, String), String> {
        let install_dir = self.resolve_install_bin_dir();
        let entries = std::fs::read_dir(&install_dir)
            .map_err(|e| format!("cannot read install dir {}: {e}", install_dir.display()))?;
        let mut prev_files: Vec<(String, PathBuf, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if let Some(orig_owned) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".prev"))
                .filter(|orig| is_allowed_upgrade_binary(orig))
                .map(ToOwned::to_owned)
            {
                let dst = install_dir.join(&orig_owned);
                prev_files.push((orig_owned, path, dst));
            }
        }
        if prev_files.is_empty() {
            return Err(format!(
                "No *.prev binaries found in {} to roll back to",
                install_dir.display()
            ));
        }

        // Bind rollback strictly to the exact DB backup recorded for the last upgrade;
        // never scan `backups/` with `.max()` and NEVER overwrite the live open WAL DB in-process.
        let recorded_upgrade = self.read_upgrade_result();
        let recorded_db_backup: Option<PathBuf> = match recorded_upgrade
            .as_ref()
            .and_then(|r| r.db_backup_path.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            Some(bak_str) => {
                let bak_path = PathBuf::from(bak_str);
                if !bak_path.is_file() {
                    return Err(format!(
                        "Recorded pre-upgrade DB backup '{}' is missing; refusing rollback",
                        bak_path.display()
                    ));
                }
                if let Some(rec) = recorded_upgrade.as_ref()
                    && let Ok(started) = chrono::DateTime::parse_from_rfc3339(&rec.started_at)
                    && let Ok(meta) = std::fs::metadata(&bak_path)
                    && let Ok(mtime) = meta.modified()
                {
                    let mtime_dt: chrono::DateTime<Utc> = mtime.into();
                    let boundary = started.with_timezone(&Utc) - chrono::Duration::seconds(120);
                    if mtime_dt < boundary {
                        return Err(format!(
                            "Recorded DB backup '{}' predates the last upgrade boundary ({}); refusing automatic DB rollback",
                            bak_path.display(),
                            rec.started_at
                        ));
                    }
                }
                Some(bak_path)
            }
            None => None,
        };

        let restored_names: Vec<String> = prev_files.iter().map(|(n, _, _)| n.clone()).collect();
        let daemon_name = if cfg!(windows) {
            "tmated.exe"
        } else {
            "tmated"
        };
        let is_real_daemon = is_real_daemon_process();

        let now = Utc::now().to_rfc3339();
        if is_real_daemon {
            let tmated_bin = install_dir.join(daemon_name);
            let msg = format!(
                "Scheduled detached rollback for {} binary(ies) ({}){}",
                restored_names.len(),
                restored_names.join(", "),
                if recorded_db_backup.is_some() {
                    " + recorded DB backup"
                } else {
                    ""
                }
            );
            self.write_upgrade_result(&UpgradeResultRecord {
                target: "local".to_string(),
                phase: "rolling_back".to_string(),
                result: "pending".to_string(),
                rolled_back: false,
                previous_version: Some(DAEMON_VERSION.to_string()),
                target_version: recorded_upgrade
                    .as_ref()
                    .and_then(|r| r.previous_version.clone()),
                message: msg.clone(),
                started_at: now,
                completed_at: None,
                db_backup_path: recorded_db_backup
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string()),
                swapped_binaries: restored_names.clone(),
            });
            self.schedule_detached_rollback(
                tmated_bin,
                install_dir,
                restored_names.clone(),
                recorded_db_backup,
                recorded_upgrade
                    .as_ref()
                    .and_then(|r| r.previous_version.clone()),
            );
            return Ok((restored_names, msg));
        }

        // In-process test harness path (not a real `tmated` process): restore `*.prev` binaries
        // without touching the live open SQLite WAL DB.
        for (orig_name, prev_path, dst_path) in prev_files {
            #[cfg(windows)]
            {
                if dst_path.exists() {
                    let parked = install_dir
                        .join(format!(".{orig_name}.rollback-old.{}", std::process::id()));
                    let _ = std::fs::remove_file(&parked);
                    std::fs::rename(&dst_path, &parked).map_err(|e| {
                        format!("failed to park running '{orig_name}' for rollback: {e}")
                    })?;
                }
            }
            std::fs::rename(&prev_path, &dst_path)
                .or_else(|_| std::fs::copy(&prev_path, &dst_path).map(|_| ()))
                .map_err(|e| format!("failed to restore '{orig_name}' from .prev: {e}"))?;
        }

        let msg = format!(
            "Restored {} binary(ies) from *.prev ({}) and scheduled restart",
            restored_names.len(),
            restored_names.join(", ")
        );
        self.write_upgrade_result(&UpgradeResultRecord {
            target: "local".to_string(),
            phase: "rolled_back".to_string(),
            result: "rolled_back".to_string(),
            rolled_back: true,
            previous_version: Some(DAEMON_VERSION.to_string()),
            target_version: recorded_upgrade
                .as_ref()
                .and_then(|r| r.previous_version.clone()),
            message: msg.clone(),
            started_at: now.clone(),
            completed_at: Some(now),
            db_backup_path: recorded_db_backup
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
            swapped_binaries: restored_names.clone(),
        });
        Ok((restored_names, msg))
    }

    fn collect_local_diagnostics(
        &self,
        tail_lines: Option<u32>,
    ) -> (u64, Option<String>, Vec<String>) {
        let uptime_secs = (Utc::now() - self.started_at).num_seconds().max(0) as u64;
        let last_upgrade = self
            .read_upgrade_result()
            .map(|r| format!("{}/{}: {}", r.phase, r.result, r.message));
        let limit = tail_lines.unwrap_or(100).clamp(1, 500) as usize;
        let log_candidates = [
            self.config.data_dir.join("tmated.log"),
            self.config.data_dir.join("logs").join("tmated.log"),
        ];
        let mut lines = Vec::new();
        for path in log_candidates {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let all: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
                let start = all.len().saturating_sub(limit);
                lines = all[start..].to_vec();
                break;
            }
        }
        (uptime_secs, last_upgrade, lines)
    }

    async fn handle_l0_upgrade_status(&self, server_id: Option<&str>) -> L0Response {
        let target = server_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
        if let Some(remote) = target {
            let Some((canonical, addr)) = self.resolve_peer_mesh_addr(remote) else {
                return L0Response::Error {
                    code: "server_not_found".to_string(),
                    message: format!("Server '{remote}' has no reachable Mesh address"),
                };
            };
            let req_id = format!(
                "upg-st-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
            return match self
                .mesh
                .send_frame(
                    &addr,
                    &MeshFrame::ControlUpgradeStatus { request_id: req_id },
                )
                .await
            {
                Ok(MeshFrame::ControlUpgradeStatusAck {
                    accepted: true,
                    has_record,
                    phase,
                    result,
                    rolled_back,
                    previous_version,
                    target_version,
                    message,
                    started_at,
                    completed_at,
                    ..
                }) => L0Response::UpgradeStatus {
                    target: canonical,
                    has_record,
                    phase,
                    result,
                    rolled_back,
                    previous_version,
                    target_version,
                    message,
                    started_at,
                    completed_at,
                },
                Ok(MeshFrame::ControlUpgradeStatusAck {
                    accepted: false,
                    message,
                    ..
                }) => L0Response::Error {
                    code: "remote_rejected".to_string(),
                    message,
                },
                Ok(other) => L0Response::Error {
                    code: "unexpected_mesh_reply".to_string(),
                    message: format!("unexpected mesh reply: {other:?}"),
                },
                Err(e) => L0Response::Error {
                    code: "mesh_error".to_string(),
                    message: e.to_string(),
                },
            };
        }
        match self.read_upgrade_result() {
            Some(rec) => L0Response::UpgradeStatus {
                target: "local".to_string(),
                has_record: true,
                phase: rec.phase,
                result: rec.result,
                rolled_back: rec.rolled_back,
                previous_version: rec.previous_version,
                target_version: rec.target_version,
                message: rec.message,
                started_at: Some(rec.started_at),
                completed_at: rec.completed_at,
            },
            None => L0Response::UpgradeStatus {
                target: "local".to_string(),
                has_record: false,
                phase: "idle".to_string(),
                result: "none".to_string(),
                rolled_back: false,
                previous_version: None,
                target_version: None,
                message: "no upgrade recorded on this node".to_string(),
                started_at: None,
                completed_at: None,
            },
        }
    }

    async fn handle_l0_rollback(&self, server_id: Option<&str>) -> L0Response {
        let target = server_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
        if let Some(remote) = target {
            let Some((canonical, addr)) = self.resolve_peer_mesh_addr(remote) else {
                return L0Response::Error {
                    code: "server_not_found".to_string(),
                    message: format!("Server '{remote}' has no reachable Mesh address"),
                };
            };
            let req_id = format!(
                "rb-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
            return match self
                .mesh
                .send_frame(&addr, &MeshFrame::ControlRollback { request_id: req_id })
                .await
            {
                Ok(MeshFrame::ControlRollbackAck {
                    accepted,
                    restored_binaries,
                    message,
                    ..
                }) => L0Response::RollbackResult {
                    target: canonical,
                    rolled_back: accepted,
                    restored_binaries,
                    message,
                },
                Ok(other) => L0Response::Error {
                    code: "unexpected_mesh_reply".to_string(),
                    message: format!("unexpected mesh reply: {other:?}"),
                },
                Err(e) => L0Response::Error {
                    code: "mesh_error".to_string(),
                    message: e.to_string(),
                },
            };
        }
        match self.perform_local_rollback() {
            Ok((restored_binaries, message)) => L0Response::RollbackResult {
                target: "local".to_string(),
                rolled_back: true,
                restored_binaries,
                message,
            },
            Err(message) => L0Response::RollbackResult {
                target: "local".to_string(),
                rolled_back: false,
                restored_binaries: Vec::new(),
                message,
            },
        }
    }

    async fn handle_l0_diagnostics(
        &self,
        server_id: Option<&str>,
        tail_lines: Option<u32>,
    ) -> L0Response {
        let target = server_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
        if let Some(remote) = target {
            let Some((canonical, addr)) = self.resolve_peer_mesh_addr(remote) else {
                return L0Response::Error {
                    code: "server_not_found".to_string(),
                    message: format!("Server '{remote}' has no reachable Mesh address"),
                };
            };
            let req_id = format!(
                "diag-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
            return match self
                .mesh
                .send_frame(
                    &addr,
                    &MeshFrame::ControlDiagnostics {
                        request_id: req_id,
                        tail_lines,
                    },
                )
                .await
            {
                Ok(MeshFrame::ControlDiagnosticsAck {
                    accepted: true,
                    app_version,
                    pid,
                    uptime_secs,
                    last_upgrade_result,
                    log_tail,
                    ..
                }) => L0Response::Diagnostics {
                    target: canonical,
                    app_version,
                    pid,
                    uptime_secs,
                    last_upgrade_result,
                    log_tail,
                },
                Ok(MeshFrame::ControlDiagnosticsAck {
                    accepted: false,
                    message,
                    ..
                }) => L0Response::Error {
                    code: "remote_rejected".to_string(),
                    message,
                },
                Ok(other) => L0Response::Error {
                    code: "unexpected_mesh_reply".to_string(),
                    message: format!("unexpected mesh reply: {other:?}"),
                },
                Err(e) => L0Response::Error {
                    code: "mesh_error".to_string(),
                    message: e.to_string(),
                },
            };
        }
        let (uptime_secs, last_upgrade_result, log_tail) =
            self.collect_local_diagnostics(tail_lines);
        L0Response::Diagnostics {
            target: "local".to_string(),
            app_version: DAEMON_VERSION.to_string(),
            pid: std::process::id(),
            uptime_secs,
            last_upgrade_result,
            log_tail,
        }
    }

    fn resolve_self_daemon_binary(&self) -> Result<PathBuf, String> {
        let daemon_name = if cfg!(windows) {
            "tmated.exe"
        } else {
            "tmated"
        };
        if is_real_daemon_process()
            && let Some(exe) = initial_current_exe()
            && exe.is_file()
        {
            return Ok(exe.to_path_buf());
        }
        let installed = self.resolve_install_bin_dir().join(daemon_name);
        if installed.is_file() {
            return Ok(installed);
        }
        if let Some(exe) = initial_current_exe() {
            for dir in [
                exe.parent().map(Path::to_path_buf),
                exe.parent().and_then(Path::parent).map(Path::to_path_buf),
            ]
            .into_iter()
            .flatten()
            {
                let cand = dir.join(daemon_name);
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
        Err(format!(
            "cannot locate `{daemon_name}` binary for detached self-restart"
        ))
    }

    fn build_self_restart_args(&self) -> Vec<std::ffi::OsString> {
        let is_real_daemon = is_real_daemon_process();

        let mut args: Vec<std::ffi::OsString> = if is_real_daemon {
            std::env::args_os().skip(1).collect()
        } else {
            let mut v = vec![
                std::ffi::OsString::from("--data-dir"),
                self.config.data_dir.clone().into_os_string(),
                std::ffi::OsString::from("--ipc"),
                std::ffi::OsString::from(&self.config.ipc_endpoint),
            ];
            if self.config.sandbox_mode {
                v.push(std::ffi::OsString::from("--sandbox"));
            }
            if let Some(name) = self
                .config
                .node_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                v.push(std::ffi::OsString::from("--node-name"));
                v.push(std::ffi::OsString::from(name));
            }
            v
        };

        // Preserve the actual bound Mesh port across restarts (critical when launched with
        // `--sandbox` or `--mesh-listen 127.0.0.1:0` so peers can reconnect to the same port).
        if let Some(actual_mesh) = self.mesh.mesh_addr().filter(|s| !s.trim().is_empty()) {
            let mut replaced = false;
            let mut i = 0;
            while i < args.len() {
                let s = args[i].to_string_lossy();
                if s == "--mesh-listen" && i + 1 < args.len() {
                    args[i + 1] = std::ffi::OsString::from(&actual_mesh);
                    replaced = true;
                    break;
                } else if s.starts_with("--mesh-listen=") {
                    args[i] = std::ffi::OsString::from(format!("--mesh-listen={actual_mesh}"));
                    replaced = true;
                    break;
                }
                i += 1;
            }
            if !replaced && self.config.sandbox_mode {
                args.push(std::ffi::OsString::from("--mesh-listen"));
                args.push(std::ffi::OsString::from(&actual_mesh));
            }
        }
        args
    }

    fn schedule_detached_self_restart(&self, new_tmated_bin: PathBuf) {
        // Never spawn a detached restart helper when running inside an in-process `cargo test`
        // binary (where `current_exe()` is the test harness, not `tmated`).
        if !is_real_daemon_process() {
            return;
        }
        let shutdown_tx = self.shutdown_tx.clone();
        let orig_args = self.build_self_restart_args();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let bin_str = new_tmated_bin.to_string_lossy().to_string();
            #[cfg(unix)]
            {
                let old_pid = std::process::id();
                let mut cmd = std::process::Command::new("sh");
                cmd.arg("-c")
                    .arg(format!(
                        "i=0; while kill -0 {old_pid} 2>/dev/null && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; exec \"$0\" \"$@\""
                    ))
                    .arg(&bin_str);
                for a in &orig_args {
                    cmd.arg(a);
                }
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Err(e) = cmd.spawn() {
                    tracing::error!("failed to spawn detached tmated restart: {e}");
                    return;
                }
            }
            #[cfg(windows)]
            {
                // Wait deterministically for the current tmated PID to exit (releasing `tmated.lock`
                // and the Named Pipe) before launching the upgraded binary invisibly.
                // Use ProcessStartInfo with CommandLineToArgvW-quoted Arguments so paths with
                // spaces, quotes, or trailing backslashes are never split (PowerShell's
                // `Start-Process -ArgumentList @(...)` joins without quoting).
                let old_pid = std::process::id();
                let ps_bin = bin_str.replace('\'', "''");
                let ps_arg_line = join_windows_cmdline_args(&orig_args).replace('\'', "''");
                let script = format!(
                    "Wait-Process -Id {old_pid} -ErrorAction SilentlyContinue; \
                     Start-Sleep -Milliseconds 150; \
                     $psi = New-Object System.Diagnostics.ProcessStartInfo; \
                     $psi.FileName = '{ps_bin}'; \
                     $psi.Arguments = '{ps_arg_line}'; \
                     $psi.UseShellExecute = $false; \
                     $psi.CreateNoWindow = $true; \
                     [void][System.Diagnostics.Process]::Start($psi)"
                );
                let mut cmd = hidden_command("powershell");
                cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Err(e) = cmd.spawn() {
                    tracing::error!("failed to spawn detached tmated restart: {e}");
                    return;
                }
            }
            let _ = shutdown_tx.send(true);
        });
    }

    /// R2: Detached upgrade restart helper with 15s health check (`daemon-ready.json` matching
    /// candidate PID + process liveness). On early exit or timeout, restores every swapped
    /// `*.prev` binary and the pre-upgrade SQLite backup, relaunches the previous `tmated`,
    /// and records the outcome in `data_dir/upgrade-result.json`.
    fn schedule_detached_upgrade_restart(
        &self,
        new_tmated_bin: PathBuf,
        install_dir: PathBuf,
        swapped_bins: Vec<String>,
        db_backup_path: Option<PathBuf>,
        prev_ver: Option<String>,
        target_ver: Option<String>,
    ) {
        let started_at = Utc::now().to_rfc3339();
        let db_backup_str = db_backup_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());
        self.write_upgrade_result(&UpgradeResultRecord {
            target: "local".to_string(),
            phase: "scheduled".to_string(),
            result: "pending".to_string(),
            rolled_back: false,
            previous_version: prev_ver.clone(),
            target_version: target_ver.clone(),
            message: "Upgrade binaries swapped; detached restart and health check scheduled"
                .to_string(),
            started_at: started_at.clone(),
            completed_at: None,
            db_backup_path: db_backup_str.clone(),
            swapped_binaries: swapped_bins.clone(),
        });

        if !is_real_daemon_process() {
            return;
        }

        let shutdown_tx = self.shutdown_tx.clone();
        let orig_args = self.build_self_restart_args();
        let data_dir = self.config.data_dir.clone();
        let ready_path = data_dir.join("daemon-ready.json");
        let result_path = self.upgrade_result_path();
        let db_path = data_dir.join("tmated.db");

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let old_pid = std::process::id();
            let bin_str = new_tmated_bin.to_string_lossy().to_string();
            let prev_ver_s = prev_ver.unwrap_or_default();
            let target_ver_s = target_ver.unwrap_or_default();

            #[cfg(unix)]
            {
                let sh_escape = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
                let bins_list = swapped_bins
                    .iter()
                    .map(|b| sh_escape(&install_dir.join(b).to_string_lossy()))
                    .collect::<Vec<_>>()
                    .join(" ");
                let db_backup_s = db_backup_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let script = format!(
                    r#"
OLD_PID={old_pid}
BIN={bin}
READY={ready}
RESULT={result}
DB={db}
DB_BAK={db_bak}
PREV_VER={prev_ver}
TGT_VER={tgt_ver}
STARTED={started}
i=0
while kill -0 "$OLD_PID" 2>/dev/null && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
rm -f "$READY"
"$BIN" "$@" >/dev/null 2>&1 </dev/null &
NEW_PID=$!
HEALTHY=0
j=0
while [ $j -lt 75 ]; do
  if ! kill -0 "$NEW_PID" 2>/dev/null; then
    break
  fi
  if [ -f "$READY" ] && grep -q "\"pid\": *$NEW_PID" "$READY" 2>/dev/null; then
    HEALTHY=1
    break
  fi
  sleep 0.2
  j=$((j+1))
done
NOW="$(date -u +"%Y-%m-%dT%H:%M:%SZ" 2>/dev/null || echo "")"
if [ "$HEALTHY" = "1" ]; then
  printf '{{"target":"local","phase":"completed","result":"ok","rolled_back":false,"previous_version":"%s","target_version":"%s","message":"Upgrade healthy (pid %s)","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$NEW_PID" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
  exit 0
fi
kill "$NEW_PID" 2>/dev/null || true
sleep 0.2
kill -9 "$NEW_PID" 2>/dev/null || true
ROLLBACK_ERR=""
if [ -n "$DB_BAK" ] && [ ! -f "$DB_BAK" ]; then
  ROLLBACK_ERR="recorded DB backup missing"
fi
SWAPPED=""
if [ -z "$ROLLBACK_ERR" ]; then
  for f in {bins_list}; do
    if [ -f "$f.prev" ]; then
      d="$(dirname "$f")"
      n="$(basename "$f")"
      aside="$d/.$n.rollback-old.$OLD_PID"
      rm -f "$aside" 2>/dev/null || true
      HAD_LIVE=0
      if [ -f "$f" ]; then
        if ! mv -f "$f" "$aside" 2>/dev/null; then
          ROLLBACK_ERR="failed to rename live binary $f aside"
          break
        fi
        HAD_LIVE=1
      fi
      if ! mv -f "$f.prev" "$f" 2>/dev/null; then
        if [ "$HAD_LIVE" = "1" ] && [ -f "$aside" ]; then
          mv -f "$aside" "$f" 2>/dev/null || true
        fi
        ROLLBACK_ERR="failed to restore $f.prev"
        break
      fi
      SWAPPED="$f|$aside|$HAD_LIVE
$SWAPPED"
    fi
  done
fi
if [ -z "$ROLLBACK_ERR" ] && [ -n "$DB_BAK" ]; then
  rm -f "$DB-wal" "$DB-shm"
  if ! cp -f "$DB_BAK" "$DB" 2>/dev/null; then
    ROLLBACK_ERR="failed to restore DB backup"
  fi
fi
if [ -n "$ROLLBACK_ERR" ]; then
  printf '%s' "$SWAPPED" | while IFS='|' read -r sf saside shad; do
    [ -n "$sf" ] || continue
    mv -f "$sf" "$sf.prev" 2>/dev/null || true
    if [ "$shad" = "1" ] && [ -f "$saside" ]; then
      mv -f "$saside" "$sf" 2>/dev/null || true
    fi
  done
else
  printf '%s' "$SWAPPED" | while IFS='|' read -r sf saside shad; do
    if [ "$shad" = "1" ] && [ -n "$saside" ]; then
      rm -f "$saside" 2>/dev/null || true
    fi
  done
fi
rm -f "$READY"
"$BIN" "$@" >/dev/null 2>&1 </dev/null &
if [ -z "$ROLLBACK_ERR" ]; then
  printf '{{"target":"local","phase":"rolled_back","result":"rolled_back","rolled_back":true,"previous_version":"%s","target_version":"%s","message":"Candidate failed health check; rolled back to previous binary and DB backup","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
else
  printf '{{"target":"local","phase":"rollback_failed","result":"error","rolled_back":false,"previous_version":"%s","target_version":"%s","message":"Candidate failed health check; rollback error: %s","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$ROLLBACK_ERR" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
fi
"#,
                    old_pid = old_pid,
                    bin = sh_escape(&bin_str),
                    ready = sh_escape(&ready_path.to_string_lossy()),
                    result = sh_escape(&result_path.to_string_lossy()),
                    db = sh_escape(&db_path.to_string_lossy()),
                    db_bak = sh_escape(&db_backup_s),
                    prev_ver = sh_escape(&prev_ver_s),
                    tgt_ver = sh_escape(&target_ver_s),
                    started = sh_escape(&started_at),
                    bins_list = bins_list,
                );
                let mut cmd = std::process::Command::new("sh");
                cmd.arg("-c").arg(&script).arg("tmated-upgrade-helper");
                for a in &orig_args {
                    cmd.arg(a);
                }
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Err(e) = cmd.spawn() {
                    tracing::error!("failed to spawn detached upgrade helper: {e}");
                    return;
                }
            }

            #[cfg(windows)]
            {
                let ps_esc = |s: &str| s.replace('\'', "''");
                let ps_arg_line = ps_esc(&join_windows_cmdline_args(&orig_args));
                let ps_bins_array = swapped_bins
                    .iter()
                    .map(|b| format!("'{}'", ps_esc(&install_dir.join(b).to_string_lossy())))
                    .collect::<Vec<_>>()
                    .join(",");
                let db_backup_s = db_backup_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let script = format!(
                    "$oldPid = {old_pid}\n\
                     $bin = '{bin}'\n\
                     $argLine = '{arg_line}'\n\
                     $ready = '{ready}'\n\
                     $result = '{result}'\n\
                     $db = '{db}'\n\
                     $dbBak = '{db_bak}'\n\
                     $prevVer = '{prev_ver}'\n\
                     $tgtVer = '{tgt_ver}'\n\
                     $started = '{started}'\n\
                     $bins = @({bins})\n\
                     function Start-TmatedDetached($exePath, $argsStr) {{\n\
                       $psi = New-Object System.Diagnostics.ProcessStartInfo\n\
                       $psi.FileName = $exePath\n\
                       $psi.Arguments = $argsStr\n\
                       $psi.UseShellExecute = $false\n\
                       $psi.CreateNoWindow = $true\n\
                       return [System.Diagnostics.Process]::Start($psi)\n\
                     }}\n\
                     function Write-JsonNoBom($path, $obj) {{\n\
                       $json = $obj | ConvertTo-Json -Compress\n\
                       [System.IO.File]::WriteAllText($path, $json, [System.Text.UTF8Encoding]::new($false))\n\
                     }}\n\
                     Wait-Process -Id $oldPid -Timeout 5 -ErrorAction SilentlyContinue\n\
                     Start-Sleep -Milliseconds 150\n\
                     Remove-Item -LiteralPath $ready -Force -ErrorAction SilentlyContinue\n\
                     $proc = $null\n\
                     try {{ $proc = Start-TmatedDetached $bin $argLine }} catch {{ $proc = $null }}\n\
                     $healthy = $false\n\
                     if ($proc) {{\n\
                       for ($i = 0; $i -lt 75; $i++) {{\n\
                         if ($proc.HasExited) {{ break }}\n\
                         if (Test-Path -LiteralPath $ready) {{\n\
                           try {{\n\
                             $j = Get-Content -LiteralPath $ready -Raw | ConvertFrom-Json\n\
                             if ($j.pid -eq $proc.Id) {{ $healthy = $true; break }}\n\
                           }} catch {{}}\n\
                         }}\n\
                         Start-Sleep -Milliseconds 200\n\
                       }}\n\
                     }}\n\
                     $now = (Get-Date).ToUniversalTime().ToString('o')\n\
                     if ($healthy) {{\n\
                       Write-JsonNoBom $result @{{ target='local'; phase='completed'; result='ok'; rolled_back=$false; previous_version=$prevVer; target_version=$tgtVer; message=('Upgrade healthy (pid ' + $proc.Id + ')'); started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                       exit 0\n\
                     }}\n\
                     if ($proc -and (-not $proc.HasExited)) {{ Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 200 }}\n\
                     $rbErr = $null\n\
                     $swapped = New-Object System.Collections.ArrayList\n\
                     try {{\n\
                       if ($dbBak -and (-not (Test-Path -LiteralPath $dbBak))) {{ throw ('Recorded DB backup missing: ' + $dbBak) }}\n\
                       foreach ($f in $bins) {{\n\
                         $p = $f + '.prev'\n\
                         if (Test-Path -LiteralPath $p) {{\n\
                           $dir = [System.IO.Path]::GetDirectoryName($f)\n\
                           $name = [System.IO.Path]::GetFileName($f)\n\
                           $aside = Join-Path $dir ('.' + $name + '.rollback-old.' + $oldPid)\n\
                           if (Test-Path -LiteralPath $aside) {{ Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue }}\n\
                           $movedLive = $false\n\
                           if (Test-Path -LiteralPath $f) {{\n\
                             Move-Item -LiteralPath $f -Destination $aside -Force -ErrorAction Stop\n\
                             $movedLive = $true\n\
                           }}\n\
                           try {{\n\
                             Move-Item -LiteralPath $p -Destination $f -Force -ErrorAction Stop\n\
                           }} catch {{\n\
                             if ($movedLive -and (Test-Path -LiteralPath $aside)) {{ Move-Item -LiteralPath $aside -Destination $f -Force -ErrorAction SilentlyContinue }}\n\
                             throw\n\
                           }}\n\
                           [void]$swapped.Add(@{{ Live=$f; Prev=$p; Aside=$aside; HadLive=$movedLive }})\n\
                         }}\n\
                       }}\n\
                       if ($dbBak) {{\n\
                         Remove-Item -LiteralPath ($db + '-wal') -Force -ErrorAction SilentlyContinue\n\
                         Remove-Item -LiteralPath ($db + '-shm') -Force -ErrorAction SilentlyContinue\n\
                         Copy-Item -LiteralPath $dbBak -Destination $db -Force -ErrorAction Stop\n\
                       }}\n\
                       foreach ($s in $swapped) {{\n\
                         if ($s.HadLive -and (Test-Path -LiteralPath $s.Aside)) {{ Remove-Item -LiteralPath $s.Aside -Force -ErrorAction SilentlyContinue }}\n\
                       }}\n\
                     }} catch {{\n\
                       $rbErr = $_.Exception.Message\n\
                       for ($idx = $swapped.Count - 1; $idx -ge 0; $idx--) {{\n\
                         $s = $swapped[$idx]\n\
                         if (Test-Path -LiteralPath $s.Live) {{ Move-Item -LiteralPath $s.Live -Destination $s.Prev -Force -ErrorAction SilentlyContinue }}\n\
                         if ($s.HadLive -and (Test-Path -LiteralPath $s.Aside)) {{ Move-Item -LiteralPath $s.Aside -Destination $s.Live -Force -ErrorAction SilentlyContinue }}\n\
                       }}\n\
                     }}\n\
                     Remove-Item -LiteralPath $ready -Force -ErrorAction SilentlyContinue\n\
                     [void](Start-TmatedDetached $bin $argLine)\n\
                     if (-not $rbErr) {{\n\
                       Write-JsonNoBom $result @{{ target='local'; phase='rolled_back'; result='rolled_back'; rolled_back=$true; previous_version=$prevVer; target_version=$tgtVer; message='Candidate failed health check; rolled back to previous binary and DB backup'; started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                     }} else {{\n\
                       Write-JsonNoBom $result @{{ target='local'; phase='rollback_failed'; result='error'; rolled_back=$false; previous_version=$prevVer; target_version=$tgtVer; message=('Candidate failed health check; rollback error: ' + $rbErr); started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                     }}\n",
                    old_pid = old_pid,
                    bin = ps_esc(&bin_str),
                    arg_line = ps_arg_line,
                    ready = ps_esc(&ready_path.to_string_lossy()),
                    result = ps_esc(&result_path.to_string_lossy()),
                    db = ps_esc(&db_path.to_string_lossy()),
                    db_bak = ps_esc(&db_backup_s),
                    prev_ver = ps_esc(&prev_ver_s),
                    tgt_ver = ps_esc(&target_ver_s),
                    started = ps_esc(&started_at),
                    bins = ps_bins_array,
                );
                let helper_ps1 = data_dir.join(format!(".upgrade-helper-{old_pid}.ps1"));
                if let Err(e) = std::fs::write(&helper_ps1, &script) {
                    tracing::error!("failed to write upgrade helper script: {e}");
                    return;
                }
                let mut cmd = hidden_command("powershell");
                cmd.args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-WindowStyle",
                    "Hidden",
                    "-File",
                ])
                .arg(&helper_ps1)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
                if let Err(e) = cmd.spawn() {
                    tracing::error!("failed to spawn detached upgrade helper: {e}");
                    return;
                }
            }
            let _ = shutdown_tx.send(true);
        });
    }

    /// V1: Detached rollback helper — waits for the running `tmated` PID to exit (closing the
    /// live SQLite WAL store) BEFORE restoring the exact recorded DB backup and swapping `*.prev`
    /// binaries back in-place, then relaunches `tmated` and writes `upgrade-result.json`.
    fn schedule_detached_rollback(
        &self,
        tmated_bin: PathBuf,
        install_dir: PathBuf,
        rollback_bins: Vec<String>,
        db_backup_path: Option<PathBuf>,
        target_ver: Option<String>,
    ) {
        let shutdown_tx = self.shutdown_tx.clone();
        let orig_args = self.build_self_restart_args();
        let data_dir = self.config.data_dir.clone();
        let ready_path = data_dir.join("daemon-ready.json");
        let result_path = self.upgrade_result_path();
        let db_path = data_dir.join("tmated.db");
        let started_at = Utc::now().to_rfc3339();
        let prev_ver_s = DAEMON_VERSION.to_string();
        let target_ver_s = target_ver.unwrap_or_default();

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let old_pid = std::process::id();
            let bin_str = tmated_bin.to_string_lossy().to_string();
            let db_backup_s = db_backup_path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            #[cfg(unix)]
            {
                let sh_escape = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
                let bins_list = rollback_bins
                    .iter()
                    .map(|b| sh_escape(&install_dir.join(b).to_string_lossy()))
                    .collect::<Vec<_>>()
                    .join(" ");
                let script = format!(
                    r#"
OLD_PID={old_pid}
BIN={bin}
READY={ready}
RESULT={result}
DB={db}
DB_BAK={db_bak}
PREV_VER={prev_ver}
TGT_VER={tgt_ver}
STARTED={started}
i=0
while kill -0 "$OLD_PID" 2>/dev/null && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
ERR=""
if [ -n "$DB_BAK" ] && [ ! -f "$DB_BAK" ]; then
  ERR="recorded DB backup missing"
fi
SWAPPED=""
if [ -z "$ERR" ]; then
  for f in {bins_list}; do
    if [ -f "$f.prev" ]; then
      d="$(dirname "$f")"
      n="$(basename "$f")"
      aside="$d/.$n.rollback-old.$OLD_PID"
      rm -f "$aside" 2>/dev/null || true
      HAD_LIVE=0
      if [ -f "$f" ]; then
        if ! mv -f "$f" "$aside" 2>/dev/null; then
          ERR="failed to rename live binary $f aside"
          break
        fi
        HAD_LIVE=1
      fi
      if ! mv -f "$f.prev" "$f" 2>/dev/null; then
        if [ "$HAD_LIVE" = "1" ] && [ -f "$aside" ]; then
          mv -f "$aside" "$f" 2>/dev/null || true
        fi
        ERR="failed to restore $f.prev"
        break
      fi
      SWAPPED="$f|$aside|$HAD_LIVE
$SWAPPED"
    fi
  done
fi
if [ -z "$ERR" ] && [ -n "$DB_BAK" ]; then
  rm -f "$DB-wal" "$DB-shm"
  if ! cp -f "$DB_BAK" "$DB" 2>/dev/null; then
    ERR="failed to restore DB backup"
  fi
fi
if [ -n "$ERR" ]; then
  printf '%s' "$SWAPPED" | while IFS='|' read -r sf saside shad; do
    [ -n "$sf" ] || continue
    mv -f "$sf" "$sf.prev" 2>/dev/null || true
    if [ "$shad" = "1" ] && [ -f "$saside" ]; then
      mv -f "$saside" "$sf" 2>/dev/null || true
    fi
  done
else
  printf '%s' "$SWAPPED" | while IFS='|' read -r sf saside shad; do
    if [ "$shad" = "1" ] && [ -n "$saside" ]; then
      rm -f "$saside" 2>/dev/null || true
    fi
  done
fi
rm -f "$READY"
"$BIN" "$@" >/dev/null 2>&1 </dev/null &
NOW="$(date -u +"%Y-%m-%dT%H:%M:%SZ" 2>/dev/null || echo "")"
if [ -z "$ERR" ]; then
  printf '{{"target":"local","phase":"rolled_back","result":"rolled_back","rolled_back":true,"previous_version":"%s","target_version":"%s","message":"Rolled back binaries and recorded DB backup after clean shutdown","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
else
  printf '{{"target":"local","phase":"rollback_failed","result":"error","rolled_back":false,"previous_version":"%s","target_version":"%s","message":"Rollback error: %s","started_at":"%s","completed_at":"%s","db_backup_path":"%s"}}\n' "$PREV_VER" "$TGT_VER" "$ERR" "$STARTED" "$NOW" "$DB_BAK" > "$RESULT"
fi
"#,
                    old_pid = old_pid,
                    bin = sh_escape(&bin_str),
                    ready = sh_escape(&ready_path.to_string_lossy()),
                    result = sh_escape(&result_path.to_string_lossy()),
                    db = sh_escape(&db_path.to_string_lossy()),
                    db_bak = sh_escape(&db_backup_s),
                    prev_ver = sh_escape(&prev_ver_s),
                    tgt_ver = sh_escape(&target_ver_s),
                    started = sh_escape(&started_at),
                    bins_list = bins_list,
                );
                let mut cmd = std::process::Command::new("sh");
                cmd.arg("-c").arg(&script).arg("tmated-rollback-helper");
                for a in &orig_args {
                    cmd.arg(a);
                }
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Err(e) = cmd.spawn() {
                    tracing::error!("failed to spawn detached rollback helper: {e}");
                    return;
                }
            }

            #[cfg(windows)]
            {
                let ps_esc = |s: &str| s.replace('\'', "''");
                let ps_arg_line = ps_esc(&join_windows_cmdline_args(&orig_args));
                let ps_bins_array = rollback_bins
                    .iter()
                    .map(|b| format!("'{}'", ps_esc(&install_dir.join(b).to_string_lossy())))
                    .collect::<Vec<_>>()
                    .join(",");
                let script = format!(
                    "$oldPid = {old_pid}\n\
                     $bin = '{bin}'\n\
                     $argLine = '{arg_line}'\n\
                     $ready = '{ready}'\n\
                     $result = '{result}'\n\
                     $db = '{db}'\n\
                     $dbBak = '{db_bak}'\n\
                     $prevVer = '{prev_ver}'\n\
                     $tgtVer = '{tgt_ver}'\n\
                     $started = '{started}'\n\
                     $bins = @({bins})\n\
                     Wait-Process -Id $oldPid -Timeout 5 -ErrorAction SilentlyContinue\n\
                     Start-Sleep -Milliseconds 150\n\
                     $err = $null\n\
                     $swapped = New-Object System.Collections.ArrayList\n\
                     try {{\n\
                       if ($dbBak -and (-not (Test-Path -LiteralPath $dbBak))) {{ throw ('Recorded DB backup missing: ' + $dbBak) }}\n\
                       foreach ($f in $bins) {{\n\
                         $p = $f + '.prev'\n\
                         if (Test-Path -LiteralPath $p) {{\n\
                           $dir = [System.IO.Path]::GetDirectoryName($f)\n\
                           $name = [System.IO.Path]::GetFileName($f)\n\
                           $aside = Join-Path $dir ('.' + $name + '.rollback-old.' + $oldPid)\n\
                           if (Test-Path -LiteralPath $aside) {{ Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue }}\n\
                           $movedLive = $false\n\
                           if (Test-Path -LiteralPath $f) {{\n\
                             Move-Item -LiteralPath $f -Destination $aside -Force -ErrorAction Stop\n\
                             $movedLive = $true\n\
                           }}\n\
                           try {{\n\
                             Move-Item -LiteralPath $p -Destination $f -Force -ErrorAction Stop\n\
                           }} catch {{\n\
                             if ($movedLive -and (Test-Path -LiteralPath $aside)) {{ Move-Item -LiteralPath $aside -Destination $f -Force -ErrorAction SilentlyContinue }}\n\
                             throw\n\
                           }}\n\
                           [void]$swapped.Add(@{{ Live=$f; Prev=$p; Aside=$aside; HadLive=$movedLive }})\n\
                         }}\n\
                       }}\n\
                       if ($dbBak) {{\n\
                         Remove-Item -LiteralPath ($db + '-wal') -Force -ErrorAction SilentlyContinue\n\
                         Remove-Item -LiteralPath ($db + '-shm') -Force -ErrorAction SilentlyContinue\n\
                         Copy-Item -LiteralPath $dbBak -Destination $db -Force -ErrorAction Stop\n\
                       }}\n\
                       foreach ($s in $swapped) {{\n\
                         if ($s.HadLive -and (Test-Path -LiteralPath $s.Aside)) {{ Remove-Item -LiteralPath $s.Aside -Force -ErrorAction SilentlyContinue }}\n\
                       }}\n\
                     }} catch {{\n\
                       $err = $_.Exception.Message\n\
                       for ($idx = $swapped.Count - 1; $idx -ge 0; $idx--) {{\n\
                         $s = $swapped[$idx]\n\
                         if (Test-Path -LiteralPath $s.Live) {{ Move-Item -LiteralPath $s.Live -Destination $s.Prev -Force -ErrorAction SilentlyContinue }}\n\
                         if ($s.HadLive -and (Test-Path -LiteralPath $s.Aside)) {{ Move-Item -LiteralPath $s.Aside -Destination $s.Live -Force -ErrorAction SilentlyContinue }}\n\
                       }}\n\
                     }}\n\
                     Remove-Item -LiteralPath $ready -Force -ErrorAction SilentlyContinue\n\
                     $psi = New-Object System.Diagnostics.ProcessStartInfo\n\
                     $psi.FileName = $bin\n\
                     $psi.Arguments = $argLine\n\
                     $psi.UseShellExecute = $false\n\
                     $psi.CreateNoWindow = $true\n\
                     [void][System.Diagnostics.Process]::Start($psi)\n\
                     $now = (Get-Date).ToUniversalTime().ToString('o')\n\
                     if (-not $err) {{\n\
                       $obj = @{{ target='local'; phase='rolled_back'; result='rolled_back'; rolled_back=$true; previous_version=$prevVer; target_version=$tgtVer; message='Rolled back binaries and recorded DB backup after clean shutdown'; started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                     }} else {{\n\
                       $obj = @{{ target='local'; phase='rollback_failed'; result='error'; rolled_back=$false; previous_version=$prevVer; target_version=$tgtVer; message=('Rollback error: ' + $err); started_at=$started; completed_at=$now; db_backup_path=$dbBak }}\n\
                     }}\n\
                     [System.IO.File]::WriteAllText($result, ($obj | ConvertTo-Json -Compress), [System.Text.UTF8Encoding]::new($false))\n",
                    old_pid = old_pid,
                    bin = ps_esc(&bin_str),
                    arg_line = ps_arg_line,
                    ready = ps_esc(&ready_path.to_string_lossy()),
                    result = ps_esc(&result_path.to_string_lossy()),
                    db = ps_esc(&db_path.to_string_lossy()),
                    db_bak = ps_esc(&db_backup_s),
                    prev_ver = ps_esc(&prev_ver_s),
                    tgt_ver = ps_esc(&target_ver_s),
                    started = ps_esc(&started_at),
                    bins = ps_bins_array,
                );
                let helper_ps1 = data_dir.join(format!(".rollback-helper-{old_pid}.ps1"));
                if let Err(e) = std::fs::write(&helper_ps1, &script) {
                    tracing::error!("failed to write rollback helper script: {e}");
                    return;
                }
                let mut cmd = hidden_command("powershell");
                cmd.args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-WindowStyle",
                    "Hidden",
                    "-File",
                ])
                .arg(&helper_ps1)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
                if let Err(e) = cmd.spawn() {
                    tracing::error!("failed to spawn detached rollback helper: {e}");
                    return;
                }
            }
            let _ = shutdown_tx.send(true);
        });
    }

    fn handle_stage_binary_chunk(
        &self,
        transfer_id: String,
        binary_name: String,
        offset: u64,
        total_size: u64,
        data: Vec<u8>,
    ) -> MeshFrame {
        const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
        if !validate_transfer_id(&transfer_id) {
            return MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some("invalid transfer_id".to_string()),
            };
        }
        if !is_allowed_upgrade_binary(&binary_name) {
            return MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some(format!("binary '{binary_name}' is not allowed")),
            };
        }
        if total_size == 0 || total_size > MAX_BINARY_BYTES {
            return MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some(format!("invalid total_size {total_size}")),
            };
        }
        let end = match offset.checked_add(data.len() as u64) {
            Some(v) if v <= total_size => v,
            _ => {
                return MeshFrame::StageBinaryChunkAck {
                    transfer_id,
                    bytes_written: 0,
                    error: Some("chunk range exceeds total_size".to_string()),
                };
            }
        };

        let stage_dir = self.config.data_dir.join("ota-stage").join(&transfer_id);
        if let Err(e) = std::fs::create_dir_all(&stage_dir) {
            return MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some(format!("create stage dir: {e}")),
            };
        }
        let part_path = stage_dir.join(format!("{binary_name}.part"));
        let res = (|| -> std::io::Result<u64> {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(offset == 0)
                .open(&part_path)?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(&data)?;
            Ok(end)
        })();
        match res {
            Ok(written) => MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: written,
                error: None,
            },
            Err(e) => MeshFrame::StageBinaryChunkAck {
                transfer_id,
                bytes_written: 0,
                error: Some(format!("write chunk failed: {e}")),
            },
        }
    }

    fn handle_commit_binary_upgrade(
        &self,
        transfer_id: String,
        files: Vec<StagedBinaryDigest>,
        restart_daemon: bool,
    ) -> MeshFrame {
        let install_dir = self.resolve_install_bin_dir();
        if !validate_transfer_id(&transfer_id) || files.is_empty() {
            return MeshFrame::CommitBinaryUpgradeAck {
                succeeded: false,
                installed_dir: install_dir.to_string_lossy().to_string(),
                new_version: None,
                restarting: false,
                error: Some("invalid transfer_id or empty file list".to_string()),
            };
        }

        let stage_dir = self.config.data_dir.join("ota-stage").join(&transfer_id);
        let mut verified: Vec<(String, PathBuf)> = Vec::with_capacity(files.len());
        for spec in &files {
            if !is_allowed_upgrade_binary(&spec.binary_name) {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::CommitBinaryUpgradeAck {
                    succeeded: false,
                    installed_dir: install_dir.to_string_lossy().to_string(),
                    new_version: None,
                    restarting: false,
                    error: Some(format!("disallowed binary '{}'", spec.binary_name)),
                };
            }
            let part_path = stage_dir.join(format!("{}.part", spec.binary_name));
            let meta = match std::fs::metadata(&part_path) {
                Ok(m) => m,
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::CommitBinaryUpgradeAck {
                        succeeded: false,
                        installed_dir: install_dir.to_string_lossy().to_string(),
                        new_version: None,
                        restarting: false,
                        error: Some(format!("missing staged '{}': {e}", spec.binary_name)),
                    };
                }
            };
            if meta.len() != spec.total_size {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::CommitBinaryUpgradeAck {
                    succeeded: false,
                    installed_dir: install_dir.to_string_lossy().to_string(),
                    new_version: None,
                    restarting: false,
                    error: Some(format!(
                        "size mismatch for '{}': got {}, expected {}",
                        spec.binary_name,
                        meta.len(),
                        spec.total_size
                    )),
                };
            }
            match sha256_file(&part_path) {
                Ok(actual) if actual.eq_ignore_ascii_case(&spec.sha256) => {
                    verified.push((spec.binary_name.clone(), part_path));
                }
                Ok(actual) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::CommitBinaryUpgradeAck {
                        succeeded: false,
                        installed_dir: install_dir.to_string_lossy().to_string(),
                        new_version: None,
                        restarting: false,
                        error: Some(format!(
                            "SHA-256 mismatch for '{}': got {actual}, expected {}",
                            spec.binary_name, spec.sha256
                        )),
                    };
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return MeshFrame::CommitBinaryUpgradeAck {
                        succeeded: false,
                        installed_dir: install_dir.to_string_lossy().to_string(),
                        new_version: None,
                        restarting: false,
                        error: Some(format!("hash '{}': {e}", spec.binary_name)),
                    };
                }
            }
        }

        let db_backup = self.backup_db_before_upgrade();

        if let Err(e) = std::fs::create_dir_all(&install_dir) {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return MeshFrame::CommitBinaryUpgradeAck {
                succeeded: false,
                installed_dir: install_dir.to_string_lossy().to_string(),
                new_version: None,
                restarting: false,
                error: Some(format!("create install dir: {e}")),
            };
        }
        let mut installed_tmated: Option<PathBuf> = None;
        let mut swapped_bins: Vec<String> = Vec::new();
        for (name, part_path) in &verified {
            let dst = install_dir.join(name);
            if let Err(e) = atomic_install_binary(part_path, &dst) {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return MeshFrame::CommitBinaryUpgradeAck {
                    succeeded: false,
                    installed_dir: install_dir.to_string_lossy().to_string(),
                    new_version: None,
                    restarting: false,
                    error: Some(format!("install '{name}' failed: {e}")),
                };
            }
            swapped_bins.push(name.clone());
            if name == "tmated" || name == "tmated.exe" {
                installed_tmated = Some(dst);
            }
        }
        let _ = std::fs::remove_dir_all(&stage_dir);

        let new_version = installed_tmated.as_deref().and_then(probe_binary_version);
        let restarting = restart_daemon && installed_tmated.is_some();
        if restarting && let Some(bin) = installed_tmated {
            self.schedule_detached_upgrade_restart(
                bin,
                install_dir.clone(),
                swapped_bins,
                db_backup,
                Some(DAEMON_VERSION.to_string()),
                new_version.clone(),
            );
        }

        self.record_audit(
            "mesh",
            "node.ota_commit",
            &install_dir.to_string_lossy(),
            &format!(
                "Installed {} binaries via Mesh mTLS (restarting={restarting})",
                verified.len()
            ),
        );

        MeshFrame::CommitBinaryUpgradeAck {
            succeeded: true,
            installed_dir: install_dir.to_string_lossy().to_string(),
            new_version,
            restarting,
            error: None,
        }
    }

    fn is_github_cli_fallback_allowed(&self) -> bool {
        self.store
            .list_dynamic_credentials()
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.kind == tmate_domain::DynamicCredentialKind::GithubCli)
            .map(|c| c.detected_locally && c.enabled)
            .unwrap_or(false)
    }

    async fn handle_check_updates(&self, force_refresh: bool) -> ClientResponse {
        let mut report = self
            .cached_release_check
            .lock()
            .expect("cached_release_check lock")
            .cached_response(std::time::Instant::now(), force_refresh);

        if report.is_none() {
            let allow_gh = self.is_github_cli_fallback_allowed();
            let fetched =
                tokio::task::spawn_blocking(move || fetch_latest_github_release(allow_gh))
                    .await
                    .unwrap_or_else(|e| Err(format!("release check task failed: {e}")));
            let rep = self
                .cached_release_check
                .lock()
                .expect("cached_release_check lock")
                .record_fetch_result(std::time::Instant::now(), Utc::now(), fetched);
            self.emit_event(
                "update.checked",
                "local",
                "Completed release update check",
                serde_json::json!({
                    "latest_release_version": rep.latest_release_version,
                    "error": rep.error,
                }),
            );
            report = Some(rep);
        }

        let mut report = report.unwrap_or_default();

        // Always inspect local developer build artifacts so newly compiled `target/release` or
        // `target/debug` binaries surface the Dev Build Sync section immediately.
        let (local_dir, local_ver) = match self.discover_upgrade_source_binaries(None, false) {
            Ok((dir, bins)) => {
                let ver = bins
                    .iter()
                    .find(|(n, _)| n == "tmated" || n == "tmated.exe")
                    .and_then(|(_, p)| probe_binary_version(p))
                    .or_else(|| Some(DAEMON_VERSION.to_string()));
                (Some(dir.to_string_lossy().to_string()), ver)
            }
            Err(_) => (None, Some(DAEMON_VERSION.to_string())),
        };
        let has_newer_dev = match (
            local_ver.as_deref(),
            report.latest_release_version.as_deref(),
        ) {
            (Some(dev_v), Some(rel_v)) => {
                is_version_newer(dev_v, rel_v) || is_version_newer(DAEMON_VERSION, rel_v)
            }
            _ => false,
        };
        report.local_dev_build_dir = local_dir;
        report.local_dev_build_version = local_ver;
        report.has_newer_local_dev_build = has_newer_dev;

        ClientResponse::UpdateCheck(report)
    }

    async fn handle_upgrade_node(
        &self,
        server_id: String,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
    ) -> Result<NodeUpgradeOutcome, (String, String)> {
        self.emit_event(
            "update.progress",
            &server_id,
            format!("Starting upgrade for {server_id}"),
            serde_json::json!({ "stage": "starting" }),
        );
        if server_id == "local" || server_id == self.node_id {
            let res = self
                .handle_upgrade_local_node(source, local_bin_dir, release_tag)
                .await;
            match &res {
                Ok(out) => self.emit_event(
                    "update.progress",
                    &server_id,
                    format!("Upgrade staged for {server_id}"),
                    serde_json::json!({ "stage": "completed", "new_version": out.new_version }),
                ),
                Err((code, msg)) => self.emit_event(
                    "update.progress",
                    &server_id,
                    format!("Upgrade failed for {server_id}: {msg}"),
                    serde_json::json!({ "stage": "failed", "code": code }),
                ),
            }
            return res;
        }

        let _ = self.sync_ssh_config_servers();
        let srv = match self.store.list_servers() {
            Ok(list) => match self
                .dedupe_local_servers(list)
                .into_iter()
                .find(|s| s.id == server_id)
            {
                Some(s) => s,
                None => {
                    return Err((
                        "server_not_found".into(),
                        format!("Unknown server '{server_id}'"),
                    ));
                }
            },
            Err(e) => return Err(("storage".into(), e.to_string())),
        };
        let prev_ver = srv.daemon_version.clone();
        let mut remote_os = srv.capabilities.os.clone();
        let mut remote_arch = srv.capabilities.arch.clone();
        if (remote_os.is_empty() || remote_arch.is_empty()) && srv.ssh.is_some() {
            let sid = server_id.clone();
            let ssh = srv.ssh.clone();
            if let Ok(probe) =
                tokio::task::spawn_blocking(move || probe_remote_ssh_host(&sid, ssh.as_ref(), 10))
                    .await
                && probe.reachable
            {
                if let Some(os) = probe.detected_os {
                    remote_os = os;
                }
                if let Some(arch) = probe.detected_arch {
                    remote_arch = arch;
                }
            }
        }
        let same_platform =
            remote_os == std::env::consts::OS && remote_arch == std::env::consts::ARCH;

        let use_github = match source {
            UpdateSource::GithubRelease => true,
            UpdateSource::LocalCopy => {
                if !same_platform {
                    return Ok(NodeUpgradeOutcome {
                        server_id,
                        succeeded: false,
                        method: "local_copy".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!(
                            "Platform mismatch: local is {}/{}, remote is {}/{}. Use Auto or GitHub Release.",
                            std::env::consts::OS,
                            std::env::consts::ARCH,
                            remote_os,
                            remote_arch
                        ),
                    });
                }
                false
            }
            UpdateSource::Auto => !same_platform,
        };

        if use_github {
            let target_os = if remote_os.is_empty() {
                "linux".to_string()
            } else {
                remote_os
            };
            let target_arch = if remote_arch.is_empty() {
                "x86_64".to_string()
            } else {
                remote_arch
            };
            let resp = self
                .handle_execute_remote_bootstrap(
                    server_id.clone(),
                    target_os,
                    target_arch,
                    release_tag,
                )
                .await;
            return match resp {
                ClientResponse::BootstrapOutcome(out) => {
                    let new_ver = self
                        .store
                        .get_server(&server_id)
                        .ok()
                        .flatten()
                        .and_then(|s| s.daemon_version);
                    Ok(NodeUpgradeOutcome {
                        server_id,
                        succeeded: out.succeeded,
                        method: "github_release".to_string(),
                        previous_version: prev_ver,
                        new_version: new_ver,
                        restarted_daemon: out.succeeded,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: if out.succeeded {
                            format!("Updated from GitHub Release ({})", out.plan.release_tag)
                        } else {
                            format!("GitHub Release update failed: {}", out.stderr)
                        },
                    })
                }
                ClientResponse::Error { message, .. } => Ok(NodeUpgradeOutcome {
                    server_id,
                    succeeded: false,
                    method: "github_release".to_string(),
                    previous_version: prev_ver,
                    new_version: None,
                    restarted_daemon: false,
                    desktop_updated: false,
                    desktop_bin_path: None,
                    message,
                }),
                _ => Err(("upgrade".into(), "unexpected bootstrap response".into())),
            };
        }

        let (src_dir, bins) =
            match self.discover_upgrade_source_binaries(local_bin_dir.as_deref(), false) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(NodeUpgradeOutcome {
                        server_id,
                        succeeded: false,
                        method: "mesh_local_copy".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: e,
                    });
                }
            };

        if let Some(peer_addr) = self.peer_mesh_addr(&server_id) {
            match self
                .upgrade_remote_via_mesh(&server_id, &peer_addr, &src_dir, &bins, prev_ver.clone())
                .await
            {
                Ok(outcome) => return Ok(outcome),
                Err(MeshOtaError::UnsupportedByPeer(reason)) => {
                    tracing::info!(
                        "remote node '{server_id}' does not support Mesh OTA yet ({reason}); falling back to SSH/SCP"
                    );
                }
                Err(MeshOtaError::Failed(msg)) => {
                    return Ok(NodeUpgradeOutcome {
                        server_id,
                        succeeded: false,
                        method: "mesh_local_copy".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: msg,
                    });
                }
            }
        }

        let ssh = srv.ssh.clone();
        let token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let peer_addr = self.advertise_mesh_addr();
        let plan = build_github_release_plan(
            &server_id,
            ssh.as_ref(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            "local-dev",
            &peer_addr,
            &token,
        );
        let bin_paths: Vec<PathBuf> = bins.into_iter().map(|(_, p)| p).collect();
        let res = tokio::task::spawn_blocking(move || {
            execute_remote_local_binary_bootstrap(
                ssh.as_ref(),
                plan,
                &bin_paths,
                &peer_addr,
                &token,
                20,
            )
        })
        .await;
        match res {
            Ok(out) => {
                if out.succeeded {
                    let _ = self.sync_mesh_and_refresh_caches().await;
                } else {
                    tracing::warn!(
                        server_id = %server_id,
                        stderr = %out.stderr,
                        "SSH/SCP upgrade fallback failed"
                    );
                }
                let new_ver = self
                    .store
                    .get_server(&server_id)
                    .ok()
                    .flatten()
                    .and_then(|s| s.daemon_version);
                Ok(NodeUpgradeOutcome {
                    server_id,
                    succeeded: out.succeeded,
                    method: "ssh_local_fallback".to_string(),
                    previous_version: prev_ver,
                    new_version: new_ver,
                    restarted_daemon: out.succeeded,
                    desktop_updated: false,
                    desktop_bin_path: None,
                    message: if out.succeeded {
                        format!(
                            "Updated via SSH/SCP fallback from {} (next update will use Mesh)",
                            src_dir.display()
                        )
                    } else {
                        format!("SSH/SCP fallback failed: {}", out.stderr)
                    },
                })
            }
            Err(e) => Err(("upgrade_join".into(), e.to_string())),
        }
    }

    async fn upgrade_remote_via_mesh(
        &self,
        server_id: &str,
        peer_addr: &str,
        src_dir: &Path,
        bins: &[(String, PathBuf)],
        prev_ver: Option<String>,
    ) -> Result<NodeUpgradeOutcome, MeshOtaError> {
        const CHUNK_BYTES: usize = 1024 * 1024;
        let transfer_id = new_id("ota");
        let mut manifests = Vec::with_capacity(bins.len());

        for (bin_idx, (name, path)) in bins.iter().enumerate() {
            let bytes = std::fs::read(path)
                .map_err(|e| MeshOtaError::Failed(format!("read {}: {e}", path.display())))?;
            let total_size = bytes.len() as u64;
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let digest = hex::encode(hasher.finalize());

            let mut offset: u64 = 0;
            for chunk in bytes.chunks(CHUNK_BYTES) {
                let frame = MeshFrame::StageBinaryChunk {
                    transfer_id: transfer_id.clone(),
                    binary_name: name.clone(),
                    offset,
                    total_size,
                    data: chunk.to_vec(),
                };
                match self.mesh.send_frame(peer_addr, &frame).await {
                    Ok(MeshFrame::StageBinaryChunkAck { error: None, .. }) => {}
                    Ok(MeshFrame::StageBinaryChunkAck {
                        error: Some(err), ..
                    }) => return Err(MeshOtaError::Failed(format!("stage '{name}': {err}"))),
                    Ok(MeshFrame::Reject { reason }) => {
                        if bin_idx == 0 && offset == 0 {
                            return Err(MeshOtaError::UnsupportedByPeer(reason));
                        }
                        return Err(MeshOtaError::Failed(format!(
                            "peer rejected chunk: {reason}"
                        )));
                    }
                    Ok(other) => {
                        return Err(MeshOtaError::Failed(format!(
                            "unexpected stage reply: {other:?}"
                        )));
                    }
                    Err(e) => {
                        if bin_idx == 0 && offset == 0 {
                            return Err(MeshOtaError::UnsupportedByPeer(format!(
                                "first chunk rejected/closed by peer ({e})"
                            )));
                        }
                        return Err(MeshOtaError::Failed(format!(
                            "Mesh chunk transfer to {peer_addr} failed: {e}"
                        )));
                    }
                }
                offset += chunk.len() as u64;
            }
            manifests.push(StagedBinaryDigest {
                binary_name: name.clone(),
                sha256: digest,
                total_size,
            });
        }

        let commit = MeshFrame::CommitBinaryUpgrade {
            transfer_id,
            files: manifests,
            restart_daemon: true,
        };
        let (installed_dir, mut new_version, restarting) =
            match self.mesh.send_frame(peer_addr, &commit).await {
                Ok(MeshFrame::CommitBinaryUpgradeAck {
                    succeeded: true,
                    installed_dir,
                    new_version,
                    restarting,
                    ..
                }) => (installed_dir, new_version, restarting),
                Ok(MeshFrame::CommitBinaryUpgradeAck {
                    succeeded: false,
                    error,
                    ..
                }) => {
                    return Err(MeshOtaError::Failed(
                        error.unwrap_or_else(|| "remote commit failed".to_string()),
                    ));
                }
                Ok(MeshFrame::Reject { reason }) => {
                    return Err(MeshOtaError::UnsupportedByPeer(reason));
                }
                Ok(other) => {
                    return Err(MeshOtaError::Failed(format!(
                        "unexpected commit reply: {other:?}"
                    )));
                }
                Err(e) => {
                    return Err(MeshOtaError::Failed(format!(
                        "Mesh commit to {peer_addr} failed: {e}"
                    )));
                }
            };

        if restarting {
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            for _ in 0..18 {
                let _ = self.sync_mesh_and_refresh_caches().await;
                if let Ok(Some(s)) = self.store.get_server(server_id)
                    && s.status == ServerStatus::Online
                {
                    if s.daemon_version.is_some() {
                        new_version = s.daemon_version;
                    }
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }

        self.record_audit(
            "client",
            "server.upgrade_mesh",
            server_id,
            &format!("Pushed {} binaries over mTLS Mesh", bins.len()),
        );

        Ok(NodeUpgradeOutcome {
            server_id: server_id.to_string(),
            succeeded: true,
            method: "mesh_local_copy".to_string(),
            previous_version: prev_ver,
            new_version,
            restarted_daemon: restarting,
            desktop_updated: false,
            desktop_bin_path: None,
            message: format!(
                "Updated {} binaries over Mesh mTLS from {} -> {}",
                bins.len(),
                src_dir.display(),
                installed_dir
            ),
        })
    }

    async fn handle_remote_control_restart(&self, target: &str) -> L0Response {
        // Resolve target against both incompatible Mesh peers (control_only) and stored servers
        // (matching id, formal server_slug, ssh_alias, or node_id).
        let incomp = self
            .mesh
            .list_incompatible_peers()
            .into_iter()
            .find(|p| p.server_id == target || p.display_name == target || p.node_id == target);
        if let Some(peer) = incomp.as_ref().filter(|p| p.foreign) {
            return L0Response::Error {
                code: "foreign_peer".to_string(),
                message: format!(
                    "Server '{}' is running an unrecognized / foreign version — reinstall over SSH instead of restarting",
                    peer.display_name
                ),
            };
        }
        let stored = self.store.list_servers().ok().and_then(|list| {
            list.into_iter().find(|s| {
                s.id == target
                    || s.server_slug.as_deref() == Some(target)
                    || s.display_name == target
                    || s.node_id.as_deref() == Some(target)
            })
        });

        let canonical_target = stored
            .as_ref()
            .map(|s| {
                s.server_slug
                    .clone()
                    .unwrap_or_else(|| s.display_name.clone())
            })
            .or_else(|| incomp.as_ref().map(|p| p.display_name.clone()))
            .unwrap_or_else(|| target.to_string());
        let mesh_addr = incomp
            .as_ref()
            .map(|p| p.mesh_addr.clone())
            .or_else(|| stored.as_ref().and_then(|s| s.mesh_addr.clone()));
        let prev_ver = incomp
            .as_ref()
            .map(|p| p.app_version.clone())
            .or_else(|| stored.as_ref().and_then(|s| s.daemon_version.clone()));
        let ssh_endpoint = stored.as_ref().and_then(|s| s.ssh.clone());
        let ssh_alias = stored
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_else(|| target.to_string());

        if mesh_addr.is_none() && ssh_endpoint.is_none() {
            return L0Response::Error {
                code: "server_not_found".to_string(),
                message: format!("Server '{target}' has neither a Mesh address nor SSH endpoint"),
            };
        }

        let mut mesh_err: Option<String> = None;
        if let Some(addr) = mesh_addr.as_deref() {
            let req_id = format!(
                "restart-{}",
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            );
            let frame = MeshFrame::ControlRestart { request_id: req_id };
            match self.mesh.send_frame(addr, &frame).await {
                Ok(MeshFrame::ControlRestartAck {
                    accepted: true,
                    strategy,
                    pid: old_pid,
                    app_version,
                    message,
                    ..
                }) => {
                    // Give the detached self-restart helper time to cycle the daemon, then probe L0 Heartbeat briefly
                    // so we confirm the peer is responsive again when possible.
                    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
                    let mut back_online = false;
                    while tokio::time::Instant::now() < deadline {
                        let hb = MeshFrame::Heartbeat {
                            node_id: self.node_id.clone(),
                            timestamp: Utc::now(),
                        };
                        if matches!(
                            self.mesh.send_frame(addr, &hb).await,
                            Ok(MeshFrame::Heartbeat { .. })
                        ) {
                            back_online = true;
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                    self.record_audit(
                        "local",
                        "daemon.remote_control_restart",
                        &canonical_target,
                        &format!("via=mesh strategy={strategy} back_online={back_online}"),
                    );
                    let detail = if back_online {
                        format!("{message}; peer reconnected over Mesh")
                    } else {
                        format!("{message}; peer restart scheduled")
                    };
                    return L0Response::RestartResult {
                        target: canonical_target,
                        restarted: true,
                        method: "mesh".to_string(),
                        mode: "graceful".to_string(),
                        pid: old_pid,
                        app_version: app_version.or(prev_ver),
                        message: detail,
                    };
                }
                Ok(MeshFrame::ControlRestartAck {
                    accepted: false,
                    strategy,
                    message,
                    ..
                }) => {
                    if strategy == L0_STRATEGY_REJECTED {
                        return L0Response::Error {
                            code: "remote_restart_rejected".to_string(),
                            message,
                        };
                    }
                    mesh_err = Some(format!("{strategy}: {message}"));
                }
                Ok(other) => {
                    mesh_err = Some(format!("unexpected mesh reply: {other:?}"));
                }
                Err(e) => {
                    mesh_err = Some(e.to_string());
                }
            }
        }

        // Fallback: SSH restart when Mesh is unreachable/offline or remote self-restart was unavailable.
        if let Some(ssh) = ssh_endpoint {
            let ssh_target = ssh_alias.clone();
            let res = tokio::task::spawn_blocking(move || {
                tmate_ssh_bootstrap::restart_remote_daemon_via_ssh(&ssh_target, &ssh, 20)
            })
            .await;
            match res {
                Ok(Ok((pid, detail))) => {
                    self.record_audit(
                        "local",
                        "daemon.remote_control_restart",
                        &canonical_target,
                        &format!("via=ssh pid={pid:?}"),
                    );
                    return L0Response::RestartResult {
                        target: canonical_target,
                        restarted: true,
                        method: "ssh".to_string(),
                        mode: "graceful".to_string(),
                        pid,
                        app_version: prev_ver,
                        message: detail,
                    };
                }
                Ok(Err(ssh_err)) => {
                    let combined = match mesh_err {
                        Some(m) => {
                            format!("Mesh restart failed ({m}); SSH fallback failed: {ssh_err}")
                        }
                        None => format!("SSH restart failed: {ssh_err}"),
                    };
                    return L0Response::Error {
                        code: "remote_restart_failed".to_string(),
                        message: combined,
                    };
                }
                Err(join_err) => {
                    return L0Response::Error {
                        code: "remote_restart_failed".to_string(),
                        message: format!("SSH restart task panicked: {join_err}"),
                    };
                }
            }
        }

        L0Response::Error {
            code: "remote_restart_failed".to_string(),
            message: mesh_err.unwrap_or_else(|| {
                format!("Failed to restart '{canonical_target}': Mesh unreachable and no SSH endpoint configured")
            }),
        }
    }

    async fn handle_local_release_upgrade(
        &self,
        release_tag: Option<String>,
        artifact_url: Option<String>,
        expected_sha256: Option<String>,
    ) -> NodeUpgradeOutcome {
        let prev_ver = Some(DAEMON_VERSION.to_string());
        let install_dir = self.resolve_install_bin_dir();
        let explicit_url = artifact_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let raw_tag = release_tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("latest")
            .to_string();

        // R1: Resolve "latest" to a concrete release tag before downloading (when not using an
        // explicit artifact_url).
        let resolved_tag = if raw_tag.eq_ignore_ascii_case("latest") && explicit_url.is_none() {
            let allow_gh = self.is_github_cli_fallback_allowed();
            match tokio::task::spawn_blocking(move || fetch_latest_github_release(allow_gh)).await {
                Ok(Ok((tag, _))) => tag,
                Ok(Err(e)) => {
                    return NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: "github_release".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!("Failed to resolve 'latest' release tag: {e}"),
                    };
                }
                Err(e) => {
                    return NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: "github_release".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!("Failed to resolve 'latest' release tag: {e}"),
                    };
                }
            }
        } else {
            raw_tag
        };

        // R1: Refuse downgrades below the running daemon version (use ControlRollback for `*.prev`).
        if let (Some(cur), Some(tgt)) = (
            parse_semver_tuple(DAEMON_VERSION),
            parse_semver_tuple(&resolved_tag),
        ) && tgt < cur
        {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: "github_release".to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message: format!(
                    "Refusing downgrade from v{DAEMON_VERSION} to {resolved_tag}; use ControlRollback to restore *.prev"
                ),
            };
        }

        let (archive_url, checksums_url) = if let Some(url) = explicit_url {
            (url, None)
        } else {
            let plan = build_github_release_plan(
                "local",
                None,
                std::env::consts::OS,
                std::env::consts::ARCH,
                &resolved_tag,
                &self.advertise_mesh_addr(),
                "",
            );
            let desktop_bin = if cfg!(windows) {
                "tmate-desktop.exe"
            } else {
                "tmate-desktop"
            };
            let url = if install_dir.join(desktop_bin).is_file() {
                plan.archive_url.replace("tmate-server-", "tmate-desktop-")
            } else {
                plan.archive_url
            };
            (url, Some(plan.checksums_url))
        };

        let tmp_dir = self
            .config
            .data_dir
            .join("ota-stage")
            .join(new_id("gh-local"));
        let tmp_clone = tmp_dir.clone();
        let dl = tokio::task::spawn_blocking(move || {
            download_and_extract_github_release(
                &archive_url,
                checksums_url.as_deref(),
                expected_sha256.as_deref(),
                &tmp_clone,
            )
        })
        .await;
        let extracted_bins = match dl {
            Ok(Ok(bins)) => bins,
            Ok(Err(e)) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return NodeUpgradeOutcome {
                    server_id: "local".to_string(),
                    succeeded: false,
                    method: "github_release".to_string(),
                    previous_version: prev_ver,
                    new_version: None,
                    restarted_daemon: false,
                    desktop_updated: false,
                    desktop_bin_path: None,
                    message: e,
                };
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return NodeUpgradeOutcome {
                    server_id: "local".to_string(),
                    succeeded: false,
                    method: "github_release".to_string(),
                    previous_version: prev_ver,
                    new_version: None,
                    restarted_daemon: false,
                    desktop_updated: false,
                    desktop_bin_path: None,
                    message: format!("upgrade task failed: {e}"),
                };
            }
        };
        let res = self.install_local_binaries_atomic(
            &install_dir,
            &extracted_bins,
            prev_ver,
            "github_release",
            &format!("GitHub Release ({resolved_tag})"),
            Some(resolved_tag),
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
        res
    }

    async fn handle_upgrade_local_node(
        &self,
        source: UpdateSource,
        local_bin_dir: Option<String>,
        release_tag: Option<String>,
    ) -> Result<NodeUpgradeOutcome, (String, String)> {
        let prev_ver = Some(DAEMON_VERSION.to_string());
        let install_dir = self.resolve_install_bin_dir();

        if source == UpdateSource::GithubRelease {
            return Ok(self
                .handle_local_release_upgrade(release_tag, None, None)
                .await);
        }

        let (src_dir, bins) =
            match self.discover_upgrade_source_binaries(local_bin_dir.as_deref(), true) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: "local_atomic".to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: e,
                    });
                }
            };

        let outcome = self.install_local_binaries_atomic(
            &install_dir,
            &bins,
            prev_ver,
            "local_atomic",
            &src_dir.to_string_lossy(),
            None,
        );
        Ok(outcome)
    }

    fn install_local_binaries_atomic(
        &self,
        install_dir: &Path,
        bins: &[(String, PathBuf)],
        prev_ver: Option<String>,
        method: &str,
        source_label: &str,
        explicit_target_ver: Option<String>,
    ) -> NodeUpgradeOutcome {
        if let Err(e) = std::fs::create_dir_all(install_dir) {
            return NodeUpgradeOutcome {
                server_id: "local".to_string(),
                succeeded: false,
                method: method.to_string(),
                previous_version: prev_ver,
                new_version: None,
                restarted_daemon: false,
                desktop_updated: false,
                desktop_bin_path: None,
                message: format!("create {}: {e}", install_dir.display()),
            };
        }

        let db_backup = self.backup_db_before_upgrade();

        let mut installed_count = 0usize;
        let mut daemon_changed = false;
        let mut desktop_updated = false;
        let mut desktop_bin_path: Option<String> = None;
        let mut installed_tmated: Option<PathBuf> = None;
        let mut swapped_bins: Vec<String> = Vec::new();

        for (name, src) in bins {
            let dst = install_dir.join(name);
            let same_path = std::fs::canonicalize(src)
                .ok()
                .zip(std::fs::canonicalize(&dst).ok())
                .is_some_and(|(a, b)| a == b);
            let src_hash = sha256_file(src).ok();
            let dst_hash = if dst.is_file() {
                sha256_file(&dst).ok()
            } else {
                None
            };
            let changed = !same_path && src_hash != dst_hash;

            if changed {
                if let Err(e) = atomic_install_binary(src, &dst) {
                    return NodeUpgradeOutcome {
                        server_id: "local".to_string(),
                        succeeded: false,
                        method: method.to_string(),
                        previous_version: prev_ver,
                        new_version: None,
                        restarted_daemon: false,
                        desktop_updated: false,
                        desktop_bin_path: None,
                        message: format!("install '{name}' failed: {e}"),
                    };
                }
                swapped_bins.push(name.clone());
                installed_count += 1;
            }
            if name == "tmated" || name == "tmated.exe" {
                installed_tmated = Some(dst.clone());
                if changed {
                    daemon_changed = true;
                }
            }
            if name == "tmate-desktop" || name == "tmate-desktop.exe" {
                desktop_bin_path = Some(dst.to_string_lossy().to_string());
                if changed {
                    desktop_updated = true;
                }
            }
        }

        let new_version = installed_tmated
            .as_deref()
            .and_then(probe_binary_version)
            .or(explicit_target_ver)
            .or_else(|| Some(DAEMON_VERSION.to_string()));
        let version_differs = new_version.as_deref().is_some_and(|v| v != DAEMON_VERSION);
        let restarting = daemon_changed || version_differs;
        if restarting && let Some(bin) = installed_tmated {
            self.schedule_detached_upgrade_restart(
                bin,
                install_dir.to_path_buf(),
                swapped_bins,
                db_backup,
                prev_ver.clone(),
                new_version.clone(),
            );
        }

        self.record_audit(
            "client",
            "node.upgrade_local",
            "local",
            &format!("Updated {installed_count} local binaries from {source_label}"),
        );

        NodeUpgradeOutcome {
            server_id: "local".to_string(),
            succeeded: true,
            method: method.to_string(),
            previous_version: prev_ver,
            new_version,
            restarted_daemon: restarting,
            desktop_updated,
            desktop_bin_path,
            message: if installed_count == 0 {
                format!(
                    "Local binaries in {} are already up to date",
                    install_dir.display()
                )
            } else {
                format!(
                    "Updated {installed_count} binaries from {source_label} -> {}",
                    install_dir.display()
                )
            },
        }
    }

    async fn handle_execute_remote_bootstrap(
        &self,
        server_id: String,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
    ) -> ClientResponse {
        let srv_record = self.store.get_server(&server_id).ok().flatten();
        let ssh = srv_record.as_ref().and_then(|s| s.ssh.clone());
        let prev_ver = srv_record.as_ref().and_then(|s| s.daemon_version.clone());
        let existing_mesh_peer = self.peer_mesh_addr(&server_id);
        let token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let peer_addr = self.advertise_mesh_addr();
        let explicit_version_pin = release_tag
            .as_deref()
            .is_some_and(|t| !t.is_empty() && t != "latest");
        // Never default to `"latest"` (which may resolve to a pre-Epoch-1 release like v0.2.4
        // and silently reinstall the same incompatible binary onto a Foreign peer). Pin to the
        // local daemon's own SemVer tag when no explicit release tag is provided.
        let tag = resolve_bootstrap_release_tag(release_tag, env!("CARGO_PKG_VERSION"));
        let local_bins = find_local_server_binaries();
        let is_foreign_peer = srv_record
            .as_ref()
            .is_some_and(|s| s.status == ServerStatus::Foreign)
            || self.mesh.is_peer_foreign(
                &server_id,
                srv_record.as_ref().and_then(|s| s.node_id.as_deref()),
                existing_mesh_peer.as_deref(),
            );

        // Fast-fail missing GitHub release tags (404) BEFORE opening any SSH connection
        // when the target platform is already known to require a cross-platform release download.
        let known_os = srv_record
            .as_ref()
            .map(|s| s.capabilities.os.as_str())
            .filter(|s| !s.is_empty() && *s != "unknown")
            .unwrap_or(target_os.as_str())
            .to_string();
        let known_arch = srv_record
            .as_ref()
            .map(|s| s.capabilities.arch.as_str())
            .filter(|s| !s.is_empty() && *s != "unknown")
            .unwrap_or(target_arch.as_str())
            .to_string();
        let mut preflight_checked_url: Option<String> = None;
        let mut early_outcome: Option<(
            &'static str,
            tmate_ssh_bootstrap::RemoteBootstrapExecution,
        )> = None;
        if should_preflight_release_before_ssh(
            &known_os,
            &known_arch,
            std::env::consts::OS,
            std::env::consts::ARCH,
            is_foreign_peer,
            explicit_version_pin,
        ) {
            let preflight_plan = build_github_release_plan(
                &server_id,
                ssh.as_ref(),
                &known_os,
                &known_arch,
                &tag,
                &peer_addr,
                &token,
            );
            let check_url = preflight_plan.archive_url.clone();
            preflight_checked_url = Some(check_url.clone());
            let probe_res =
                tokio::task::spawn_blocking(move || probe_github_release_asset_status(&check_url))
                    .await
                    .unwrap_or(ReleaseAssetProbe::Unreachable);
            if probe_res == ReleaseAssetProbe::NotFound {
                let err_msg = format_bootstrap_download_failure(
                    &tag,
                    &known_os,
                    &known_arch,
                    "HTTP 404 Not Found",
                    "HTTP 404 Not Found",
                );
                early_outcome = Some((
                    "server.bootstrap_github",
                    tmate_ssh_bootstrap::RemoteBootstrapExecution {
                        succeeded: false,
                        fallback_required: true,
                        stdout: String::new(),
                        stderr: err_msg,
                        plan: preflight_plan,
                    },
                ));
            }
        }

        let (audit_action, outcome) = if let Some(early) = early_outcome {
            early
        } else {
            // Probe remote OS/arch and existing binaries first so we pick the right strategy.
            let ssh_probe = ssh.clone();
            let sid_probe = server_id.clone();
            let probe = tokio::task::spawn_blocking(move || {
                probe_remote_ssh_host(&sid_probe, ssh_probe.as_ref(), 10)
            })
            .await;
            let (effective_os, effective_arch, remote_already_installed) = match probe {
                Ok(p) => (
                    p.detected_os
                        .filter(|s| !s.is_empty() && s != "unknown")
                        .unwrap_or(target_os),
                    p.detected_arch
                        .filter(|s| !s.is_empty() && s != "unknown")
                        .unwrap_or(target_arch),
                    p.reachable && p.tmated_installed && p.tmate_installed,
                ),
                Err(_) => (target_os, target_arch, false),
            };
            let same_arch =
                effective_os == std::env::consts::OS && effective_arch == std::env::consts::ARCH;
            // 0. If the remote host already has tmated + tmate-ctl installed (and no specific version
            //    upgrade was requested, and the peer is NOT Foreign), try connecting/joining directly
            //    before downloading anything. Foreign (pre-Epoch-1) peers MUST reinstall fresh binaries.
            let existing_join_outcome =
                if remote_already_installed && !explicit_version_pin && !is_foreign_peer {
                    let join_plan = build_github_release_plan(
                        &server_id,
                        ssh.as_ref(),
                        &effective_os,
                        &effective_arch,
                        &tag,
                        &peer_addr,
                        &token,
                    );
                    let ssh_join = ssh.clone();
                    match tokio::task::spawn_blocking(move || {
                        execute_remote_existing_join(ssh_join.as_ref(), join_plan, 15)
                    })
                    .await
                    {
                        Ok(exec) if exec.succeeded => Some(exec),
                        _ => None,
                    }
                } else {
                    None
                };

            // Helper: try pushing a set of binaries over an existing Mesh connection first.
            let try_mesh_push = |mesh_peer: String,
                                 src_dir: PathBuf,
                                 bins: Vec<(String, PathBuf)>,
                                 prev_ver: Option<String>,
                                 server_id: String| async move {
                self.upgrade_remote_via_mesh(&server_id, &mesh_peer, &src_dir, &bins, prev_ver)
                    .await
            };

            if let Some(exec) = existing_join_outcome {
                ("server.bootstrap_existing_join", exec)
            } else if same_arch && !local_bins.is_empty() {
                // 1. Same OS/arch: prefer copying local binaries (Mesh first, fallback to SCP).
                let plan = build_github_release_plan(
                    &server_id,
                    ssh.as_ref(),
                    &effective_os,
                    &effective_arch,
                    "local-dev",
                    &peer_addr,
                    &token,
                );
                let mut mesh_outcome: Option<tmate_ssh_bootstrap::RemoteBootstrapExecution> = None;
                if let Some(mesh_peer) = existing_mesh_peer.clone() {
                    let src_dir = local_bins[0]
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| PathBuf::from("."));
                    let named_bins: Vec<(String, PathBuf)> = local_bins
                        .iter()
                        .filter_map(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| (n.to_string(), p.clone()))
                        })
                        .collect();
                    match try_mesh_push(
                        mesh_peer,
                        src_dir,
                        named_bins,
                        prev_ver.clone(),
                        server_id.clone(),
                    )
                    .await
                    {
                        Ok(o) if o.succeeded => {
                            mesh_outcome = Some(tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                succeeded: true,
                                fallback_required: false,
                                stdout: o.message,
                                stderr: String::new(),
                                plan: plan.clone(),
                            });
                        }
                        Ok(o) => {
                            tracing::info!(
                                server_id = %server_id,
                                msg = %o.message,
                                "Mesh local push did not succeed; falling back to SCP"
                            );
                        }
                        Err(MeshOtaError::UnsupportedByPeer(reason))
                        | Err(MeshOtaError::Failed(reason)) => {
                            tracing::info!(
                                server_id = %server_id,
                                reason = %reason,
                                "Mesh local push unavailable; falling back to SCP"
                            );
                        }
                    }
                }
                if let Some(out) = mesh_outcome {
                    ("server.bootstrap_local_mesh", out)
                } else {
                    let ssh_clone = ssh.clone();
                    let peer_addr_clone = peer_addr.clone();
                    let token_clone = token.clone();
                    match tokio::task::spawn_blocking(move || {
                        execute_remote_local_binary_bootstrap(
                            ssh_clone.as_ref(),
                            plan,
                            &local_bins,
                            &peer_addr_clone,
                            &token_clone,
                            15,
                        )
                    })
                    .await
                    {
                        Ok(out) => ("server.bootstrap_local_scp", out),
                        Err(e) => return err_resp("bootstrap_join", e),
                    }
                }
            } else {
                // 2. Different OS/arch: preflight release URL if not yet checked, then try remote GitHub pull.
                let plan = build_github_release_plan(
                    &server_id,
                    ssh.as_ref(),
                    &effective_os,
                    &effective_arch,
                    &tag,
                    &peer_addr,
                    &token,
                );
                let preflight_not_found =
                    if preflight_checked_url.as_deref() != Some(plan.archive_url.as_str()) {
                        let check_url = plan.archive_url.clone();
                        tokio::task::spawn_blocking(move || {
                            probe_github_release_asset_status(&check_url)
                        })
                        .await
                        .unwrap_or(ReleaseAssetProbe::Unreachable)
                            == ReleaseAssetProbe::NotFound
                    } else {
                        false
                    };
                if preflight_not_found {
                    let err_msg = format_bootstrap_download_failure(
                        &tag,
                        &effective_os,
                        &effective_arch,
                        "HTTP 404 Not Found",
                        "HTTP 404 Not Found",
                    );
                    (
                        "server.bootstrap_github",
                        tmate_ssh_bootstrap::RemoteBootstrapExecution {
                            succeeded: false,
                            fallback_required: true,
                            stdout: String::new(),
                            stderr: err_msg,
                            plan,
                        },
                    )
                } else {
                    let ssh_clone = ssh.clone();
                    let plan_for_remote = plan.clone();
                    let remote_out = match tokio::task::spawn_blocking(move || {
                        execute_remote_github_bootstrap(ssh_clone.as_ref(), plan_for_remote, 15)
                    })
                    .await
                    {
                        Ok(out) => out,
                        Err(e) => return err_resp("bootstrap_join", e),
                    };

                    if remote_out.succeeded {
                        ("server.bootstrap_github", remote_out)
                    } else {
                        // 3. Remote cannot reach GitHub: download locally (honoring local/WPAD proxy)
                        //    and relay to remote (Mesh first, fallback to SCP).
                        tracing::info!(
                            server_id = %server_id,
                            remote_err = %remote_out.stderr,
                            "Remote GitHub pull failed; attempting local download + relay"
                        );
                        let tmp_dir = std::env::temp_dir().join(format!(
                            "tmate-relay-{}-{}",
                            std::process::id(),
                            new_id("dl")
                        ));
                        let archive_url = plan.archive_url.clone();
                        let checksums_url = plan.checksums_url.clone();
                        let tmp_dl = tmp_dir.clone();
                        let dl_res = tokio::task::spawn_blocking(move || {
                            download_and_extract_github_release(
                                &archive_url,
                                Some(&checksums_url),
                                None,
                                &tmp_dl,
                            )
                        })
                        .await;

                        let relay_result = match dl_res {
                            Ok(Ok(downloaded_bins)) => {
                                let mut mesh_out: Option<
                                    tmate_ssh_bootstrap::RemoteBootstrapExecution,
                                > = None;
                                if let Some(mesh_peer) = existing_mesh_peer.clone() {
                                    match try_mesh_push(
                                        mesh_peer,
                                        tmp_dir.clone(),
                                        downloaded_bins.clone(),
                                        prev_ver.clone(),
                                        server_id.clone(),
                                    )
                                    .await
                                    {
                                        Ok(o) if o.succeeded => {
                                            mesh_out = Some(
                                                tmate_ssh_bootstrap::RemoteBootstrapExecution {
                                                    succeeded: true,
                                                    fallback_required: false,
                                                    stdout: format!(
                                                        "Downloaded locally & pushed via Mesh: {}",
                                                        o.message
                                                    ),
                                                    stderr: String::new(),
                                                    plan: plan.clone(),
                                                },
                                            );
                                        }
                                        Ok(o) => {
                                            tracing::info!(
                                                server_id = %server_id,
                                                msg = %o.message,
                                                "Mesh relay push did not succeed; falling back to SCP"
                                            );
                                        }
                                        Err(MeshOtaError::UnsupportedByPeer(reason))
                                        | Err(MeshOtaError::Failed(reason)) => {
                                            tracing::info!(
                                                server_id = %server_id,
                                                reason = %reason,
                                                "Mesh relay push unavailable; falling back to SCP"
                                            );
                                        }
                                    }
                                }

                                if let Some(out) = mesh_out {
                                    ("server.bootstrap_relay_mesh", out)
                                } else {
                                    let bin_paths: Vec<PathBuf> =
                                        downloaded_bins.into_iter().map(|(_, p)| p).collect();
                                    let ssh_clone = ssh.clone();
                                    let peer_addr_clone = peer_addr.clone();
                                    let token_clone = token.clone();
                                    let plan_scp = plan.clone();
                                    match tokio::task::spawn_blocking(move || {
                                        execute_remote_local_binary_bootstrap(
                                            ssh_clone.as_ref(),
                                            plan_scp,
                                            &bin_paths,
                                            &peer_addr_clone,
                                            &token_clone,
                                            20,
                                        )
                                    })
                                    .await
                                    {
                                        Ok(out) => ("server.bootstrap_relay_scp", out),
                                        Err(e) => {
                                            let _ = std::fs::remove_dir_all(&tmp_dir);
                                            return err_resp("bootstrap_join", e);
                                        }
                                    }
                                }
                            }
                            Ok(Err(local_err)) => {
                                let mut failed = remote_out;
                                failed.stderr = format_bootstrap_download_failure(
                                    &tag,
                                    &effective_os,
                                    &effective_arch,
                                    &failed.stderr,
                                    &local_err,
                                );
                                ("server.bootstrap_github", failed)
                            }
                            Err(e) => {
                                let _ = std::fs::remove_dir_all(&tmp_dir);
                                return err_resp("bootstrap_join", e);
                            }
                        };
                        let _ = std::fs::remove_dir_all(&tmp_dir);
                        relay_result
                    }
                }
            }
        };

        if outcome.succeeded {
            let _ = self.sync_mesh_and_refresh_caches().await;
        }
        self.record_audit(
            "client",
            audit_action,
            &outcome.plan.server_id,
            if outcome.succeeded {
                "succeeded"
            } else {
                "fallback_required"
            },
        );
        self.emit_event(
            "server.bootstrap",
            &outcome.plan.server_id,
            if outcome.succeeded {
                format!("Connected {} to Mesh", outcome.plan.server_id)
            } else {
                format!(
                    "Auto-connect failed for {} — manual fallback commands ready",
                    outcome.plan.server_id
                )
            },
            serde_json::json!({
                "succeeded": outcome.succeeded,
                "fallback_required": outcome.fallback_required
            }),
        );
        ClientResponse::BootstrapOutcome(RemoteBootstrapOutcome {
            succeeded: outcome.succeeded,
            fallback_required: outcome.fallback_required,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            plan: BootstrapPlanSummary {
                server_id: outcome.plan.server_id,
                target_os: outcome.plan.target_os,
                target_arch: outcome.plan.target_arch,
                release_tag: outcome.plan.release_tag,
                archive_url: outcome.plan.archive_url,
                checksums_url: outcome.plan.checksums_url,
                auto_ssh_command: outcome.plan.auto_ssh_command,
                manual_desktop_scp_commands: outcome.plan.manual_desktop_scp_commands,
                manual_direct_commands: outcome.plan.manual_direct_commands,
            },
        })
    }

    fn handle_build_bootstrap_plan(
        &self,
        server_id: String,
        target_os: String,
        target_arch: String,
        release_tag: Option<String>,
    ) -> ClientResponse {
        let srv = self.store.get_server(&server_id).ok().flatten();
        let ssh = srv.as_ref().and_then(|s| s.ssh.as_ref());
        let token = self
            .mesh
            .create_join_token_for(self.desired_slug_for_server(&server_id));
        let peer_addr = self.advertise_mesh_addr();
        let tag = resolve_bootstrap_release_tag(release_tag, env!("CARGO_PKG_VERSION"));
        let plan = build_github_release_plan(
            &server_id,
            ssh,
            &target_os,
            &target_arch,
            &tag,
            &peer_addr,
            &token,
        );
        ClientResponse::BootstrapPlan(BootstrapPlanSummary {
            server_id: plan.server_id,
            target_os: plan.target_os,
            target_arch: plan.target_arch,
            release_tag: plan.release_tag,
            archive_url: plan.archive_url,
            checksums_url: plan.checksums_url,
            auto_ssh_command: plan.auto_ssh_command,
            manual_desktop_scp_commands: plan.manual_desktop_scp_commands,
            manual_direct_commands: plan.manual_direct_commands,
        })
    }

    fn handle_scan_workspace(
        &self,
        server_id: String,
        root_path: String,
        name: Option<String>,
    ) -> ClientResponse {
        let server_id = self.canonical_server_id(&server_id);
        match scan_workspace(&server_id, &root_path, name) {
            Ok(mut ws) => {
                if let Ok(Some(existing)) = self
                    .store
                    .find_workspace_by_server_and_path(&server_id, &ws.root_path)
                {
                    ws.id = existing.id;
                    ws.workspace_num = existing.workspace_num;
                    ws.auto_checkpoint_enabled = existing.auto_checkpoint_enabled;
                } else {
                    ws.workspace_num = self.store.alloc_workspace_num(&server_id).unwrap_or(1);
                }
                if let Err(e) = self.store.upsert_workspace(&ws) {
                    return err_resp("storage", e);
                }
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "workspace",
                    &ws.id,
                    &serde_json::to_string(&ws).unwrap_or_default(),
                );
                self.emit_event(
                    "workspace.scanned",
                    &ws.id,
                    format!("Scanned workspace '{}' ({} repos)", ws.name, ws.repos.len()),
                    serde_json::json!({ "repos": ws.repos.len() }),
                );
                ClientResponse::Workspace(ws)
            }
            Err(e) => err_resp("workspace_scan", e),
        }
    }

    fn handle_set_auto_checkpoint(&self, workspace_id: String, enabled: bool) -> ClientResponse {
        let Ok(Some(mut ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        ws.auto_checkpoint_enabled = enabled;
        ws.updated_at = Utc::now();
        if let Err(e) = self.store.upsert_workspace(&ws) {
            return err_resp("storage", e);
        }
        self.emit_event(
            "workspace.checkpoint_policy",
            &ws.id,
            format!("Auto-checkpoint set to {enabled} for '{}'", ws.name),
            serde_json::json!({ "enabled": enabled }),
        );
        ClientResponse::Workspace(ws)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_create_pane(
        &self,
        server_id: String,
        working_dir: String,
        workspace_name: Option<String>,
        title: Option<String>,
        runtime: tmate_domain::RuntimeKind,
        use_devcontainer: bool,
        aliases: Vec<String>,
        venv: Option<String>,
        extra_args: Vec<String>,
        workspace_id: Option<String>,
        tab_num: Option<u32>,
        cols: Option<u16>,
        rows: Option<u16>,
        is_forwarded: bool,
    ) -> ClientResponse {
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&server_id) {
            let req_workspace_id = workspace_id.clone();
            let req_working_dir = working_dir.clone();
            let req_workspace_name = workspace_name.clone();
            let req_tab_num = tab_num;
            let remote_resp = self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::CreatePane {
                        server_id: "local".into(),
                        working_dir,
                        workspace_name,
                        title,
                        runtime,
                        use_devcontainer,
                        aliases,
                        venv,
                        extra_args,
                        workspace_id,
                        tab_num,
                        cols,
                        rows,
                    },
                )
                .await;
            if let ClientResponse::Pane(mut sess) = remote_resp {
                sess.server_id = server_id.clone();
                // Runner socket belongs to the remote node's filesystem, never local.
                sess.runner_socket = None;

                // N-1 rolling compatibility: if the remote peer is an older tmated that did not
                // populate workspace_id / wX / tY / pZ, allocate them locally so multi-tab
                // handoffs stay grouped in one Workspace with unique smallest-free addresses.
                if sess.workspace_id.trim().is_empty()
                    || sess.workspace_num == 0
                    || sess.tab_num == 0
                    || sess.pane_num == 0
                {
                    let ws = req_workspace_id
                        .as_deref()
                        .filter(|id| !id.trim().is_empty())
                        .and_then(|id| self.store.get_workspace(id).ok().flatten())
                        .or_else(|| {
                            let sid = sess.workspace_id.trim();
                            if sid.is_empty() {
                                None
                            } else {
                                self.store.get_workspace(sid).ok().flatten()
                            }
                        })
                        .or_else(|| {
                            let dir = if !sess.working_dir.trim().is_empty() {
                                sess.working_dir.as_str()
                            } else {
                                req_working_dir.as_str()
                            };
                            self.store
                                .ensure_workspace(&server_id, dir, req_workspace_name)
                                .ok()
                        });
                    if let Some(ws) = ws {
                        sess.workspace_id = ws.id.clone();
                        sess.workspace_num = ws.workspace_num;
                        if sess.tab_num == 0 {
                            sess.tab_num = req_tab_num
                                .filter(|&n| n > 0)
                                .unwrap_or_else(|| self.store.alloc_tab_num(&ws.id).unwrap_or(1));
                        }
                        if sess.pane_num == 0 {
                            sess.pane_num =
                                self.store.alloc_pane_num(&ws.id, sess.tab_num).unwrap_or(1);
                        }
                    }
                }

                let _ = self.store.upsert_pane(&sess);
                let display_server = self.display_server_slug(&sess.server_id);
                let display_addr = format!(
                    "{}/w{}/t{}/p{}",
                    display_server, sess.workspace_num, sess.tab_num, sess.pane_num
                );
                self.emit_event(
                    "pane.created_remote",
                    &sess.id,
                    format!(
                        "Started remote pane {} ({}) on {}",
                        sess.title, display_addr, display_server
                    ),
                    serde_json::json!({ "server_id": display_server, "addr": display_addr }),
                );
                return ClientResponse::Pane(sess);
            }
            return remote_resp;
        }

        let Some(srv) = self.resolve_server(&server_id) else {
            let label = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("server {label} not found"),
            };
        };
        let server_id = self.canonical_server_id(&srv.id);
        if srv.status != ServerStatus::Online {
            let label = self.display_server_slug(&server_id);
            return ClientResponse::Error {
                code: "server_not_online".into(),
                message: format!(
                    "server {label} is {:?}; initialize/connect it first",
                    srv.status
                ),
            };
        }

        let trimmed_dir = working_dir.trim();
        let work_path = if trimmed_dir.is_empty() || trimmed_dir == "~" {
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
        } else if let Some(rest) = trimmed_dir.strip_prefix("~/") {
            dirs::home_dir()
                .map(|h| h.join(rest))
                .unwrap_or_else(|| PathBuf::from(trimmed_dir))
        } else {
            PathBuf::from(trimmed_dir)
        };
        let resolved_working_dir = work_path.to_string_lossy().to_string();
        if !work_path.exists()
            && let Err(e) = std::fs::create_dir_all(&work_path)
        {
            return err_resp("io", e);
        }

        let selected_aliases: Vec<PathAlias> = srv
            .path_aliases
            .iter()
            .filter(|a| aliases.is_empty() || aliases.contains(&a.name))
            .cloned()
            .collect();
        let selected_venv: Option<LocalVenv> = venv
            .as_deref()
            .and_then(|vname| srv.local_venvs.iter().find(|v| v.name == vname).cloned());

        let pane_id = new_id("pane");

        // Resolve the existing Workspace when `workspace_id` is explicitly provided (new Tab/Pane
        // inside an existing Workspace) or when an existing Workspace already owns
        // `(server_id, normalized root_path)` so reopening a directory preserves its `ws-*` ID
        // and `wX` number instead of churning identity.
        let req_ws_id = workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let workspace = match req_ws_id
            .as_deref()
            .and_then(|id| self.store.get_workspace(id).ok().flatten())
            .or_else(|| {
                self.store
                    .find_workspace_by_server_and_path(&server_id, &resolved_working_dir)
                    .ok()
                    .flatten()
            }) {
            Some(existing) => existing,
            None => match self.store.create_workspace_with_id(
                req_ws_id,
                &server_id,
                &resolved_working_dir,
                workspace_name.clone(),
            ) {
                Ok(ws) => ws,
                Err(e) => return err_resp("storage", e),
            },
        };
        let resolved_tab_num = match tab_num.filter(|&n| n > 0) {
            Some(n) => n,
            None => match self.store.alloc_tab_num(&workspace.id) {
                Ok(n) => n,
                Err(e) => return err_resp("storage", e),
            },
        };
        let resolved_pane_num = match self.store.alloc_pane_num(&workspace.id, resolved_tab_num) {
            Ok(n) => n,
            Err(e) => return err_resp("storage", e),
        };
        let display_server = self.display_server_slug(&server_id);
        let tmate_addr = format!(
            "{}/w{}/t{}/p{}",
            display_server, workspace.workspace_num, resolved_tab_num, resolved_pane_num
        );

        let ws_name = workspace_name.unwrap_or_else(|| workspace.name.clone());
        let initial_cols = cols.unwrap_or(120).max(20);
        let initial_rows = rows.unwrap_or(32).max(8);

        let spawned = match self
            .spawn_runner_for_pane(
                &pane_id,
                &server_id,
                &workspace.id,
                &ws_name,
                &tmate_addr,
                &work_path,
                runtime,
                use_devcontainer,
                &srv.capabilities,
                &selected_aliases,
                selected_venv.as_ref(),
                &extra_args,
                initial_cols,
                initial_rows,
            )
            .await
        {
            Ok(s) => s,
            Err((code, message)) => return ClientResponse::Error { code, message },
        };

        let session_title =
            title.unwrap_or_else(|| format!("{} · {}", spawned.agent_label, ws_name));
        let now = Utc::now();
        let session = PaneRecord {
            id: pane_id.clone(),
            title: session_title,
            workspace_id: workspace.id.clone(),
            workspace_num: workspace.workspace_num,
            tab_num: resolved_tab_num,
            pane_num: resolved_pane_num,
            workspace_name: ws_name,
            server_id,
            working_dir: resolved_working_dir,
            task_folder_path: None,
            runtime,
            agent_label: spawned.agent_label,
            use_devcontainer,
            status: PaneStatus::Running,
            runner_id: Some(spawned.runner_id),
            runner_socket: Some(spawned.runner_endpoint),
            attached_aliases: selected_aliases.into_iter().map(|a| a.name).collect(),
            selected_venv: selected_venv.map(|v| v.name),
            created_at: now,
            updated_at: now,
            version: 1,
            detected_agent: None,
            runner_version: None,
            runner_pid: None,
            runner_vt_snapshot: None,
            runner_started_at: None,
            runner_build_mtime: None,
            active_tool: None,
            unread_completed: false,
        };

        if let Err(e) = self.store.upsert_pane(&session) {
            return err_resp("storage", e);
        }
        self.emit_event(
            "pane.created",
            &session.id,
            format!(
                "Started {} ({}) on {}",
                session.title, tmate_addr, display_server
            ),
            serde_json::json!({ "detached_runner": true, "addr": tmate_addr }),
        );
        self.ensure_pane_output_pumps();
        ClientResponse::Pane(session)
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_runner_for_pane(
        &self,
        pane_id: &str,
        server_id: &str,
        workspace_id: &str,
        workspace_name: &str,
        tmate_addr: &str,
        work_path: &Path,
        runtime: tmate_domain::RuntimeKind,
        use_devcontainer: bool,
        capabilities: &tmate_domain::ServerCapabilities,
        selected_aliases: &[PathAlias],
        selected_venv: Option<&LocalVenv>,
        extra_args: &[String],
        initial_cols: u16,
        initial_rows: u16,
    ) -> Result<SpawnedRunner, (String, String)> {
        let runner_id = new_id("run");

        let launch = resolve_launch_command(
            pane_id,
            runtime,
            use_devcontainer,
            work_path,
            selected_aliases,
            capabilities,
            extra_args,
        )
        .map_err(|e| ("runtime_unavailable".to_string(), e.to_string()))?;

        let projection =
            project_server_local_environment(work_path, selected_aliases, selected_venv)
                .map_err(|e| ("alias_projection".to_string(), e.to_string()))?;

        let mut launch_args = launch.args.clone();
        let mut env_vars = projection.env_vars;
        env_vars.extend(launch.env);
        env_vars.insert("TMATE_ADDR".to_string(), tmate_addr.to_string());
        env_vars.insert("TMATE_SERVER_ID".to_string(), server_id.to_string());
        env_vars.insert("TMATE_WORKSPACE_ID".to_string(), workspace_id.to_string());
        env_vars.insert("TMATE_PANE_ID".to_string(), pane_id.to_string());

        if let Ok(Some(team)) = self.store.find_team_by_workspace(workspace_id) {
            env_vars.insert("TMATE_TEAM_ID".to_string(), team.id);
            let alias = team
                .members
                .iter()
                .find(|m| m.workspace_id == workspace_id)
                .map(|m| m.alias.clone())
                .filter(|a| !a.trim().is_empty())
                .unwrap_or_else(|| workspace_name.to_string());
            env_vars.insert("TMATE_TEAM_ALIAS".to_string(), alias);
            env_vars.insert("TMATE_TEAM_HOP_DEPTH".to_string(), "0".to_string());
        }
        let (dotenv_gen, dotenv_token) = {
            let guard = self.cred_proxy_state.read().expect("cred proxy state lock");
            if guard.dotenv_enabled {
                env_vars.extend(guard.dotenv_vars.clone());
            }
            (guard.dotenv_generation, guard.dotenv_token.clone())
        };
        // Attach Teammate's pane-scoped Login Shell integration (per-launch agent wrappers for
        // copilot/claude/codex/gemini + zero-fork live `.env` refresh when the proxy is active).
        if runtime == tmate_domain::RuntimeKind::LoginShell
            && extra_args.is_empty()
            && let Ok(hooks) = ensure_shell_env_hooks(&self.config.data_dir)
        {
            let prog_stem = Path::new(&launch.program)
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_pwsh = matches!(prog_stem.as_str(), "pwsh" | "powershell");

            if let Some(proxy) = &self.cred_proxy {
                let gen_file = dotenv_gen_file_path(&self.config.data_dir);
                let _ = write_dotenv_gen_file(&self.config.data_dir, dotenv_gen);
                env_vars.insert(
                    "TMATE_ENV_GEN_FILE".to_string(),
                    gen_file.to_string_lossy().to_string(),
                );
                env_vars.insert("TMATE_ENV_GEN".to_string(), dotenv_gen.to_string());
                env_vars.insert("TMATE_ENV_TOKEN".to_string(), dotenv_token);
                env_vars.insert(
                    "TMATE_ENV_URL".to_string(),
                    format!(
                        "{}/_tmate/{}",
                        proxy.proxy_url(),
                        if is_pwsh { "env.ps1" } else { "env.sh" }
                    ),
                );
            }

            if prog_stem == "zsh" {
                if let Ok(orig) = std::env::var("ZDOTDIR")
                    && !orig.is_empty()
                {
                    env_vars.insert("TMATE_ORIG_ZDOTDIR".to_string(), orig);
                }
                env_vars.insert(
                    "ZDOTDIR".to_string(),
                    hooks.zsh_dir.to_string_lossy().to_string(),
                );
            } else if prog_stem == "bash" && launch_args == vec!["-l".to_string()] {
                launch_args = vec![
                    "--rcfile".to_string(),
                    hooks.bash_init.to_string_lossy().to_string(),
                    "-i".to_string(),
                ];
            } else if is_pwsh {
                let ps_init = hooks.pwsh_init.to_string_lossy().replace('\'', "''");
                let dot_source = format!(". '{ps_init}'");
                if let Some(cmd_pos) = launch_args
                    .iter()
                    .position(|a| a.eq_ignore_ascii_case("-Command"))
                    && cmd_pos + 1 < launch_args.len()
                {
                    launch_args[cmd_pos + 1].push_str("; ");
                    launch_args[cmd_pos + 1].push_str(&dot_source);
                } else {
                    launch_args.push("-NoLogo".to_string());
                    launch_args.push("-NoExit".to_string());
                    launch_args.push("-Command".to_string());
                    launch_args.push(dot_source);
                }
            }
        }
        #[cfg(windows)]
        {
            let has_explicit_path = env_vars.keys().any(|k| k.eq_ignore_ascii_case("PATH"));
            if !has_explicit_path && let Some(fresh_path) = rebuild_windows_registry_path() {
                env_vars.insert("PATH".to_string(), fresh_path);
            }
        }
        let hs_cfg = self.load_hindsight_config();
        if hs_cfg.enabled {
            let ws_key = if !workspace_name.trim().is_empty() {
                workspace_name.to_string()
            } else {
                work_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "default".to_string())
            };
            let provider = HindsightProvider::new(hs_cfg, None);
            env_vars.extend(provider.build_agent_env_vars(&ws_key));
        }

        let runner_endpoint = runner_ipc_endpoint(&self.config.data_dir, &runner_id);
        let descriptor_path = self
            .config
            .data_dir
            .join("runners")
            .join(format!("{runner_id}.json"));

        // Always spawn a detached `tmate-runner` binary so live PTYs (and their loopback Agent
        // HTTP endpoints) survive `tmated` online upgrades.
        let Some(runner_bin) = &self.config.runner_binary else {
            return Err((
                "runner_missing".to_string(),
                "tmate-runner binary not found next to tmated (build with `cargo build -p tmate-runner` or reinstall Teammate)".to_string(),
            ));
        };
        // Phase 1: spawn runner in pending mode so it binds its loopback HTTP server & per-runner
        // token before the agent starts.
        spawn_detached_runner_pending(
            runner_bin,
            &runner_id,
            pane_id,
            &runner_endpoint,
            &descriptor_path,
            work_path,
            initial_cols,
            initial_rows,
        )
        .map_err(|e| ("runner_spawn".to_string(), e.to_string()))?;
        if !wait_for_runner_ready(&runner_endpoint).await {
            return Err((
                "runner_timeout".to_string(),
                format!("detached tmate-runner failed to become ready at {runner_endpoint}"),
            ));
        }

        // Phase 2: query runner's loopback Agent HTTP address & per-runner token over L2,
        // materialize non-invasive per-pane Hook & MCP wiring, attach the L2 Agent Bridge,
        // and send `RunnerRequest::StartPty`.
        if let Ok(RunnerResponse::Info(info)) =
            send_runner_request(&runner_endpoint, &RunnerRequest::GetInfo).await
            && let (Some(http_addr), Some(agent_token)) = (info.agent_http_addr, info.agent_token)
        {
            let runner_bin_str = runner_bin.to_string_lossy().to_string();
            let endpoints = tmate_agent_adapters::AgentControlEndpoints {
                hook_url: format!("http://{http_addr}/hook"),
                mcp_url: format!("http://{http_addr}/mcp"),
                token: agent_token,
                pane_id: pane_id.to_string(),
                runner_bin: Some(runner_bin_str.clone()),
                state_dir: self.config.data_dir.join("agent-hooks").join(pane_id),
            };
            if let Ok(wiring) = tmate_agent_adapters::materialize_agent_wiring(runtime, &endpoints)
            {
                if !wiring.prepend_args.is_empty() {
                    let mut combined = wiring.prepend_args;
                    combined.extend(launch_args);
                    launch_args = combined;
                }
                env_vars.extend(wiring.env);
            }
        }

        // Ensure agent HTTP clients (MCP / hooks) bypass corporate proxies for loopback.
        let inherited_env: BTreeMap<String, String> = std::env::vars().collect();
        merge_loopback_no_proxy(&mut env_vars, &inherited_env);

        self.attach_runner_agent_bridge(
            runner_id.clone(),
            pane_id.to_string(),
            runner_endpoint.clone(),
        );

        match send_runner_request(
            &runner_endpoint,
            &RunnerRequest::StartPty {
                program: launch.program,
                args: launch_args,
                working_dir: work_path.to_string_lossy().to_string(),
                env: env_vars,
                cols: initial_cols,
                rows: initial_rows,
            },
        )
        .await
        {
            Ok(RunnerResponse::Ok) => {}
            Ok(RunnerResponse::Error { message }) => {
                let _ = send_runner_request(&runner_endpoint, &RunnerRequest::Terminate).await;
                return Err(("runner_spawn".to_string(), message));
            }
            Ok(other) => {
                let _ = send_runner_request(&runner_endpoint, &RunnerRequest::Terminate).await;
                return Err((
                    "runner_spawn".to_string(),
                    format!("unexpected runner response starting pty: {other:?}"),
                ));
            }
            Err(e) => {
                let _ = send_runner_request(&runner_endpoint, &RunnerRequest::Terminate).await;
                return Err(("runner_spawn".to_string(), e.to_string()));
            }
        }

        Ok(SpawnedRunner {
            runner_id,
            runner_endpoint,
            agent_label: launch.agent_label,
        })
    }

    async fn handle_stop_pane(&self, pane_id: String, is_forwarded: bool) -> ClientResponse {
        let Ok(Some(mut sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            let remote_resp = self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::StopPane {
                        pane_id: pane_id.clone(),
                    },
                )
                .await;
            if let ClientResponse::Pane(mut updated) = remote_resp {
                updated.server_id = sess.server_id;
                updated.runner_socket = None;
                let _ = self.store.upsert_pane(&updated);
                self.prune_closed_pane_from_teams(&updated.id);
                return ClientResponse::Pane(updated);
            }
            return remote_resp;
        }
        // Persist Completed + clear runner_socket BEFORE terminating the runner so the always-on
        // L2 pump or ListPanes cannot mistake an explicit user close for a runner crash.
        let old_endpoint = sess.runner_socket.take();
        sess.status = PaneStatus::Completed;
        sess.updated_at = Utc::now();
        sess.version += 1;
        let _ = self.store.upsert_pane(&sess);
        self.prune_closed_pane_from_teams(&sess.id);
        if let Some(endpoint) = old_endpoint.as_deref() {
            let _ = send_runner_request(endpoint, &RunnerRequest::Terminate).await;
        }
        let display_server = self.display_server_slug(&sess.server_id);
        let display_addr = format!(
            "{}/w{}/t{}/p{}",
            display_server, sess.workspace_num, sess.tab_num, sess.pane_num
        );
        self.emit_event(
            "pane.stopped",
            &pane_id,
            format!("Stopped pane {pane_id} ({display_addr})"),
            serde_json::json!({ "addr": display_addr }),
        );
        ClientResponse::Pane(sess)
    }

    async fn handle_read_terminal(
        &self,
        pane_id: String,
        since_offset: u64,
        wait_ms: Option<u64>,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::ReadTerminal {
                        pane_id,
                        since_offset,
                        wait_ms,
                    },
                )
                .await;
        }

        let wait_deadline = wait_ms
            .filter(|ms| *ms > 0)
            .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms.min(30_000)));

        if let Some(endpoint) = sess.runner_socket.as_deref() {
            let mut legacy_backoff_ms: u64 = 25;
            loop {
                let remaining_ms = wait_deadline.map(|deadline| {
                    deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis() as u64
                });
                let req_wait = remaining_ms.filter(|&ms| ms > 0);
                match send_runner_request(
                    endpoint,
                    &RunnerRequest::ReadOutput {
                        since_offset,
                        wait_ms: req_wait,
                    },
                )
                .await
                {
                    Ok(RunnerResponse::Output {
                        next_offset,
                        data,
                        exited,
                        exit_code,
                        working_dir,
                        detected_agent,
                        detected_agent_checked,
                    }) => {
                        if data.is_empty()
                            && !exited
                            && !detected_agent_checked
                            && working_dir.is_none()
                            && let Some(deadline) = wait_deadline
                        {
                            let now = std::time::Instant::now();
                            if now < deadline {
                                // Only reached when talking to an older `tmate-runner` that
                                // ignores `wait_ms` and returns immediately; use adaptive
                                // backoff instead of a tight busy-poll loop.
                                let sleep_ms =
                                    legacy_backoff_ms
                                        .min(deadline.saturating_duration_since(now).as_millis()
                                            as u64);
                                if sleep_ms > 0 {
                                    tokio::time::sleep(std::time::Duration::from_millis(sleep_ms))
                                        .await;
                                }
                                legacy_backoff_ms = (legacy_backoff_ms * 2).min(120);
                                continue;
                            }
                        }
                        if !data.is_empty()
                            || exited
                            || detected_agent_checked
                            || working_dir.is_some()
                        {
                            self.apply_runner_output_metadata(
                                &pane_id,
                                working_dir,
                                detected_agent,
                                detected_agent_checked,
                                exited,
                                exit_code,
                            );
                        }
                        self.auto_link_prs_from_terminal_output(&sess, &data);
                        return ClientResponse::Terminal(TerminalChunk {
                            pane_id,
                            next_offset,
                            data,
                            exited,
                            exit_code,
                        });
                    }
                    Ok(RunnerResponse::Error { message }) => {
                        return ClientResponse::Error {
                            code: "runner_error".into(),
                            message,
                        };
                    }
                    Err(e) => return err_resp("runner_unreachable", e),
                    _ => {
                        return ClientResponse::Error {
                            code: "runner_protocol".into(),
                            message: "unexpected runner response".into(),
                        };
                    }
                }
            }
        }

        ClientResponse::Error {
            code: "pane_inactive".into(),
            message: format!("pane {pane_id} has no live runner"),
        }
    }

    async fn handle_write_terminal(
        &self,
        pane_id: String,
        data: Vec<u8>,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            return self
                .forward_request_to_peer(&peer_addr, ClientRequest::WriteTerminal { pane_id, data })
                .await;
        }
        let Some(endpoint) = sess.runner_socket.as_deref() else {
            return ClientResponse::Error {
                code: "pane_inactive".into(),
                message: format!("pane {pane_id} has no live runner"),
            };
        };
        match send_runner_request(endpoint, &RunnerRequest::WriteInput { data }).await {
            Ok(RunnerResponse::Ok) => ClientResponse::Ok {
                message: "written".into(),
            },
            Ok(RunnerResponse::Error { message }) => ClientResponse::Error {
                code: "runner_error".into(),
                message,
            },
            Err(e) => err_resp("runner_unreachable", e),
            _ => ClientResponse::Ok {
                message: "written".into(),
            },
        }
    }

    async fn handle_resize_terminal(
        &self,
        pane_id: String,
        cols: u16,
        rows: u16,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(sess)) = self.store.get_pane(&pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {pane_id} not found"),
            };
        };
        if !is_forwarded && let Some(peer_addr) = self.peer_mesh_addr(&sess.server_id) {
            return self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::ResizeTerminal {
                        pane_id,
                        cols,
                        rows,
                    },
                )
                .await;
        }
        let Some(endpoint) = sess.runner_socket.as_deref() else {
            return ClientResponse::Error {
                code: "pane_inactive".into(),
                message: format!("pane {pane_id} has no live runner"),
            };
        };
        match send_runner_request(endpoint, &RunnerRequest::Resize { cols, rows }).await {
            Ok(_) => ClientResponse::Ok {
                message: "resized".into(),
            },
            Err(e) => err_resp("runner_unreachable", e),
        }
    }

    fn handle_link_pr(
        &self,
        repo: String,
        number: u64,
        title: String,
        branch: String,
        workspace_id: Option<String>,
        pane_id: Option<String>,
    ) -> ClientResponse {
        let ws_name = workspace_id
            .as_deref()
            .and_then(|id| self.store.get_workspace(id).ok().flatten())
            .map(|w| w.name);
        let pr = make_linked_pr(
            repo,
            number,
            title,
            branch,
            workspace_id,
            ws_name,
            pane_id,
            Some("local".to_string()),
        );
        if let Err(e) = self.store.upsert_pr(&pr) {
            return err_resp("storage", e);
        }
        let _ = self.store.append_local_causal_event(
            &self.node_id,
            "pr",
            &pr.id,
            &serde_json::to_string(&pr).unwrap_or_default(),
        );
        self.emit_event(
            "pr.linked",
            &pr.id,
            format!("Linked PR {}", pr.id),
            serde_json::json!({ "repo": pr.repo, "number": pr.number }),
        );
        ClientResponse::Pr(pr)
    }

    fn auto_link_prs_from_terminal_output(&self, sess: &PaneRecord, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        if !text.contains("github.com/") {
            return;
        }
        let refs = GitHubForgeAdapter.extract_pr_refs(&text);
        if refs.is_empty() {
            return;
        }
        let existing = self.store.list_prs().unwrap_or_default();
        let ws_name = self
            .store
            .get_workspace(&sess.workspace_id)
            .ok()
            .flatten()
            .map(|w| w.name);

        for (repo, number, _url) in refs {
            let pr_id = format!("{repo}#{number}");
            if existing.iter().any(|p| p.id == pr_id) {
                continue;
            }
            let pr = make_linked_pr(
                repo,
                number,
                format!("PR #{number} (detected in {})", sess.title),
                "detected".to_string(),
                Some(sess.workspace_id.clone()),
                ws_name.clone(),
                Some(sess.id.clone()),
                Some(sess.server_id.clone()),
            );
            if self.store.upsert_pr(&pr).is_ok() {
                let _ = self.store.append_local_causal_event(
                    &self.node_id,
                    "pr",
                    &pr.id,
                    &serde_json::to_string(&pr).unwrap_or_default(),
                );
                self.emit_event(
                    "pr.auto_linked",
                    &pr.id,
                    format!("Auto-linked PR {} from pane '{}'", pr.id, sess.title),
                    serde_json::json!({ "repo": pr.repo, "number": pr.number, "pane_id": sess.id }),
                );
            }
        }
    }

    async fn handle_sync_prs(&self, repo_filter: Option<String>) -> ClientResponse {
        // Respect Two-Zone Credentials: only invoke local `gh` CLI when Dynamic `GithubCli` is enabled.
        let gh_enabled = self
            .store
            .list_dynamic_credentials()
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.kind == tmate_domain::DynamicCredentialKind::GithubCli)
            .map(|c| c.enabled)
            .unwrap_or(false);

        if !gh_enabled {
            let prs = self.store.list_prs().unwrap_or_default();
            return ClientResponse::PrSync(PrSyncReport {
                repos_synced: Vec::new(),
                prs_updated: 0,
                prs,
                warning: Some(
                    "GitHub CLI (gh) dynamic credential toggle is OFF — enable it in Credentials to sync live PR status."
                        .to_string(),
                ),
            });
        }

        let existing = self.store.list_prs().unwrap_or_default();
        let mut target_repos: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        if let Some(r) = repo_filter.filter(|s| !s.trim().is_empty()) {
            target_repos.insert(r.trim().to_string());
        } else {
            for pr in &existing {
                target_repos.insert(pr.repo.clone());
            }
            for ws in self.store.list_workspaces().unwrap_or_default() {
                if let Some(r) = infer_github_repo_from_git_remote(Path::new(&ws.root_path)) {
                    target_repos.insert(r);
                }
                for m in &ws.repos {
                    let repo_path = Path::new(&ws.root_path).join(&m.relative_path);
                    if let Some(r) = infer_github_repo_from_git_remote(&repo_path) {
                        target_repos.insert(r);
                    }
                }
            }
            if let Some(hint) = &self.config.repo_root_hint
                && let Some(r) = infer_github_repo_from_git_remote(hint)
            {
                target_repos.insert(r);
            }
        }

        if target_repos.is_empty() {
            return ClientResponse::PrSync(PrSyncReport {
                repos_synced: Vec::new(),
                prs_updated: 0,
                prs: existing,
                warning: Some(
                    "No GitHub repositories detected yet. Link a PR or scan a workspace with a GitHub origin remote."
                        .to_string(),
                ),
            });
        }

        let existing_by_id: BTreeMap<String, tmate_domain::PrRecord> =
            existing.into_iter().map(|p| (p.id.clone(), p)).collect();

        let repos_vec: Vec<String> = target_repos.into_iter().collect();
        let mut synced_repos = Vec::new();
        let mut updated_count = 0usize;
        let mut warnings = Vec::new();

        for repo in repos_vec {
            let repo_clone = repo.clone();
            let fetched =
                tokio::task::spawn_blocking(move || sync_repo_prs_via_gh(&repo_clone)).await;
            match fetched {
                Ok(Ok(prs)) => {
                    synced_repos.push(repo);
                    for mut pr in prs {
                        if let Some(prev) = existing_by_id.get(&pr.id) {
                            pr.workspace_id = prev.workspace_id.clone();
                            pr.workspace_name = prev.workspace_name.clone();
                            pr.pane_id = prev.pane_id.clone();
                            pr.server_id = prev.server_id.clone();
                        }
                        if self.store.upsert_pr(&pr).is_ok() {
                            let _ = self.store.append_local_causal_event(
                                &self.node_id,
                                "pr",
                                &pr.id,
                                &serde_json::to_string(&pr).unwrap_or_default(),
                            );
                            updated_count += 1;
                        }
                    }
                }
                Ok(Err(e)) => warnings.push(format!("{repo}: {e}")),
                Err(e) => warnings.push(format!("{repo}: {e}")),
            }
        }

        let all_prs = self.store.list_prs().unwrap_or_default();
        self.emit_event(
            "pr.synced",
            &self.node_id,
            format!(
                "Synced {} PRs across {} GitHub repo(s)",
                updated_count,
                synced_repos.len()
            ),
            serde_json::json!({ "repos": synced_repos, "updated": updated_count }),
        );
        ClientResponse::PrSync(PrSyncReport {
            repos_synced: synced_repos,
            prs_updated: updated_count,
            prs: all_prs,
            warning: if warnings.is_empty() {
                None
            } else {
                Some(warnings.join("; "))
            },
        })
    }

    fn credential_catalog_view(
        &self,
    ) -> Result<CredentialCatalogView, tmate_storage::StorageError> {
        // Re-probe local metadata (named pipe / hosts.yml) so newly installed/authenticated
        // tools like `gh` appear without restarting `tmated`.
        let _ = self.seed_dynamic_credentials();
        let dynamic = self.store.list_dynamic_credentials()?;
        Ok(CredentialCatalogView { dynamic })
    }

    async fn handle_toggle_dynamic_cred(
        &self,
        kind: tmate_domain::DynamicCredentialKind,
        enabled: bool,
    ) -> ClientResponse {
        let Ok(mut list) = self.store.list_dynamic_credentials() else {
            return ClientResponse::Error {
                code: "storage".into(),
                message: "failed to list dynamic credentials".into(),
            };
        };
        let Some(cred) = list.iter_mut().find(|c| c.kind == kind) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: "dynamic credential not found".into(),
            };
        };
        cred.enabled = enabled;
        if let Err(e) = self.store.upsert_dynamic_credential(cred) {
            return err_resp("storage", e);
        }
        self.record_audit(
            "client",
            "credential.toggle_dynamic",
            &cred.id,
            &format!("enabled={enabled}"),
        );
        self.emit_event(
            "credential.toggled",
            &cred.id,
            format!("Toggled {} -> {}", cred.display_name, enabled),
            serde_json::json!({ "enabled": enabled }),
        );
        if kind == tmate_domain::DynamicCredentialKind::GithubCli {
            self.refresh_dynamic_gh_token_and_sync(true).await;
        }
        match self.credential_catalog_view() {
            Ok(view) => ClientResponse::Credentials(view),
            Err(e) => err_resp("storage", e),
        }
    }

    /// Create a live **Needs You** approval card and suspend until any user client resolves it
    /// via optimistic CAS `ResolveApproval` (or until `timeout` expires).
    pub async fn request_interactive_approval(
        &self,
        server_id: &str,
        kind: &str,
        summary: String,
        timeout: std::time::Duration,
    ) -> Result<bool, String> {
        let item = tmate_domain::ApprovalItem {
            id: new_id("apr"),
            pane_id: None,
            bot_run_id: None,
            server_id: server_id.to_string(),
            kind: kind.to_string(),
            summary: summary.clone(),
            status: ApprovalStatus::Pending,
            version: 1,
            created_at: Utc::now(),
        };
        let approval_id = item.id.clone();
        self.store
            .upsert_approval(&item)
            .map_err(|e| e.to_string())?;
        let _ = self.store.append_local_causal_event(
            &self.node_id,
            "approval",
            &item.id,
            &serde_json::to_string(&item).unwrap_or_default(),
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_approval_waiters
            .lock()
            .expect("pending_approval_waiters lock")
            .insert(approval_id.clone(), tx);
        self.emit_event(
            "approval.created",
            &approval_id,
            summary,
            serde_json::json!({ "kind": kind, "server_id": server_id }),
        );

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(approved)) => Ok(approved),
            Ok(Err(_)) => Err("approval waiter canceled".to_string()),
            Err(_) => {
                self.pending_approval_waiters
                    .lock()
                    .expect("pending_approval_waiters lock")
                    .remove(&approval_id);
                let _ = self.store.resolve_approval_cas(&approval_id, false, 1);
                Err("approval request timed out".to_string())
            }
        }
    }

    async fn handle_request_dynamic_cred_use(
        &self,
        kind: tmate_domain::DynamicCredentialKind,
        reason: String,
        target_host: Option<String>,
        _timeout_secs: u64,
    ) -> ClientResponse {
        let Ok(list) = self.store.list_dynamic_credentials() else {
            return ClientResponse::Error {
                code: "storage".into(),
                message: "failed to read dynamic credential state".into(),
            };
        };
        let Some(cred) = list.into_iter().find(|c| c.kind == kind) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: "dynamic credential not found".into(),
            };
        };
        let host_label = target_host.as_deref().unwrap_or("(default)");
        if !cred.enabled {
            self.record_audit(
                "client",
                "credential.dynamic_denied",
                &cred.id,
                &format!("Disabled: {reason} (host={host_label})"),
            );
            return ClientResponse::Error {
                code: "credential_disabled".into(),
                message: format!(
                    "{} is currently toggled OFF in Credentials",
                    cred.display_name
                ),
            };
        }

        self.record_audit(
            "client",
            "credential.dynamic_use",
            &cred.id,
            &format!("Granted: {reason} (host={host_label})"),
        );
        ClientResponse::Ok {
            message: format!("Allowed {}", cred.display_name),
        }
    }

    fn record_bot_run_and_approval(&self, rule: &BotRule, run: &BotRun) -> bool {
        let inserted = self.store.insert_bot_run_once(run).unwrap_or(false);
        if !inserted {
            return false;
        }
        self.emit_event(
            "bot.run",
            &run.id,
            run.summary.clone(),
            serde_json::json!({ "rule_id": rule.id, "status": run.status }),
        );
        if let Some(apr) = build_approval_for_bot_run(rule, run)
            && self.store.upsert_approval(&apr).is_ok()
        {
            let _ = self.store.append_local_causal_event(
                &self.node_id,
                "approval",
                &apr.id,
                &serde_json::to_string(&apr).unwrap_or_default(),
            );
            self.emit_event(
                "approval.created",
                &apr.id,
                apr.summary.clone(),
                serde_json::json!({ "bot_run_id": run.id, "rule_id": rule.id }),
            );
        }
        true
    }

    /// Evaluate all enabled local scheduled Bot rules whose cron slot matches `now`.
    /// Uses `insert_bot_run_once` with deterministic `idempotency_key` so each slot fires once.
    pub fn run_scheduled_bots_tick(&self, now: DateTime<Utc>) -> usize {
        let Ok(rules) = self.store.list_bot_rules() else {
            return 0;
        };
        let mut fired = 0usize;
        for rule in rules {
            if !rule.enabled || rule.target_server_id != "local" {
                continue;
            }
            let BotTrigger::Schedule { ref cron } = rule.trigger else {
                continue;
            };
            let Some(slot) = cron_slot_for_time(cron, now) else {
                continue;
            };
            let work_dir = rule
                .workspace_id
                .as_deref()
                .and_then(|id| self.store.get_workspace(id).ok().flatten())
                .map(|w| PathBuf::from(w.root_path))
                .unwrap_or_else(std::env::temp_dir);
            if let Ok(run) = evaluate_bot_rule(&rule, &self.node_id, &slot, &work_dir, false)
                && self.record_bot_run_and_approval(&rule, &run)
            {
                fired += 1;
            }
        }
        fired
    }

    fn handle_trigger_bot_now(&self, rule_id: String) -> ClientResponse {
        let Ok(rules) = self.store.list_bot_rules() else {
            return ClientResponse::Error {
                code: "storage".into(),
                message: "failed to list bot rules".into(),
            };
        };
        let Some(rule) = rules.into_iter().find(|r| r.id == rule_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("bot rule {rule_id} not found"),
            };
        };
        let work_dir = rule
            .workspace_id
            .as_deref()
            .and_then(|id| self.store.get_workspace(id).ok().flatten())
            .map(|w| PathBuf::from(w.root_path))
            .unwrap_or_else(std::env::temp_dir);
        let slot = format!("manual-{}", Utc::now().timestamp_millis());
        match evaluate_bot_rule(&rule, &self.node_id, &slot, &work_dir, true) {
            Ok(run) => {
                self.record_bot_run_and_approval(&rule, &run);
                ClientResponse::BotRun(run)
            }
            Err(e) => err_resp("bot_eval", e),
        }
    }

    async fn handle_handoff_workspace(
        &self,
        workspace_id: String,
        target_server_id: String,
        target_root_path: Option<String>,
    ) -> ClientResponse {
        let Ok(Some(mut ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        let mut delta = match package_workspace_delta(&ws) {
            Ok(d) => d,
            Err(e) => return err_resp("delta_package", e),
        };

        // Layer 1 Agent Memory: bundle a deterministic, secret-scrubbed `HANDOFF.md` inside
        // every Workspace Delta so the agent on the destination server resumes seamlessly even
        // offline without external memory services.
        let hs_cfg = self.load_hindsight_config();
        let hs_mcp_url = if hs_cfg.enabled {
            Some(HindsightProvider::new(hs_cfg.clone(), None).mcp_endpoint(&ws.name))
        } else {
            None
        };
        let recent_notes: Vec<String> = self
            .memory
            .recall(Some(&ws.name), "", 8)
            .unwrap_or_default()
            .into_iter()
            .map(|e| format!("[{:?}] {}", e.kind, e.content))
            .collect();
        let touched_repos: Vec<String> = delta
            .repos
            .iter()
            .map(|r| {
                format!(
                    "{} ({})",
                    r.relative_path,
                    r.branch.as_deref().unwrap_or("HEAD")
                )
            })
            .collect();
        let from_canonical = self.canonical_server_id(&ws.primary_server_id);
        let to_canonical = self.canonical_server_id(&target_server_id);
        let dossier = HandoffDossier {
            workspace_name: ws.name.clone(),
            from_server_id: from_canonical,
            to_server_id: to_canonical.clone(),
            goal: format!(
                "Continue workspace '{}' on '{}' with {} packaged repositories.",
                ws.name,
                to_canonical,
                delta.repos.len()
            ),
            touched_repos,
            recent_notes,
            next_steps: vec![],
            hindsight_mcp_url: hs_mcp_url,
            generated_at: Utc::now(),
        };
        let handoff_md = dossier.render_markdown();
        delta.root_files.retain(|f| f.relative_path != "HANDOFF.md");
        delta.root_files.push(InlineFile {
            relative_path: "HANDOFF.md".to_string(),
            content: handoff_md.as_bytes().to_vec(),
        });

        let _ = self.memory.remember(
            &ws.name,
            MemoryKind::Handoff,
            &format!(
                "Handed off '{}' from {} to {} ({} repos)",
                ws.name,
                ws.primary_server_id,
                target_server_id,
                delta.repos.len()
            ),
            vec!["handoff".to_string(), target_server_id.clone()],
            &ws.primary_server_id,
        );
        if hs_cfg.enabled && hs_cfg.auto_retain_on_handoff {
            let provider = HindsightProvider::new(hs_cfg, None);
            let bank = provider.workspace_bank_id(&ws.name);
            let tags = vec!["handoff".to_string(), target_server_id.clone()];
            if let Err(e) = provider
                .retain(&bank, &handoff_md, "workspace-handoff", &tags, true)
                .await
            {
                tracing::warn!("Hindsight retain on handoff failed (non-fatal): {e}");
            }
        }

        let delta_json = match serde_json::to_string(&delta) {
            Ok(j) => j,
            Err(e) => return err_resp("delta_serialize", e),
        };
        let delta_bytes = delta_json.len();

        let (target_path_str, patches) =
            if let Some(peer_addr) = self.peer_mesh_addr(&target_server_id) {
                // Real cross-server Mesh transfer!
                let frame = MeshFrame::ApplyWorkspaceDelta {
                    workspace_name: ws.name.clone(),
                    target_root: target_root_path,
                    delta_json,
                    read_only_slot: false,
                };
                match self.mesh.send_frame(&peer_addr, &frame).await {
                    Ok(MeshFrame::ApplyWorkspaceDeltaAck {
                        target_path,
                        patches_applied,
                        workspace,
                    }) => {
                        if let Some(mut remote_ws) = workspace {
                            remote_ws.primary_server_id = target_server_id.clone();
                            let _ = self.store.upsert_workspace(&remote_ws);
                        }
                        (target_path, patches_applied)
                    }
                    Ok(MeshFrame::Reject { reason }) => {
                        return ClientResponse::Error {
                            code: "remote_delta_rejected".into(),
                            message: reason,
                        };
                    }
                    Ok(other) => {
                        return ClientResponse::Error {
                            code: "mesh_protocol".into(),
                            message: format!("unexpected delta ack: {other:?}"),
                        };
                    }
                    Err(e) => return err_resp("mesh_delta_push", e),
                }
            } else {
                let isolated_fallback = self
                    .config
                    .data_dir
                    .join("handoff-targets")
                    .join(&target_server_id)
                    .join(&ws.name);
                let requested = target_root_path.map(|raw| {
                    let trimmed = raw.trim();
                    if trimmed == "~" {
                        dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
                    } else if let Some(rest) = trimmed.strip_prefix("~/") {
                        dirs::home_dir()
                            .map(|h| h.join(rest))
                            .unwrap_or_else(|| PathBuf::from(trimmed))
                    } else {
                        PathBuf::from(trimmed)
                    }
                });
                let home_dir = dirs::home_dir();
                let outcome = match resolve_and_apply_workspace_delta(
                    &delta,
                    requested.as_deref(),
                    &isolated_fallback,
                    home_dir.as_deref(),
                ) {
                    Ok(o) => o,
                    Err(e) => return err_resp("delta_apply", e),
                };
                let target_dir = outcome.target_path;
                let patches = outcome.patches_applied;
                if let Ok(new_ws) =
                    scan_workspace(&target_server_id, &target_dir, Some(ws.name.clone()))
                {
                    let _ = self.store.upsert_workspace(&new_ws);
                }
                (target_dir.to_string_lossy().to_string(), patches)
            };

        let from_server_label = self.display_server_slug(&ws.primary_server_id);
        let target_server_label = self.display_server_slug(&target_server_id);
        ws.ownership = WorkspaceOwnership::HandedOffReadOnly;
        ws.updated_at = Utc::now();
        let _ = self.store.upsert_workspace(&ws);

        let report = HandoffReport {
            workspace_id: ws.id.clone(),
            from_server_id: from_server_label,
            to_server_id: target_server_label.clone(),
            target_path: target_path_str,
            repos_packaged: delta.repos.len(),
            patches_packaged: patches,
            delta_bytes,
            source_marked_read_only: true,
        };
        self.emit_event(
            "workspace.handed_off",
            &ws.id,
            format!(
                "Handed off '{}' to {} ({} patches, {} bytes)",
                ws.name, target_server_label, patches, delta_bytes
            ),
            serde_json::json!({ "target_server": target_server_label, "patches": patches }),
        );
        ClientResponse::Handoff(report)
    }

    async fn handle_remote_verify(
        &self,
        workspace_id: String,
        target_server_id: String,
        command: String,
    ) -> ClientResponse {
        let Ok(Some(ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };
        let delta = match package_workspace_delta(&ws) {
            Ok(d) => d,
            Err(e) => return err_resp("delta_package", e),
        };
        let delta_json = match serde_json::to_string(&delta) {
            Ok(j) => j,
            Err(e) => return err_resp("delta_serialize", e),
        };
        let delta_bytes = delta_json.len();

        let (slot_path_str, patches) =
            if let Some(peer_addr) = self.peer_mesh_addr(&target_server_id) {
                let frame = MeshFrame::ApplyWorkspaceDelta {
                    workspace_name: ws.name.clone(),
                    target_root: None,
                    delta_json,
                    read_only_slot: true,
                };
                match self.mesh.send_frame(&peer_addr, &frame).await {
                    Ok(MeshFrame::ApplyWorkspaceDeltaAck {
                        target_path,
                        patches_applied,
                        ..
                    }) => (target_path, patches_applied),
                    Ok(MeshFrame::Reject { reason }) => {
                        return ClientResponse::Error {
                            code: "remote_verify_rejected".into(),
                            message: reason,
                        };
                    }
                    Ok(other) => {
                        return ClientResponse::Error {
                            code: "mesh_protocol".into(),
                            message: format!("unexpected verify delta ack: {other:?}"),
                        };
                    }
                    Err(e) => return err_resp("mesh_delta_push", e),
                }
            } else {
                let slot_dir = self
                    .config
                    .data_dir
                    .join("remote-verify-slots")
                    .join(&target_server_id)
                    .join(format!("{}--ro", ws.name));
                let patches = match apply_workspace_delta(&delta, &slot_dir) {
                    Ok(n) => n,
                    Err(e) => return err_resp("delta_apply", e),
                };
                (slot_dir.to_string_lossy().to_string(), patches)
            };

        let from_server_label = self.display_server_slug(&ws.primary_server_id);
        let target_server_label = self.display_server_slug(&target_server_id);
        self.emit_event(
            "workspace.remote_verify",
            &ws.id,
            format!(
                "Prepared read-only Remote Verify slot on {} for `{command}`",
                target_server_label
            ),
            serde_json::json!({ "target_server": target_server_label, "command": command }),
        );
        ClientResponse::Handoff(HandoffReport {
            workspace_id: ws.id,
            from_server_id: from_server_label,
            to_server_id: target_server_label,
            target_path: slot_path_str,
            repos_packaged: delta.repos.len(),
            patches_packaged: patches,
            delta_bytes,
            source_marked_read_only: false,
        })
    }

    fn handle_plan_self_evolve(&self, idea: String) -> ClientResponse {
        let repo_root = self
            .config
            .repo_root_hint
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let worktrees_root = self.config.data_dir.join("self-evolve-worktrees");
        let plan = build_self_evolve_plan(&repo_root, &idea, &worktrees_root);
        self.emit_event(
            "self_evolve.planned",
            &plan.slug,
            format!(
                "Planned Self-Evolve branch {} ({})",
                plan.branch,
                plan.trial_mode.as_label()
            ),
            serde_json::json!({ "branch": plan.branch, "trial_mode": plan.trial_mode.as_label() }),
        );
        ClientResponse::SelfEvolvePlan(SelfEvolvePlanView {
            slug: plan.slug,
            branch: plan.branch,
            worktree_path: plan.worktree_path.to_string_lossy().to_string(),
            trial_mode: plan.trial_mode.as_label().to_string(),
            bootstrap_prompt: plan.bootstrap_prompt,
        })
    }

    fn resolve_self_evolve_repo_root(&self) -> PathBuf {
        if let Some(hint) = &self.config.repo_root_hint
            && hint.join("AGENTS.md").exists()
        {
            return hint.clone();
        }
        if let Some(compile_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            && compile_root.join("AGENTS.md").exists()
        {
            return compile_root.to_path_buf();
        }
        self.config
            .repo_root_hint
            .clone()
            .unwrap_or_else(|| PathBuf::from("."))
    }

    async fn handle_launch_self_evolve(
        &self,
        idea: String,
        agent: tmate_domain::RuntimeKind,
        target_server_id: String,
        agent_profile: Option<String>,
    ) -> ClientResponse {
        let repo_root = self.resolve_self_evolve_repo_root();
        let worktrees_root = self.config.data_dir.join("self-evolve-worktrees");
        let trimmed_idea = idea.trim();
        let effective_idea = if trimmed_idea.is_empty() {
            format!("interactive-{}", Utc::now().format("%H%M%S"))
        } else {
            trimmed_idea.to_string()
        };
        let plan = build_self_evolve_plan(&repo_root, &effective_idea, &worktrees_root);

        let plan_for_git = plan.clone();
        let repo_for_git = repo_root.clone();
        let provision =
            tokio::task::spawn_blocking(move || materialize_worktree(&repo_for_git, &plan_for_git))
                .await;

        let prov = match provision {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return err_resp("self_evolve_worktree", e),
            Err(e) => return err_resp("self_evolve_join", e),
        };

        let ws_name = format!("self-evolve-{}", plan.slug);
        let title = format!("Self-Evolve · {}", plan.slug);
        let worktree_str = prov.worktree_path.to_string_lossy().to_string();

        // Build a concise interactive bootstrap prompt so any supported agent automatically
        // loads AGENTS.md, .agents/skills/self-evolve/SKILL.md, and .tm/self-evolve-brief.md.
        let bootstrap_prompt = if trimmed_idea.is_empty() {
            format!(
                "You are running inside an isolated Teammate Self-Improve git worktree on branch `{}` at `{}`. \
                 Read `.tm/self-evolve-brief.md`, `AGENTS.md`, and `.agents/skills/self-evolve/SKILL.md`. \
                 Greet the user in 2 short lines confirming the isolated branch/worktree is ready, \
                 and ask what they want to improve in Teammate. Once they reply, implement the change \
                 strictly inside this worktree, run cargo fmt/test/clippy, and trial safely without touching main.",
                plan.branch, worktree_str
            )
        } else {
            format!(
                "You are running inside an isolated Teammate Self-Improve git worktree on branch `{}` at `{}`. \
                 Read `.tm/self-evolve-brief.md`, `AGENTS.md`, and `.agents/skills/self-evolve/SKILL.md`, \
                 then implement, verify (cargo fmt/test/clippy), and safely trial this improvement: {}",
                plan.branch, worktree_str, trimmed_idea
            )
        };

        let default_profile_id = match agent {
            tmate_domain::RuntimeKind::CopilotCli => "copilot",
            tmate_domain::RuntimeKind::OpenCode => "opencode",
            tmate_domain::RuntimeKind::ClaudeCode => "claude",
            tmate_domain::RuntimeKind::CodexCli => "codex",
            tmate_domain::RuntimeKind::GeminiCli => "gemini",
            _ => "shell",
        };
        let profile = agent_profile
            .as_deref()
            .and_then(tmate_agent_adapters::find_self_improve_agent)
            .or_else(|| tmate_agent_adapters::find_self_improve_agent(default_profile_id))
            .expect("built-in shell profile always exists");

        let caps = self
            .store
            .get_server(&target_server_id)
            .ok()
            .flatten()
            .map(|s| s.capabilities)
            .unwrap_or_default();
        let (effective_runtime, extra_args) =
            tmate_agent_adapters::build_self_improve_launch_args(profile, &bootstrap_prompt, &caps);

        let sess_resp = self
            .handle_create_pane(
                target_server_id,
                worktree_str.clone(),
                Some(ws_name),
                Some(title),
                effective_runtime,
                false,
                vec![],
                None,
                extra_args,
                None,
                None,
                None,
                None,
                false,
            )
            .await;

        let session = match sess_resp {
            ClientResponse::Pane(s) => s,
            other => return other,
        };

        self.emit_event(
            "self_evolve.launched",
            &plan.slug,
            format!(
                "Launched Self-Evolve pane '{}' in isolated worktree {}",
                plan.branch, worktree_str
            ),
            serde_json::json!({
                "branch": plan.branch,
                "worktree_path": worktree_str,
                "pane_id": session.id,
                "created_new": prov.created_new
            }),
        );

        ClientResponse::SelfEvolveLaunched(Box::new(SelfEvolveLaunchView {
            plan: SelfEvolvePlanView {
                slug: plan.slug,
                branch: plan.branch,
                worktree_path: worktree_str,
                trial_mode: plan.trial_mode.as_label().to_string(),
                bootstrap_prompt: plan.bootstrap_prompt,
            },
            worktree_created: prov.created_new,
            brief_path: prov.brief_path.to_string_lossy().to_string(),
            pane: session,
        }))
    }

    async fn handle_delete_self_evolve_worktree(&self, workspace_id: String) -> ClientResponse {
        let workspace_id = workspace_id.trim().to_string();
        if workspace_id.is_empty() {
            return ClientResponse::Error {
                code: "invalid_request".into(),
                message: "workspace_id is required".into(),
            };
        }

        let ws = match self.store.get_workspace(&workspace_id) {
            Ok(Some(ws)) => ws,
            Ok(None) => {
                return ClientResponse::Error {
                    code: "not_found".into(),
                    message: format!("workspace {workspace_id} not found"),
                };
            }
            Err(e) => return err_resp("store_error", e),
        };

        let Some(slug) = ws.name.strip_prefix("self-evolve-") else {
            return ClientResponse::Error {
                code: "invalid_workspace".into(),
                message: format!("workspace '{}' is not a Self-Evolve workspace", ws.name),
            };
        };

        let panes_in_ws: Vec<PaneRecord> = match self.store.list_panes() {
            Ok(panes) => panes
                .into_iter()
                .filter(|p| p.workspace_id == workspace_id)
                .collect(),
            Err(e) => return err_resp("store_error", e),
        };

        // Ownership guard: never touch Mesh-synced remote peer Self-Evolve workspaces or panes.
        if let Err(msg) = validate_local_self_evolve_ownership(&self.node_id, &ws, &panes_in_ws) {
            return ClientResponse::Error {
                code: "not_local_owner".into(),
                message: msg,
            };
        }

        let branch = format!("self-evolve/{slug}");
        if let Err(e) = validate_self_evolve_branch(&branch) {
            return err_resp("invalid_branch", e);
        }

        let worktrees_root = self.config.data_dir.join("self-evolve-worktrees");
        let worktree_path = PathBuf::from(&ws.root_path);
        if let Err(e) = validate_self_evolve_worktree_path(&worktrees_root, &worktree_path) {
            return err_resp("invalid_worktree_path", e);
        }

        // Stop any live panes inside this worktree first so Windows/Unix processes release
        // open directory handles before `git worktree remove --force`.
        let mut stopped_any = false;
        for pane in &panes_in_ws {
            if pane.status == tmate_domain::PaneStatus::Running {
                let _ = self.handle_stop_pane(pane.id.clone(), false).await;
                stopped_any = true;
            }
        }
        if stopped_any {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }

        let repo_root = self.resolve_self_evolve_repo_root();
        let branch_for_git = branch.clone();
        let worktree_for_git = worktree_path.clone();
        let git_res = tokio::task::spawn_blocking(move || {
            remove_worktree_and_branch(
                &repo_root,
                &worktrees_root,
                &worktree_for_git,
                &branch_for_git,
            )
        })
        .await;

        match git_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return err_resp("self_evolve_delete", e),
            Err(e) => return err_resp("self_evolve_join", e),
        }

        if let Err(e) = self.store.delete_workspace_and_panes(&workspace_id) {
            return err_resp("store_error", e);
        }

        let worktree_str = worktree_path.to_string_lossy().to_string();
        self.emit_event(
            "self_evolve.deleted",
            slug,
            format!(
                "Deleted Self-Evolve worktree {} and branch '{}'",
                worktree_str, branch
            ),
            serde_json::json!({
                "workspace_id": workspace_id,
                "branch": branch,
                "worktree_path": worktree_str,
            }),
        );

        ClientResponse::Ok {
            message: format!("Deleted worktree & branch {branch}"),
        }
    }

    fn load_hindsight_config(&self) -> HindsightConfig {
        self.store
            .get_meta("hindsight_config")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<HindsightConfig>(&raw).ok())
            .unwrap_or_default()
    }

    fn load_dotenv_config(&self) -> tmate_domain::DotenvConfig {
        self.store
            .get_meta("dotenv_config")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<tmate_domain::DotenvConfig>(&raw).ok())
            .unwrap_or_default()
    }

    fn handle_get_dotenv_config(&self) -> ClientResponse {
        ClientResponse::DotenvConfig(self.load_dotenv_config())
    }

    async fn handle_save_dotenv_config(
        &self,
        mut config: tmate_domain::DotenvConfig,
    ) -> ClientResponse {
        let prev = self.load_dotenv_config();
        config.generation = prev.generation.saturating_add(1).max(1);
        let json = match serde_json::to_string(&config) {
            Ok(j) => j,
            Err(e) => return err_resp("serialize", e),
        };
        if let Err(e) = self.store.set_meta("dotenv_config", &json) {
            return err_resp("storage", e);
        }

        let parsed_vars = config.parsed_vars();
        self.apply_local_env_to_proxy(&config);

        // Bump monotonic remote env generation and push merged (.env + ephemeral dynamic vars)
        // to all online Mesh peers (never persisted to remote disk).
        self.remote_env_generation
            .fetch_max(config.generation, Ordering::SeqCst);
        self.remote_env_generation.fetch_add(1, Ordering::SeqCst);
        self.sync_peer_envs(true).await;

        self.emit_event(
            "env.dotenv_updated",
            "dotenv",
            format!(
                "Dotenv v{} saved ({} vars, {})",
                config.generation,
                parsed_vars.len(),
                if config.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            serde_json::json!({
                "generation": config.generation,
                "enabled": config.enabled,
                "var_count": parsed_vars.len(),
                "disabled_servers": config.disabled_servers,
            }),
        );
        ClientResponse::DotenvConfig(config)
    }

    fn handle_sync_remote_dotenv(
        &self,
        enabled: bool,
        vars: BTreeMap<String, String>,
        generation: u64,
    ) -> ClientResponse {
        let next_gen = {
            let mut guard = self
                .cred_proxy_state
                .write()
                .expect("cred proxy state lock");
            guard.dotenv_enabled = enabled;
            let effective_gen = generation.max(guard.dotenv_generation.saturating_add(1));
            let active_vars = if enabled { vars } else { BTreeMap::new() };
            guard.set_dotenv_vars(active_vars, effective_gen);
            effective_gen
        };
        let _ = write_dotenv_gen_file(&self.config.data_dir, next_gen);
        ClientResponse::Ok {
            message: format!("synced dotenv v{next_gen}"),
        }
    }

    fn is_dynamic_gh_enabled(&self) -> bool {
        self.store
            .list_dynamic_credentials()
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.kind == tmate_domain::DynamicCredentialKind::GithubCli)
            .map(|c| c.enabled && c.detected_locally)
            .unwrap_or(false)
    }

    /// Update the in-memory ephemeral dynamic credential map forwarded to remote peers.
    /// Returns `(changed, effective_generation)`.
    pub fn set_forwarded_dynamic_vars(&self, vars: BTreeMap<String, String>) -> (bool, u64) {
        let mut guard = self
            .forwarded_dynamic_vars
            .write()
            .expect("forwarded_dynamic_vars lock");
        if *guard == vars {
            return (false, self.remote_env_generation.load(Ordering::SeqCst));
        }
        *guard = vars;
        let next_gen = self
            .remote_env_generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        (true, next_gen)
    }

    /// Push merged `.env` + ephemeral dynamic credential vars (e.g. `GH_TOKEN`) strictly in memory
    /// to online Mesh peers. Skips peers already at `current_gen` unless `force_all` is true, and
    /// clears sync tracking for offline peers so reconnecting/restarted peers re-sync automatically.
    pub async fn sync_peer_envs(&self, force_all: bool) {
        let config = self.load_dotenv_config();
        let dyn_vars = self
            .forwarded_dynamic_vars
            .read()
            .expect("forwarded_dynamic_vars lock")
            .clone();
        let current_gen = self.remote_env_generation.load(Ordering::SeqCst);

        let Ok(servers) = self.store.list_servers() else {
            return;
        };

        let mut targets: Vec<(String, String)> = Vec::new();
        {
            let mut synced = self
                .peer_env_sync_gen
                .lock()
                .expect("peer_env_sync_gen lock");
            for srv in servers {
                if srv.id == "local" {
                    continue;
                }
                if srv.status != ServerStatus::Online {
                    synced.remove(&srv.id);
                    continue;
                }
                if !force_all && synced.get(&srv.id) == Some(&current_gen) {
                    continue;
                }
                if let Some(peer_addr) = self.peer_mesh_addr(&srv.id) {
                    targets.push((srv.id, peer_addr));
                }
            }
        }

        for (srv_id, peer_addr) in targets {
            let (enabled_for_peer, peer_vars) = merge_peer_env_vars(&config, &srv_id, &dyn_vars);
            let resp = self
                .forward_request_to_peer(
                    &peer_addr,
                    ClientRequest::SyncRemoteDotenv {
                        enabled: enabled_for_peer,
                        vars: peer_vars,
                        generation: current_gen,
                    },
                )
                .await;
            if matches!(resp, ClientResponse::Ok { .. }) {
                self.peer_env_sync_gen
                    .lock()
                    .expect("peer_env_sync_gen lock")
                    .insert(srv_id, current_gen);
            }
        }
    }

    fn apply_local_env_to_proxy(&self, config: &tmate_domain::DotenvConfig) {
        let dyn_vars = self
            .forwarded_dynamic_vars
            .read()
            .expect("forwarded_dynamic_vars lock")
            .clone();
        let (local_enabled, local_vars) = merge_peer_env_vars(config, "local", &dyn_vars);
        let next_gen = {
            let mut guard = self
                .cred_proxy_state
                .write()
                .expect("cred proxy state lock");
            guard.dotenv_enabled = local_enabled;
            let effective_gen = config
                .generation
                .max(guard.dotenv_generation.saturating_add(1));
            let active_vars = if local_enabled {
                local_vars
            } else {
                BTreeMap::new()
            };
            guard.set_dotenv_vars(active_vars, effective_gen);
            effective_gen
        };
        let _ = write_dotenv_gen_file(&self.config.data_dir, next_gen);
    }

    /// Re-read the local `gh auth token` strictly in memory when `GitHub CLI (gh)` is enabled
    /// (or clear it when disabled / logged out), update the local loopback env proxy for local
    /// shells, and push updates to online Mesh peers if the token changed (e.g. scope refresh,
    /// expiring token rotation, logout) or `force_push` is set.
    pub async fn refresh_dynamic_gh_token_and_sync(&self, force_push: bool) {
        let mut next_vars = BTreeMap::new();
        if self.is_dynamic_gh_enabled()
            && let Ok(Some(tok)) = tokio::task::spawn_blocking(read_ephemeral_gh_token).await
        {
            next_vars.insert("GH_TOKEN".to_string(), tok);
        }
        let (changed, _) = self.set_forwarded_dynamic_vars(next_vars);
        if changed || force_push {
            let cfg = self.load_dotenv_config();
            self.apply_local_env_to_proxy(&cfg);
        }
        if changed {
            self.emit_event(
                "credentials.updated",
                "gh",
                "GitHub CLI credential status changed",
                serde_json::json!({ "source": "gh" }),
            );
        }
        self.sync_peer_envs(changed || force_push).await;
    }

    fn handle_get_memory_config(&self) -> ClientResponse {
        let hindsight = self.load_hindsight_config();
        let local_entries_count = self.memory.count().unwrap_or(0);
        ClientResponse::MemoryConfig(MemoryConfigView {
            hindsight,
            local_entries_count,
        })
    }

    fn handle_set_memory_config(&self, config: HindsightConfig) -> ClientResponse {
        let json = match serde_json::to_string(&config) {
            Ok(j) => j,
            Err(e) => return err_resp("serialize", e),
        };
        if let Err(e) = self.store.set_meta("hindsight_config", &json) {
            return err_resp("storage", e);
        }
        self.emit_event(
            "memory.config_updated",
            "hindsight",
            format!(
                "Hindsight integration {}",
                if config.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            serde_json::json!({ "enabled": config.enabled, "base_url": config.base_url }),
        );
        self.handle_get_memory_config()
    }

    async fn handle_remember_note(
        &self,
        workspace_name: String,
        kind: MemoryKind,
        content: String,
        tags: Vec<String>,
    ) -> ClientResponse {
        let entry =
            match self
                .memory
                .remember(&workspace_name, kind, &content, tags.clone(), "local")
            {
                Ok(e) => e,
                Err(e) => return err_resp("memory_store", e),
            };
        let hs_cfg = self.load_hindsight_config();
        if hs_cfg.enabled {
            let provider = HindsightProvider::new(hs_cfg, None);
            let bank = provider.workspace_bank_id(&workspace_name);
            if let Err(e) = provider
                .retain(&bank, &entry.content, "remember-note", &tags, false)
                .await
            {
                tracing::warn!("Hindsight retain failed (non-fatal): {e}");
            }
        }
        self.emit_event(
            "memory.remembered",
            &entry.id,
            format!("Saved memory note for workspace '{workspace_name}'"),
            serde_json::json!({ "workspace": workspace_name }),
        );
        ClientResponse::MemoryEntry(entry)
    }

    async fn handle_recall_memory(
        &self,
        workspace_name: Option<String>,
        query: String,
        limit: usize,
    ) -> ClientResponse {
        let mut results = match self.memory.recall(workspace_name.as_deref(), &query, limit) {
            Ok(entries) => entries,
            Err(e) => return err_resp("memory_recall", e),
        };

        let hs_cfg = self.load_hindsight_config();
        if hs_cfg.enabled
            && !query.trim().is_empty()
            && let Some(ws) = workspace_name.as_deref().filter(|w| !w.is_empty())
        {
            let provider = HindsightProvider::new(hs_cfg, None);
            let bank = provider.workspace_bank_id(ws);
            match provider.recall(&bank, ws, &query, limit).await {
                Ok(mut remote) => results.append(&mut remote),
                Err(e) => tracing::warn!("Hindsight recall failed (using local FTS5 only): {e}"),
            }
        }
        ClientResponse::MemoryEntries(results)
    }
}

#[cfg(target_os = "windows")]
fn detect_live_agent_windows(root_pid: u32) -> Option<String> {
    use std::collections::{BTreeMap, HashSet, VecDeque};
    use std::ffi::c_void;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
        fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    if root_pid == 0 {
        return None;
    }

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut children: BTreeMap<u32, Vec<(u32, String)>> = BTreeMap::new();
    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0u16; 260],
    };

    let mut ok = unsafe { Process32FirstW(snap, &mut entry) };
    while ok != 0 {
        let end = entry
            .sz_exe_file
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.sz_exe_file.len());
        let exe = String::from_utf16_lossy(&entry.sz_exe_file[..end]);
        children
            .entry(entry.th32_parent_process_id)
            .or_default()
            .push((entry.th32_process_id, exe));
        ok = unsafe { Process32NextW(snap, &mut entry) };
    }
    unsafe {
        CloseHandle(snap);
    }

    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back((root_pid, 0u8));
    visited.insert(root_pid);

    while let Some((pid, depth)) = queue.pop_front() {
        if visited.len() > 64 || depth >= 5 {
            continue;
        }
        if let Some(kids) = children.get(&pid) {
            for (child_pid, exe) in kids {
                if let Some(agent) = tmate_domain::detect_agent_from_exe_name(exe) {
                    return Some(agent.to_string());
                }
                if visited.insert(*child_pid) {
                    queue.push_back((*child_pid, depth + 1));
                }
            }
        }
    }
    None
}

fn err_resp(code: &str, err: impl std::fmt::Display) -> ClientResponse {
    ClientResponse::Error {
        code: code.to_string(),
        message: err.to_string(),
    }
}

fn runner_ipc_endpoint(data_dir: &Path, runner_id: &str) -> String {
    #[cfg(unix)]
    {
        data_dir
            .join("runners")
            .join(format!("{runner_id}.sock"))
            .to_string_lossy()
            .to_string()
    }
    #[cfg(windows)]
    {
        let _ = data_dir;
        format!(r"\\.\pipe\tmate-runner-{runner_id}")
    }
}

pub struct ShellEnvHookPaths {
    pub zsh_dir: PathBuf,
    pub bash_init: PathBuf,
    pub pwsh_init: PathBuf,
}

fn dotenv_gen_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("env-sync").join("gen")
}

fn write_dotenv_gen_file(data_dir: &Path, generation: u64) -> std::io::Result<()> {
    let path = dotenv_gen_file_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{generation}\n"))
}

/// Expand `%VAR%` references in a Windows registry PATH string using `lookup`.
#[cfg_attr(not(windows), allow(dead_code))]
fn expand_windows_env_vars(raw: &str, lookup: &impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var_name = &after[..end];
            if !var_name.is_empty()
                && let Some(val) = lookup(var_name)
            {
                out.push_str(&val);
            } else {
                out.push('%');
                out.push_str(var_name);
                out.push('%');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Merge HKLM system PATH, HKCU user PATH, and any extra entries from the current process PATH,
/// expanding `%VAR%` placeholders and deduplicating case-insensitively while preserving order.
#[cfg_attr(not(windows), allow(dead_code))]
fn merge_and_expand_windows_path(
    hklm_path: &str,
    hkcu_path: &str,
    current_path: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> String {
    let mut seen = std::collections::HashSet::<String>::new();
    let mut entries = Vec::<String>::new();
    for source in [hklm_path, hkcu_path, current_path] {
        let expanded = expand_windows_env_vars(source, &lookup);
        for raw_entry in expanded.split(';') {
            let trimmed = raw_entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            let norm = trimmed.trim_end_matches('\\').to_ascii_lowercase();
            if seen.insert(norm) {
                entries.push(trimmed.to_string());
            }
        }
    }
    entries.join(";")
}

#[cfg(windows)]
fn query_windows_registry_path(key: &str) -> Option<String> {
    let out = hidden_command("reg")
        .args(["query", key, "/v", "Path"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(pos) = trimmed.find("REG_EXPAND_SZ") {
            return Some(trimmed[pos + "REG_EXPAND_SZ".len()..].trim().to_string());
        }
        if let Some(pos) = trimmed.find("REG_SZ") {
            return Some(trimmed[pos + "REG_SZ".len()..].trim().to_string());
        }
    }
    None
}

#[cfg(windows)]
fn rebuild_windows_registry_path() -> Option<String> {
    let hklm = query_windows_registry_path(
        r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
    )
    .unwrap_or_default();
    let hkcu = query_windows_registry_path(r"HKCU\Environment").unwrap_or_default();
    if hklm.is_empty() && hkcu.is_empty() {
        return None;
    }
    let current = std::env::var("PATH").unwrap_or_default();
    let merged = merge_and_expand_windows_path(&hklm, &hkcu, &current, |name| {
        std::env::vars()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    });
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// Materialize lightweight, non-destructive Zsh (`ZDOTDIR` proxy), Bash (`--rcfile`), and
/// PowerShell (`init.ps1`) hooks under `<data_dir>/env-sync/`.
/// - Hot path (no dotenv change): pure shell/in-process file read (< 0.1ms, zero fork).
/// - Cold path (dotenv edited): single loopback request to `/_tmate/env.sh` or `/_tmate/env.ps1`.
/// - Preserves every existing user hook (`precmd_functions` / `PROMPT_COMMAND` / `prompt`).
/// - Defines Teammate-pane-only per-launch wrappers for `copilot`, `claude`, `codex`, and `gemini`
///   so manually invoked agents inside a LoginShell pane receive this pane's runner MCP and hooks
///   without ever modifying user rc files or user-global agent configs.
pub fn ensure_shell_env_hooks(data_dir: &Path) -> std::io::Result<ShellEnvHookPaths> {
    let base = data_dir.join("env-sync");
    let zsh_dir = base.join("zsh");
    let bash_dir = base.join("bash");
    let pwsh_dir = base.join("pwsh");
    std::fs::create_dir_all(&zsh_dir)?;
    std::fs::create_dir_all(&bash_dir)?;
    std::fs::create_dir_all(&pwsh_dir)?;

    let sync_fn = r#"__tmate_env_sync() {
  local __g=""
  [ -r "${TMATE_ENV_GEN_FILE:-}" ] && read -r __g < "$TMATE_ENV_GEN_FILE" 2>/dev/null || return 0
  [ -n "$__g" ] && [ "$__g" != "${TMATE_ENV_GEN:-}" ] || return 0
  local __s
  __s="$(curl --noproxy '*' -fsS --max-time 0.5 -H "Authorization: Bearer ${TMATE_ENV_TOKEN:-}" "${TMATE_ENV_URL:-}" 2>/dev/null)" || return 0
  eval "$__s"
  TMATE_ENV_GEN="$__g"
}
"#;

    let posix_agent_wrappers = r#"__tmate_agent_wrap_enabled() {
  [ "${TMATE_NO_AGENT_WRAP:-}" != "1" ] && [ -n "${TMATE_AGENT_WIRING_DIR:-}" ] && [ -n "${TMATE_HOOK_URL:-}" ]
}
unalias copilot claude codex gemini 2>/dev/null || true
copilot() {
  if __tmate_agent_wrap_enabled && [ -d "$TMATE_AGENT_WIRING_DIR/copilot-plugin" ] && [ -r "$TMATE_AGENT_WIRING_DIR/mcp-config.json" ]; then
    COPILOT_HOOK_ALLOW_LOCALHOST=1 COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS=1 command copilot \
      --plugin-dir "$TMATE_AGENT_WIRING_DIR/copilot-plugin" \
      --additional-mcp-config "@$TMATE_AGENT_WIRING_DIR/mcp-config.json" \
      "$@"
  else
    command copilot "$@"
  fi
}
claude() {
  if __tmate_agent_wrap_enabled && [ -r "$TMATE_AGENT_WIRING_DIR/claude-settings.json" ] && [ -r "$TMATE_AGENT_WIRING_DIR/mcp-config.json" ]; then
    command claude \
      --settings "$TMATE_AGENT_WIRING_DIR/claude-settings.json" \
      --mcp-config "$TMATE_AGENT_WIRING_DIR/mcp-config.json" \
      "$@"
  else
    command claude "$@"
  fi
}
codex() {
  if __tmate_agent_wrap_enabled && [ -r "$TMATE_AGENT_WIRING_DIR/codex-args.txt" ]; then
    local __args=() __line=""
    while IFS= read -r __line; do
      [ -n "$__line" ] && __args+=("$__line")
    done < "$TMATE_AGENT_WIRING_DIR/codex-args.txt"
    command codex "${__args[@]}" "$@"
  else
    command codex "$@"
  fi
}
gemini() {
  if __tmate_agent_wrap_enabled && [ -r "$TMATE_AGENT_WIRING_DIR/gemini-settings.json" ]; then
    GEMINI_CLI_SYSTEM_DEFAULTS_PATH="$TMATE_AGENT_WIRING_DIR/gemini-settings.json" command gemini "$@"
  else
    command gemini "$@"
  fi
}
"#;

    std::fs::write(
        zsh_dir.join(".zshenv"),
        "__tmate_orig=\"${TMATE_ORIG_ZDOTDIR:-$HOME}\"\n[ -r \"$__tmate_orig/.zshenv\" ] && source \"$__tmate_orig/.zshenv\"\n",
    )?;
    std::fs::write(
        zsh_dir.join(".zprofile"),
        "__tmate_orig=\"${TMATE_ORIG_ZDOTDIR:-$HOME}\"\n[ -r \"$__tmate_orig/.zprofile\" ] && source \"$__tmate_orig/.zprofile\"\n",
    )?;
    std::fs::write(
        zsh_dir.join(".zshrc"),
        format!(
            "__tmate_orig=\"${{TMATE_ORIG_ZDOTDIR:-$HOME}}\"\n\
if [ -n \"${{TMATE_ORIG_ZDOTDIR:-}}\" ]; then\n  export ZDOTDIR=\"$TMATE_ORIG_ZDOTDIR\"\nelse\n  unset ZDOTDIR\nfi\n\
[ -r \"$__tmate_orig/.zshrc\" ] && source \"$__tmate_orig/.zshrc\"\n\
{sync_fn}\
{posix_agent_wrappers}\
autoload -Uz add-zsh-hook 2>/dev/null && add-zsh-hook precmd __tmate_env_sync\n\
unset __tmate_orig\n"
        ),
    )?;
    std::fs::write(
        zsh_dir.join(".zlogin"),
        "__tmate_orig=\"${TMATE_ORIG_ZDOTDIR:-$HOME}\"\n[ -r \"$__tmate_orig/.zlogin\" ] && source \"$__tmate_orig/.zlogin\"\n",
    )?;

    let bash_init = bash_dir.join("init.sh");
    std::fs::write(
        &bash_init,
        format!(
            "[ -r /etc/profile ] && source /etc/profile\n\
if [ -r \"$HOME/.bash_profile\" ]; then\n  source \"$HOME/.bash_profile\"\n\
elif [ -r \"$HOME/.bash_login\" ]; then\n  source \"$HOME/.bash_login\"\n\
elif [ -r \"$HOME/.profile\" ]; then\n  source \"$HOME/.profile\"\n\
elif [ -r \"$HOME/.bashrc\" ]; then\n  source \"$HOME/.bashrc\"\n\
fi\n\
{sync_fn}\
{posix_agent_wrappers}\
if [[ \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" == \"declare -a\"* ]]; then\n  PROMPT_COMMAND+=(__tmate_env_sync)\n\
elif [ -n \"${{PROMPT_COMMAND:-}}\" ]; then\n  PROMPT_COMMAND=\"__tmate_env_sync; ${{PROMPT_COMMAND}}\"\n\
else\n  PROMPT_COMMAND=\"__tmate_env_sync\"\n\
fi\n"
        ),
    )?;

    let pwsh_init = pwsh_dir.join("init.ps1");
    std::fs::write(
        &pwsh_init,
        r#"function global:__tmate_env_sync {
    if (-not $env:TMATE_ENV_GEN_FILE -or -not (Test-Path -LiteralPath $env:TMATE_ENV_GEN_FILE)) { return }
    try {
        $g = [System.IO.File]::ReadAllText($env:TMATE_ENV_GEN_FILE).Trim()
        if (-not $g -or $g -eq $env:TMATE_ENV_GEN) { return }
        if (-not $env:TMATE_ENV_URL) { return }
        $req = [System.Net.HttpWebRequest]::Create($env:TMATE_ENV_URL)
        $req.Method = 'GET'
        $req.Timeout = 500
        $req.Proxy = $null
        if ($env:TMATE_ENV_TOKEN) {
            $req.Headers.Add('Authorization', "Bearer $($env:TMATE_ENV_TOKEN)")
        }
        $resp = $req.GetResponse()
        try {
            $sr = New-Object System.IO.StreamReader($resp.GetResponseStream())
            $script = $sr.ReadToEnd()
            $sr.Close()
        } finally {
            $resp.Close()
        }
        if ($script) {
            Invoke-Expression $script
        }
        $env:TMATE_ENV_GEN = $g
    } catch {
        # Best-effort live refresh; never disrupt the user's prompt.
    }
}
function global:__tmate_resolve_real_bin([string]$Name) {
    $bin = Get-Command -Name $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $bin) {
        $bin = Get-Command -Name $Name -CommandType ExternalScript -ErrorAction SilentlyContinue | Select-Object -First 1
    }
    return $bin
}
function global:__tmate_agent_wrap_enabled {
    return ($env:TMATE_NO_AGENT_WRAP -ne '1') -and (-not [string]::IsNullOrEmpty($env:TMATE_AGENT_WIRING_DIR)) -and (-not [string]::IsNullOrEmpty($env:TMATE_HOOK_URL))
}
function global:copilot {
    $bin = __tmate_resolve_real_bin 'copilot'
    if (-not $bin) { Write-Error "copilot: command not found"; return }
    if (__tmate_agent_wrap_enabled) {
        $pluginDir = Join-Path $env:TMATE_AGENT_WIRING_DIR 'copilot-plugin'
        $mcpPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'mcp-config.json'
        if ((Test-Path -LiteralPath $pluginDir -PathType Container) -and (Test-Path -LiteralPath $mcpPath -PathType Leaf)) {
            $prevLocal = $env:COPILOT_HOOK_ALLOW_LOCALHOST
            $prevAuth = $env:COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS
            $env:COPILOT_HOOK_ALLOW_LOCALHOST = '1'
            $env:COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS = '1'
            try {
                & $bin.Source '--plugin-dir' $pluginDir '--additional-mcp-config' "@$mcpPath" @args
            } finally {
                if ($null -eq $prevLocal) { Remove-Item Env:COPILOT_HOOK_ALLOW_LOCALHOST -ErrorAction SilentlyContinue } else { $env:COPILOT_HOOK_ALLOW_LOCALHOST = $prevLocal }
                if ($null -eq $prevAuth) { Remove-Item Env:COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS -ErrorAction SilentlyContinue } else { $env:COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS = $prevAuth }
            }
            return
        }
    }
    & $bin.Source @args
}
function global:claude {
    $bin = __tmate_resolve_real_bin 'claude'
    if (-not $bin) { Write-Error "claude: command not found"; return }
    if (__tmate_agent_wrap_enabled) {
        $settingsPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'claude-settings.json'
        $mcpPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'mcp-config.json'
        if ((Test-Path -LiteralPath $settingsPath -PathType Leaf) -and (Test-Path -LiteralPath $mcpPath -PathType Leaf)) {
            & $bin.Source '--settings' $settingsPath '--mcp-config' $mcpPath @args
            return
        }
    }
    & $bin.Source @args
}
function global:codex {
    $bin = __tmate_resolve_real_bin 'codex'
    if (-not $bin) { Write-Error "codex: command not found"; return }
    if (__tmate_agent_wrap_enabled) {
        $argsPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'codex-args.txt'
        if (Test-Path -LiteralPath $argsPath -PathType Leaf) {
            $prefix = [System.IO.File]::ReadAllLines($argsPath) | Where-Object { -not [string]::IsNullOrEmpty($_) }
            & $bin.Source @prefix @args
            return
        }
    }
    & $bin.Source @args
}
function global:gemini {
    $bin = __tmate_resolve_real_bin 'gemini'
    if (-not $bin) { Write-Error "gemini: command not found"; return }
    if (__tmate_agent_wrap_enabled) {
        $settingsPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'gemini-settings.json'
        if (Test-Path -LiteralPath $settingsPath -PathType Leaf) {
            $prev = $env:GEMINI_CLI_SYSTEM_DEFAULTS_PATH
            $env:GEMINI_CLI_SYSTEM_DEFAULTS_PATH = $settingsPath
            try {
                & $bin.Source @args
            } finally {
                if ($null -eq $prev) { Remove-Item Env:GEMINI_CLI_SYSTEM_DEFAULTS_PATH -ErrorAction SilentlyContinue } else { $env:GEMINI_CLI_SYSTEM_DEFAULTS_PATH = $prev }
            }
            return
        }
    }
    & $bin.Source @args
}
$global:__tmate_env_prev_prompt = $function:prompt
function global:prompt {
    __tmate_env_sync
    if ($global:__tmate_env_prev_prompt) {
        & $global:__tmate_env_prev_prompt
    } else {
        "PS $($executionContext.SessionState.Path.CurrentLocation)> "
    }
}
"#,
    )?;

    Ok(ShellEnvHookPaths {
        zsh_dir,
        bash_init,
        pwsh_init,
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_detached_runner_pending(
    runner_bin: &Path,
    runner_id: &str,
    pane_id: &str,
    endpoint: &str,
    descriptor_path: &Path,
    working_dir: &Path,
    cols: u16,
    rows: u16,
) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(runner_bin);
    cmd.arg("--runner-id")
        .arg(runner_id)
        .arg("--pane-id")
        .arg(pane_id)
        .arg("--endpoint")
        .arg(endpoint)
        .arg("--descriptor")
        .arg(descriptor_path)
        .arg("--cwd")
        .arg(working_dir)
        .arg("--cols")
        .arg(cols.to_string())
        .arg("--rows")
        .arg(rows.to_string());
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach into its own session so `tmated` stop/upgrade never sends SIGHUP/SIGTERM to runners.
        unsafe {
            cmd.pre_exec(|| {
                if libc_setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    }

    cmd.spawn()?;
    Ok(())
}

#[cfg(unix)]
fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}

async fn wait_for_runner_ready(endpoint: &str) -> bool {
    for _ in 0..40 {
        if send_runner_request(
            endpoint,
            &RunnerRequest::Hello {
                epoch: EPOCH,
                l0_supported: L0_SUPPORTED,
                protocol_version: PROTOCOL_VERSION,
                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                app_version: DAEMON_VERSION.to_string(),
                control_capabilities: default_control_capabilities(),
            },
        )
        .await
        .is_ok()
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// Serve one Client <-> `tmated` local IPC connection (supports L0 control plane,
/// L1/L2 request/response, and full-duplex long-lived L1 push subscription streams).
pub async fn serve_client_stream<S>(engine: Arc<TmatedEngine>, mut stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    #[derive(serde::Deserialize)]
    struct PlanePeek {
        #[serde(default)]
        plane: Option<String>,
    }

    loop {
        let raw = match read_raw_frame(&mut stream).await {
            Ok(raw) => raw,
            Err(_) => break,
        };

        // Route L0 Bootstrap / Upgrade plane frames BEFORE touching L1/L2 business types.
        if let Ok(peek) = serde_json::from_slice::<PlanePeek>(&raw)
            && peek.plane.as_deref() == Some(L0_PLANE_TAG)
        {
            let resp = match serde_json::from_slice::<L0Envelope>(&raw) {
                Ok(l0_env) => engine.handle_l0_request(l0_env).await,
                Err(e) => L0Response::Unsupported {
                    message: format!("invalid L0 control frame: {e}"),
                },
            };
            if write_frame(&mut stream, &resp).await.is_err() {
                break;
            }
            continue;
        }

        let env = match serde_json::from_slice::<ClientEnvelope>(&raw) {
            Ok(env) => env,
            Err(e) => {
                let resp = ClientResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!("failed to decode L1/L2 request frame: {e}"),
                };
                let _ = write_frame(&mut stream, &resp).await;
                break;
            }
        };

        if let ClientRequest::Subscribe {
            since_revision,
            expected_instance_id,
            visible_panes,
        } = env.request
        {
            serve_l1_subscription_stream(
                engine,
                stream,
                since_revision,
                expected_instance_id,
                visible_panes,
            )
            .await;
            return;
        }

        let resp = engine.handle_request(env).await;
        if write_frame(&mut stream, &resp).await.is_err() {
            break;
        }
    }
}

struct L1SubscriberGuard {
    sub_id: u64,
    counter: Arc<std::sync::atomic::AtomicUsize>,
    visible_map: Arc<Mutex<std::collections::HashMap<u64, std::collections::HashSet<String>>>>,
}

impl Drop for L1SubscriberGuard {
    fn drop(&mut self) {
        self.visible_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.sub_id);
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn serve_l1_subscription_stream<S>(
    engine: Arc<TmatedEngine>,
    stream: S,
    since_revision: u64,
    expected_instance_id: Option<String>,
    initial_visible_panes: Vec<String>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // Register broadcast receivers BEFORE snapshotting history so zero events can be missed
    // between replay and live delivery.
    let mut events_rx = engine.events_tx.subscribe();
    let mut pane_output_rx = engine.pane_output_tx.subscribe();
    let mut shutdown_rx = engine.subscribe_shutdown();

    let sub_id = engine.next_l1_subscriber_id.fetch_add(1, Ordering::SeqCst);
    let mut visible_set: std::collections::HashSet<String> =
        initial_visible_panes.into_iter().collect();
    engine
        .l1_subscriber_visible
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(sub_id, visible_set.clone());
    engine.active_l1_subscribers.fetch_add(1, Ordering::SeqCst);
    let _guard = L1SubscriberGuard {
        sub_id,
        counter: Arc::clone(&engine.active_l1_subscribers),
        visible_map: Arc::clone(&engine.l1_subscriber_visible),
    };

    let mut dirty_notified: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Decide initial replay vs. explicit Resync atomically under the history lock.
    let (resync_reason, replay, current_rev): (Option<&'static str>, Vec<DaemonEvent>, u64) = {
        let hist = engine.event_history.lock().expect("event_history lock");
        let cur = engine.current_revision();
        let instance_mismatch = expected_instance_id
            .as_deref()
            .is_some_and(|exp| !exp.is_empty() && exp != engine.instance_id);
        if instance_mismatch {
            (Some("daemon_restarted"), Vec::new(), cur)
        } else if since_revision > cur {
            (Some("revision_ahead_of_daemon"), Vec::new(), cur)
        } else if since_revision < cur
            && hist
                .first()
                .map(|first| first.seq > since_revision + 1)
                .unwrap_or(true)
        {
            (Some("revision_evicted_from_buffer"), Vec::new(), cur)
        } else {
            let items = hist
                .iter()
                .filter(|e| e.seq > since_revision)
                .cloned()
                .collect();
            (None, items, cur)
        }
    };

    let (mut reader, mut writer) = tokio::io::split(stream);

    // Dedicated cancel-safe reader task for dynamic `UpdateSubscription` frames & EOF detection.
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<Vec<String>>(16);
    let reader_task = tokio::spawn(async move {
        while let Ok(raw) = read_raw_frame(&mut reader).await {
            if let Ok(env) = serde_json::from_slice::<ClientEnvelope>(&raw)
                && let ClientRequest::UpdateSubscription { visible_panes } = env.request
                && cmd_tx.send(visible_panes).await.is_err()
            {
                break;
            }
        }
    });
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _reader_abort = AbortOnDrop(reader_task);

    let mut last_sent_rev: u64 = since_revision;
    if let Some(reason) = resync_reason {
        let frame = ClientResponse::Resync {
            current_revision: current_rev,
            instance_id: engine.instance_id.clone(),
            reason: reason.to_string(),
        };
        if write_frame(&mut writer, &frame).await.is_err() {
            return;
        }
        last_sent_rev = current_rev;
    } else {
        for ev in replay {
            last_sent_rev = ev.seq;
            if write_frame(&mut writer, &ClientResponse::Event(ev))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    engine.ensure_pane_output_pumps();

    loop {
        tokio::select! {
            ev_res = events_rx.recv() => {
                match ev_res {
                    Ok(ev) => {
                        if ev.seq <= last_sent_rev {
                            continue;
                        }
                        if ev.seq > last_sent_rev + 1 {
                            let frame = ClientResponse::Resync {
                                current_revision: ev.seq,
                                instance_id: engine.instance_id.clone(),
                                reason: "revision_gap_detected".to_string(),
                            };
                            last_sent_rev = ev.seq;
                            if write_frame(&mut writer, &frame).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        last_sent_rev = ev.seq;
                        if write_frame(&mut writer, &ClientResponse::Event(ev)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let cur = engine.current_revision();
                        last_sent_rev = cur;
                        let frame = ClientResponse::Resync {
                            current_revision: cur,
                            instance_id: engine.instance_id.clone(),
                            reason: "event_stream_lagged".to_string(),
                        };
                        if write_frame(&mut writer, &frame).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            out_res = pane_output_rx.recv() => {
                match out_res {
                    Ok(chunk) => {
                        if visible_set.contains(&chunk.pane_id) {
                            dirty_notified.remove(&chunk.pane_id);
                            if write_frame(&mut writer, &ClientResponse::PaneOutput(chunk))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        } else if chunk.exited || dirty_notified.insert(chunk.pane_id.clone()) {
                            let dirty = ClientResponse::PaneOutputAvailable {
                                pane_id: chunk.pane_id,
                                next_offset: chunk.next_offset,
                                exited: chunk.exited,
                            };
                            if write_frame(&mut writer, &dirty).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Notify the client to perform a lossless catch-up read for every
                        // visible pane rather than silently skipping dropped PTY bytes.
                        let mut write_failed = false;
                        for pid in &visible_set {
                            let dirty = ClientResponse::PaneOutputAvailable {
                                pane_id: pid.clone(),
                                next_offset: 0,
                                exited: false,
                            };
                            if write_frame(&mut writer, &dirty).await.is_err() {
                                write_failed = true;
                                break;
                            }
                        }
                        if write_failed {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(new_visible) => {
                        visible_set = new_visible.into_iter().collect();
                        engine
                            .l1_subscriber_visible
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(sub_id, visible_set.clone());
                        for pid in &visible_set {
                            dirty_notified.remove(pid);
                        }
                        engine.ensure_pane_output_pumps();
                    }
                    // Client closed its write side / disconnected.
                    None => break,
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

/// Run both the Local IPC server and the Mutual-TLS Peer-to-Peer Mesh listener until shutdown.
pub async fn run_daemon(engine: Arc<TmatedEngine>) -> Result<(), ServerError> {
    // 1. Start mTLS Peer Mesh listener (non-fatal fallback to ephemeral port if default port is busy).
    let mesh_bind =
        match bind_tls_mesh_listener(&engine.config.mesh_listen_addr, engine.mesh.identity()).await
        {
            Ok(ok) => Some(ok),
            Err(e) => {
                tracing::warn!(
                    "mesh port {} busy ({e}); binding ephemeral port",
                    engine.config.mesh_listen_addr
                );
                bind_tls_mesh_listener("127.0.0.1:0", engine.mesh.identity())
                    .await
                    .ok()
            }
        };

    if let Some((mesh_listener, actual_addr)) = mesh_bind {
        engine.mesh.set_mesh_addr(actual_addr.to_string());
        if let Ok(Some(mut local)) = engine.store.get_server("local") {
            local.mesh_addr = Some(actual_addr.to_string());
            let _ = engine.store.upsert_server(&local);
        }
        let mesh_daemon = Arc::clone(&engine);
        let mut mesh_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = mesh_listener.accept() => {
                        match res {
                            Ok((mut sock, peer_node_id)) => {
                                let eng = Arc::clone(&mesh_daemon);
                                let mut conn_shutdown = eng.subscribe_shutdown();
                                tokio::spawn(async move {
                                    let mut control_only = false;
                                    loop {
                                        let frame = tokio::select! {
                                            res = read_frame::<_, MeshFrame>(&mut sock) => {
                                                match res {
                                                    Ok(f) => f,
                                                    Err(_) => break,
                                                }
                                            }
                                            _ = conn_shutdown.changed() => {
                                                if *conn_shutdown.borrow() {
                                                    break;
                                                }
                                                continue;
                                            }
                                        };
                                        let reply = if control_only && !frame.is_l0_control_frame() {
                                            MeshFrame::Unsupported {
                                                message: "session is in L0 control-only mode due to protocol mismatch; upgrade required".into(),
                                            }
                                        } else {
                                            let r = eng
                                                .handle_mesh_frame(frame, Some(&peer_node_id))
                                                .await;
                                            if let MeshFrame::HelloAck { control_only: co, .. } = &r {
                                                control_only = *co;
                                            }
                                            r
                                        };
                                        if write_frame(&mut sock, &reply).await.is_err() {
                                            break;
                                        }
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::warn!("rejected unauthenticated/invalid Mesh mTLS peer: {e}");
                            }
                        }
                    }
                    _ = mesh_shutdown.changed() => {
                        if *mesh_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 1b. Probe full local tool/GPU capabilities asynchronously so IPC is immediately ready on startup.
    {
        let probe_engine = Arc::clone(&engine);
        tokio::spawn(async move {
            if let Ok(caps) = tokio::task::spawn_blocking(probe_local_capabilities).await
                && let Ok(Some(mut local)) = probe_engine.store.get_server("local")
            {
                local.display_name = format!("local ({})", caps.hostname);
                local.capabilities = caps;
                local.last_seen_at = Some(Utc::now());
                if probe_engine.store.upsert_server(&local).is_ok() {
                    probe_engine.emit_event(
                        "server.probed",
                        "local",
                        "Completed background local capability probe",
                        serde_json::json!({}),
                    );
                }
            }
        });
    }

    // 2. Start background Mesh anti-entropy & heartbeat liveness loop (every 15s, reusing
    //    pooled persistent mTLS keep-alive streams with offline backoff & bounded gossip fan-out).
    {
        let sync_engine = Arc::clone(&engine);
        let mut sync_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(15));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let _ = sync_engine.sync_mesh_background().await;
                    }
                    _ = sync_shutdown.changed() => {
                        if *sync_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 3. Start lightweight background Bot scheduler (evaluates enabled scheduled rules with
    //    deterministic minute-slot deduplication and zero-token Precheck gates).
    {
        let gh_engine = Arc::clone(&engine);
        let mut gh_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            // Initial startup sync (wait briefly for Mesh peers to connect). Afterwards, stat
            // `gh` CLI's `hosts.yml` mtime every 30s (zero subprocess overhead) and only invoke
            // `gh` when `hosts.yml` changes or on a 10-minute full-check fallback (covers
            // background keyring/expiring-token rotations that do not touch `hosts.yml`).
            const GH_STAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
            const GH_FULL_FALLBACK_INTERVAL: std::time::Duration =
                std::time::Duration::from_secs(600);

            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {
                    gh_engine.refresh_dynamic_gh_token_and_sync(false).await;
                }
                _ = gh_shutdown.changed() => {
                    if *gh_shutdown.borrow() {
                        return;
                    }
                }
            }
            let mut last_hosts_mtime = tmate_credentials::stat_gh_hosts_mtime();
            let mut last_full_check = std::time::Instant::now();
            let mut ticker = tokio::time::interval(GH_STAT_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let cur_mtime = tmate_credentials::stat_gh_hosts_mtime();
                        if tmate_credentials::should_refresh_gh_token(
                            last_hosts_mtime,
                            cur_mtime,
                            last_full_check.elapsed(),
                            GH_FULL_FALLBACK_INTERVAL,
                        ) {
                            last_hosts_mtime = cur_mtime;
                            last_full_check = std::time::Instant::now();
                            let _ = gh_engine.seed_dynamic_credentials();
                            gh_engine.refresh_dynamic_gh_token_and_sync(false).await;
                        }
                    }
                    _ = gh_shutdown.changed() => {
                        if *gh_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    {
        let sched_engine = Arc::clone(&engine);
        let mut sched_shutdown = engine.subscribe_shutdown();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let eng = Arc::clone(&sched_engine);
                        let _ = tokio::task::spawn_blocking(move || {
                            eng.run_scheduled_bots_tick(Utc::now())
                        })
                        .await;
                    }
                    _ = sched_shutdown.changed() => {
                        if *sched_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 3. Run Local IPC listener (Unix Domain Socket on Unix / Named Pipe on Windows).
    run_local_ipc_server(engine).await
}

#[cfg(unix)]
async fn run_local_ipc_server(engine: Arc<TmatedEngine>) -> Result<(), ServerError> {
    let sock_path = PathBuf::from(&engine.config.ipc_endpoint);
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = tokio::net::UnixListener::bind(&sock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    }

    engine.write_daemon_ready_marker();
    tracing::info!(
        node_id = %engine.node_id,
        ipc = %engine.config.ipc_endpoint,
        mesh = ?engine.mesh.mesh_addr(),
        "tmated listening"
    );

    let mut shutdown_rx = engine.subscribe_shutdown();
    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            serve_client_stream(eng, stream).await;
                        });
                    }
                    Err(e) => tracing::warn!("local ipc accept error: {e}"),
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    let _ = std::fs::remove_file(&sock_path);
    Ok(())
}

#[cfg(windows)]
async fn run_local_ipc_server(engine: Arc<TmatedEngine>) -> Result<(), ServerError> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let endpoint = engine.config.ipc_endpoint.clone();
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&endpoint)?;

    engine.write_daemon_ready_marker();
    tracing::info!(
        node_id = %engine.node_id,
        ipc = %endpoint,
        mesh = ?engine.mesh.mesh_addr(),
        "tmated listening on Windows Named Pipe"
    );

    let mut shutdown_rx = engine.subscribe_shutdown();
    loop {
        tokio::select! {
            conn = server.connect() => {
                conn?;
                let connected = server;
                server = ServerOptions::new().create(&endpoint)?;
                let eng = Arc::clone(&engine);
                tokio::spawn(async move {
                    serve_client_stream(eng, connected).await;
                });
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Verify that a Self-Evolve workspace and all of its panes are owned by this local daemon.
/// Prevents `DeleteSelfEvolveWorktree` from ever stopping remote panes, deleting a colliding
/// local git branch, or dropping Mesh-synced peer records.
pub(crate) fn validate_local_self_evolve_ownership(
    local_node_id: &str,
    ws: &tmate_domain::WorkspaceRecord,
    panes_in_ws: &[PaneRecord],
) -> Result<(), String> {
    let is_local = |server_id: &str| {
        let trimmed = server_id.trim();
        trimmed.is_empty() || trimmed == "local" || trimmed == local_node_id
    };
    if !is_local(&ws.primary_server_id) {
        return Err(format!(
            "refusing to delete remote Self-Evolve workspace '{}' owned by server '{}'",
            ws.name, ws.primary_server_id
        ));
    }
    if let Some(remote_pane) = panes_in_ws.iter().find(|p| !is_local(&p.server_id)) {
        return Err(format!(
            "refusing to delete Self-Evolve workspace '{}' containing remote pane '{}' on server '{}'",
            ws.name, remote_pane.id, remote_pane.server_id
        ));
    }
    Ok(())
}

#[cfg(test)]
mod env_sync_tests {
    use super::*;

    #[test]
    fn merge_and_expand_windows_path_expands_vars_and_deduplicates_preserving_order() {
        let lookup = |k: &str| match k.to_ascii_uppercase().as_str() {
            "SYSTEMROOT" => Some(r"C:\Windows".to_string()),
            "USERPROFILE" => Some(r"C:\Users\majian".to_string()),
            _ => None,
        };
        let hklm = r"%SystemRoot%\system32;C:\Program Files\GitHub CLI\";
        let hkcu = r"%USERPROFILE%\.cargo\bin;c:\program files\github cli";
        let current = r"C:\Windows\System32;C:\custom\venv\bin";

        let merged = merge_and_expand_windows_path(hklm, hkcu, current, lookup);
        assert_eq!(
            merged,
            r"C:\Windows\system32;C:\Program Files\GitHub CLI\;C:\Users\majian\.cargo\bin;C:\custom\venv\bin"
        );
    }

    #[test]
    fn ensure_shell_env_hooks_writes_zsh_bash_and_pwsh_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let hooks = ensure_shell_env_hooks(tmp.path()).unwrap();
        assert!(hooks.zsh_dir.join(".zshrc").is_file());
        assert!(hooks.bash_init.is_file());
        assert!(hooks.pwsh_init.is_file());
        let ps = std::fs::read_to_string(&hooks.pwsh_init).unwrap();
        assert!(ps.contains("__tmate_env_sync"));
        assert!(ps.contains("TMATE_ENV_GEN_FILE"));
        assert!(ps.contains("$req.Proxy = $null"));
        assert!(ps.contains("function global:prompt"));
    }

    #[test]
    fn v2_windows_cmdline_quoting_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_cmdline_arg("--data-dir"), "--data-dir");
        assert_eq!(quote_windows_cmdline_arg(""), "\"\"");
        assert_eq!(
            quote_windows_cmdline_arg(r"C:\Users\John Doe\AppData\Local\tmate"),
            r#""C:\Users\John Doe\AppData\Local\tmate""#
        );
        // Trailing backslash before closing quote must be doubled.
        assert_eq!(
            quote_windows_cmdline_arg(r"C:\Users\John Doe\dir\"),
            r#""C:\Users\John Doe\dir\\""#
        );
        assert_eq!(
            quote_windows_cmdline_arg(r"C:\Users\John Doe\dir\\"),
            r#""C:\Users\John Doe\dir\\\\""#
        );
        // Embedded quotes and backslashes preceding quotes.
        assert_eq!(quote_windows_cmdline_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_windows_cmdline_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(
            quote_windows_cmdline_arg("https://example.com/dl?a=1&b=hello world"),
            r#""https://example.com/dl?a=1&b=hello world""#
        );

        let args: Vec<std::ffi::OsString> = vec![
            "--data-dir".into(),
            r"C:\Users\John Doe\tmate data\".into(),
            "--name".into(),
            r#"box "alpha""#.into(),
            "--sandbox".into(),
        ];
        assert_eq!(
            join_windows_cmdline_args(&args),
            r#"--data-dir "C:\Users\John Doe\tmate data\\" --name "box \"alpha\"" --sandbox"#
        );
    }

    #[test]
    fn parse_binary_version_output_matches_daemon_version_and_legacy_forms() {
        // Current `tmated --version` format with profile + UTC date suffix must equal DAEMON_VERSION.
        let full = format!("tmated {}\n", tmate_domain::FULL_VERSION);
        assert_eq!(
            parse_binary_version_output(&full).as_deref(),
            Some(DAEMON_VERSION)
        );
        assert_eq!(
            parse_binary_version_output("tmated 0.4.0+16c942f (debug, 2026-12-28 15:46Z)")
                .as_deref(),
            Some("0.4.0+16c942f (2026-12-28 15:46Z)")
        );
        assert_eq!(
            parse_binary_version_output("tmated.exe 0.4.0+16c942f (release, 2026-12-28 15:46Z)")
                .as_deref(),
            Some("0.4.0+16c942f (2026-12-28 15:46Z)")
        );
        // Without profile in parens
        assert_eq!(
            parse_binary_version_output("tmated 0.4.0+16c942f (2026-12-28 15:46Z)").as_deref(),
            Some("0.4.0+16c942f (2026-12-28 15:46Z)")
        );
        // Legacy forms without date suffix
        assert_eq!(
            parse_binary_version_output("tmated 0.3.1\r\n").as_deref(),
            Some("0.3.1")
        );
        assert_eq!(
            parse_binary_version_output("tmated.exe v0.2.4+7d9f023").as_deref(),
            Some("0.2.4+7d9f023")
        );
        assert_eq!(
            parse_binary_version_output("0.4.0").as_deref(),
            Some("0.4.0")
        );
        assert_eq!(parse_binary_version_output("   \n  "), None);
    }

    #[test]
    fn parse_github_release_redirect_url_handles_normal_trailing_encoded_and_missing() {
        let (tag, url) = parse_github_release_redirect_url(
            "https://github.com/majian4work/teammate/releases/tag/v0.4.0",
        )
        .expect("normal redirect URL");
        assert_eq!(tag, "v0.4.0");
        assert_eq!(
            url,
            "https://github.com/majian4work/teammate/releases/tag/v0.4.0"
        );

        let (tag, url) = parse_github_release_redirect_url(
            "Location: https://github.com/majian4work/teammate/releases/tag/v0.4.1/\r\n",
        )
        .expect("trailing slash with Location header");
        assert_eq!(tag, "v0.4.1");
        assert_eq!(
            url,
            "https://github.com/majian4work/teammate/releases/tag/v0.4.1"
        );

        let (tag, url) = parse_github_release_redirect_url(
            "https://github.com/majian4work/teammate/releases/tag/v0.4.0%2Bbuild.1?ref=latest",
        )
        .expect("url-encoded tag");
        assert_eq!(tag, "v0.4.0+build.1");
        assert_eq!(
            url,
            "https://github.com/majian4work/teammate/releases/tag/v0.4.0%2Bbuild.1"
        );

        assert!(
            parse_github_release_redirect_url("https://github.com/majian4work/teammate/releases")
                .is_err()
        );
        assert!(
            parse_github_release_redirect_url(
                "https://github.com/majian4work/teammate/releases/tag/"
            )
            .is_err()
        );
        assert!(parse_github_release_redirect_url("").is_err());
    }

    #[test]
    fn release_fetch_provider_order_respects_redirect_gh_and_rest_fallbacks() {
        let calls = std::cell::RefCell::new(Vec::new());
        let res = fetch_latest_github_release_with_providers(
            true,
            || {
                calls.borrow_mut().push("redirect");
                Ok(("v0.4.0".into(), Some("https://example.com/v0.4.0".into())))
            },
            || {
                calls.borrow_mut().push("gh");
                Ok(("v0.3.9".into(), None))
            },
            || {
                calls.borrow_mut().push("rest");
                Ok(("v0.3.8".into(), None))
            },
        );
        assert_eq!(res.expect("redirect wins").0, "v0.4.0");
        assert_eq!(*calls.borrow(), vec!["redirect"]);

        let calls = std::cell::RefCell::new(Vec::new());
        let res = fetch_latest_github_release_with_providers(
            true,
            || {
                calls.borrow_mut().push("redirect");
                Err("redirect failed".into())
            },
            || {
                calls.borrow_mut().push("gh");
                Ok(("v0.4.1".into(), Some("https://example.com/v0.4.1".into())))
            },
            || {
                calls.borrow_mut().push("rest");
                Ok(("v0.3.8".into(), None))
            },
        );
        assert_eq!(res.expect("gh fallback wins").0, "v0.4.1");
        assert_eq!(*calls.borrow(), vec!["redirect", "gh"]);

        let calls = std::cell::RefCell::new(Vec::new());
        let res = fetch_latest_github_release_with_providers(
            false,
            || {
                calls.borrow_mut().push("redirect");
                Err("redirect failed".into())
            },
            || {
                calls.borrow_mut().push("gh");
                Ok(("v0.4.1".into(), None))
            },
            || {
                calls.borrow_mut().push("rest");
                Ok(("v0.4.2".into(), None))
            },
        );
        assert_eq!(res.expect("rest fallback when gh disabled").0, "v0.4.2");
        assert_eq!(*calls.borrow(), vec!["redirect", "rest"]);

        let calls = std::cell::RefCell::new(Vec::new());
        let res = fetch_latest_github_release_with_providers(
            true,
            || {
                calls.borrow_mut().push("redirect");
                Err("redirect failed".into())
            },
            || {
                calls.borrow_mut().push("gh");
                Err("gh failed".into())
            },
            || {
                calls.borrow_mut().push("rest");
                Ok(("v0.4.3".into(), None))
            },
        );
        assert_eq!(res.expect("rest fallback after gh fails").0, "v0.4.3");
        assert_eq!(*calls.borrow(), vec!["redirect", "gh", "rest"]);

        let (tag, url) = parse_gh_release_jq_output(
            "v0.4.0\nhttps://github.com/majian4work/teammate/releases/tag/v0.4.0\n",
        )
        .expect("parse gh jq output");
        assert_eq!(tag, "v0.4.0");
        assert_eq!(
            url.as_deref(),
            Some("https://github.com/majian4work/teammate/releases/tag/v0.4.0")
        );
        assert!(parse_gh_release_jq_output("null\n").is_err());
    }

    #[test]
    fn release_check_cache_backs_off_on_rate_limit_and_preserves_last_ok_report() {
        let mut cache = ReleaseCheckCache::default();
        let t0 = std::time::Instant::now();
        let utc = Utc::now();

        let ok_rep = cache.record_fetch_result(
            t0,
            utc,
            Ok((
                "v0.4.0".into(),
                Some("https://github.com/majian4work/teammate/releases/tag/v0.4.0".into()),
            )),
        );
        assert_eq!(ok_rep.latest_release_tag.as_deref(), Some("v0.4.0"));
        assert!(ok_rep.error.is_none());

        // Within TTL, non-forced call uses cache; forced call bypasses cache.
        assert_eq!(
            cache
                .cached_response(t0 + std::time::Duration::from_secs(30), false)
                .and_then(|r| r.latest_release_tag)
                .as_deref(),
            Some("v0.4.0")
        );
        assert!(
            cache
                .cached_response(t0 + std::time::Duration::from_secs(30), true)
                .is_none()
        );

        // Rate-limit failure preserves last_ok tag/url and sets rate-limit error.
        let t1 = t0 + std::time::Duration::from_secs(60);
        let limited =
            cache.record_fetch_result(t1, utc, Err("HTTP 403 API rate limit exceeded".into()));
        assert_eq!(limited.latest_release_tag.as_deref(), Some("v0.4.0"));
        assert!(
            limited
                .error
                .as_deref()
                .is_some_and(is_release_check_rate_limited)
        );

        // During cooldown, even force_refresh=true returns the cached report without hitting network.
        let during_backoff = cache
            .cached_response(t1 + std::time::Duration::from_secs(120), true)
            .expect("rate-limit backoff must short-circuit force_refresh");
        assert_eq!(during_backoff.latest_release_tag.as_deref(), Some("v0.4.0"));
        assert!(
            during_backoff
                .error
                .as_deref()
                .is_some_and(is_release_check_rate_limited)
        );

        // Once 600s TTL expires, network fetch is allowed again.
        assert!(
            cache
                .cached_response(
                    t1 + std::time::Duration::from_secs(RELEASE_CACHE_TTL_SECS),
                    true
                )
                .is_none()
        );
    }

    #[test]
    fn delete_self_evolve_ownership_rejects_remote_workspace_and_remote_panes() {
        let local_node = "local-node-1";
        let local_ws = tmate_domain::WorkspaceRecord {
            id: "ws-local".into(),
            name: "self-evolve-fix-ui".into(),
            primary_server_id: local_node.into(),
            root_path: "/tmp/self-evolve-worktrees/tmate--fix-ui".into(),
            ..Default::default()
        };
        let remote_ws = tmate_domain::WorkspaceRecord {
            id: "ws-remote".into(),
            name: "self-evolve-fix-ui".into(),
            primary_server_id: "peer-node-2".into(),
            root_path: "/home/peer/self-evolve-worktrees/tmate--fix-ui".into(),
            ..Default::default()
        };
        let local_pane = PaneRecord {
            id: "p-local".into(),
            workspace_id: "ws-local".into(),
            server_id: local_node.into(),
            ..Default::default()
        };
        let remote_pane = PaneRecord {
            id: "p-remote".into(),
            workspace_id: "ws-local".into(),
            server_id: "peer-node-2".into(),
            ..Default::default()
        };

        assert!(
            validate_local_self_evolve_ownership(
                local_node,
                &local_ws,
                std::slice::from_ref(&local_pane),
            )
            .is_ok()
        );

        // Mesh-synced peer workspace must be rejected before any side effect.
        let err = validate_local_self_evolve_ownership(local_node, &remote_ws, &[]).unwrap_err();
        assert!(err.contains("peer-node-2"));

        // Workspace containing any remote pane must also be rejected.
        let err =
            validate_local_self_evolve_ownership(local_node, &local_ws, &[local_pane, remote_pane])
                .unwrap_err();
        assert!(err.contains("p-remote"));
    }

    async fn test_daemon_engine(tag: &str) -> (Arc<TmatedEngine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("cfg"),
            ipc_endpoint: {
                #[cfg(windows)]
                {
                    format!(r"\\.\pipe\tmate-p0-2-{tag}-{}", new_id("pipe"))
                }
                #[cfg(unix)]
                {
                    dir.path()
                        .join(format!("tmate-p0-2-{tag}.sock"))
                        .to_string_lossy()
                        .to_string()
                }
            },
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some(format!("test-{tag}")),
            runner_binary: None,
            repo_root_hint: None,
        };
        let eng = TmatedEngine::initialize(cfg).await.expect("init daemon");
        (eng, dir)
    }

    #[tokio::test]
    async fn p0_2_l1_subscription_monotonic_push_and_reconnect_resume() {
        let (engine, _dir) = test_daemon_engine("resume").await;
        let inst_id = engine.instance_id().to_string();

        // Emit initial event before subscribing.
        engine.emit_event(
            "workspace.created",
            "ws-1",
            "Created ws-1",
            serde_json::json!({}),
        );
        let rev1 = engine.current_revision();

        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(serve_client_stream(Arc::clone(&engine), server_io));

        let sub_env = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "sub-1".into(),
            idempotency_key: None,
            request: ClientRequest::Subscribe {
                since_revision: 0,
                expected_instance_id: Some(inst_id.clone()),
                visible_panes: vec![],
            },
        };
        write_frame(&mut client_io, &sub_env).await.unwrap();

        // Receive replayed rev1.
        let f1: ClientResponse = read_frame(&mut client_io).await.unwrap();
        match f1 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.seq, rev1);
                assert_eq!(ev.event_type, "workspace.created");
            }
            other => panic!("expected Event, got {other:?}"),
        }

        // Emit live events (credentials + update status) and assert monotonic push.
        engine.emit_event(
            "credentials.updated",
            "gh",
            "gh changed",
            serde_json::json!({}),
        );
        engine.emit_event("update.checked", "local", "checked", serde_json::json!({}));

        let f2: ClientResponse = read_frame(&mut client_io).await.unwrap();
        let f3: ClientResponse = read_frame(&mut client_io).await.unwrap();
        let rev2 = match f2 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "credentials.updated");
                ev.seq
            }
            other => panic!("expected credentials.updated, got {other:?}"),
        };
        let rev3 = match f3 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "update.checked");
                ev.seq
            }
            other => panic!("expected update.checked, got {other:?}"),
        };
        assert_eq!(rev2, rev1 + 1);
        assert_eq!(rev3, rev2 + 1);

        // Disconnect at rev3.
        drop(client_io);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;

        // Emit 2 more events while disconnected.
        engine.emit_event(
            "update.progress",
            "local",
            "starting",
            serde_json::json!({}),
        );
        engine.emit_event("pane.updated", "p-1", "updated", serde_json::json!({}));

        // Reconnect from rev3 with same instance_id -> exact replay without Resync or duplicates.
        let (mut client_io2, server_io2) = tokio::io::duplex(64 * 1024);
        let server2 = tokio::spawn(serve_client_stream(Arc::clone(&engine), server_io2));
        let sub_env2 = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "sub-2".into(),
            idempotency_key: None,
            request: ClientRequest::Subscribe {
                since_revision: rev3,
                expected_instance_id: Some(inst_id),
                visible_panes: vec![],
            },
        };
        write_frame(&mut client_io2, &sub_env2).await.unwrap();

        let f4: ClientResponse = read_frame(&mut client_io2).await.unwrap();
        let f5: ClientResponse = read_frame(&mut client_io2).await.unwrap();
        match (f4, f5) {
            (ClientResponse::Event(e4), ClientResponse::Event(e5)) => {
                assert_eq!(e4.seq, rev3 + 1);
                assert_eq!(e4.event_type, "update.progress");
                assert_eq!(e5.seq, rev3 + 2);
                assert_eq!(e5.event_type, "pane.updated");
            }
            other => panic!("expected replayed events without Resync, got {other:?}"),
        }
        drop(client_io2);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server2).await;
    }

    #[tokio::test]
    async fn p0_2_l1_subscription_resync_on_restart_eviction_ahead_and_lag() {
        let (engine, _dir) = test_daemon_engine("resync").await;
        engine.set_event_history_capacity_for_test(3);
        for i in 0..6 {
            engine.emit_event(
                "pane.updated",
                &format!("p-{i}"),
                "upd",
                serde_json::json!({}),
            );
        }
        let cur = engine.current_revision();

        // 1. Daemon restarted (instance_id mismatch even though since_revision <= cur).
        {
            let (mut c, s) = tokio::io::duplex(16 * 1024);
            let h = tokio::spawn(serve_client_stream(Arc::clone(&engine), s));
            write_frame(
                &mut c,
                &ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r1".into(),
                    idempotency_key: None,
                    request: ClientRequest::Subscribe {
                        since_revision: cur,
                        expected_instance_id: Some("inst-old-daemon".into()),
                        visible_panes: vec![],
                    },
                },
            )
            .await
            .unwrap();
            let resp: ClientResponse = read_frame(&mut c).await.unwrap();
            match resp {
                ClientResponse::Resync {
                    current_revision,
                    instance_id,
                    reason,
                } => {
                    assert_eq!(current_revision, cur);
                    assert_eq!(instance_id, engine.instance_id());
                    assert_eq!(reason, "daemon_restarted");
                }
                other => panic!("expected Resync(daemon_restarted), got {other:?}"),
            }
            drop(c);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }

        // 2. Client revision ahead of daemon.
        {
            let (mut c, s) = tokio::io::duplex(16 * 1024);
            let h = tokio::spawn(serve_client_stream(Arc::clone(&engine), s));
            write_frame(
                &mut c,
                &ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r2".into(),
                    idempotency_key: None,
                    request: ClientRequest::Subscribe {
                        since_revision: cur + 50,
                        expected_instance_id: None,
                        visible_panes: vec![],
                    },
                },
            )
            .await
            .unwrap();
            let resp: ClientResponse = read_frame(&mut c).await.unwrap();
            match resp {
                ClientResponse::Resync { reason, .. } => {
                    assert_eq!(reason, "revision_ahead_of_daemon");
                }
                other => panic!("expected Resync(revision_ahead_of_daemon), got {other:?}"),
            }
            drop(c);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }

        // 3. Evicted from bounded ring buffer (cap=3, emitted 6, asking from rev 1).
        {
            let (mut c, s) = tokio::io::duplex(16 * 1024);
            let h = tokio::spawn(serve_client_stream(Arc::clone(&engine), s));
            write_frame(
                &mut c,
                &ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r3".into(),
                    idempotency_key: None,
                    request: ClientRequest::Subscribe {
                        since_revision: 1,
                        expected_instance_id: Some(engine.instance_id().to_string()),
                        visible_panes: vec![],
                    },
                },
            )
            .await
            .unwrap();
            let resp: ClientResponse = read_frame(&mut c).await.unwrap();
            match resp {
                ClientResponse::Resync { reason, .. } => {
                    assert_eq!(reason, "revision_evicted_from_buffer");
                }
                other => panic!("expected Resync(revision_evicted_from_buffer), got {other:?}"),
            }
            drop(c);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }

        // 4. Broadcast lag on slow live subscriber emits Resync instead of silently dropping.
        {
            let (mut c, s) = tokio::io::duplex(256);
            let h = tokio::spawn(serve_client_stream(Arc::clone(&engine), s));
            write_frame(
                &mut c,
                &ClientEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r4".into(),
                    idempotency_key: None,
                    request: ClientRequest::Subscribe {
                        since_revision: cur,
                        expected_instance_id: Some(engine.instance_id().to_string()),
                        visible_panes: vec![],
                    },
                },
            )
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            // Flood >512 events so the slow subscriber's broadcast receiver overflows.
            for i in 0..700 {
                engine.emit_event(
                    "pane.updated",
                    &format!("lag-{i}"),
                    "flood",
                    serde_json::json!({}),
                );
            }
            let mut saw_lag_resync = false;
            for _ in 0..20 {
                let resp: ClientResponse =
                    tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut c))
                        .await
                        .expect("read timeout")
                        .unwrap();
                if let ClientResponse::Resync { reason, .. } = resp
                    && (reason == "event_stream_lagged" || reason == "revision_gap_detected")
                {
                    saw_lag_resync = true;
                    break;
                }
            }
            assert!(saw_lag_resync, "slow subscriber must receive Resync on lag");
            drop(c);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }
    }

    #[tokio::test]
    async fn p0_2_l1_subscription_visible_vs_hidden_and_concurrent_desktops() {
        let (engine, _dir) = test_daemon_engine("vis").await;
        let cur = engine.current_revision();

        let (mut sub_a, srv_a) = tokio::io::duplex(64 * 1024);
        let (mut sub_b, srv_b) = tokio::io::duplex(64 * 1024);
        let ha = tokio::spawn(serve_client_stream(Arc::clone(&engine), srv_a));
        let hb = tokio::spawn(serve_client_stream(Arc::clone(&engine), srv_b));

        // Desktop A watches p1; Desktop B watches p2.
        write_frame(
            &mut sub_a,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "a1".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: cur,
                    expected_instance_id: None,
                    visible_panes: vec!["p1".into()],
                },
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut sub_b,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "b1".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: cur,
                    expected_instance_id: None,
                    visible_panes: vec!["p2".into()],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // Broadcast two chunks on p1 and two chunks on p2.
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p1".into(),
            next_offset: 5,
            data: b"hello".to_vec(),
            exited: false,
            exit_code: None,
        });
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p1".into(),
            next_offset: 10,
            data: b"world".to_vec(),
            exited: false,
            exit_code: None,
        });
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p2".into(),
            next_offset: 3,
            data: b"foo".to_vec(),
            exited: false,
            exit_code: None,
        });
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p2".into(),
            next_offset: 6,
            data: b"bar".to_vec(),
            exited: false,
            exit_code: None,
        });

        // Desktop A should receive 2 full PaneOutput for p1 + 1 coalesced PaneOutputAvailable for p2.
        let a1: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        let a2: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        let a3: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        assert!(
            matches!(a1, ClientResponse::PaneOutput(ref c) if c.pane_id == "p1" && c.data == b"hello")
        );
        assert!(
            matches!(a2, ClientResponse::PaneOutput(ref c) if c.pane_id == "p1" && c.data == b"world")
        );
        assert!(
            matches!(a3, ClientResponse::PaneOutputAvailable { ref pane_id, .. } if pane_id == "p2")
        );

        // Desktop B should receive 1 coalesced PaneOutputAvailable for p1 + 2 full PaneOutput for p2.
        let b1: ClientResponse = read_frame(&mut sub_b).await.unwrap();
        let b2: ClientResponse = read_frame(&mut sub_b).await.unwrap();
        let b3: ClientResponse = read_frame(&mut sub_b).await.unwrap();
        assert!(
            matches!(b1, ClientResponse::PaneOutputAvailable { ref pane_id, .. } if pane_id == "p1")
        );
        assert!(
            matches!(b2, ClientResponse::PaneOutput(ref c) if c.pane_id == "p2" && c.data == b"foo")
        );
        assert!(
            matches!(b3, ClientResponse::PaneOutput(ref c) if c.pane_id == "p2" && c.data == b"bar")
        );

        // Now Desktop A dynamically switches visible pane from p1 -> p2 over the SAME stream!
        write_frame(
            &mut sub_a,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "a-vis".into(),
                idempotency_key: None,
                request: ClientRequest::UpdateSubscription {
                    visible_panes: vec!["p2".into()],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p1".into(),
            next_offset: 13,
            data: b"bye".to_vec(),
            exited: false,
            exit_code: None,
        });
        engine.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p2".into(),
            next_offset: 9,
            data: b"baz".to_vec(),
            exited: false,
            exit_code: None,
        });

        let a4: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        let a5: ClientResponse = read_frame(&mut sub_a).await.unwrap();
        assert!(
            matches!(a4, ClientResponse::PaneOutputAvailable { ref pane_id, .. } if pane_id == "p1")
        );
        assert!(
            matches!(a5, ClientResponse::PaneOutput(ref c) if c.pane_id == "p2" && c.data == b"baz")
        );

        drop(sub_a);
        drop(sub_b);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ha).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), hb).await;
    }

    #[tokio::test]
    async fn p0_2_l1_subscription_real_os_ipc_full_duplex_and_daemon_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ipc_endpoint = {
            #[cfg(windows)]
            {
                format!(r"\\.\pipe\tmate-p0-2-osipc-{}", new_id("pipe"))
            }
            #[cfg(unix)]
            {
                dir.path()
                    .join("tmate-p0-2-osipc.sock")
                    .to_string_lossy()
                    .to_string()
            }
        };

        let make_cfg = || DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("cfg"),
            ipc_endpoint: ipc_endpoint.clone(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("test-osipc".into()),
            runner_binary: None,
            repo_root_hint: None,
        };

        let engine1 = TmatedEngine::initialize(make_cfg()).await.unwrap();
        let inst1 = engine1.instance_id().to_string();
        let srv1_handle = tokio::spawn(run_daemon(Arc::clone(&engine1)));
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        let client = tmate_client::TmateClient::new(tmate_client::ClientOptions {
            ipc_endpoint: ipc_endpoint.clone(),
            auto_spawn: false,
            ..Default::default()
        });

        let mut sub = client
            .subscribe(0, Some(inst1.clone()), vec![])
            .await
            .expect("subscribe over OS IPC");

        // Dynamically switch visible panes over the real OS IPC full-duplex stream.
        sub.set_visible_panes(vec!["p-os".into()])
            .await
            .expect("set_visible_panes");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        engine1.broadcast_pane_output_for_test(TerminalChunk {
            pane_id: "p-os".into(),
            next_offset: 4,
            data: b"ping".to_vec(),
            exited: false,
            exit_code: None,
        });
        let msg = tokio::time::timeout(std::time::Duration::from_secs(3), sub.next())
            .await
            .expect("timeout waiting for PaneOutput")
            .expect("stream closed early");
        assert!(matches!(
            msg,
            tmate_client::SubscriptionMessage::PaneOutput(ref c) if c.pane_id == "p-os" && c.data == b"ping"
        ));

        // Emit one event and record its revision.
        engine1.emit_event(
            "workspace.created",
            "ws-os",
            "created",
            serde_json::json!({}),
        );
        let ev_msg = tokio::time::timeout(std::time::Duration::from_secs(3), sub.next())
            .await
            .expect("timeout waiting for Event")
            .expect("stream closed early");
        let last_rev = match ev_msg {
            tmate_client::SubscriptionMessage::Event(ev) => ev.seq,
            other => panic!("expected Event, got {other:?}"),
        };

        // Simulate tmated restart: shut down engine1 -> subscriber must see immediate EOF!
        let _ = engine1.shutdown_tx.send(true);
        let eof = tokio::time::timeout(std::time::Duration::from_secs(3), sub.next())
            .await
            .expect("timeout waiting for EOF on daemon shutdown");
        assert!(
            eof.is_none(),
            "subscriber must observe EOF on tmated restart"
        );
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), srv1_handle).await;
        drop(engine1);

        // Start fresh engine2 on the same OS IPC endpoint.
        let engine2 = TmatedEngine::initialize(make_cfg()).await.unwrap();
        let inst2 = engine2.instance_id().to_string();
        assert_ne!(inst1, inst2);
        let srv2_handle = tokio::spawn(run_daemon(Arc::clone(&engine2)));
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        // Reconnect with old (last_rev, inst1) -> must receive explicit Resync(daemon_restarted)!
        let mut sub2 = client
            .subscribe(last_rev, Some(inst1), vec!["p-os".into()])
            .await
            .expect("reconnect over OS IPC");
        let resync = tokio::time::timeout(std::time::Duration::from_secs(3), sub2.next())
            .await
            .expect("timeout waiting for Resync")
            .expect("stream closed early");
        match resync {
            tmate_client::SubscriptionMessage::Resync {
                instance_id,
                reason,
                ..
            } => {
                assert_eq!(instance_id, inst2);
                assert_eq!(reason, "daemon_restarted");
            }
            other => panic!("expected Resync after daemon restart, got {other:?}"),
        }

        let _ = engine2.shutdown_tx.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), srv2_handle).await;
    }

    /// Regression guard: concurrent `emit_event` calls from multiple tasks must preserve
    /// strict monotonic ordering across `event_seq`, `event_history`, and `events_tx`
    /// without spurious `Resync("revision_gap_detected")` or dropped events.
    #[tokio::test]
    async fn p0_2_concurrent_emit_event_never_reorders_or_false_resyncs() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-concurrent".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let base_rev = engine.current_revision();

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let srv_engine = Arc::clone(&engine);
        let srv = tokio::spawn(async move {
            serve_client_stream(srv_engine, server).await;
        });

        write_frame(
            &mut client,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "sub-concurrent".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: base_rev,
                    expected_instance_id: Some(engine.instance_id().to_string()),
                    visible_panes: vec![],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let mut handles = Vec::new();
        for t in 0..8usize {
            let eng = Arc::clone(&engine);
            handles.push(tokio::spawn(async move {
                for i in 0..10usize {
                    eng.emit_event(
                        "pane.updated",
                        &format!("p-{t}-{i}"),
                        "concurrent",
                        serde_json::json!({}),
                    );
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let mut prev = base_rev;
        for _ in 0..80 {
            let resp: ClientResponse =
                tokio::time::timeout(std::time::Duration::from_secs(3), read_frame(&mut client))
                    .await
                    .expect("timeout waiting for concurrent event")
                    .unwrap();
            match resp {
                ClientResponse::Event(ev) => {
                    assert_eq!(
                        ev.seq,
                        prev + 1,
                        "expected strictly monotonic seq {}, got {}",
                        prev + 1,
                        ev.seq
                    );
                    prev = ev.seq;
                }
                other => panic!("unexpected non-Event frame (false Resync?): {other:?}"),
            }
        }

        drop(client);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn p0_2_r1_inbound_mesh_sync_batch_and_gossip_pushes_to_l1_subscriber() {
        use tmate_domain::{
            CausalEvent, HlcTimestamp, RuntimeKind, ServerCapabilities, ServerRecord, ServerSource,
            ServerStatus,
        };
        use tmate_protocol::MeshFrame;

        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("peer-b".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let base_rev = engine.current_revision();

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let srv_engine = Arc::clone(&engine);
        let srv = tokio::spawn(async move {
            serve_client_stream(srv_engine, server).await;
        });

        write_frame(
            &mut client,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "sub-r1".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: base_rev,
                    expected_instance_id: Some(engine.instance_id().to_string()),
                    visible_panes: vec![],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // 1. Peer A pushes a SyncBatch with a new remote Pane snapshot to Peer B.
        let remote_pane = PaneRecord {
            id: "pane-remote-r1".into(),
            title: "remote-shell".into(),
            workspace_id: "ws-remote-r1".into(),
            workspace_name: "remote-ws".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "peer-a".into(),
            working_dir: "/tmp/remote".into(),
            runtime: RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            ..Default::default()
        };
        let sync_batch = MeshFrame::SyncBatch {
            events: vec![CausalEvent {
                origin_node_id: "node-peer-a".into(),
                origin_seq: 1,
                hlc: HlcTimestamp {
                    wall_ms: Utc::now().timestamp_millis(),
                    logical: 0,
                    node_id: "node-peer-a".into(),
                },
                entity_type: "pane".into(),
                entity_id: remote_pane.id.clone(),
                payload_json: serde_json::to_string(&remote_pane).unwrap(),
            }],
        };

        let ack = engine.handle_mesh_frame(sync_batch.clone(), None).await;
        assert!(matches!(ack, MeshFrame::Heartbeat { .. }));

        // Peer B's L1 subscriber must immediately receive `mesh.synced`.
        let resp: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for inbound SyncBatch L1 push")
                .unwrap();
        match resp {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "mesh.synced");
                assert_eq!(ev.payload["applied"].as_u64(), Some(1));
            }
            other => panic!("expected mesh.synced Event, got {other:?}"),
        }

        // 2. Re-sending the exact same SyncBatch applies 0 events -> must NOT emit a duplicate push.
        let ack2 = engine.handle_mesh_frame(sync_batch, None).await;
        assert!(matches!(ack2, MeshFrame::Heartbeat { .. }));
        let no_dup = tokio::time::timeout(
            std::time::Duration::from_millis(120),
            read_frame::<_, ClientResponse>(&mut client),
        )
        .await;
        assert!(
            no_dup.is_err(),
            "duplicate SyncBatch with applied==0 must not emit spurious L1 events"
        );

        // 3. Peer A pushes GossipPeers with a newly discovered peer -> must emit `mesh.synced`.
        let gossip = MeshFrame::GossipPeers {
            peers: vec![ServerRecord {
                id: "peer-c".into(),
                node_id: Some("node-peer-c".into()),
                server_slug: Some("peer-c".into()),
                server_slug_claimed: true,
                name_updated_at_ms: 0,
                display_name: "peer-c".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ssh: None,
                mesh_addr: Some("10.0.0.3:7443".into()),
                daemon_version: Some(DAEMON_VERSION.into()),
                default_workspace_root: None,
                capabilities: ServerCapabilities::default(),
                path_aliases: vec![],
                local_venvs: vec![],
                last_seen_at: Some(Utc::now()),
                is_local_alias: false,
            }],
        };
        let ack3 = engine.handle_mesh_frame(gossip, None).await;
        assert!(matches!(ack3, MeshFrame::GossipPeers { .. }));

        let resp3: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for inbound GossipPeers L1 push")
                .unwrap();
        match resp3 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "mesh.synced");
                assert_eq!(ev.payload["applied"].as_u64(), Some(1));
            }
            other => panic!("expected mesh.synced Event for gossip, got {other:?}"),
        }

        drop(client);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn p0_2_r3_runner_output_metadata_updates_pane_and_emits_l1_events() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-r3".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        let ws_root = dir.path().join("ws-r3");
        std::fs::create_dir_all(&ws_root).unwrap();
        let ws = tmate_domain::WorkspaceRecord {
            id: "ws-r3".into(),
            primary_server_id: "local".into(),
            workspace_num: 1,
            name: "ws-r3".into(),
            root_path: ws_root.to_string_lossy().to_string(),
            ..Default::default()
        };
        engine.store.upsert_workspace(&ws).unwrap();

        let pane = PaneRecord {
            id: "pane-r3".into(),
            title: "shell".into(),
            workspace_id: "ws-r3".into(),
            workspace_name: "ws-r3".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: ws.root_path.clone(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();

        let base_rev = engine.current_revision();
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let srv_engine = Arc::clone(&engine);
        let srv = tokio::spawn(async move {
            serve_client_stream(srv_engine, server).await;
        });

        write_frame(
            &mut client,
            &ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "sub-r3".into(),
                idempotency_key: None,
                request: ClientRequest::Subscribe {
                    since_revision: base_rev,
                    expected_instance_id: Some(engine.instance_id().to_string()),
                    visible_panes: vec![],
                },
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // 1. Runner reports updated CWD + detected_agent="copilot" via L2 Output piggyback.
        let next_dir = ws_root.join("sub");
        std::fs::create_dir_all(&next_dir).unwrap();
        let next_dir_str = next_dir.to_string_lossy().to_string();
        engine.apply_runner_output_metadata(
            "pane-r3",
            Some(next_dir_str.clone()),
            Some("copilot".to_string()),
            true,
            false,
            None,
        );

        let ev1: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for pane.updated")
                .unwrap();
        match ev1 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "pane.updated");
                assert_eq!(ev.entity_id, "pane-r3");
            }
            other => panic!("expected pane.updated, got {other:?}"),
        }
        let stored = engine.store.get_pane("pane-r3").unwrap().unwrap();
        assert_eq!(stored.working_dir, next_dir_str);
        assert_eq!(stored.detected_agent.as_deref(), Some("copilot"));

        // 2. Runner reports detected_agent cleared (checked=true, agent=None).
        engine.apply_runner_output_metadata("pane-r3", None, None, true, false, None);
        let ev2: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for pane.updated (agent cleared)")
                .unwrap();
        match ev2 {
            ClientResponse::Event(ev) => assert_eq!(ev.event_type, "pane.updated"),
            other => panic!("expected pane.updated, got {other:?}"),
        }
        let stored2 = engine.store.get_pane("pane-r3").unwrap().unwrap();
        assert_eq!(stored2.detected_agent, None);

        // 3. Runner reports exited=true, exit_code=Some(0) -> pane.exited emitted immediately.
        engine.apply_runner_output_metadata("pane-r3", None, None, false, true, Some(0));
        let ev3: ClientResponse =
            tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("timeout waiting for pane.exited")
                .unwrap();
        match ev3 {
            ClientResponse::Event(ev) => {
                assert_eq!(ev.event_type, "pane.exited");
                assert_eq!(ev.entity_id, "pane-r3");
                assert_eq!(ev.payload["exit_code"].as_i64(), Some(0));
            }
            other => panic!("expected pane.exited, got {other:?}"),
        }
        let stored3 = engine.store.get_pane("pane-r3").unwrap().unwrap();
        assert_eq!(stored3.status, PaneStatus::Completed);

        drop(client);
        let _ = srv.await;
    }

    fn test_runner_ipc_endpoint(dir: &Path, label: &str) -> String {
        #[cfg(windows)]
        {
            let _ = dir;
            format!(
                r"\\.\pipe\tmate-test-{}-{}",
                label,
                tmate_domain::new_id("p")
            )
        }
        #[cfg(unix)]
        {
            dir.join(format!("{label}.sock")).display().to_string()
        }
    }

    fn test_mock_runner_info(
        runner_id: &str,
        pane_id: &str,
        pid: u32,
    ) -> tmate_protocol::RunnerInfo {
        tmate_protocol::RunnerInfo {
            runner_id: runner_id.into(),
            pane_id: pane_id.into(),
            pid,
            command: "sh".into(),
            working_dir: String::new(),
            running: true,
            exit_code: None,
            total_bytes_written: 0,
            ring_start_offset: 0,
            detected_agent: None,
            runner_version: Some(env!("CARGO_PKG_VERSION").into()),
            executable_path: None,
            build_mtime: None,
            started_at: None,
            vt_snapshot_supported: false,
            agent_http_addr: None,
            agent_token: None,
        }
    }

    #[tokio::test]
    async fn p0_2_r5_headless_local_pane_tracks_cwd_exit_mesh_without_broadcasting_output() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "r5-headless-exit");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&srv_ep);
            tokio::net::UnixListener::bind(&srv_ep).expect("bind mock runner unix sock")
        };

        let next_cwd = dir.path().join("next-cwd");
        std::fs::create_dir_all(&next_cwd).unwrap();
        let next_cwd_str = next_cwd.to_string_lossy().to_string();
        let next_cwd_for_srv = next_cwd_str.clone();
        let observed_waits = Arc::new(Mutex::new(Vec::<Option<u64>>::new()));
        let observed_waits_srv = Arc::clone(&observed_waits);

        let mock_runner = tokio::spawn(async move {
            #[cfg(unix)]
            let _ = &srv_ep;
            let mut read_count = 0u32;
            for _ in 0..4 {
                #[cfg(windows)]
                let mut stream = {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let srv = ServerOptions::new()
                        .create(&srv_ep)
                        .expect("create mock runner pipe");
                    srv.connect().await.expect("accept mock runner pipe");
                    srv
                };
                #[cfg(unix)]
                let mut stream = {
                    let (s, _) = unix_listener.accept().await.expect("accept unix");
                    s
                };
                let req: RunnerRequest = read_frame(&mut stream).await.expect("read runner req");
                let resp = match req {
                    RunnerRequest::GetInfo => {
                        RunnerResponse::Info(test_mock_runner_info("run-r5", "pane-r5", 12345))
                    }
                    RunnerRequest::ReadOutput { wait_ms, .. } => {
                        observed_waits_srv.lock().unwrap().push(wait_ms);
                        read_count += 1;
                        if read_count == 1 {
                            RunnerResponse::Output {
                                next_offset: 7,
                                data: b"hello\r\n".to_vec(),
                                exited: false,
                                exit_code: None,
                                working_dir: Some(next_cwd_for_srv.clone()),
                                detected_agent: Some("copilot".into()),
                                detected_agent_checked: true,
                            }
                        } else {
                            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                            RunnerResponse::Output {
                                next_offset: 7,
                                data: Vec::new(),
                                exited: true,
                                exit_code: Some(0),
                                working_dir: Some(next_cwd_for_srv.clone()),
                                detected_agent: None,
                                detected_agent_checked: true,
                            }
                        }
                    }
                    _ => RunnerResponse::Ok,
                };
                write_frame(&mut stream, &resp)
                    .await
                    .expect("write runner resp");
                if read_count >= 2 {
                    break;
                }
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-r5".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        assert_eq!(
            engine.active_l1_subscribers.load(Ordering::SeqCst),
            0,
            "test must run with zero L1 subscribers"
        );

        let pane = PaneRecord {
            id: "pane-r5".into(),
            title: "headless-shell".into(),
            workspace_id: "ws-r5".into(),
            workspace_name: "ws-r5".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: dir.path().to_string_lossy().to_string(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            runner_id: Some("run-r5".into()),
            runner_socket: Some(endpoint),
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();

        let mut events_rx = engine.events_tx.subscribe();
        let mut output_rx = engine.pane_output_tx.subscribe();

        // Start local pump without any L1 subscribers.
        engine.ensure_pane_output_pumps();

        let mut saw_updated = false;
        let mut saw_exited = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !(saw_updated && saw_exited) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for headless pane.updated/pane.exited (updated={saw_updated}, exited={saw_exited})"
            );
            if let Ok(Ok(ev)) = tokio::time::timeout(remaining, events_rx.recv()).await
                && ev.entity_id == "pane-r5"
            {
                if ev.event_type == "pane.updated" {
                    saw_updated = true;
                } else if ev.event_type == "pane.exited" {
                    saw_exited = true;
                }
            }
        }

        // Verify store reflects both CWD update and exit.
        let stored = engine.store.get_pane("pane-r5").unwrap().unwrap();
        assert_eq!(stored.working_dir, next_cwd_str);
        assert_eq!(stored.status, PaneStatus::Completed);

        // Verify no raw PTY bytes were broadcast while active_l1_subscribers == 0.
        assert!(
            output_rx.try_recv().is_err(),
            "headless pump must not broadcast raw PTY output when there are no L1 subscribers"
        );

        // Verify wait_ms used ~30s long-poll without subscribers (remaining deadline may be 29999ms).
        let waits = observed_waits.lock().unwrap().clone();
        assert!(
            !waits.is_empty()
                && waits
                    .iter()
                    .all(|w| matches!(w, Some(ms) if (25_000..=30_000).contains(ms))),
            "expected ~30s long-poll wait_ms without subscribers, got {waits:?}"
        );

        // Verify Mesh causal log recorded the pane state update for replication.
        let causal = engine
            .store
            .events_missing_for(&tmate_domain::VersionVector::default())
            .unwrap();
        assert!(
            causal
                .iter()
                .any(|e| e.entity_type == "pane" && e.entity_id == "pane-r5"),
            "headless pane exit/cwd update must be appended to Mesh causal event log"
        );

        let _ = engine.shutdown_tx.send(true);
        let _ = mock_runner.await;
    }

    #[tokio::test]
    async fn p0_2_r5_headless_idle_pane_uses_long_poll_not_1hz() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "r5-idle-longpoll");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&srv_ep);
            tokio::net::UnixListener::bind(&srv_ep).expect("bind mock idle runner unix sock")
        };

        let read_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read_requests_srv = Arc::clone(&read_requests);
        let first_wait_ms = Arc::new(Mutex::new(None::<Option<u64>>));
        let first_wait_ms_srv = Arc::clone(&first_wait_ms);
        let (release_tx, mut release_rx) = tokio::sync::watch::channel(false);

        let mock_runner = tokio::spawn(async move {
            #[cfg(unix)]
            let _ = &srv_ep;
            loop {
                #[cfg(windows)]
                let mut stream = {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let srv = ServerOptions::new()
                        .create(&srv_ep)
                        .expect("create mock idle pipe");
                    tokio::select! {
                        r = srv.connect() => {
                            if r.is_err() { break; }
                            srv
                        }
                        _ = release_rx.changed() => break,
                    }
                };
                #[cfg(unix)]
                let mut stream = {
                    tokio::select! {
                        r = unix_listener.accept() => {
                            match r {
                                Ok((s, _)) => s,
                                Err(_) => break,
                            }
                        }
                        _ = release_rx.changed() => break,
                    }
                };
                let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await else {
                    break;
                };
                match req {
                    RunnerRequest::GetInfo => {
                        let resp = RunnerResponse::Info(test_mock_runner_info(
                            "run-idle",
                            "pane-idle",
                            22222,
                        ));
                        let _ = write_frame(&mut stream, &resp).await;
                    }
                    RunnerRequest::ReadOutput { wait_ms, .. } => {
                        let count = read_requests_srv.fetch_add(1, Ordering::SeqCst);
                        if count == 0 {
                            *first_wait_ms_srv.lock().unwrap() = Some(wait_ms);
                        }
                        // Simulate runner honoring long-poll wait_ms until released.
                        let dur =
                            std::time::Duration::from_millis(wait_ms.unwrap_or(0).min(30_000));
                        tokio::select! {
                            _ = tokio::time::sleep(dur) => {}
                            _ = release_rx.changed() => { break; }
                        }
                        let resp = RunnerResponse::Output {
                            next_offset: 0,
                            data: Vec::new(),
                            exited: false,
                            exit_code: None,
                            working_dir: None,
                            detected_agent: None,
                            detected_agent_checked: false,
                        };
                        let _ = write_frame(&mut stream, &resp).await;
                    }
                    _ => {
                        let _ = write_frame(&mut stream, &RunnerResponse::Ok).await;
                    }
                }
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-r5-idle".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let pane = PaneRecord {
            id: "pane-idle".into(),
            title: "idle-shell".into(),
            workspace_id: "ws-idle".into(),
            workspace_name: "ws-idle".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: dir.path().to_string_lossy().to_string(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            runner_id: Some("run-idle".into()),
            runner_socket: Some(endpoint),
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();
        engine.ensure_pane_output_pumps();

        // Wait 1.5s (> 1Hz interval): an idle pane must issue only a single 30s long-poll.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let count = read_requests.load(Ordering::SeqCst);
        assert_eq!(
            count, 1,
            "idle headless pane must not wake at 1Hz (expected 1 ReadOutput in 1.5s, got {count})"
        );
        let first_wait = *first_wait_ms.lock().unwrap();
        assert!(
            matches!(first_wait, Some(Some(ms)) if (25_000..=30_000).contains(&ms)),
            "expected ~30s long-poll wait_ms, got {first_wait:?}"
        );

        let _ = release_tx.send(true);
        let _ = engine.shutdown_tx.send(true);
        let _ = mock_runner.await;
    }

    #[tokio::test]
    async fn p0_2_r5_killed_runner_detected_and_marked_exited_without_subscribers() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "r5-killed-runner");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let unix_listener = {
            let _ = std::fs::remove_file(&srv_ep);
            tokio::net::UnixListener::bind(&srv_ep).expect("bind mock killed runner unix sock")
        };

        // Answer initial GetInfo, then drop the listener to simulate SIGKILL / vanished socket.
        let mock_runner = tokio::spawn(async move {
            #[cfg(unix)]
            let _ = &srv_ep;
            #[cfg(windows)]
            let mut stream = {
                use tokio::net::windows::named_pipe::ServerOptions;
                let srv = ServerOptions::new()
                    .create(&srv_ep)
                    .expect("create mock killed pipe");
                srv.connect().await.expect("accept mock killed pipe");
                srv
            };
            #[cfg(unix)]
            let mut stream = {
                let (s, _) = unix_listener.accept().await.expect("accept unix");
                s
            };
            let _req: RunnerRequest = read_frame(&mut stream).await.expect("read GetInfo");
            let resp =
                RunnerResponse::Info(test_mock_runner_info("run-killed", "pane-killed", 33333));
            let _ = write_frame(&mut stream, &resp).await;
            #[cfg(unix)]
            let _ = std::fs::remove_file(&srv_ep);
        });

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        let cfg = DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("p0-2-r5-killed".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let pane = PaneRecord {
            id: "pane-killed".into(),
            title: "killed-shell".into(),
            workspace_id: "ws-killed".into(),
            workspace_name: "ws-killed".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "local".into(),
            working_dir: dir.path().to_string_lossy().to_string(),
            runtime: tmate_domain::RuntimeKind::LoginShell,
            status: PaneStatus::Running,
            runner_id: Some("run-killed".into()),
            runner_socket: Some(endpoint),
            ..Default::default()
        };
        engine.store.upsert_pane(&pane).unwrap();

        let mut events_rx = engine.events_tx.subscribe();
        engine.ensure_pane_output_pumps();

        let mut saw_exited = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !saw_exited {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for pane.exited after runner disappeared"
            );
            if let Ok(Ok(ev)) = tokio::time::timeout(remaining, events_rx.recv()).await
                && ev.entity_id == "pane-killed"
                && ev.event_type == "pane.exited"
            {
                saw_exited = true;
            }
        }

        let stored = engine.store.get_pane("pane-killed").unwrap().unwrap();
        assert_eq!(stored.status, PaneStatus::Failed);

        let _ = engine.shutdown_tx.send(true);
        let _ = mock_runner.await;
    }

    #[tokio::test]
    async fn r4_list_servers_includes_foreign_while_isolating_workspaces_and_panes() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig {
            ipc_endpoint: dir
                .path()
                .join("r4-foreign.sock")
                .to_string_lossy()
                .to_string(),
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("r4-foreign-test".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();

        // Seed a Foreign peer (simulating 0.2.4 bmg-dev) with an existing workspace & pane.
        let foreign_node = "node-foreign-bmg".to_string();
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "bmg-dev".into(),
                display_name: "bmg-dev".into(),
                node_id: Some(foreign_node.clone()),
                source: ServerSource::Custom,
                status: ServerStatus::Foreign,
                mesh_addr: Some("10.238.4.56:47200".into()),
                daemon_version: Some("0.2.4".into()),
                ..Default::default()
            })
            .unwrap();
        // Also verify reconcile_ssh_config_servers preserves Foreign daemon_version/mesh_addr/node_id.
        engine
            .store
            .upsert_server(&ServerRecord {
                id: "dvt02".into(),
                display_name: "dvt02".into(),
                node_id: Some("node-foreign-dvt".into()),
                source: ServerSource::SshConfig,
                status: ServerStatus::Foreign,
                mesh_addr: Some("10.238.4.57:47200".into()),
                daemon_version: Some("0.2.4".into()),
                ..Default::default()
            })
            .unwrap();
        engine
            .reconcile_ssh_config_servers(vec![ServerRecord {
                id: "dvt02".into(),
                display_name: "dvt02".into(),
                source: ServerSource::SshConfig,
                status: ServerStatus::NotInitialized,
                ..Default::default()
            }])
            .unwrap();
        let dvt_after = engine.store.get_server("dvt02").unwrap().unwrap();
        assert_eq!(dvt_after.status, ServerStatus::Foreign);
        assert_eq!(dvt_after.daemon_version.as_deref(), Some("0.2.4"));
        assert_eq!(dvt_after.mesh_addr.as_deref(), Some("10.238.4.57:47200"));
        assert_eq!(dvt_after.node_id.as_deref(), Some("node-foreign-dvt"));
        engine
            .mesh
            .record_incompatible_peer(tmate_protocol::IncompatiblePeerInfo {
                node_id: foreign_node.clone(),
                server_id: "bmg-dev".into(),
                display_name: "bmg-dev".into(),
                mesh_addr: "10.238.4.56:47200".into(),
                app_version: "0.2.4".into(),
                protocol_version: 2,
                min_supported_protocol: 0,
                foreign: true,
                reason: "pre-Epoch-1".into(),
                detected_at_ms: 1,
            });
        engine
            .store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-bmg".into(),
                name: "bmg-ws".into(),
                primary_server_id: "bmg-dev".into(),
                root_path: "/home/majian/repo".into(),
                workspace_num: 1,
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-bmg".into(),
                title: "shell".into(),
                workspace_id: "ws-bmg".into(),
                workspace_name: "bmg-ws".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: "bmg-dev".into(),
                working_dir: "/home/majian/repo".into(),
                runtime: tmate_domain::RuntimeKind::LoginShell,
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();

        // 1. ListServers MUST return the Foreign server with status=Foreign & daemon_version.
        let mk_env = |request| ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "r4-test".into(),
            idempotency_key: None,
            request,
        };
        let resp = engine
            .handle_request(mk_env(ClientRequest::ListServers))
            .await;
        let ClientResponse::Servers(servers) = resp else {
            panic!("expected Servers response, got {resp:?}");
        };
        let bmg = servers
            .iter()
            .find(|s| s.id == "bmg-dev")
            .expect("ListServers must include Foreign server bmg-dev");
        assert_eq!(bmg.status, ServerStatus::Foreign);
        assert_eq!(bmg.daemon_version.as_deref(), Some("0.2.4"));

        // 2. Workspaces and panes belonging to the Foreign server MUST remain isolated.
        let ws_resp = engine
            .handle_request(mk_env(ClientRequest::ListWorkspaces))
            .await;
        let ClientResponse::Workspaces(workspaces) = ws_resp else {
            panic!("expected Workspaces response, got {ws_resp:?}");
        };
        assert!(
            !workspaces.iter().any(|w| w.primary_server_id == "bmg-dev"),
            "Foreign server workspaces must stay isolated"
        );

        let pane_resp = engine
            .handle_request(mk_env(ClientRequest::ListPanes))
            .await;
        let ClientResponse::Panes(panes) = pane_resp else {
            panic!("expected Panes response, got {pane_resp:?}");
        };
        assert!(
            !panes.iter().any(|p| p.server_id == "bmg-dev"),
            "Foreign server panes must stay isolated"
        );

        let _ = engine.shutdown_tx.send(true);
    }

    #[test]
    fn r4_bootstrap_pins_current_version_and_formats_missing_release_error() {
        assert_eq!(resolve_bootstrap_release_tag(None, "0.4.0"), "v0.4.0");
        assert_eq!(
            resolve_bootstrap_release_tag(Some("latest".into()), "0.4.0"),
            "v0.4.0"
        );
        assert_eq!(
            resolve_bootstrap_release_tag(Some("v0.4.1".into()), "0.4.0"),
            "v0.4.1"
        );

        let missing = format_bootstrap_download_failure(
            "v0.4.0",
            "linux",
            "x86_64",
            "curl: (22) The requested URL returned error: 404",
            "HTTP 404 Not Found",
        );
        assert_eq!(
            missing,
            "No v0.4.0 build for linux/x86_64 available — publish a v0.4.0 release or provide a local artifact."
        );

        let net_err = format_bootstrap_download_failure(
            "v0.4.0",
            "linux",
            "x86_64",
            "ssh connection refused",
            "dns lookup failed",
        );
        assert!(
            net_err.contains("ssh connection refused") && net_err.contains("dns lookup failed")
        );
    }

    #[tokio::test]
    async fn r5_foreign_isolation_survives_daemon_restart_and_backfills_compat_app_version() {
        let dir = tempfile::tempdir().unwrap();
        let make_cfg = |sock_name: &str| DaemonConfig {
            ipc_endpoint: dir.path().join(sock_name).to_string_lossy().to_string(),
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("r5-restart-test".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: false,
        };

        // First daemon lifetime: persist a Foreign server with its workspace and pane.
        let engine1 = TmatedEngine::initialize(make_cfg("r5-run1.sock"))
            .await
            .unwrap();
        engine1
            .store
            .upsert_server(&ServerRecord {
                id: "dvt02".into(),
                display_name: "dvt02".into(),
                node_id: Some("node-foreign-dvt02".into()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Foreign,
                mesh_addr: Some("10.238.4.57:47200".into()),
                daemon_version: Some("v0.2.4+abc1234".into()),
                ..Default::default()
            })
            .unwrap();
        engine1
            .store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-dvt02".into(),
                name: "dvt02-ws".into(),
                primary_server_id: "dvt02".into(),
                root_path: "/home/majian/dvt02".into(),
                workspace_num: 1,
                ..Default::default()
            })
            .unwrap();
        engine1
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-dvt02".into(),
                title: "shell".into(),
                workspace_id: "ws-dvt02".into(),
                workspace_name: "dvt02-ws".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                server_id: "dvt02".into(),
                working_dir: "/home/majian/dvt02".into(),
                runtime: tmate_domain::RuntimeKind::LoginShell,
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
        let _ = engine1.shutdown_tx.send(true);
        drop(engine1);

        // Second daemon lifetime (simulates restart reading the same SQLite store,
        // with empty in-memory mesh.incompatible_peers and without running `tmate sync`).
        let engine2 = TmatedEngine::initialize(make_cfg("r5-run2.sock"))
            .await
            .unwrap();
        assert!(
            engine2.mesh.list_incompatible_peers().is_empty(),
            "in-memory incompatible_peers must start empty after restart"
        );

        let mk_env = |request| ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "r5-restart".into(),
            idempotency_key: None,
            request,
        };

        // ListWorkspaces and ListPanes MUST immediately isolate the persisted Foreign server.
        let ClientResponse::Workspaces(workspaces) = engine2
            .handle_request(mk_env(ClientRequest::ListWorkspaces))
            .await
        else {
            panic!("expected Workspaces response");
        };
        assert!(
            !workspaces.iter().any(|w| w.primary_server_id == "dvt02"),
            "persisted Foreign server workspaces must stay isolated immediately after restart"
        );

        let ClientResponse::Panes(panes) = engine2
            .handle_request(mk_env(ClientRequest::ListPanes))
            .await
        else {
            panic!("expected Panes response");
        };
        assert!(
            !panes.iter().any(|p| p.server_id == "dvt02"),
            "persisted Foreign server panes must stay isolated immediately after restart"
        );

        // ListServers still exposes the Foreign server so the user can reinstall it.
        let ClientResponse::Servers(servers) = engine2
            .handle_request(mk_env(ClientRequest::ListServers))
            .await
        else {
            panic!("expected Servers response");
        };
        assert!(
            servers
                .iter()
                .any(|s| s.id == "dvt02" && s.status == ServerStatus::Foreign),
            "ListServers must continue exposing persisted Foreign server after restart"
        );

        // `tmate compat ls` (incompatible_report) must include the persisted Foreign server
        // with its known daemon_version instead of empty/unknown.
        let report = engine2.incompatible_report();
        let dvt_peer = report
            .peers
            .iter()
            .find(|p| p.server_id == "dvt02")
            .expect("compat report must include persisted Foreign server");
        assert_eq!(dvt_peer.app_version, "v0.2.4+abc1234");
        assert!(dvt_peer.foreign);

        // Also verify in-memory incompatible peer with empty app_version gets backfilled from store.
        engine2
            .mesh
            .record_incompatible_peer(tmate_protocol::IncompatiblePeerInfo {
                node_id: "node-foreign-dvt02".into(),
                server_id: "dvt02".into(),
                display_name: "dvt02".into(),
                mesh_addr: "10.238.4.57:47200".into(),
                protocol_version: 0,
                min_supported_protocol: 0,
                app_version: String::new(),
                reason: "closed after mTLS Hello".into(),
                detected_at_ms: 1,
                foreign: true,
            });
        let report_after = engine2.incompatible_report();
        let dvt_backfilled = report_after
            .peers
            .iter()
            .find(|p| p.server_id == "dvt02")
            .expect("backfilled peer must exist");
        assert_eq!(dvt_backfilled.app_version, "v0.2.4+abc1234");

        let _ = engine2.shutdown_tx.send(true);
    }

    #[test]
    fn r5_release_preflight_classifies_http_404_and_gates_before_ssh() {
        assert_eq!(
            classify_http_head_status("200"),
            ReleaseAssetProbe::Available
        );
        assert_eq!(
            classify_http_head_status("206\n"),
            ReleaseAssetProbe::Available
        );
        assert_eq!(
            classify_http_head_status("404"),
            ReleaseAssetProbe::NotFound
        );
        assert_eq!(
            classify_http_head_status("000"),
            ReleaseAssetProbe::Unreachable
        );
        assert_eq!(
            classify_http_head_status("502"),
            ReleaseAssetProbe::Unreachable
        );

        // Cross-OS Foreign reinstall with known platform -> preflight BEFORE any SSH!
        assert!(should_preflight_release_before_ssh(
            "linux", "x86_64", "windows", "x86_64", true, false
        ));
        // Explicit version pin on cross-arch -> preflight BEFORE SSH.
        assert!(should_preflight_release_before_ssh(
            "linux", "aarch64", "linux", "x86_64", false, true
        ));
        // Same OS & arch -> local binary push path, do not preflight GitHub.
        assert!(!should_preflight_release_before_ssh(
            "linux", "x86_64", "linux", "x86_64", true, false
        ));
        // Unknown target OS/arch -> must probe over SSH first.
        assert!(!should_preflight_release_before_ssh(
            "unknown", "x86_64", "windows", "x86_64", true, false
        ));
        // Non-foreign normal reconnect without version pin -> may use existing_join.
        assert!(!should_preflight_release_before_ssh(
            "linux", "x86_64", "windows", "x86_64", false, false
        ));
    }
}
