//! Lightweight supervisor for versioned directory switching (`versions/<ver>/`, `current.json` pointer),
//! `SHA256SUMS.txt` verification, pre-upgrade SQLite WAL backup, health checks, and automatic rollback
//! on Linux & Windows. Also powers Self-Evolve isolated `--sandbox` daemon trials with crash-stderr capture.

use anyhow::{Context, bail};
use chrono::Utc;
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tmate_client::{ClientOptions, TmateClient, default_client_ipc_endpoint};
use tmate_storage::Store;

#[derive(Debug, Parser)]
#[command(
    name = "tmate-supervisor",
    version = tmate_domain::FULL_VERSION,
    about = "Atomic versioned switcher, online upgrade health-checker, and Self-Evolve trial supervisor"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Verify SHA-256 digest of a downloaded release binary or archive.
    VerifySha256 {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        expected: String,
    },
    /// Verify a downloaded release artifact against a `SHA256SUMS.txt` manifest file.
    VerifyManifest {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        file: PathBuf,
    },
    /// Stage a candidate `tmated` binary into `versions/<version>/`, back up SQLite WAL,
    /// verify IPC health (preserving live `tmate-runner` panes), and automatically roll back
    /// to the previous version on failure.
    OnlineUpgrade {
        #[arg(long)]
        install_root: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        candidate_bin: PathBuf,
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        ipc: String,
        /// Optional expected SHA-256 hex digest for `candidate_bin`.
        #[arg(long)]
        expected_sha256: Option<String>,
        /// Optional `SHA256SUMS.txt` manifest to validate `candidate_bin` before staging.
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Maximum seconds to wait for candidate IPC health check before rolling back.
        #[arg(long, default_value_t = 15)]
        health_timeout_secs: u64,
        /// Launch daemon in isolated `--sandbox` mode (ephemeral mesh port).
        #[arg(long, default_value_t = false)]
        sandbox: bool,
    },
    /// Download a GitHub release archive matching THIS host's OS/arch, verify `SHA256SUMS.txt`
    /// (or `--expected-sha256`), extract `tmated`, and perform an atomic `OnlineUpgrade` with
    /// SQLite WAL backup, `current.json` swap, health-check, and automatic rollback.
    ReleaseUpgrade {
        #[arg(long)]
        install_root: PathBuf,
        #[arg(long, default_value = "latest")]
        target_version: String,
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        ipc: String,
        /// Optional explicit archive URL (defaults to GitHub Releases for this host's OS/arch).
        #[arg(long)]
        artifact_url: Option<String>,
        /// Optional explicit SHA-256 hex digest (skips `SHA256SUMS.txt` lookup if provided).
        #[arg(long)]
        expected_sha256: Option<String>,
        /// Optional explicit `SHA256SUMS.txt` URL.
        #[arg(long)]
        checksums_url: Option<String>,
        /// Maximum seconds to wait for candidate IPC health check before rolling back.
        #[arg(long, default_value_t = 15)]
        health_timeout_secs: u64,
        /// Launch daemon in isolated `--sandbox` mode (ephemeral mesh port).
        #[arg(long, default_value_t = false)]
        sandbox: bool,
    },
    /// Cleanly restart `tmated` while preserving detached `tmate-runner` panes, respawn the
    /// daemon binary, and verify L0 `ControlHello` IPC health with a new PID.
    Restart {
        #[arg(long)]
        daemon_bin: PathBuf,
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        ipc: String,
        /// Optional mesh listen address to preserve across restart (e.g. sandbox ephemeral port).
        #[arg(long)]
        mesh_listen: Option<String>,
        /// Optional node name to preserve across restart.
        #[arg(long)]
        node_name: Option<String>,
        /// Maximum seconds to wait for restarted daemon IPC health check.
        #[arg(long, default_value_t = 15)]
        health_timeout_secs: u64,
        /// Launch daemon in isolated `--sandbox` mode.
        #[arg(long, default_value_t = false)]
        sandbox: bool,
    },
    /// Launch a candidate `tmated` inside an isolated `--sandbox` temporary copy of the DB,
    /// probe IPC health (`status`, `servers`, `panes`), and capture crash stderr on failure.
    SandboxTrial {
        #[arg(long)]
        candidate_daemon: PathBuf,
        /// Optional live `data_dir` whose `tmated.db` will be WAL-copied into the temp sandbox.
        #[arg(long)]
        source_data_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 15)]
        health_timeout_secs: u64,
    },
    /// Launch a candidate binary for Self-Evolve trial and capture crash stderr on failure.
    Trial {
        #[arg(long)]
        candidate_bin: PathBuf,
        #[arg(long)]
        arg: Vec<String>,
    },
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct CurrentPointer {
    active_version: String,
    previous_version: Option<String>,
}

fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

fn lookup_manifest_sha256(manifest_path: &Path, target_file: &Path) -> anyhow::Result<String> {
    let filename = target_file
        .file_name()
        .and_then(|n| n.to_str())
        .context("target file has no valid UTF-8 basename")?;
    let content = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading manifest {}", manifest_path.display()))?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let (Some(digest), Some(rest)) = (parts.next(), parts.next()) else {
            continue;
        };
        let entry_name = rest.trim().trim_start_matches('*');
        let entry_base = Path::new(entry_name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(entry_name);
        if entry_base == filename {
            return Ok(digest.trim().to_string());
        }
    }
    bail!(
        "artifact '{}' not found in manifest {}",
        filename,
        manifest_path.display()
    )
}

fn verify_file_against_manifest(manifest_path: &Path, file_path: &Path) -> anyhow::Result<String> {
    let expected = lookup_manifest_sha256(manifest_path, file_path)?;
    let actual = sha256_file(file_path)?;
    if !actual.eq_ignore_ascii_case(&expected) {
        bail!(
            "SHA-256 mismatch for {}: expected={}, actual={}",
            file_path.display(),
            expected,
            actual
        );
    }
    Ok(actual)
}

fn backup_daemon_db(data_dir: &Path, label: &str) -> anyhow::Result<Option<PathBuf>> {
    let db_path = data_dir.join("tmated.db");
    if !db_path.is_file() {
        return Ok(None);
    }
    let store = Store::open(&db_path)?;
    let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
    let backup_path = data_dir
        .join("backups")
        .join(format!("tmated-{label}-{ts}.db"));
    store.checkpoint_and_backup(&backup_path)?;
    Ok(Some(backup_path))
}

fn write_current_pointer_atomic(path: &Path, ptr: &CurrentPointer) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(ptr)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn bin_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

fn spawn_daemon_process(
    bin: &Path,
    data_dir: &Path,
    ipc: &str,
    sandbox: bool,
) -> anyhow::Result<std::process::Child> {
    spawn_daemon_process_with_opts(bin, data_dir, ipc, sandbox, None, None)
}

fn spawn_daemon_process_with_opts(
    bin: &Path,
    data_dir: &Path,
    ipc: &str,
    sandbox: bool,
    mesh_listen: Option<&str>,
    node_name: Option<&str>,
) -> anyhow::Result<std::process::Child> {
    let mut cmd = Command::new(bin);
    cmd.arg("--data-dir")
        .arg(data_dir)
        .arg("--ipc")
        .arg(ipc)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if sandbox {
        cmd.arg("--sandbox");
    }
    if let Some(addr) = mesh_listen.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--mesh-listen").arg(addr);
    } else if sandbox {
        cmd.arg("--mesh-listen").arg("127.0.0.1:0");
    }
    if let Some(name) = node_name.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--node-name").arg(name);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn()
        .with_context(|| format!("spawning daemon {}", bin.display()))
}

async fn run_restart(
    daemon_bin: PathBuf,
    data_dir: PathBuf,
    ipc: String,
    mesh_listen: Option<String>,
    node_name: Option<String>,
    health_timeout_secs: u64,
    sandbox: bool,
) -> anyhow::Result<String> {
    if !daemon_bin.is_file() {
        bail!("daemon binary not found: {}", daemon_bin.display());
    }
    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        auto_spawn: false,
        sandbox_mode: sandbox,
        data_dir: Some(data_dir.clone()),
        daemon_binary: Some(daemon_bin.clone()),
    });
    let old_pid = client.control_hello().await.ok().map(|h| h.pid);
    // Stop running daemon cleanly (detached `tmate-runner` panes remain alive for re-attach).
    let _ = client.stop_local_daemon().await;
    wait_for_old_daemon_exit(&client, old_pid, Duration::from_secs(5)).await;

    let mut child = spawn_daemon_process_with_opts(
        &daemon_bin,
        &data_dir,
        &ipc,
        sandbox,
        mesh_listen.as_deref(),
        node_name.as_deref(),
    )?;
    let new_pid = child.id();
    let timeout = Duration::from_secs(health_timeout_secs.max(3));
    match wait_for_daemon_healthy(&client, timeout, Some(new_pid), Some(&mut child)).await {
        Ok((ver, pid)) => Ok(format!("Daemon restarted: version={ver} pid={pid}")),
        Err(reason) => {
            let _ = child.kill();
            bail!("restarted daemon failed health check: {reason}")
        }
    }
}

async fn wait_for_old_daemon_exit(client: &TmateClient, old_pid: Option<u32>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match client.control_hello().await {
            Ok(info) => {
                if old_pid.is_some_and(|p| info.pid != p) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(_) => {
                // IPC endpoint is closed / no longer answering; give OS a moment to release pipe/socket.
                tokio::time::sleep(Duration::from_millis(100)).await;
                return;
            }
        }
    }
}

async fn wait_for_daemon_healthy(
    client: &TmateClient,
    timeout: Duration,
    expected_pid: Option<u32>,
    mut child: Option<&mut std::process::Child>,
) -> Result<(String, u32), String> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::from("timed out waiting for daemon health");
    while Instant::now() < deadline {
        if let Some(c) = child.as_deref_mut()
            && let Ok(Some(status)) = c.try_wait()
        {
            return Err(format!("daemon exited prematurely with {status}"));
        }
        // Use L0 ControlHello first so supervisor health checks remain resilient
        // even across L1 business protocol bumps.
        match client.control_hello().await {
            Ok(info) => {
                if expected_pid.is_none_or(|p| info.pid == p) {
                    return Ok((info.app_version, info.pid));
                }
                last_err = format!(
                    "IPC answered by pid {} instead of expected candidate pid {:?}",
                    info.pid, expected_pid
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => {
                last_err = e.to_string();
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
    }
    Err(last_err)
}

fn build_release_urls(
    target_version: &str,
    os: &str,
    arch: &str,
) -> anyhow::Result<(String, String, String)> {
    tmate_domain::server_release_urls(tmate_domain::DEFAULT_GITHUB_REPO, target_version, os, arch)
        .map_err(anyhow::Error::msg)
}

/// Resolve `"latest"` (or empty) to a concrete release tag via GitHub Releases redirect.
fn resolve_github_latest_tag() -> anyhow::Result<String> {
    let url = format!(
        "https://github.com/{}/releases/latest",
        tmate_domain::DEFAULT_GITHUB_REPO
    );
    let out = Command::new("curl")
        .args(["-fsSLI", "-o"])
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" })
        .args(["-w", "%{url_effective}"])
        .arg(&url)
        .output()
        .with_context(|| format!("resolving latest release tag from {url}"))?;
    if !out.status.success() {
        bail!(
            "failed to resolve latest release tag from {url} (exit {:?})",
            out.status.code()
        );
    }
    let effective = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let tag = effective
        .rsplit("/tag/")
        .next()
        .map(|s| s.trim_matches('/').to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("latest") && !s.contains("://"))
        .with_context(|| format!("could not parse concrete release tag from '{effective}'"))?;
    Ok(tag)
}

/// Probe a candidate `tmated` binary's `--version` output to derive a concrete version tag
/// when upgrading from an explicit URL that used `"latest"`.
fn probe_candidate_version_tag(candidate_bin: &Path) -> Option<String> {
    let out = Command::new(candidate_bin).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    // e.g. "tmated 0.4.0 (2026-...)" -> "v0.4.0"
    let ver = stdout.split_whitespace().nth(1)?;
    let cleaned = ver.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-');
    if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("latest") {
        None
    } else {
        Some(tmate_domain::normalize_release_tag(cleaned))
    }
}

fn curl_download(url: &str, dest: &Path) -> anyhow::Result<()> {
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "-o"])
        .arg(dest)
        .arg(url)
        .status()
        .with_context(|| format!("spawning curl to download {url}"))?;
    if !status.success() {
        bail!("curl download failed for {url} (exit {:?})", status.code());
    }
    Ok(())
}

fn extract_archive_binaries(archive: &Path, dest_dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dest_dir)?;
    let name = archive
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let status = if name.ends_with(".zip") {
        if cfg!(windows) {
            Command::new("tar")
                .args(["-xf"])
                .arg(archive)
                .arg("-C")
                .arg(dest_dir)
                .status()
        } else {
            Command::new("unzip")
                .args(["-o"])
                .arg(archive)
                .arg("-d")
                .arg(dest_dir)
                .status()
        }
    } else {
        Command::new("tar")
            .args(["-xzf"])
            .arg(archive)
            .arg("-C")
            .arg(dest_dir)
            .status()
    }
    .with_context(|| format!("extracting {}", archive.display()))?;
    if !status.success() {
        bail!("archive extraction failed for {}", archive.display());
    }
    Ok(())
}

fn find_extracted_binary(root: &Path, filename: &str) -> Option<PathBuf> {
    let direct = root.join(filename);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && let Some(found) = find_extracted_binary(&path, filename)
        {
            return Some(found);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn run_release_upgrade(
    install_root: PathBuf,
    target_version: String,
    data_dir: PathBuf,
    ipc: String,
    artifact_url: Option<String>,
    expected_sha256: Option<String>,
    checksums_url: Option<String>,
    health_timeout_secs: u64,
    sandbox: bool,
) -> anyhow::Result<String> {
    let norm_req = tmate_domain::normalize_release_tag(&target_version);
    // F3: Resolve `"latest"` to a concrete release tag before downloading/staging so we
    // never create `versions/latest` or record `"latest"` in `current.json`.
    let mut resolved_tag = if norm_req == "latest" {
        if let Some(u) = artifact_url.as_deref() {
            u.rsplit('/')
                .next()
                .and_then(tmate_domain::extract_release_tag_from_archive_name)
        } else {
            Some(resolve_github_latest_tag()?)
        }
    } else {
        Some(norm_req)
    };

    let url_tag = resolved_tag.as_deref().unwrap_or("latest");
    let (default_url, default_sums_url, default_name) =
        build_release_urls(url_tag, std::env::consts::OS, std::env::consts::ARCH)?;
    let url = artifact_url.unwrap_or(default_url);
    let sums_url = checksums_url.unwrap_or(default_sums_url);
    let archive_name = url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_name)
        .to_string();

    let tmp = tempfile::tempdir()?;
    let archive_path = tmp.path().join(&archive_name);
    curl_download(&url, &archive_path)?;

    if let Some(expected) = expected_sha256.as_deref() {
        let actual = sha256_file(&archive_path)?;
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            bail!(
                "downloaded archive SHA-256 mismatch: expected={}, actual={}",
                expected.trim(),
                actual
            );
        }
    } else {
        let manifest_path = tmp.path().join("SHA256SUMS.txt");
        curl_download(&sums_url, &manifest_path)?;
        verify_file_against_manifest(&manifest_path, &archive_path)?;
    }

    let extract_dir = tmp.path().join("extracted");
    extract_archive_binaries(&archive_path, &extract_dir)?;

    let tmated_name = bin_name("tmated");
    let candidate_bin = find_extracted_binary(&extract_dir, &tmated_name)
        .with_context(|| format!("extracted archive missing {tmated_name}"))?;

    if resolved_tag.is_none() {
        resolved_tag = probe_candidate_version_tag(&candidate_bin)
            .or_else(|| Some(format!("v-build-{}", Utc::now().format("%Y%m%d%H%M%S"))));
    }
    let concrete_version = resolved_tag.expect("resolved concrete version tag");

    // Determine final staging version label without ever overwriting the running version dir.
    let pointer_path = install_root.join("current.json");
    let prev = std::fs::read_to_string(&pointer_path)
        .ok()
        .and_then(|s| serde_json::from_str::<CurrentPointer>(&s).ok())
        .map(|p| p.active_version);
    let stage_version = if prev.as_deref() == Some(concrete_version.as_str()) {
        format!("{concrete_version}-{}", Utc::now().format("%Y%m%d%H%M%S"))
    } else {
        concrete_version
    };

    // Stage companion binaries (tmate-runner, tmate) into the version directory as well.
    let version_dir = install_root.join("versions").join(&stage_version);
    std::fs::create_dir_all(&version_dir)?;
    for companion in ["tmate-runner", "tmate"] {
        let cname = bin_name(companion);
        if let Some(src) = find_extracted_binary(&extract_dir, &cname) {
            let dst = version_dir.join(&cname);
            let _ = std::fs::copy(&src, &dst);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
            }
        }
    }

    run_online_upgrade(
        install_root,
        stage_version,
        candidate_bin,
        data_dir,
        ipc,
        None,
        None,
        health_timeout_secs,
        sandbox,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_online_upgrade(
    install_root: PathBuf,
    version: String,
    candidate_bin: PathBuf,
    data_dir: PathBuf,
    ipc: String,
    expected_sha256: Option<String>,
    manifest: Option<PathBuf>,
    health_timeout_secs: u64,
    sandbox: bool,
) -> anyhow::Result<String> {
    if version.trim().is_empty() || version.trim().eq_ignore_ascii_case("latest") {
        bail!("online-upgrade requires a concrete version tag (refusing literal '{version}')");
    }
    if let Some(manifest_path) = manifest.as_deref() {
        verify_file_against_manifest(manifest_path, &candidate_bin)?;
    }
    if let Some(expected) = expected_sha256.as_deref() {
        let actual = sha256_file(&candidate_bin)?;
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            bail!(
                "candidate SHA-256 mismatch: expected={}, actual={}",
                expected.trim(),
                actual
            );
        }
    }

    let pointer_path = install_root.join("current.json");
    let prev = std::fs::read_to_string(&pointer_path)
        .ok()
        .and_then(|s| serde_json::from_str::<CurrentPointer>(&s).ok())
        .map(|p| p.active_version);

    // Never overwrite the currently active version directory (needed for rollback & running binary).
    let version = if prev.as_deref() == Some(version.as_str()) {
        format!("{version}-{}", Utc::now().format("%Y%m%d%H%M%S"))
    } else {
        version
    };

    // 1. Atomic WAL-checkpointed SQLite backup BEFORE touching the live daemon.
    let backup_path = backup_daemon_db(&data_dir, &format!("pre-{version}"))?;

    // 2. Stage candidate into versioned directory `versions/<version>/`.
    let versions_dir = install_root.join("versions");
    let new_dir = versions_dir.join(&version);
    std::fs::create_dir_all(&new_dir)?;
    let staged_bin = new_dir.join(bin_name("tmated"));
    std::fs::copy(&candidate_bin, &staged_bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o755));
    }

    // 3. Gracefully stop running `tmated` and wait for its PID/IPC to exit so
    //    health checks can never accidentally succeed against the old daemon.
    let old_client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: sandbox,
        auto_spawn: false,
        daemon_binary: None,
    });
    let old_pid = old_client.control_hello().await.ok().map(|h| h.pid);
    if old_pid.is_some() {
        let _ = old_client.shutdown_daemon().await;
        wait_for_old_daemon_exit(&old_client, old_pid, Duration::from_secs(5)).await;
    }

    // 4. Explicitly spawn candidate `tmated` and verify its PID via L0 ControlHello.
    let mut candidate_child = spawn_daemon_process(&staged_bin, &data_dir, &ipc, sandbox)?;
    let candidate_pid = candidate_child.id();

    let probe_client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: sandbox,
        auto_spawn: false,
        daemon_binary: None,
    });

    let timeout = Duration::from_secs(health_timeout_secs.max(1));
    match wait_for_daemon_healthy(
        &probe_client,
        timeout,
        Some(candidate_pid),
        Some(&mut candidate_child),
    )
    .await
    {
        Ok((app_version, pid)) => {
            let ptr = CurrentPointer {
                active_version: version.clone(),
                previous_version: prev,
            };
            write_current_pointer_atomic(&pointer_path, &ptr)?;
            Ok(format!(
                "Online upgrade succeeded: version={} pid={} backup={}",
                app_version,
                pid,
                backup_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none".to_string())
            ))
        }
        Err(e) => {
            eprintln!("Candidate health check failed ({e}); rolling back...");
            let _ = candidate_child.kill();
            let _ = candidate_child.wait();
            // Restore SQLite DB from pre-upgrade WAL backup if available.
            if let Some(bkp) = &backup_path
                && bkp.is_file()
            {
                let live_db = data_dir.join("tmated.db");
                let _ = std::fs::remove_file(data_dir.join("tmated.db-wal"));
                let _ = std::fs::remove_file(data_dir.join("tmated.db-shm"));
                let _ = std::fs::copy(bkp, &live_db);
            }
            if let Some(prev_ver) = prev {
                let prev_bin = versions_dir.join(&prev_ver).join(bin_name("tmated"));
                if prev_bin.is_file() {
                    match spawn_daemon_process(&prev_bin, &data_dir, &ipc, sandbox) {
                        Ok(mut prev_child) => {
                            let prev_pid = prev_child.id();
                            match wait_for_daemon_healthy(
                                &probe_client,
                                Duration::from_secs(10),
                                Some(prev_pid),
                                Some(&mut prev_child),
                            )
                            .await
                            {
                                Ok((ver, pid)) => {
                                    eprintln!(
                                        "Rolled back cleanly to version {prev_ver} (app={ver}, pid={pid})"
                                    );
                                }
                                Err(rb_err) => {
                                    eprintln!(
                                        "Rollback relaunch of {prev_ver} failed health check: {rb_err}"
                                    );
                                }
                            }
                        }
                        Err(spawn_err) => {
                            eprintln!("Rollback spawn of {prev_ver} failed: {spawn_err}");
                        }
                    }
                }
            }
            bail!("online upgrade rolled back due to candidate failure: {e}");
        }
    }
}

async fn run_sandbox_trial(
    candidate_daemon: PathBuf,
    source_data_dir: Option<PathBuf>,
    health_timeout_secs: u64,
) -> anyhow::Result<String> {
    let tmp = tempfile::tempdir()?;
    let sb_data = tmp.path().join("data");
    let sb_cfg = tmp.path().join("config");
    std::fs::create_dir_all(&sb_data)?;
    std::fs::create_dir_all(&sb_cfg)?;

    // Copy an atomic WAL snapshot of production DB into the isolated sandbox (never touches live DB).
    if let Some(src_dir) = source_data_dir {
        let src_db = src_dir.join("tmated.db");
        if src_db.is_file() {
            let store = Store::open(&src_db)?;
            store.checkpoint_and_backup(sb_data.join("tmated.db"))?;
        }
    }

    let sb_ipc = default_client_ipc_endpoint(&sb_data, true);
    let mut child = Command::new(&candidate_daemon)
        .arg("--sandbox")
        .arg("--data-dir")
        .arg(&sb_data)
        .arg("--config-dir")
        .arg(&sb_cfg)
        .arg("--ipc")
        .arg(&sb_ipc)
        .arg("--mesh-listen")
        .arg("127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning sandbox candidate {}", candidate_daemon.display()))?;

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: sb_ipc,
        data_dir: Some(sb_data),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let probe_res = wait_for_daemon_healthy(
        &client,
        Duration::from_secs(health_timeout_secs.max(1)),
        Some(child.id()),
        Some(&mut child),
    )
    .await;
    match probe_res {
        Ok((app_version, _pid)) => {
            let st = client.status().await.ok();
            let servers = client.list_servers().await.unwrap_or_default();
            let panes = client.list_panes().await.unwrap_or_default();
            let _ = client.shutdown_daemon().await;
            let _ = child.wait();
            Ok(format!(
                "Sandbox trial PASSED: daemon={} protocol=v{} sandbox={} servers={} panes={}",
                st.as_ref()
                    .map(|s| s.daemon_version.as_str())
                    .unwrap_or(&app_version),
                st.as_ref().map(|s| s.protocol_version).unwrap_or(0),
                st.as_ref().map(|s| s.sandbox_mode).unwrap_or(true),
                servers.len(),
                panes.len()
            ))
        }
        Err(err) => {
            let _ = child.kill();
            let out = child.wait_with_output().ok();
            let stderr = out
                .as_ref()
                .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                .unwrap_or_default();
            bail!(
                "sandbox trial FAILED ({err}); captured stderr for Self-Evolve feedback:\n{stderr}"
            );
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::VerifySha256 { file, expected } => {
            let actual = sha256_file(&file)?;
            if actual.eq_ignore_ascii_case(expected.trim()) {
                println!("OK sha256={actual}");
                Ok(())
            } else {
                bail!(
                    "SHA-256 mismatch: expected={}, actual={}",
                    expected.trim(),
                    actual
                );
            }
        }
        Cmd::VerifyManifest { manifest, file } => {
            let actual = verify_file_against_manifest(&manifest, &file)?;
            println!("OK manifest_verified sha256={actual}");
            Ok(())
        }
        Cmd::OnlineUpgrade {
            install_root,
            version,
            candidate_bin,
            data_dir,
            ipc,
            expected_sha256,
            manifest,
            health_timeout_secs,
            sandbox,
        } => {
            let msg = run_online_upgrade(
                install_root,
                version,
                candidate_bin,
                data_dir,
                ipc,
                expected_sha256,
                manifest,
                health_timeout_secs,
                sandbox,
            )
            .await?;
            println!("{msg}");
            Ok(())
        }
        Cmd::ReleaseUpgrade {
            install_root,
            target_version,
            data_dir,
            ipc,
            artifact_url,
            expected_sha256,
            checksums_url,
            health_timeout_secs,
            sandbox,
        } => {
            let msg = run_release_upgrade(
                install_root,
                target_version,
                data_dir,
                ipc,
                artifact_url,
                expected_sha256,
                checksums_url,
                health_timeout_secs,
                sandbox,
            )
            .await?;
            println!("{msg}");
            Ok(())
        }
        Cmd::Restart {
            daemon_bin,
            data_dir,
            ipc,
            mesh_listen,
            node_name,
            health_timeout_secs,
            sandbox,
        } => {
            let msg = run_restart(
                daemon_bin,
                data_dir,
                ipc,
                mesh_listen,
                node_name,
                health_timeout_secs,
                sandbox,
            )
            .await?;
            println!("{msg}");
            Ok(())
        }
        Cmd::SandboxTrial {
            candidate_daemon,
            source_data_dir,
            health_timeout_secs,
        } => {
            let msg =
                run_sandbox_trial(candidate_daemon, source_data_dir, health_timeout_secs).await?;
            println!("{msg}");
            Ok(())
        }
        Cmd::Trial { candidate_bin, arg } => {
            let output = Command::new(&candidate_bin).args(&arg).output()?;
            if output.status.success() {
                print!("{}", String::from_utf8_lossy(&output.stdout));
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "trial build exited with {:?}; captured stderr for Self-Evolve feedback:\n{}",
                    output.status.code(),
                    stderr
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_sha256sums_manifest_and_rejects_tampered_files() {
        let tmp = tempfile::tempdir().unwrap();
        let artifact = tmp.path().join("tmate-server-v0.1.0-linux-x86_64.tar.gz");
        std::fs::write(&artifact, b"release-archive-bytes").unwrap();
        let digest = sha256_file(&artifact).unwrap();

        let manifest = tmp.path().join("SHA256SUMS.txt");
        std::fs::write(
            &manifest,
            format!("{digest}  tmate-server-v0.1.0-linux-x86_64.tar.gz\n"),
        )
        .unwrap();

        let verified = verify_file_against_manifest(&manifest, &artifact).unwrap();
        assert_eq!(verified, digest);

        // Tamper artifact -> MUST fail verification!
        std::fs::write(&artifact, b"tampered-bytes").unwrap();
        assert!(verify_file_against_manifest(&manifest, &artifact).is_err());
    }

    #[test]
    fn pre_upgrade_wal_backup_and_atomic_pointer_write() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = Store::open(data_dir.join("tmated.db")).unwrap();
        store.set_meta("version_marker", "v1").unwrap();

        let backup = backup_daemon_db(&data_dir, "pre-v2")
            .unwrap()
            .expect("backup created");
        assert!(backup.is_file());
        let restored = Store::open(&backup).unwrap();
        assert_eq!(
            restored.get_meta("version_marker").unwrap().as_deref(),
            Some("v1")
        );

        let ptr_path = tmp.path().join("current.json");
        let ptr = CurrentPointer {
            active_version: "v0.2.0".into(),
            previous_version: Some("v0.1.0".into()),
        };
        write_current_pointer_atomic(&ptr_path, &ptr).unwrap();
        let read_back: CurrentPointer =
            serde_json::from_str(&std::fs::read_to_string(&ptr_path).unwrap()).unwrap();
        assert_eq!(read_back, ptr);
    }

    #[test]
    fn release_urls_target_host_os_and_arch_accurately() {
        let (url, sums, name) = build_release_urls("0.4.0", "linux", "x86_64").unwrap();
        assert_eq!(name, "tmate-server-v0.4.0-linux-x86_64.tar.gz");
        assert!(url.ends_with("/download/v0.4.0/tmate-server-v0.4.0-linux-x86_64.tar.gz"));
        assert!(sums.ends_with("/download/v0.4.0/SHA256SUMS.txt"));

        let (win_url, _, win_name) = build_release_urls("latest", "windows", "x86_64").unwrap();
        assert_eq!(win_name, "tmate-server-latest-windows-x86_64.zip");
        assert!(
            win_url.ends_with("/releases/latest/download/tmate-server-latest-windows-x86_64.zip")
        );
        assert_eq!(
            tmate_domain::extract_release_tag_from_archive_name(&name).as_deref(),
            Some("v0.4.0")
        );
        assert_eq!(
            tmate_domain::extract_release_tag_from_archive_name(&win_name),
            None
        );

        let (arm_url, _, _) = build_release_urls("v0.5.0", "macos", "aarch64").unwrap();
        assert!(arm_url.ends_with("/download/v0.5.0/tmate-server-v0.5.0-macos-aarch64.tar.gz"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sandbox_trial_captures_crash_stderr_cleanly() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bad_bin = tmp.path().join("bad-tmated");
        std::fs::write(
            &bad_bin,
            "#!/bin/sh\necho 'simulated migration panic' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&bad_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = run_sandbox_trial(bad_bin, None, 1).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("simulated migration panic"),
            "expected captured stderr in error, got: {msg}"
        );
    }
}
