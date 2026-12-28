use clap::Parser;
use std::path::PathBuf;
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};
use tracing_subscriber::EnvFilter;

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
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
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

    let engine = TmatedEngine::initialize(cfg).await?;
    run_daemon(engine).await?;
    drop(lock_file);
    Ok(())
}
