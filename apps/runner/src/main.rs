#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tmate_runner_core::{PtySessionHost, SpawnSpec, run_runner_ipc_server};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "tmate-runner",
    version = tmate_domain::FULL_VERSION,
    about = "Minimal detached PTY/ConPTY session host surviving tmated online upgrades"
)]
struct Args {
    #[arg(long)]
    runner_id: String,
    #[arg(long)]
    session_id: String,
    #[arg(long)]
    endpoint: String,
    #[arg(long)]
    descriptor: PathBuf,
    #[arg(long)]
    cwd: PathBuf,
    #[arg(long)]
    program: String,
    #[arg(long = "arg", allow_hyphen_values = true)]
    args: Vec<String>,
    #[arg(long, default_value_t = 120)]
    cols: u16,
    #[arg(long, default_value_t = 32)]
    rows: u16,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    let args = Args::parse();
    let host = Arc::new(PtySessionHost::spawn(SpawnSpec {
        runner_id: args.runner_id,
        session_id: args.session_id,
        program: args.program,
        args: args.args,
        working_dir: args.cwd,
        env: BTreeMap::new(),
        cols: args.cols,
        rows: args.rows,
    })?);

    run_runner_ipc_server(host, &args.endpoint, Some(&args.descriptor)).await?;
    Ok(())
}
