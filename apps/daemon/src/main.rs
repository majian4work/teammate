use clap::Parser;
use std::path::{Path, PathBuf};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

#[derive(Debug, Parser)]
#[command(
    name = "tmated",
    version = tmate_domain::FULL_VERSION,
    about = "Teammate persistent daemon & peer-to-peer Mesh node"
)]
struct Args {
    /// Custom data directory (SQLite store, node identity, runner descriptors).
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Custom configuration directory (`servers.toml`).
    #[arg(long)]
    config_dir: Option<PathBuf>,

    /// Override Local IPC endpoint (Unix socket path or Windows Named Pipe).
    #[arg(long)]
    ipc: Option<String>,

    /// Peer-to-peer Mesh listen address (host:port).
    #[arg(long)]
    mesh_listen: Option<String>,

    /// Optional display name advertised to Mesh peers (defaults to system hostname).
    #[arg(long)]
    name: Option<String>,

    /// Run in isolated sandbox mode (used by Self-Evolve daemon/protocol trials).
    #[arg(long, default_value_t = false)]
    sandbox: bool,

    /// Print machine-readable build & storage schema metadata as JSON and exit.
    #[arg(long, default_value_t = false, hide = true)]
    build_info: bool,

    /// Probe a running daemon's Local IPC endpoint with an L0 ControlHello and exit 0 if healthy.
    #[arg(long, default_value_t = false, hide = true)]
    health_probe: bool,

    /// Optional expected daemon PID when running `--health-probe`.
    #[arg(long, hide = true)]
    expect_pid: Option<u32>,

    /// Optional PID to reject when running `--health-probe` (e.g. an exiting pre-upgrade daemon).
    #[arg(long, hide = true)]
    exclude_pid: Option<u32>,

    /// Optional expected daemon version or build hash when running `--health-probe`.
    #[arg(long, hide = true)]
    expect_version: Option<String>,

    /// Print the probed daemon's PID to stdout when `--health-probe` succeeds.
    #[arg(long, default_value_t = false, hide = true)]
    print_pid: bool,

    /// Check whether `<data_dir>/tmated.lock` is free (exit 0 if free; exit 1 and print
    /// the recorded holder PID if held by a live `tmated` process).
    #[arg(long, default_value_t = false, hide = true)]
    check_lock_free: bool,
}

fn version_matches_expected(actual: &str, expected: &str) -> bool {
    fn norm(s: &str) -> &str {
        let s = s.trim();
        if s.starts_with(['v', 'V']) && s.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
            &s[1..]
        } else {
            s
        }
    }
    fn build_token(s: &str) -> Option<&str> {
        s.split_once('+')
            .map(|(_, rest)| rest.split_whitespace().next().unwrap_or("").trim())
            .filter(|tok| !tok.is_empty())
    }
    let a = norm(actual);
    let e = norm(expected);
    if a.is_empty() || e.is_empty() {
        return false;
    }
    if a == e {
        return true;
    }
    matches!((build_token(a), build_token(e)), (Some(ab), Some(eb)) if ab == eb)
}

fn run_check_lock_free(data_dir: &Path) -> anyhow::Result<()> {
    use std::io::Read;
    let lock_path = data_dir.join("tmated.lock");
    if !lock_path.exists() {
        return Ok(());
    }
    let mut lock_file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    match lock_file.try_lock() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => {
            // Read the unlocked sidecar `tmated.pid` first (Windows `LockFileEx` is mandatory and
            // blocks cross-process reads of `tmated.lock`), then fall back to `tmated.lock`.
            let pid_path = data_dir.join("tmated.pid");
            if let Ok(raw) = std::fs::read_to_string(&pid_path)
                && let Ok(holder_pid) = raw.trim().parse::<u32>()
                && holder_pid > 0
                && tmate_protocol::platform::is_process_alive(holder_pid)
            {
                println!("{holder_pid}");
            } else {
                let mut raw = String::new();
                if lock_file.read_to_string(&mut raw).is_ok()
                    && let Ok(holder_pid) = raw.trim().parse::<u32>()
                    && holder_pid > 0
                    && tmate_protocol::platform::is_process_alive(holder_pid)
                {
                    println!("{holder_pid}");
                }
            }
            anyhow::bail!("tmated.lock is held by a live process");
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

async fn run_health_probe(
    ipc_endpoint: &str,
    sandbox: bool,
    expect_pid: Option<u32>,
    exclude_pid: Option<u32>,
    expect_version: Option<&str>,
    print_pid: bool,
) -> anyhow::Result<()> {
    use tmate_protocol::{
        DataDirKind, EPOCH, L0_SUPPORTED, L0Envelope, L0Request, L0Response,
        MIN_COMPAT_PROTOCOL_VERSION, PROTOCOL_VERSION, default_control_capabilities, read_frame,
        write_frame,
    };

    let req = L0Envelope::new(
        "health-probe",
        L0Request::ControlHello {
            l0_supported: L0_SUPPORTED,
            app_version: tmate_domain::FULL_VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            control_capabilities: default_control_capabilities(),
            pid: std::process::id(),
            data_dir_kind: if sandbox {
                DataDirKind::Sandbox
            } else {
                DataDirKind::Prod
            },
        },
    );

    let probe_fut = async {
        #[cfg(unix)]
        let mut stream = tokio::net::UnixStream::connect(ipc_endpoint).await?;

        #[cfg(windows)]
        let mut stream =
            tokio::net::windows::named_pipe::ClientOptions::new().open(ipc_endpoint)?;

        write_frame(&mut stream, &req).await?;
        let resp: L0Response = read_frame(&mut stream).await?;
        match resp {
            L0Response::ControlHelloAck {
                epoch,
                pid,
                app_version,
                ..
            } => {
                if epoch != EPOCH {
                    anyhow::bail!("unexpected epoch {epoch} (expected {EPOCH})");
                }
                if let Some(excluded) = exclude_pid
                    && pid == excluded
                {
                    anyhow::bail!("health probe connected to excluded pid {pid}");
                }
                if let Some(expected) = expect_pid
                    && pid != expected
                {
                    anyhow::bail!("health probe connected to pid {pid}, expected {expected}");
                }
                if let Some(expected_ver) = expect_version
                    && !version_matches_expected(&app_version, expected_ver)
                {
                    anyhow::bail!(
                        "health probe connected to version '{app_version}', expected '{expected_ver}'"
                    );
                }
                if print_pid {
                    println!("{pid}");
                }
                Ok(())
            }
            other => anyhow::bail!("unexpected L0 health probe response: {other:?}"),
        }
    };

    tokio::time::timeout(std::time::Duration::from_secs(2), probe_fut)
        .await
        .map_err(|_| anyhow::anyhow!("IPC L0 ControlHello health probe timed out"))?
}

fn reexec_restored_daemon(restored_bin: &Path, data_dir: &Path) -> anyhow::Result<()> {
    let forward_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        let _ = data_dir;
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(restored_bin)
            .args(&forward_args)
            .exec();
        Err(anyhow::anyhow!(
            "failed to re-exec restored daemon '{}': {err}",
            restored_bin.display()
        ))
    }
    #[cfg(windows)]
    {
        use std::process::Stdio;
        let (log_out, log_err) = tmated::logging::open_daemon_log_stdio(data_dir);
        std::process::Command::new(restored_bin)
            .args(&forward_args)
            .stdin(Stdio::null())
            .stdout(log_out)
            .stderr(log_err)
            .spawn()
            .map_err(|e| {
                anyhow::anyhow!(
                    "failed to spawn restored daemon '{}': {e}",
                    restored_bin.display()
                )
            })?;
        Ok(())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Clear `HANDLE_FLAG_INHERIT` on `tmated`'s own stdio handles at startup so detached
    // children (`tmate-runner`, self-restart/upgrade/rollback helpers) never inherit pipe
    // write handles if `tmated` itself was spawned with piped stdio (e.g. CI or sandbox trial).
    tmate_protocol::platform::clear_windows_std_handle_inheritance();

    let args = Args::parse();

    if args.build_info {
        let payload = tmate_protocol::ssh_contract::DaemonBuildInfoJson {
            app_version: tmate_domain::FULL_VERSION.to_string(),
            epoch: tmate_protocol::EPOCH,
            l0_version: tmate_protocol::L0_VERSION,
            protocol_version: tmate_protocol::PROTOCOL_VERSION,
            storage_schema: tmate_storage::SCHEMA_VERSION,
        };
        println!("{}", serde_json::to_string(&payload)?);
        return Ok(());
    }

    let mut cfg = DaemonConfig::default_paths(args.sandbox);
    if let Some(dir) = args.data_dir {
        cfg.data_dir = dir.clone();
        if args.ipc.is_none() {
            cfg.ipc_endpoint = default_ipc_endpoint(&dir, args.sandbox);
        }
    }
    if let Some(cdir) = args.config_dir {
        cfg.config_dir = cdir;
    }
    if let Some(ipc) = args.ipc {
        cfg.ipc_endpoint = ipc;
    }
    if let Some(mesh) = args.mesh_listen {
        cfg.mesh_listen_addr = mesh;
    }
    if let Some(name) = args.name {
        cfg.node_name = Some(name);
    }

    if args.check_lock_free {
        return run_check_lock_free(&cfg.data_dir);
    }

    if args.health_probe {
        return run_health_probe(
            &cfg.ipc_endpoint,
            args.sandbox,
            args.expect_pid,
            args.exclude_pid,
            args.expect_version.as_deref(),
            args.print_pid,
        )
        .await;
    }

    let _log_path = tmated::logging::init_daemon_logging(&cfg.data_dir);

    let prod_data_dir = DaemonConfig::default_paths(false).data_dir;
    if cfg.data_dir == prod_data_dir
        && (args.sandbox || cfg.ipc_endpoint.contains("tmated-sandbox"))
    {
        anyhow::bail!(
            "refusing to bind sandbox mode/IPC ({}) to the default production data_dir ({})",
            cfg.ipc_endpoint,
            cfg.data_dir.display()
        );
    }

    std::fs::create_dir_all(&cfg.data_dir)?;
    let lock_path = cfg.data_dir.join("tmated.lock");
    let mut lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    match lock_file.try_lock() {
        Ok(()) => {
            use std::io::{Seek, Write};
            let _ = lock_file.set_len(0);
            let _ = lock_file.seek(std::io::SeekFrom::Start(0));
            let _ = writeln!(lock_file, "{}", std::process::id());
            let _ = lock_file.sync_all();
            let _ = std::fs::write(
                lock_path.with_file_name("tmated.pid"),
                format!("{}\n", std::process::id()),
            );
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            tracing::info!(
                lock = %lock_path.display(),
                "another tmated instance is already running for this data_dir; exiting"
            );
            return Ok(());
        }
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    }

    // P0-6: Evaluate post-upgrade boot-loop guard BEFORE opening SQLite so any automatic
    // rollback can safely replace `tmated.db` and `*.prev` binaries and re-exec the previous daemon.
    let boot_cfg = tmated::boot_guard::BootGuardConfig::from_env();
    if let tmated::boot_guard::StartupGuardDecision::TriggerRollback {
        pending, reason, ..
    } = tmated::boot_guard::evaluate_on_startup(&cfg.data_dir, std::process::id(), &boot_cfg)
    {
        tracing::error!(reason = %reason, "boot guard triggered automatic rollback");
        match tmated::boot_guard::execute_startup_rollback(&cfg.data_dir, &pending, &reason) {
            Ok(_) => {
                let daemon_name = if cfg!(windows) {
                    "tmated.exe"
                } else {
                    "tmated"
                };
                let restored_bin = pending.install_dir.join(daemon_name);
                drop(lock_file);
                reexec_restored_daemon(&restored_bin, &cfg.data_dir)?;
                return Ok(());
            }
            Err(e) => {
                tracing::error!("boot guard automatic rollback failed: {e}");
                return Err(anyhow::anyhow!("boot guard rollback failed: {e}"));
            }
        }
    }

    let engine = TmatedEngine::initialize(cfg).await?;
    run_daemon(engine).await?;
    drop(lock_file);
    Ok(())
}
