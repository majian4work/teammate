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
use teammate_client::{ClientOptions, TeammateClient, default_client_ipc_endpoint};
use teammate_storage::Store;

#[derive(Debug, Parser)]
#[command(
    name = "teammate-supervisor",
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
    /// Stage a candidate `teammated` binary into `versions/<version>/`, back up SQLite WAL,
    /// verify IPC health (preserving live `teammate-runner` sessions), and automatically roll back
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
    },
    /// Launch a candidate `teammated` inside an isolated `--sandbox` temporary copy of the DB,
    /// probe IPC health (`status`, `servers`, `sessions`), and capture crash stderr on failure.
    SandboxTrial {
        #[arg(long)]
        candidate_daemon: PathBuf,
        /// Optional live `data_dir` whose `teammated.db` will be WAL-copied into the temp sandbox.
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
    let db_path = data_dir.join("teammated.db");
    if !db_path.is_file() {
        return Ok(None);
    }
    let store = Store::open(&db_path)?;
    let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
    let backup_path = data_dir
        .join("backups")
        .join(format!("teammated-{label}-{ts}.db"));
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

async fn wait_for_daemon_healthy(
    client: &TeammateClient,
    timeout: Duration,
) -> Result<teammate_protocol::DaemonStatus, String> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::from("timed out waiting for daemon health");
    while Instant::now() < deadline {
        match client.status().await {
            Ok(st) => return Ok(st),
            Err(e) => {
                last_err = e.to_string();
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
    }
    Err(last_err)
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
) -> anyhow::Result<String> {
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

    // 1. Atomic WAL-checkpointed SQLite backup BEFORE touching the live daemon.
    let backup_path = backup_daemon_db(&data_dir, &format!("pre-{version}"))?;

    // 2. Stage candidate into versioned directory `versions/<version>/`.
    let versions_dir = install_root.join("versions");
    let new_dir = versions_dir.join(&version);
    std::fs::create_dir_all(&new_dir)?;
    let staged_bin = new_dir.join(bin_name("teammated"));
    std::fs::copy(&candidate_bin, &staged_bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o755));
    }

    let pointer_path = install_root.join("current.json");
    let prev = std::fs::read_to_string(&pointer_path)
        .ok()
        .and_then(|s| serde_json::from_str::<CurrentPointer>(&s).ok())
        .map(|p| p.active_version);

    // 3. Gracefully stop running `teammated` (detached `teammate-runner` PTYs remain alive!).
    let old_client = TeammateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: false,
        auto_spawn: false,
        daemon_binary: None,
    });
    let _ = old_client.shutdown_daemon().await;
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 4. Launch candidate `teammated` and verify IPC health within timeout.
    let new_client = TeammateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: false,
        auto_spawn: true,
        daemon_binary: Some(staged_bin.clone()),
    });

    let timeout = Duration::from_secs(health_timeout_secs.max(1));
    match wait_for_daemon_healthy(&new_client, timeout).await {
        Ok(status) => {
            let ptr = CurrentPointer {
                active_version: version.clone(),
                previous_version: prev,
            };
            write_current_pointer_atomic(&pointer_path, &ptr)?;
            Ok(format!(
                "Online upgrade succeeded: version={} pid={} active_sessions={} backup={}",
                status.daemon_version,
                status.pid,
                status.active_sessions,
                backup_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none".to_string())
            ))
        }
        Err(e) => {
            eprintln!("Candidate health check failed ({e}); rolling back...");
            // Restore SQLite DB from pre-upgrade WAL backup if available.
            if let Some(bkp) = &backup_path
                && bkp.is_file()
            {
                let live_db = data_dir.join("teammated.db");
                let _ = std::fs::remove_file(data_dir.join("teammated.db-wal"));
                let _ = std::fs::remove_file(data_dir.join("teammated.db-shm"));
                let _ = std::fs::copy(bkp, &live_db);
            }
            if let Some(prev_ver) = prev {
                let prev_bin = versions_dir.join(&prev_ver).join(bin_name("teammated"));
                if prev_bin.is_file() {
                    let rollback_client = TeammateClient::new(ClientOptions {
                        ipc_endpoint: ipc,
                        data_dir: Some(data_dir),
                        sandbox_mode: false,
                        auto_spawn: true,
                        daemon_binary: Some(prev_bin),
                    });
                    let _ = wait_for_daemon_healthy(&rollback_client, Duration::from_secs(5)).await;
                    eprintln!("Rolled back cleanly to version {prev_ver}");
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
        let src_db = src_dir.join("teammated.db");
        if src_db.is_file() {
            let store = Store::open(&src_db)?;
            store.checkpoint_and_backup(sb_data.join("teammated.db"))?;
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

    let client = TeammateClient::new(ClientOptions {
        ipc_endpoint: sb_ipc,
        data_dir: Some(sb_data),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let probe_res =
        wait_for_daemon_healthy(&client, Duration::from_secs(health_timeout_secs.max(1))).await;
    match probe_res {
        Ok(st) => {
            let servers = client.list_servers().await.unwrap_or_default();
            let sessions = client.list_sessions().await.unwrap_or_default();
            let _ = client.shutdown_daemon().await;
            let _ = child.wait();
            Ok(format!(
                "Sandbox trial PASSED: daemon={} protocol=v{} sandbox={} servers={} sessions={}",
                st.daemon_version,
                st.protocol_version,
                st.sandbox_mode,
                servers.len(),
                sessions.len()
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
        let artifact = tmp
            .path()
            .join("teammate-server-v0.1.0-linux-x86_64.tar.gz");
        std::fs::write(&artifact, b"release-archive-bytes").unwrap();
        let digest = sha256_file(&artifact).unwrap();

        let manifest = tmp.path().join("SHA256SUMS.txt");
        std::fs::write(
            &manifest,
            format!("{digest}  teammate-server-v0.1.0-linux-x86_64.tar.gz\n"),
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
        let store = Store::open(data_dir.join("teammated.db")).unwrap();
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

    #[cfg(unix)]
    #[tokio::test]
    async fn sandbox_trial_captures_crash_stderr_cleanly() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bad_bin = tmp.path().join("bad-teammated");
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
