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
}

async fn run_health_probe(
    ipc_endpoint: &str,
    sandbox: bool,
    expect_pid: Option<u32>,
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
            L0Response::ControlHelloAck { epoch, pid, .. } => {
                if epoch != EPOCH {
                    anyhow::bail!("unexpected epoch {epoch} (expected {EPOCH})");
                }
                if let Some(expected) = expect_pid
                    && pid != expected
                {
                    anyhow::bail!("health probe connected to pid {pid}, expected {expected}");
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

    if args.health_probe {
        return run_health_probe(&cfg.ipc_endpoint, args.sandbox, args.expect_pid).await;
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
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    match lock_file.try_lock() {
        Ok(()) => {}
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
