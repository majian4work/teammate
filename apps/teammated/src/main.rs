use clap::Parser;
use std::path::PathBuf;
use teammate_server_core::{DaemonConfig, TeammatedEngine, default_ipc_endpoint, run_daemon};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "teammated",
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

    let engine = TeammatedEngine::initialize(cfg).await?;
    run_daemon(engine).await?;
    Ok(())
}
