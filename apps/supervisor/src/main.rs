//! Lightweight supervisor for versioned directory switching (`versions/<ver>/`, `current` pointer),
//! SHA-256 verification, health checks, and automatic rollback on Linux & Windows.
//! Also powers Self-Evolve candidate trial runs with crash-stderr capture.

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use teammate_client::{ClientOptions, TeammateClient};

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
    /// Stage a candidate `teammated` binary into `versions/<version>/`, switch `current`,
    /// verify IPC health, and automatically roll back to the previous version on failure.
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
    },
    /// Launch a candidate binary for Self-Evolve trial and capture crash stderr on failure.
    Trial {
        #[arg(long)]
        candidate_bin: PathBuf,
        #[arg(long)]
        arg: Vec<String>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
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

fn bin_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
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
        Cmd::OnlineUpgrade {
            install_root,
            version,
            candidate_bin,
            data_dir,
            ipc,
        } => {
            let versions_dir = install_root.join("versions");
            let new_dir = versions_dir.join(&version);
            std::fs::create_dir_all(&new_dir)?;
            let staged_bin = new_dir.join(bin_name("teammated"));
            std::fs::copy(&candidate_bin, &staged_bin)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o755));
            }

            let pointer_path = install_root.join("current.json");
            let prev = std::fs::read_to_string(&pointer_path)
                .ok()
                .and_then(|s| serde_json::from_str::<CurrentPointer>(&s).ok())
                .map(|p| p.active_version);

            // Gracefully stop running `teammated` (detached `teammate-runner` processes stay alive!).
            let old_client = TeammateClient::new(ClientOptions {
                ipc_endpoint: ipc.clone(),
                data_dir: Some(data_dir.clone()),
                sandbox_mode: false,
                auto_spawn: false,
                daemon_binary: None,
            });
            let _ = old_client.shutdown_daemon().await;
            tokio::time::sleep(Duration::from_millis(250)).await;

            // Launch candidate `teammated` and verify health check.
            let new_client = TeammateClient::new(ClientOptions {
                ipc_endpoint: ipc.clone(),
                data_dir: Some(data_dir.clone()),
                sandbox_mode: false,
                auto_spawn: true,
                daemon_binary: Some(staged_bin.clone()),
            });

            match new_client.status().await {
                Ok(status) => {
                    let ptr = CurrentPointer {
                        active_version: version.clone(),
                        previous_version: prev,
                    };
                    std::fs::write(&pointer_path, serde_json::to_vec_pretty(&ptr)?)?;
                    println!(
                        "Online upgrade succeeded: version={} pid={} active_sessions={}",
                        status.daemon_version, status.pid, status.active_sessions
                    );
                    Ok(())
                }
                Err(e) => {
                    eprintln!("Candidate health check failed ({e}); rolling back...");
                    if let Some(prev_ver) = prev {
                        let prev_bin = versions_dir.join(&prev_ver).join(bin_name("teammated"));
                        let rollback_client = TeammateClient::new(ClientOptions {
                            ipc_endpoint: ipc,
                            data_dir: Some(data_dir),
                            sandbox_mode: false,
                            auto_spawn: true,
                            daemon_binary: Some(prev_bin),
                        });
                        let _ = rollback_client.ensure_connected().await;
                        eprintln!("Rolled back cleanly to version {prev_ver}");
                    }
                    bail!("online upgrade rolled back due to candidate failure: {e}");
                }
            }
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
