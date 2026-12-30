#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tmate_runner::{
    AgentBridgeConfig, PtyPaneHost, SpawnSpec, run_hook_emit, run_runner_ipc_server,
};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "tmate-runner",
    version = tmate_domain::FULL_VERSION,
    about = "Minimal detached PTY/ConPTY pane host surviving tmated online upgrades"
)]
struct Args {
    #[arg(long)]
    runner_id: String,
    #[arg(long)]
    pane_id: String,
    #[arg(long)]
    endpoint: String,
    #[arg(long)]
    descriptor: PathBuf,
    #[arg(long)]
    cwd: PathBuf,
    /// Optional eager program spawn; when omitted, runner starts its loopback Agent HTTP
    /// server + L2 IPC first and awaits `RunnerRequest::StartPty`.
    #[arg(long)]
    program: Option<String>,
    #[arg(long = "arg", allow_hyphen_values = true)]
    args: Vec<String>,
    #[arg(long, default_value_t = 120)]
    cols: u16,
    #[arg(long, default_value_t = 32)]
    rows: u16,
}

#[derive(Debug, Parser)]
#[command(
    name = "tmate-runner hook-emit",
    about = "Emit an agent hook payload from stdin to the owning runner's loopback HTTP endpoint"
)]
struct HookEmitArgs {
    #[arg(long)]
    agent: Option<String>,
    #[arg(long)]
    url: Option<String>,
    #[arg(long)]
    token: Option<String>,
    #[arg(long)]
    event: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Fast path: `tmate-runner hook-emit ...` (invoked by Copilot/Codex/Gemini command hooks).
    if std::env::args().nth(1).as_deref() == Some("hook-emit") {
        let mut raw_args: Vec<String> = std::env::args().collect();
        raw_args.remove(1);
        let args = HookEmitArgs::parse_from(raw_args);
        return run_hook_emit(args.agent, args.url, args.token, args.event).await;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    let args = Args::parse();
    let host = if let Some(program) = args.program {
        Arc::new(PtyPaneHost::spawn(SpawnSpec {
            runner_id: args.runner_id,
            pane_id: args.pane_id,
            program,
            args: args.args,
            working_dir: args.cwd,
            env: BTreeMap::new(),
            cols: args.cols,
            rows: args.rows,
            scrollback_lines: None,
        })?)
    } else {
        Arc::new(PtyPaneHost::new_pending(
            args.runner_id,
            args.pane_id,
            args.cwd,
            args.cols,
            args.rows,
            AgentBridgeConfig::default(),
        )?)
    };

    run_runner_ipc_server(host, &args.endpoint, Some(&args.descriptor)).await?;
    Ok(())
}
