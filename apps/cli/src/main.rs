//! Standalone `tmate` CLI — shares `crates/client` with the GPUI desktop app
//! and talks strictly to the local auto-spawned `tmated`.

mod epoch2;
mod todo;
mod upgrade;

use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use tmate_client::{ClientOptions, TmateClient, default_client_ipc_endpoint};
use tmate_domain::{
    BotRule, BotTrigger, DynamicCredentialKind, LocalVenv, PathAlias, RuntimeKind, new_id,
};

#[derive(Debug, Parser)]
#[command(
    name = "tmate",
    version = tmate_domain::FULL_VERSION,
    about = "Teammate CLI — lightweight multi-machine coding-agent workbench"
)]
struct Cli {
    /// Custom data directory (implies matching local IPC endpoint unless --ipc is given).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// Override Local IPC endpoint.
    #[arg(long, global = true)]
    ipc: Option<String>,

    /// Connect to isolated Self-Improve sandbox daemon.
    #[arg(long, global = true, default_value_t = false)]
    sandbox: bool,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true, default_value_t = false)]
    json: bool,

    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RuntimeArg {
    Shell,
    Copilot,
    Opencode,
    Claude,
    Codex,
    Gemini,
    Devcontainer,
}

impl From<RuntimeArg> for RuntimeKind {
    fn from(v: RuntimeArg) -> Self {
        match v {
            RuntimeArg::Shell => RuntimeKind::LoginShell,
            RuntimeArg::Copilot => RuntimeKind::CopilotCli,
            RuntimeArg::Opencode => RuntimeKind::OpenCode,
            RuntimeArg::Claude => RuntimeKind::ClaudeCode,
            RuntimeArg::Codex => RuntimeKind::CodexCli,
            RuntimeArg::Gemini => RuntimeKind::GeminiCli,
            RuntimeArg::Devcontainer => RuntimeKind::DevContainer,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ChildrenWaitArg {
    Any,
    All,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show local `tmated` and Mesh status (auto-spawns local `tmated` if stopped).
    Status,
    /// View or follow the local `tmated` rotating log (`<data_dir>/tmated.log`).
    Logs {
        /// Number of trailing lines to print.
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
        /// Follow new log output as it is written (handles log rotation).
        #[arg(short = 'f', long, default_value_t = false)]
        follow: bool,
        /// Print the resolved `tmated.log` path and exit.
        #[arg(long, default_value_t = false)]
        path: bool,
    },
    /// Manage servers (auto-discovered read-only from ~/.ssh/config + Teammate custom servers.toml).
    Servers {
        #[command(subcommand)]
        action: ServerCmd,
    },
    /// Manage Multi-Repo Workspaces.
    Workspaces {
        #[command(subcommand)]
        action: WorkspaceCmd,
    },
    /// Launch a persistent Login Shell on a server.
    Shell {
        #[arg(default_value = "local")]
        server: String,
        #[arg(long)]
        cwd: Option<String>,
        /// Open inside an existing workspace (`wN` or `ws-*`). Mutually exclusive with `--new-workspace`.
        #[arg(long, conflicts_with = "new_workspace")]
        workspace: Option<String>,
        /// Always create a brand-new workspace even if another workspace already uses the same directory.
        #[arg(long, conflicts_with = "workspace")]
        new_workspace: bool,
        #[arg(long)]
        alias: Vec<String>,
        #[arg(long)]
        venv: Option<String>,
        #[arg(long)]
        devcontainer: bool,
    },
    /// Start an Agent or Shell pane with live capability verification.
    Run {
        server: String,
        #[arg(long)]
        cwd: String,
        /// Open inside an existing workspace (`wN` or `ws-*`). Mutually exclusive with `--new-workspace`.
        #[arg(long, conflicts_with = "new_workspace")]
        workspace: Option<String>,
        /// Always create a brand-new workspace even if another workspace already uses the same directory.
        #[arg(long, conflicts_with = "workspace")]
        new_workspace: bool,
        #[arg(long, value_enum, default_value_t = RuntimeArg::Shell)]
        runtime: RuntimeArg,
        #[arg(long)]
        devcontainer: bool,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        alias: Vec<String>,
        #[arg(long)]
        venv: Option<String>,
        #[arg(last = true)]
        extra_args: Vec<String>,
    },
    /// Open a child pane of the current pane (`TMATE_PANE_ID`) and hand it a task.
    Open {
        #[arg(default_value = "local")]
        server: String,
        #[arg(long)]
        cwd: Option<String>,
        /// Open inside an existing workspace (`wN` or `ws-*`).
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long, value_enum, default_value_t = RuntimeArg::Shell)]
        runtime: RuntimeArg,
        #[arg(long)]
        title: Option<String>,
        /// Task sent to the child once it is ready (its first line becomes the task title).
        #[arg(long)]
        task: Option<String>,
        /// Parent pane (pane id or address); defaults to the current pane (`TMATE_PANE_ID`).
        #[arg(long, conflicts_with = "no_parent")]
        parent: Option<String>,
        /// Open an independent pane with no parent.
        #[arg(long, conflicts_with_all = ["task", "close_when_done"])]
        no_parent: bool,
        /// Close the child once its task finished and the parent received the result.
        #[arg(long)]
        close_when_done: bool,
    },
    /// Wait for child panes of the current pane to finish or get blocked.
    Wait {
        /// `any`: return when a child finishes, fails, exits, or gets blocked; `all`: when every child is done.
        #[arg(long, value_enum)]
        children: ChildrenWaitArg,
        /// Parent pane (pane id or address); defaults to the current pane (`TMATE_PANE_ID`).
        #[arg(long)]
        parent: Option<String>,
        /// Maximum wait in seconds (default 60, max 600).
        #[arg(long)]
        timeout: Option<u32>,
    },
    /// Follow the Epoch 2 typed delta stream (opt-in via `TMATE_EPOCH2_IPC`; internal).
    #[command(hide = true)]
    Watch {
        /// Stop after this many deltas.
        #[arg(long)]
        max_events: Option<usize>,
        /// Stop after this many seconds.
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// List, inspect, send input to, or stop panes.
    Panes {
        #[command(subcommand)]
        action: PaneCmd,
    },
    /// Manage Two-Zone Credentials (Dynamic toggle-only + Custom CRUD).
    Creds {
        #[command(subcommand)]
        action: CredCmd,
    },
    /// Manage declarative Bots & Automations.
    Bot {
        #[command(subcommand)]
        action: BotCmd,
    },
    /// Inspect and resolve pending Needs You approvals (optimistic CAS single-winner).
    Approvals {
        #[command(subcommand)]
        action: Option<ApprovalCmd>,
    },
    /// Stream live Mesh events (`tmate events --json`) for external connectors & scripts.
    Events {
        #[arg(long, default_value_t = 0)]
        since: u64,
        #[arg(long)]
        count: Option<usize>,
    },
    /// Plan/launch a Self-Improve worktree, or run isolated `trial` / `sandbox-trial` checks.
    #[command(args_conflicts_with_subcommands = true)]
    Evolve {
        #[command(subcommand)]
        action: Option<EvolveCmd>,
        idea: Option<String>,
        #[arg(long, default_value = "local")]
        server: String,
        #[arg(long, value_enum, default_value_t = RuntimeArg::Copilot)]
        agent: RuntimeArg,
        /// Materialize the isolated `git worktree` and immediately start a live pane in it.
        #[arg(long, default_value_t = false)]
        launch: bool,
    },
    /// Generate a short-lived pairing token so another server can join this Mesh.
    Token,
    /// Join an existing peer `tmated` Mesh node.
    Join {
        peer_addr: String,
        #[arg(long)]
        token: String,
    },
    /// Run an immediate Mesh heartbeat & causal anti-entropy sync with all peers.
    Sync,
    /// Inspect and clean up protocol-incompatible peers and local runners.
    Compat {
        #[command(subcommand)]
        action: CompatCmd,
    },
    /// Inspect recent security & credential audit log entries.
    Audit {
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        filter: Option<String>,
    },
    /// Control local `tmated` lifecycle.
    Daemon {
        #[command(subcommand)]
        action: DaemonCmd,
    },
    /// Manage cross-machine Teams and Team Chat (`@mention` dispatch & agent replies).
    Team {
        #[command(subcommand)]
        action: TeamCmd,
    },
    /// Shared, synced todos for agents and Teams (list/add/update/rm).
    Todo {
        #[command(subcommand)]
        action: todo::TodoCmd,
    },
    /// Inspect local, sanitized Layer 1/2 Agent Hook & MCP diagnostics.
    Diagnostics,
    /// Upgrade `tmated` on this or a peer server, or inspect upgrade status / available updates.
    Upgrade(upgrade::UpgradeArgs),
}

#[derive(Debug, Subcommand)]
enum TeamCmd {
    /// List all Teams and their member panes.
    Ls,
    /// Create a new Team.
    Create {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Delete a Team by ID.
    Delete { team_id: String },
    /// Add a pane member to a Team (1:N membership; detaches from any prior Team).
    AddMember {
        team_id: String,
        workspace_id: String,
        #[arg(long, default_value = "local")]
        server_id: String,
        #[arg(long, default_value = "")]
        alias: String,
        #[arg(long, default_value = "")]
        role: String,
    },
    /// Remove a pane member from a Team.
    RemoveMember {
        team_id: String,
        workspace_id: String,
    },
    /// Send a message to a Team Chat (supports `@all`, `@alias`, `@wX`, `@tY`, `@pZ`).
    Send { team_id: String, message: String },
    /// Post an agent report into a Team Chat (auto-reads `TMATE_TEAM_ID` if omitted).
    ///
    /// Reports never type into any terminal: mentioned members, or the member whose request
    /// this pane is answering, receive it as hidden context on their next turn or via
    /// `tmate team inbox`. Unaddressed reports without a verifiable reply stay in chat.
    Post {
        message: String,
        #[arg(long)]
        team_id: Option<String>,
        #[arg(long)]
        alias: Option<String>,
        #[arg(long, default_value_t = 0)]
        hop_depth: u32,
        /// Deliberately dispatch work to mentioned members as a terminal prompt (hop guard and
        /// chain approval apply).
        #[arg(long, default_value_t = false, conflicts_with = "decision")]
        dispatch: bool,
        /// Ask the user for a decision on a Needs You card shown inside this agent's own pane
        /// (must run inside a Team member pane); the answer comes back to this pane as a report.
        /// Never dispatches to any terminal.
        #[arg(long, default_value_t = false)]
        decision: bool,
        /// Team message ID (`tmsg-...`) this report answers.
        #[arg(long)]
        reply_to: Option<String>,
        /// Dispatch ID (`dsp-...`) this report answers; must have been delivered to this pane.
        #[arg(long)]
        dispatch_id: Option<String>,
    },
    /// Take Team reports addressed to this pane (`TMATE_PANE_ID`) and mark them delivered.
    Inbox {
        /// Wait up to this many seconds for the next report when none is pending (max 600).
        #[arg(long, default_value_t = 0)]
        wait: u64,
        #[arg(long)]
        pane_id: Option<String>,
    },
    /// List recent messages in a Team Chat.
    Messages {
        team_id: String,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// Cancel a queued or running Team dispatch (optionally interrupting the pane with Ctrl+C).
    Cancel {
        dispatch_id: String,
        #[arg(long, default_value_t = false)]
        interrupt: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CompatCmd {
    /// List isolated protocol-incompatible peers and local runners.
    Ls,
    /// Terminate incompatible local runners and/or forget incompatible peers.
    Cleanup {
        /// Clean up all incompatible runners and peers.
        #[arg(long, default_value_t = false)]
        all: bool,
        /// Terminate a specific incompatible runner by pane_id or runner_id.
        #[arg(long)]
        runner: Option<String>,
        /// Forget a specific incompatible peer by server name.
        #[arg(long)]
        peer: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ServerCmd {
    /// List all servers (Local, `~/.ssh/config` discovered, custom `servers.toml`, Mesh peers).
    Ls,
    /// Re-probe live capabilities on the local server.
    Probe,
    /// Add a custom server saved strictly to Teammate's `servers.toml` (never modifies `~/.ssh/config`).
    Add {
        id: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        identity_file: Option<String>,
        #[arg(long)]
        workspace_root: Option<String>,
    },
    /// Remove (forget) a server record — e.g. a stale self-identity Mesh peer ghost, or a
    /// no-longer-wanted custom/SSH-discovered entry. The `local` server cannot be removed.
    Rm { server_id: String },
    /// Rename a server's canonical Mesh name (`[a-z0-9._-]`, replicates across Mesh, never touches ~/.ssh/config).
    Rename { server_id: String, new_name: String },
    /// Configure server-local Path Aliases (`name=path`) and Local Venvs (`name=path`) — never synced.
    Aliases {
        server_id: String,
        #[arg(long = "alias")]
        aliases: Vec<String>,
        #[arg(long = "venv")]
        venvs: Vec<String>,
    },
    /// Build GitHub Releases auto-install plan + copyable manual fallback commands for a server.
    Setup {
        server_id: String,
        #[arg(long, default_value = "linux")]
        os: String,
        #[arg(long, default_value = "x86_64")]
        arch: String,
        #[arg(long)]
        tag: Option<String>,
    },
    /// Probe a remote SSH host read-only for OS, CPU arch, and existing Teammate binaries.
    SshProbe { server_id: String },
    /// Execute GitHub Releases bootstrap over SSH (prints copyable manual fallback if blocked).
    Bootstrap {
        server_id: String,
        #[arg(long, default_value = "linux")]
        os: String,
        #[arg(long, default_value = "x86_64")]
        arch: String,
        #[arg(long)]
        tag: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum WorkspaceCmd {
    Ls,
    Scan {
        path: String,
        #[arg(long, default_value = "local")]
        server: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// Toggle opt-in background auto-checkpointing (strictly OFF by default).
    AutoCheckpoint {
        workspace_id: String,
        #[arg(long)]
        enabled: bool,
    },
    /// Inspect `.devcontainer/devcontainer.json` and any running Teammate-managed container.
    Devcontainer {
        path: String,
        #[arg(long)]
        server: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum PaneCmd {
    Ls,
    Read {
        /// Pane address (`<server>/wX/tY[/pZ]`) or raw pane ID.
        pane_id: String,
        #[arg(long, default_value_t = 0)]
        since: u64,
    },
    Send {
        /// Pane address (`<server>/wX/tY[/pZ]`) or raw pane ID.
        pane_id: String,
        text: String,
    },
    Stop {
        /// Pane address (`<server>/wX/tY[/pZ]`) or raw pane ID.
        pane_id: String,
    },
    /// Queue invisible `additionalContext` to be injected into an agent pane on its next hook turn.
    InjectContext {
        /// Pane address (`<server>/wX/tY[/pZ]`) or raw pane ID.
        pane_id: String,
        text: String,
        #[arg(long)]
        source: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum CredCmd {
    Ls,
    /// Toggle a Dynamic credential (`ssh` or `gh`) On/Off ONLY (content is never read or stored).
    Toggle {
        #[arg(value_parser = ["ssh", "gh"])]
        kind: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Request permission to use a Dynamic credential (`ssh` or `gh`).
    RequestUse {
        #[arg(value_parser = ["ssh", "gh"])]
        kind: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        host: Option<String>,
        #[arg(long, default_value_t = 60)]
        timeout_secs: u64,
    },
}

#[derive(Debug, Subcommand)]
enum BotCmd {
    Ls,
    /// Create a declarative Bot rule (starts PAUSED by default for safety).
    Add {
        name: String,
        #[arg(long, default_value = "local")]
        server: String,
        #[arg(long)]
        cron: Option<String>,
        #[arg(long)]
        precheck: Option<String>,
        #[arg(long, default_value = "Review failing tests and propose minimal fix.")]
        instructions: String,
    },
    /// Enable or pause an existing Bot rule.
    Toggle {
        rule_id: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Delete a Bot rule.
    Rm {
        rule_id: String,
    },
    /// Manually run a Bot rule now (bypasses precheck for testing).
    Run {
        rule_id: String,
    },
}

#[derive(Debug, Subcommand)]
enum ApprovalCmd {
    Ls,
    Approve {
        approval_id: String,
        #[arg(long, default_value_t = 1)]
        version: u64,
    },
    Reject {
        approval_id: String,
        #[arg(long, default_value_t = 1)]
        version: u64,
    },
}

#[derive(Debug, Subcommand)]
enum EvolveCmd {
    /// Launch a candidate `tmated` inside an isolated `--sandbox` temporary copy of the DB,
    /// probe IPC health (`status`, `servers`, `panes`), and capture crash stderr on failure.
    SandboxTrial {
        #[arg(long)]
        candidate_daemon: PathBuf,
        /// Optional live `data_dir` whose `tmated.db` will be snapshotted into the temp sandbox.
        #[arg(long)]
        source_data_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 15)]
        health_timeout_secs: u64,
    },
    /// Launch a candidate binary for Self-Improve trial and capture crash stderr on failure.
    Trial {
        #[arg(long)]
        candidate_bin: PathBuf,
        #[arg(long)]
        arg: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCmd {
    /// Stop the local `tmated` daemon (supports both L0 and legacy pre-L0 daemons).
    Stop,
    /// Restart the local or a remote server's `tmated` daemon (existing terminal panes keep running).
    Restart {
        /// Optional target server slug/ID (omit or pass "local" for the local daemon).
        server: Option<String>,
    },
}

fn build_client_options(cli: &Cli) -> ClientOptions {
    let mut opts = ClientOptions {
        sandbox_mode: cli.sandbox,
        ..Default::default()
    };
    if let Some(dir) = &cli.data_dir {
        opts.data_dir = Some(dir.clone());
        opts.ipc_endpoint = default_client_ipc_endpoint(dir, cli.sandbox);
    } else if cli.sandbox {
        let dir = opts
            .data_dir
            .as_ref()
            .and_then(|d| d.parent().map(|p| p.join("tmate-sandbox")))
            .unwrap_or_else(|| PathBuf::from("tmate-sandbox"));
        opts.ipc_endpoint = default_client_ipc_endpoint(&dir, true);
        opts.data_dir = Some(dir);
    }
    if let Some(ipc) = &cli.ipc {
        opts.ipc_endpoint = ipc.clone();
        // Explicit `--ipc` without `--data-dir` targets an already-running daemon
        // (e.g. a sandbox instance); never auto-spawn using the default production data_dir.
        if cli.data_dir.is_none() {
            opts.auto_spawn = false;
        }
    }
    opts
}

fn build_client(cli: &Cli) -> TmateClient {
    TmateClient::new(build_client_options(cli))
}

async fn run_logs_command(
    log_path: &std::path::Path,
    lines: usize,
    follow: bool,
    print_path_only: bool,
    json: bool,
) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    if print_path_only {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "path": log_path,
                    "exists": log_path.is_file(),
                }))?
            );
        } else {
            println!("{}", log_path.display());
        }
        return Ok(());
    }

    if !log_path.is_file() {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "path": log_path,
                    "exists": false,
                    "lines": Vec::<String>::new(),
                }))?
            );
            return Ok(());
        }
        if !follow {
            anyhow::bail!("daemon log file not found: {}", log_path.display());
        }
    }

    let mut pos: u64 = 0;
    if log_path.is_file() {
        let raw = std::fs::read(log_path)?;
        pos = raw.len() as u64;
        let text = String::from_utf8_lossy(&raw);
        let all: Vec<&str> = text.lines().collect();
        let start = all.len().saturating_sub(lines);
        let slice = &all[start..];
        if json && !follow {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "path": log_path,
                    "exists": true,
                    "lines": slice,
                }))?
            );
            return Ok(());
        }
        let mut out = std::io::stdout().lock();
        for line in slice {
            writeln!(out, "{line}")?;
        }
        out.flush()?;
    }

    if !follow {
        return Ok(());
    }

    let mut buf = Vec::with_capacity(8192);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
        }
        let Ok(meta) = std::fs::metadata(log_path) else {
            continue;
        };
        let len = meta.len();
        if len < pos {
            // Log rotated: drain any trailing bytes written to `tmated.log.1` after `pos`
            // before rewinding to byte 0 of the newly opened active log file.
            let mut rotated_os = log_path.as_os_str().to_os_string();
            rotated_os.push(".1");
            let rotated_path = std::path::PathBuf::from(rotated_os);
            if let Ok(mut rf) = std::fs::File::open(&rotated_path)
                && rf.metadata().map(|m| m.len() > pos).unwrap_or(false)
                && rf.seek(SeekFrom::Start(pos)).is_ok()
            {
                buf.clear();
                if let Ok(n) = rf.read_to_end(&mut buf)
                    && n > 0
                {
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(&buf);
                    let _ = out.flush();
                }
            }
            pos = 0;
        }
        if len == pos {
            continue;
        }
        let Ok(mut f) = std::fs::File::open(log_path) else {
            continue;
        };
        if f.seek(SeekFrom::Start(pos)).is_err() {
            continue;
        }
        buf.clear();
        if let Ok(n) = f.read_to_end(&mut buf)
            && n > 0
        {
            pos = pos.saturating_add(n as u64);
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(&buf);
            let _ = out.flush();
        }
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    // Parse before entering the async body, and keep that body's large state machine on the
    // heap: in debug builds clap's derived builders and the async poll frame each take hundreds
    // of KiB, and stacked together they overflow the 1 MiB Windows main-thread stack.
    let cli = Cli::parse();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(Box::pin(run(cli)))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let client = build_client(&cli);

    match cli.cmd {
        Commands::Logs {
            lines,
            follow,
            path,
        } => {
            let opts = build_client_options(&cli);
            let data_dir = opts.data_dir.unwrap_or_else(|| PathBuf::from("."));
            let log_path = data_dir.join(tmate_protocol::ssh_contract::LOG_FILENAME);
            run_logs_command(&log_path, lines, follow, path, cli.json).await?;
        }
        Commands::Todo { action } => todo::run(&client, action, cli.json).await?,
        Commands::Upgrade(args) => {
            // Boxed so this arm never grows `run`'s poll frame (see `main`).
            Box::pin(upgrade::run(&client, args, cli.json)).await?;
        }
        Commands::Diagnostics => {
            let snap = client.get_agent_diagnostics().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&snap)?);
            } else {
                println!(
                    "Agent Hooks & MCP Diagnostics (endpoint: {})",
                    if snap.endpoint_active {
                        "active"
                    } else {
                        "inactive"
                    }
                );
                println!(
                    "  totals: hooks={}  injections={}  mcp={}  errors={}  silent_warnings={}",
                    snap.total_hooks,
                    snap.total_injections,
                    snap.total_mcp_calls,
                    snap.total_errors,
                    snap.silent_warning_count
                );
                if !snap.panes.is_empty() {
                    println!("panes:");
                    for s in &snap.panes {
                        println!(
                            "    - {} ({}) [{}] hooks={} inj={} mcp={} err={}",
                            s.title,
                            s.agent_kind,
                            format!("{:?}", s.state).to_lowercase(),
                            s.hook_count,
                            s.injected_count,
                            s.mcp_call_count,
                            s.error_count
                        );
                    }
                }
                if !snap.recent_events.is_empty() {
                    println!("  recent events:");
                    for ev in snap.recent_events.iter().take(15) {
                        let ts = ev
                            .timestamp
                            .map(|t| t.format("%H:%M:%S").to_string())
                            .unwrap_or_else(|| "--:--:--".to_string());
                        let tool = ev.tool_name.as_deref().unwrap_or("-");
                        let inj = if ev.injected_context { " [inj]" } else { "" };
                        let status = if ev.ok {
                            "ok".to_string()
                        } else {
                            ev.error_code.clone().unwrap_or_else(|| "err".to_string())
                        };
                        let dur = ev
                            .duration_ms
                            .map(|ms| format!(" {ms}ms"))
                            .unwrap_or_default();
                        println!(
                            "    {ts}  [{:?}]  {}  {}  tool={tool}{inj}  {status}{dur}",
                            ev.kind, ev.agent_kind, ev.action
                        );
                    }
                }
            }
        }
        Commands::Status => {
            let st = match client.status().await {
                Ok(st) => st,
                Err(tmate_client::ClientError::ProtocolMismatch {
                    daemon_version,
                    protocol_version,
                    min_compat_version,
                    l0_overlap,
                    foreign,
                    pid,
                }) => {
                    let cli_ver = env!("CARGO_PKG_VERSION");
                    let cli_proto = tmate_protocol::PROTOCOL_VERSION;
                    let pid_part = if pid > 0 {
                        format!(" (pid {pid})")
                    } else {
                        String::new()
                    };
                    if foreign {
                        eprintln!(
                            "Protocol mismatch: unrecognized / foreign local tmated{pid_part} (tmate v{cli_ver} epoch {} protocol v{cli_proto}) — manual reinstall or restart required",
                            tmate_protocol::EPOCH
                        );
                    } else if !l0_overlap {
                        eprintln!(
                            "Protocol mismatch: local tmated v{daemon_version}{pid_part} (protocol v{protocol_version}) has no overlapping L0 control version with tmate v{cli_ver} — manual reinstall required"
                        );
                    } else if protocol_version < cli_proto {
                        eprintln!(
                            "Protocol mismatch: tmated v{daemon_version}{pid_part} (protocol v{protocol_version}) is older than tmate v{cli_ver} (protocol v{cli_proto}) — run 'tmate daemon restart'"
                        );
                    } else {
                        eprintln!(
                            "Protocol mismatch: tmated v{daemon_version}{pid_part} (protocol v{protocol_version}, min v{min_compat_version}) is newer than tmate v{cli_ver} (protocol v{cli_proto}) — upgrade tmate CLI"
                        );
                    }
                    std::process::exit(
                        tmate_protocol::ssh_contract::CliExitCode::ProtocolMismatch.code(),
                    );
                }
                Err(err) => return Err(err.into()),
            };
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                println!(
                    "tmated v{} (protocol v{})",
                    st.daemon_version, st.protocol_version
                );
                println!("  server:            {}", st.server_slug);
                println!(
                    "  pid:               {}{}",
                    st.pid,
                    if st.sandbox_mode { " [SANDBOX]" } else { "" }
                );
                println!("  ipc:               {}", st.ipc_endpoint);
                println!(
                    "  mesh:              {}",
                    st.mesh_listen_addr.as_deref().unwrap_or("disabled")
                );
                println!(
                    "  servers:           {}/{} online",
                    st.online_servers, st.total_servers
                );
                if st.ssh_candidates > 0 {
                    println!("  ssh_candidates:    {}", st.ssh_candidates);
                }
                println!("  active_panes:      {}", st.active_panes);
                println!("  pending_approvals: {}", st.pending_approvals);
                if st.incompatible_count > 0 {
                    println!(
                        "  warning:           {} incompatible peer(s)/runner(s) isolated — run 'tmate compat ls' to inspect",
                        st.incompatible_count
                    );
                }
                if let Ok(tmate_protocol::L0Response::UpgradeStatus {
                    rolled_back: true,
                    previous_version,
                    target_version,
                    message,
                    ..
                }) = client.control_upgrade_status(None).await
                {
                    let transition = match (target_version.as_deref(), previous_version.as_deref())
                    {
                        (Some(t), Some(p)) if !t.is_empty() && !p.is_empty() => {
                            format!(" ({t} -> {p})")
                        }
                        (None, Some(p)) if !p.is_empty() => format!(" (restored {p})"),
                        _ => String::new(),
                    };
                    println!(
                        "  rollback:          previous upgrade{transition} was automatically rolled back: {message}"
                    );
                }
            }
        }
        Commands::Servers { action } => match action {
            ServerCmd::Ls => {
                let st = client.status().await.ok();
                let local_slug = st
                    .as_ref()
                    .map(|s| s.server_slug.as_str())
                    .unwrap_or("local");
                let local_node_id = st.as_ref().map(|s| s.node_id.as_str()).unwrap_or("");
                let servers = client.list_servers().await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&servers)?);
                } else {
                    for s in &servers {
                        let display_id = tmate_domain::format_display_server_id(
                            &s.id,
                            local_slug,
                            local_node_id,
                            &servers,
                        );
                        let tools = format!(
                            "copilot={} opencode={} docker={} gh={}",
                            if s.capabilities.copilot_cli.installed {
                                "yes"
                            } else {
                                "no"
                            },
                            if s.capabilities.opencode.installed {
                                "yes"
                            } else {
                                "no"
                            },
                            if s.capabilities.docker_daemon_running {
                                "live"
                            } else if s.capabilities.docker.installed {
                                "stopped"
                            } else {
                                "no"
                            },
                            if s.capabilities.gh.installed {
                                "yes"
                            } else {
                                "no"
                            },
                        );
                        if s.status == tmate_domain::ServerStatus::Foreign {
                            let raw_ver = s
                                .daemon_version
                                .as_deref()
                                .map(str::trim)
                                .filter(|v| !v.is_empty());
                            let ver = raw_ver
                                .map(|v| {
                                    if v.starts_with('v') || v.starts_with('V') {
                                        v.to_string()
                                    } else {
                                        format!("v{v}")
                                    }
                                })
                                .unwrap_or_else(|| "unknown".to_string());
                            let addr = s
                                .mesh_addr
                                .as_deref()
                                .filter(|a| !a.trim().is_empty())
                                .map(|a| format!(" ({a})"))
                                .unwrap_or_default();
                            let peer_is_newer = raw_ver.is_some_and(|v| {
                                tmate_protocol::is_version_newer(
                                    v.trim_start_matches(['v', 'V']),
                                    env!("CARGO_PKG_VERSION"),
                                )
                            });
                            let hint = if peer_is_newer {
                                "newer version — update this machine"
                            } else {
                                "update over SSH"
                            };
                            println!(
                                "{:<20} {:<16} {:<12} version={}{} — {}",
                                display_id,
                                "NeedsUpdate",
                                format!("{:?}", s.source),
                                ver,
                                addr,
                                hint,
                            );
                        } else {
                            println!(
                                "{:<20} {:<16} {:<12} {} (aliases={}, venvs={})",
                                display_id,
                                format!("{:?}", s.status),
                                format!("{:?}", s.source),
                                tools,
                                s.path_aliases.len(),
                                s.local_venvs.len()
                            );
                        }
                    }
                }
            }
            ServerCmd::Probe => {
                let s = client.probe_local_server().await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&s)?);
                } else {
                    println!(
                        "Probed {} ({}/{}):",
                        s.display_name, s.capabilities.os, s.capabilities.arch
                    );
                    println!("  shell:       {}", s.capabilities.default_shell);
                    println!(
                        "  copilot-cli: {:?}",
                        s.capabilities
                            .copilot_cli
                            .version
                            .as_deref()
                            .unwrap_or("not installed")
                    );
                    println!(
                        "  opencode:    {:?}",
                        s.capabilities
                            .opencode
                            .version
                            .as_deref()
                            .unwrap_or("not installed")
                    );
                    println!(
                        "  docker:      installed={} daemon_live={}",
                        s.capabilities.docker.installed, s.capabilities.docker_daemon_running
                    );
                    println!("  gpus:        {}", s.capabilities.gpus.len());
                }
            }
            ServerCmd::Add {
                id,
                host,
                name,
                user,
                port,
                identity_file,
                workspace_root,
            } => {
                let srv = client
                    .add_custom_server(
                        id.clone(),
                        name.unwrap_or(id),
                        host,
                        user,
                        port,
                        identity_file,
                        workspace_root,
                    )
                    .await?;
                println!("{}", serde_json::to_string_pretty(&srv)?);
            }
            ServerCmd::Rm { server_id } => {
                let msg = client.remove_server(server_id).await?;
                println!("{msg}");
            }
            ServerCmd::Rename {
                server_id,
                new_name,
            } => {
                let srv = client.rename_server(server_id.clone(), new_name).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&srv)?);
                } else {
                    let canonical = srv.server_slug.as_deref().unwrap_or(&srv.display_name);
                    println!("Renamed {server_id} -> {canonical}");
                }
            }
            ServerCmd::Aliases {
                server_id,
                aliases,
                venvs,
            } => {
                let path_aliases = aliases
                    .into_iter()
                    .filter_map(|pair| {
                        let (k, v) = pair.split_once('=')?;
                        Some(PathAlias {
                            name: k.trim().to_string(),
                            local_path: v.trim().to_string(),
                            read_only: true,
                            description: "Server-local alias".to_string(),
                            extra: Default::default(),
                        })
                    })
                    .collect();
                let local_venvs = venvs
                    .into_iter()
                    .filter_map(|pair| {
                        let (k, v) = pair.split_once('=')?;
                        Some(LocalVenv {
                            name: k.trim().to_string(),
                            local_path: v.trim().to_string(),
                            python_version: None,
                            extra: Default::default(),
                        })
                    })
                    .collect();
                let srv = client
                    .set_server_aliases(server_id, path_aliases, local_venvs)
                    .await?;
                println!("{}", serde_json::to_string_pretty(&srv)?);
            }
            ServerCmd::Setup {
                server_id,
                os,
                arch,
                tag,
            } => {
                let plan = client
                    .build_bootstrap_plan(server_id, os, arch, tag)
                    .await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&plan)?);
                } else {
                    println!(
                        "GitHub Releases Bootstrap Plan for {} ({}/{}):",
                        plan.server_id, plan.target_os, plan.target_arch
                    );
                    println!("Archive:   {}", plan.archive_url);
                    println!("Checksums: {}", plan.checksums_url);
                    println!("\nAuto SSH Command:\n  {}\n", plan.auto_ssh_command);
                    println!("Manual Fallback — Desktop Download + SCP:");
                    for line in &plan.manual_desktop_scp_commands {
                        println!("  {line}");
                    }
                    println!("\nManual Fallback — Direct on Server:");
                    for line in &plan.manual_direct_commands {
                        println!("  {line}");
                    }
                }
            }
            ServerCmd::SshProbe { server_id } => {
                let res = client.probe_remote_ssh(server_id).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!(
                        "SSH Probe {} ({}): reachable={}",
                        res.server_id, res.ssh_target, res.reachable
                    );
                    println!(
                        "  os/arch:   {:?} / {:?}",
                        res.detected_os, res.detected_arch
                    );
                    println!("  hostname:  {:?}", res.hostname);
                    println!(
                        "  binaries:  tmated={} tmate={}",
                        res.tmated_installed, res.tmate_installed
                    );
                    println!("  detail:    {}", res.detail);
                }
            }
            ServerCmd::Bootstrap {
                server_id,
                os,
                arch,
                tag,
            } => {
                let outcome = client
                    .execute_remote_bootstrap(server_id, os, arch, tag)
                    .await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&outcome)?);
                } else if outcome.succeeded {
                    match (
                        outcome.executed_by.as_deref(),
                        outcome.artifact_source.as_deref(),
                    ) {
                        (Some(peer), Some("delegated_peer")) => {
                            println!(
                                "Bootstrap succeeded for {} (updated via {})!",
                                outcome.plan.server_id, peer
                            );
                        }
                        (Some(exec), Some("peer_fetch")) => {
                            println!(
                                "Bootstrap succeeded for {} (executed by {}, artifacts fetched from peer)!",
                                outcome.plan.server_id, exec
                            );
                        }
                        (Some(exec), _) => {
                            println!(
                                "Bootstrap succeeded for {} (executed by {})!",
                                outcome.plan.server_id, exec
                            );
                        }
                        _ => {
                            println!("Bootstrap succeeded for {}!", outcome.plan.server_id);
                        }
                    }
                    if !outcome.stdout.is_empty() {
                        println!("{}", outcome.stdout);
                    }
                } else {
                    let friendly = tmate_i18n::format_user_facing_error(
                        tmate_i18n::Locale::En,
                        &outcome.stderr,
                    );
                    println!(
                        "Bootstrap failed for {}: {friendly}",
                        outcome.plan.server_id
                    );
                    if !outcome.stderr.is_empty() {
                        println!("  (Run with --json for raw diagnostic details.)\n");
                    }
                    println!("Manual fallback — Option A (Download on Desktop & SCP):");
                    for line in &outcome.plan.manual_desktop_scp_commands {
                        println!("  {line}");
                    }
                    println!("\nOption B — Run Directly on Server:");
                    for line in &outcome.plan.manual_direct_commands {
                        println!("  {line}");
                    }
                }
            }
        },
        Commands::Workspaces { action } => match action {
            WorkspaceCmd::Ls => {
                let list = client.list_workspaces().await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&list)?);
                } else {
                    let (local_slug, local_node_id, servers) = fetch_address_context(&client).await;
                    for w in list {
                        let display_srv = tmate_domain::format_display_server_id(
                            &w.primary_server_id,
                            &local_slug,
                            &local_node_id,
                            &servers,
                        );
                        let addr = format!("{display_srv}/w{}", w.workspace_num.max(1));
                        println!(
                            "{:<20}  {}  {:<22} server={:<12} repos={} ownership={:?} auto_checkpoint={} path={}",
                            addr,
                            w.id,
                            w.name,
                            display_srv,
                            w.repos.len(),
                            w.ownership,
                            w.auto_checkpoint_enabled,
                            w.root_path
                        );
                    }
                }
            }
            WorkspaceCmd::Scan { path, server, name } => {
                let ws = client.scan_workspace(server, path, name).await?;
                println!("{}", serde_json::to_string_pretty(&ws)?);
            }
            WorkspaceCmd::AutoCheckpoint {
                workspace_id,
                enabled,
            } => {
                let ws = client
                    .set_workspace_auto_checkpoint(workspace_id, enabled)
                    .await?;
                println!("{}", serde_json::to_string_pretty(&ws)?);
            }
            WorkspaceCmd::Devcontainer { path, server } => {
                let info = client.inspect_devcontainer(path, server).await?;
                println!("{}", serde_json::to_string_pretty(&info)?);
            }
        },
        Commands::Shell {
            server,
            cwd,
            workspace,
            new_workspace,
            alias,
            venv,
            devcontainer,
        } => {
            let working_dir = cwd.unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ".".to_string())
            });
            let sess = client
                .create_pane_with_options(
                    server,
                    working_dir,
                    None,
                    None,
                    RuntimeKind::LoginShell,
                    devcontainer,
                    alias,
                    venv,
                    Vec::new(),
                    workspace,
                    None,
                    None,
                    None,
                    new_workspace,
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&sess)?);
        }
        Commands::Run {
            server,
            cwd,
            workspace,
            new_workspace,
            runtime,
            devcontainer,
            title,
            alias,
            venv,
            extra_args,
        } => {
            let sess = client
                .create_pane_with_options(
                    server,
                    cwd,
                    None,
                    title,
                    runtime.into(),
                    devcontainer,
                    alias,
                    venv,
                    extra_args,
                    workspace,
                    None,
                    None,
                    None,
                    new_workspace,
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&sess)?);
        }
        Commands::Open {
            server,
            cwd,
            workspace,
            runtime,
            title,
            task,
            parent,
            no_parent,
            close_when_done,
        } => {
            let spawn = if no_parent {
                None
            } else {
                let parent = match parent.or_else(current_pane_id) {
                    Some(p) => Some(resolve_target_pane(&client, &p).await?),
                    None => None,
                };
                match parent {
                    Some(parent_pane_id) => Some(tmate_protocol::PaneSpawnRequest {
                        parent_pane_id,
                        task: task.unwrap_or_default(),
                        close_when_done,
                    }),
                    None if task.is_some() || close_when_done => anyhow::bail!(
                        "--task/--close-when-done need a parent pane: run inside a Teammate pane or pass --parent"
                    ),
                    None => None,
                }
            };
            let runtime: RuntimeKind = runtime.into();
            let sess = client
                .create_pane_request(tmate_protocol::ClientRequest::CreatePane {
                    server_id: server,
                    working_dir: cwd.unwrap_or_else(|| "~".into()),
                    workspace_name: None,
                    title,
                    runtime,
                    use_devcontainer: runtime == RuntimeKind::DevContainer,
                    aliases: Vec::new(),
                    venv: None,
                    extra_args: Vec::new(),
                    workspace_id: workspace,
                    tab_num: None,
                    cols: None,
                    rows: None,
                    new_workspace: false,
                    spawn,
                })
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&sess)?);
            } else {
                let dispatch = sess
                    .spawn
                    .as_ref()
                    .and_then(|s| s.launch_dispatch_id.as_deref())
                    .unwrap_or("-");
                println!("{} {} dispatch={dispatch}", sess.id, sess.addr());
            }
        }
        Commands::Wait {
            children,
            parent,
            timeout,
        } => {
            let parent = match parent.or_else(current_pane_id) {
                Some(p) => resolve_target_pane(&client, &p).await?,
                None => {
                    anyhow::bail!("no parent pane: run inside a Teammate pane or pass --parent")
                }
            };
            let all = children == ChildrenWaitArg::All;
            let (timed_out, rows) = match epoch2::endpoint() {
                Some(endpoint) => {
                    epoch2::wait_for_children(&client, &endpoint, &parent, all, timeout).await?
                }
                None => wait_for_children(&client, &parent, all, timeout).await?,
            };
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "timed_out": timed_out,
                        "children": rows.iter().map(ChildWaitRow::to_json).collect::<Vec<_>>(),
                    }))?
                );
            } else {
                print!("{}", format_child_wait_text(timed_out, &rows));
            }
            // close_when_done: the result has been delivered (printed) now.
            if !timed_out {
                for pane_id in children_to_close_after_delivery(&rows) {
                    if let Err(e) = client.stop_pane(pane_id.clone()).await {
                        eprintln!("warning: failed to close child {pane_id}: {e}");
                    }
                }
            }
        }
        Commands::Watch {
            max_events,
            timeout,
        } => {
            let Some(endpoint) = epoch2::endpoint() else {
                anyhow::bail!("`tmate watch` needs {} set", epoch2::ENDPOINT_ENV);
            };
            epoch2::watch(&endpoint, cli.json, max_events, timeout).await?;
        }
        Commands::Panes { action } => match action {
            PaneCmd::Ls => {
                let list = client.list_panes().await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&list)?);
                } else {
                    let (local_slug, local_node_id, servers) = fetch_address_context(&client).await;
                    for s in &list {
                        let addr = format_pane_display_addr(
                            s,
                            &list,
                            &local_slug,
                            &local_node_id,
                            &servers,
                        );
                        println!(
                            "{:<28} {:<10} {:<16} {}",
                            addr,
                            format!("{:?}", s.status),
                            s.agent_label,
                            s.title
                        );
                    }
                }
            }
            PaneCmd::Read { pane_id, since } => {
                let resolved = resolve_target_pane(&client, &pane_id).await?;
                let chunk = client.read_terminal(resolved, since).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&chunk)?);
                } else {
                    print!("{}", String::from_utf8_lossy(&chunk.data));
                }
            }
            PaneCmd::Send { pane_id, text } => {
                let resolved = resolve_target_pane(&client, &pane_id).await?;
                tmate_domain::submit_to_pty(
                    &text,
                    |bytes| client.write_terminal(resolved.clone(), bytes),
                    tokio::time::sleep,
                )
                .await?;
                println!("sent");
            }
            PaneCmd::Stop { pane_id } => {
                let resolved = resolve_target_pane(&client, &pane_id).await?;
                let s = client.stop_pane(resolved).await?;
                println!("{}", serde_json::to_string_pretty(&s)?);
            }
            PaneCmd::InjectContext {
                pane_id,
                text,
                source,
            } => {
                let resolved = resolve_target_pane(&client, &pane_id).await?;
                client
                    .enqueue_pane_context(resolved.clone(), text, source)
                    .await?;
                let (local_slug, local_node_id, servers) = fetch_address_context(&client).await;
                let sessions = client.list_panes().await.unwrap_or_default();
                let label = sessions
                    .iter()
                    .find(|s| s.id == resolved)
                    .map(|s| {
                        format_pane_display_addr(
                            s,
                            &sessions,
                            &local_slug,
                            &local_node_id,
                            &servers,
                        )
                    })
                    .unwrap_or(resolved);
                println!("queued context for {label}");
            }
        },
        Commands::Creds { action } => match action {
            CredCmd::Ls => {
                let catalog = client.list_credentials().await?;
                println!("{}", serde_json::to_string_pretty(&catalog)?);
            }
            CredCmd::Toggle { kind, state } => {
                let dyn_kind = if kind == "ssh" {
                    DynamicCredentialKind::SshAgent
                } else {
                    DynamicCredentialKind::GithubCli
                };
                let catalog = client
                    .toggle_dynamic_credential(dyn_kind, state == "on")
                    .await?;
                println!("{}", serde_json::to_string_pretty(&catalog)?);
            }
            CredCmd::RequestUse {
                kind,
                reason,
                host,
                timeout_secs,
            } => {
                let dyn_kind = if kind == "ssh" {
                    DynamicCredentialKind::SshAgent
                } else {
                    DynamicCredentialKind::GithubCli
                };
                let msg = client
                    .request_dynamic_credential_use(dyn_kind, reason, host, Some(timeout_secs))
                    .await?;
                println!("{msg}");
            }
        },
        Commands::Bot { action } => match action {
            BotCmd::Ls => {
                let (rules, runs) = client.list_bots().await?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "rules": rules, "runs": runs })
                    )?
                );
            }
            BotCmd::Add {
                name,
                server,
                cron,
                precheck,
                instructions,
            } => {
                let trigger = match cron.filter(|c| !c.trim().is_empty()) {
                    Some(c) => BotTrigger::Schedule { cron: c },
                    None => BotTrigger::Manual,
                };
                let rule = BotRule {
                    id: new_id("bot"),
                    name,
                    enabled: false, // New rules start paused for safety.
                    trigger,
                    target_server_id: server,
                    precheck_command: precheck,
                    instructions_md: instructions,
                    ..Default::default()
                };
                let msg = client.upsert_bot_rule(rule).await?;
                println!("{msg}");
            }
            BotCmd::Toggle { rule_id, state } => {
                let (rules, _) = client.list_bots().await?;
                let mut rule = rules
                    .into_iter()
                    .find(|r| r.id == rule_id)
                    .ok_or_else(|| anyhow::anyhow!("bot rule {rule_id} not found"))?;
                rule.enabled = state == "on";
                let msg = client.upsert_bot_rule(rule).await?;
                println!("{msg}");
            }
            BotCmd::Rm { rule_id } => {
                let msg = client.delete_bot_rule(rule_id).await?;
                println!("{msg}");
            }
            BotCmd::Run { rule_id } => {
                let run = client.trigger_bot_now(rule_id).await?;
                println!("{}", serde_json::to_string_pretty(&run)?);
            }
        },
        Commands::Approvals { action } => match action.unwrap_or(ApprovalCmd::Ls) {
            ApprovalCmd::Ls => {
                let items = client.list_approvals().await?;
                println!("{}", serde_json::to_string_pretty(&items)?);
            }
            ApprovalCmd::Approve {
                approval_id,
                version,
            } => {
                let item = client.resolve_approval(approval_id, true, version).await?;
                println!("{}", serde_json::to_string_pretty(&item)?);
            }
            ApprovalCmd::Reject {
                approval_id,
                version,
            } => {
                let item = client.resolve_approval(approval_id, false, version).await?;
                println!("{}", serde_json::to_string_pretty(&item)?);
            }
        },
        Commands::Events { since, count } => {
            let mut seen = 0usize;
            client
                .stream_events(since, |ev| {
                    if let Ok(line) = serde_json::to_string(&ev) {
                        println!("{line}");
                    }
                    seen += 1;
                    count.map(|max| seen < max).unwrap_or(true)
                })
                .await?;
        }
        Commands::Evolve {
            action,
            idea,
            server,
            agent,
            launch,
        } => match action {
            Some(EvolveCmd::SandboxTrial {
                candidate_daemon,
                source_data_dir,
                health_timeout_secs,
            }) => {
                let msg = run_evolve_sandbox_trial(
                    candidate_daemon,
                    source_data_dir,
                    health_timeout_secs,
                )
                .await?;
                println!("{msg}");
            }
            Some(EvolveCmd::Trial { candidate_bin, arg }) => {
                use anyhow::Context as _;
                let output = std::process::Command::new(&candidate_bin)
                    .args(&arg)
                    .output()
                    .with_context(|| format!("spawning {}", candidate_bin.display()))?;
                if output.status.success() {
                    print!("{}", String::from_utf8_lossy(&output.stdout));
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    anyhow::bail!(
                        "trial build exited with {:?}; captured stderr for Self-Improve feedback:\n{}",
                        output.status.code(),
                        stderr
                    );
                }
            }
            None => {
                let idea = idea.ok_or_else(|| {
                    anyhow::anyhow!(
                        "provide an improvement idea (`tmate evolve \"<idea>\"`) or a subcommand (`trial` / `sandbox-trial`)"
                    )
                })?;
                if launch {
                    let launched = client
                        .launch_self_evolve(idea, agent.into(), server)
                        .await?;
                    println!("{}", serde_json::to_string_pretty(&launched)?);
                } else {
                    let plan = client.plan_self_evolve(idea, agent.into(), server).await?;
                    println!("{}", serde_json::to_string_pretty(&plan)?);
                }
            }
        },
        Commands::Token => {
            let (token, mesh_addr) = client.create_join_token().await?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "token": token, "mesh_addr": mesh_addr })
                    )?
                );
            } else {
                println!("Join command for another server:");
                println!("  tmate join {mesh_addr} --token {token}");
            }
        }
        Commands::Join { peer_addr, token } => {
            let msg = client.join_peer(peer_addr, token).await?;
            println!("{msg}");
        }
        Commands::Sync => {
            let report = client.sync_mesh_now().await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Commands::Compat { action } => match action {
            CompatCmd::Ls => {
                let report = client.list_incompatible_entities().await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "Local daemon: v{} (protocol v{}, supported v{}..=v{})",
                        report.local_app_version,
                        report.local_protocol_version,
                        report.min_supported_protocol,
                        report.local_protocol_version
                    );
                    if report.total_count() == 0 {
                        println!("All peers and local runners are compatible.");
                    } else {
                        if !report.peers.is_empty() {
                            println!("Incompatible Mesh peers ({}):", report.peers.len());
                            for p in &report.peers {
                                println!(
                                    "  peer={} status=NeedsUpdate addr={} proto=v{} app={} ({})",
                                    p.display_name,
                                    p.mesh_addr,
                                    p.protocol_version,
                                    if p.app_version.is_empty() {
                                        "unknown"
                                    } else {
                                        &p.app_version
                                    },
                                    p.reason
                                );
                            }
                        }
                        if !report.runners.is_empty() {
                            println!("Incompatible local runners ({}):", report.runners.len());
                            for r in &report.runners {
                                println!(
                                    "  runner={} pane={} pid={} proto=v{} app={} ({})",
                                    r.runner_id,
                                    r.pane_id,
                                    r.pid,
                                    r.protocol_version,
                                    if r.app_version.is_empty() {
                                        "unknown"
                                    } else {
                                        &r.app_version
                                    },
                                    r.reason
                                );
                            }
                        }
                    }
                }
            }
            CompatCmd::Cleanup { all, runner, peer } => {
                if all {
                    let report = client.list_incompatible_entities().await?;
                    let mut cleaned = 0usize;
                    for r in report.runners {
                        match client.cleanup_incompatible_runner(r.pane_id).await {
                            Ok(msg) => {
                                println!("{msg}");
                                cleaned += 1;
                            }
                            Err(e) => eprintln!("failed to clean runner: {e}"),
                        }
                    }
                    for p in report.peers {
                        match client.forget_incompatible_peer(p.node_id).await {
                            Ok(msg) => {
                                println!("{msg}");
                                cleaned += 1;
                            }
                            Err(e) => eprintln!("failed to forget peer: {e}"),
                        }
                    }
                    if cleaned == 0 {
                        println!("No incompatible entities to clean up.");
                    }
                } else {
                    if let Some(sid) = runner {
                        let msg = client.cleanup_incompatible_runner(sid).await?;
                        println!("{msg}");
                    }
                    if let Some(nid) = peer {
                        let msg = client.forget_incompatible_peer(nid).await?;
                        println!("{msg}");
                    }
                }
            }
        },
        Commands::Audit { limit, filter } => {
            let mut entries = client.list_audit_log(limit).await?;
            if let Some(q) = filter.as_deref().map(|s| s.trim().to_ascii_lowercase())
                && !q.is_empty()
            {
                entries.retain(|e| {
                    e.action.to_ascii_lowercase().contains(&q)
                        || e.actor.to_ascii_lowercase().contains(&q)
                        || e.target.to_ascii_lowercase().contains(&q)
                        || e.detail.to_ascii_lowercase().contains(&q)
                });
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else {
                for e in entries {
                    println!(
                        "{}  {:<28} actor={:<12} target={:<20} {}",
                        e.timestamp.format("%Y-%m-%d %H:%M:%S"),
                        e.action,
                        e.actor,
                        e.target,
                        e.detail
                    );
                }
            }
        }
        Commands::Daemon { action } => match action {
            DaemonCmd::Stop => {
                let msg = client.stop_local_daemon().await?;
                println!("{msg}");
            }
            DaemonCmd::Restart { server } => {
                let remote = server
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
                if let Some(target) = remote {
                    match client.control_restart_server(target.to_string()).await? {
                        tmate_protocol::l0::L0Response::RestartResult {
                            target,
                            restarted,
                            method,
                            mode,
                            pid,
                            app_version,
                            message,
                        } => {
                            if cli.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&serde_json::json!({
                                        "target": target,
                                        "restarted": restarted,
                                        "method": method,
                                        "mode": mode,
                                        "pid": pid,
                                        "app_version": app_version,
                                        "message": message,
                                    }))?
                                );
                            } else {
                                println!(
                                    "{target}: {} ({method}/{mode}) — {message}",
                                    if restarted { "restarted" } else { "failed" }
                                );
                            }
                            if !restarted {
                                anyhow::bail!("failed to restart daemon on '{target}': {message}");
                            }
                        }
                        tmate_protocol::l0::L0Response::Error { code, message } => {
                            anyhow::bail!("daemon restart failed ({code}): {message}");
                        }
                        other => {
                            anyhow::bail!("unexpected L0 response to ControlRestart: {other:?}");
                        }
                    }
                } else {
                    let info = client.restart_local_daemon().await?;
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "target": "local",
                                "restarted": true,
                                "app_version": info.app_version,
                                "pid": info.pid,
                                "protocol_version": info.protocol_version,
                            }))?
                        );
                    } else {
                        println!(
                            "tmated restarted: v{} (pid {}, protocol v{})",
                            info.app_version, info.pid, info.protocol_version
                        );
                    }
                    if let Ok(incompat) = client.list_incompatible_entities().await
                        && !incompat.runners.is_empty()
                    {
                        eprintln!(
                            "Note: {} incompatible runner(s) detected (run 'tmate compat ls' to inspect).",
                            incompat.runners.len()
                        );
                    }
                }
            }
        },
        Commands::Team { action } => match action {
            TeamCmd::Ls => {
                let teams = client.list_teams().await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&teams)?);
                } else if teams.is_empty() {
                    println!("No teams yet. Create one with `tmate team create <name>`.");
                } else {
                    let (local_slug, local_node_id, servers) = fetch_address_context(&client).await;
                    let sessions = client.list_panes().await.unwrap_or_default();
                    for t in teams {
                        println!("{}\t{}\t({} member(s))", t.id, t.name, t.members.len());
                        for m in &t.members {
                            println!(
                                "{}",
                                format_team_member_line(
                                    m,
                                    &sessions,
                                    &local_slug,
                                    &local_node_id,
                                    &servers,
                                )
                            );
                        }
                    }
                }
            }
            TeamCmd::Create { name, description } => {
                let team = client.create_team(name, description, Vec::new()).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&team)?);
                } else {
                    println!("Created team {} ({})", team.name, team.id);
                }
            }
            TeamCmd::Delete { team_id } => {
                let msg = client.delete_team(team_id).await?;
                println!("{msg}");
            }
            TeamCmd::AddMember {
                team_id,
                workspace_id,
                server_id,
                alias,
                role,
            } => {
                let member = tmate_domain::TeamMember {
                    id: new_id("tm"),
                    server_id,
                    workspace_id,
                    alias,
                    role_label: role,
                    ..Default::default()
                };
                let team = client.add_team_member(team_id, member).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&team)?);
                } else {
                    println!(
                        "Team '{}' now has {} member(s)",
                        team.name,
                        team.members.len()
                    );
                }
            }
            TeamCmd::RemoveMember {
                team_id,
                workspace_id,
            } => {
                let team = client.remove_team_member(team_id, workspace_id).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&team)?);
                } else {
                    println!(
                        "Team '{}' now has {} member(s)",
                        team.name,
                        team.members.len()
                    );
                }
            }
            TeamCmd::Send { team_id, message } => {
                let msg = client
                    .send_team_message(team_id, message, Vec::new(), None, None, 0)
                    .await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&msg)?);
                } else {
                    let (local_slug, local_node_id, servers) = fetch_address_context(&client).await;
                    let sessions = client.list_panes().await.unwrap_or_default();
                    println!("Sent {} ({} dispatch(es))", msg.id, msg.dispatches.len());
                    for d in &msg.dispatches {
                        let target_label = format_dispatch_pane_label(
                            &d.resolved_pane_id,
                            &d.resolved_server_id,
                            &sessions,
                            &local_slug,
                            &local_node_id,
                            &servers,
                        );
                        println!("  -> {} status={:?}", target_label, d.status);
                    }
                }
            }
            TeamCmd::Post {
                message,
                team_id,
                alias,
                hop_depth,
                dispatch,
                decision,
                reply_to,
                dispatch_id,
            } => {
                let resolved_team_id = team_id
                    .or_else(|| std::env::var("TMATE_TEAM_ID").ok())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!("missing --team-id (or TMATE_TEAM_ID environment variable)")
                    })?;
                let server_id = std::env::var("TMATE_SERVER_ID").unwrap_or_else(|_| "local".into());
                let pane_id = std::env::var("TMATE_PANE_ID").unwrap_or_default();
                let resolved_alias = alias
                    .or_else(|| std::env::var("TMATE_TEAM_ALIAS").ok())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "agent".into());
                let author = tmate_domain::TeamMessageAuthor::Member {
                    server_id,
                    pane_id,
                    label: resolved_alias,
                };
                let effective_hop = if hop_depth > 0 {
                    hop_depth
                } else {
                    std::env::var("TMATE_TEAM_HOP_DEPTH")
                        .ok()
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(0)
                        + 1
                };
                let reply_to = reply_to.filter(|s| !s.trim().is_empty());
                let dispatch_id = dispatch_id.filter(|s| !s.trim().is_empty());
                if dispatch && dispatch_id.is_some() {
                    anyhow::bail!("--dispatch-id only applies to reports; drop --dispatch");
                }
                let msg = if dispatch {
                    client
                        .dispatch_team_message(
                            resolved_team_id,
                            message,
                            author,
                            reply_to,
                            effective_hop,
                        )
                        .await?
                } else {
                    client
                        .post_team_report(
                            resolved_team_id,
                            message,
                            author,
                            reply_to,
                            dispatch_id,
                            effective_hop,
                            if decision {
                                tmate_domain::TeamPostIntent::Decision
                            } else {
                                tmate_domain::TeamPostIntent::Report
                            },
                        )
                        .await?
                };
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&msg)?);
                } else if msg.intent == Some(tmate_domain::TeamPostIntent::Decision) {
                    println!(
                        "Posted decision request {} (waiting on a Needs You card inside this pane; the answer returns here as a report)",
                        msg.id
                    );
                } else if msg.is_report() && msg.report_recipients.is_empty() {
                    println!(
                        "Posted report {} to chat only: NOT delivered to anyone (no @mention and no verifiable request to reply to; repost with @member or --reply-to)",
                        msg.id
                    );
                } else if msg.is_report() {
                    println!(
                        "Posted report {} ({} recipient(s), no terminal input)",
                        msg.id,
                        msg.report_recipients.len()
                    );
                } else if msg.hop_depth >= 3
                    && !msg.mentions.is_empty()
                    && msg.dispatches.is_empty()
                {
                    println!(
                        "Posted {} (hop guard triggered at {}/3; 0 dispatches)",
                        msg.id, msg.hop_depth
                    );
                } else {
                    println!(
                        "Posted {} (hop {}, {} dispatch(es))",
                        msg.id,
                        msg.hop_depth,
                        msg.dispatches.len()
                    );
                }
            }
            TeamCmd::Inbox { wait, pane_id } => {
                let pane_id = pane_id
                    .or_else(|| std::env::var("TMATE_PANE_ID").ok())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!("missing --pane-id (or TMATE_PANE_ID environment variable)")
                    })?;
                let wait_ms = (wait > 0).then(|| wait.min(600) * 1000);
                let reports = client.take_team_reports(pane_id, wait_ms).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&reports)?);
                } else if reports.is_empty() {
                    println!("No pending Team reports");
                } else {
                    for r in reports {
                        let who = match &r.author {
                            tmate_domain::TeamMessageAuthor::User => "You".to_string(),
                            tmate_domain::TeamMessageAuthor::Member { label, .. } => label.clone(),
                            tmate_domain::TeamMessageAuthor::System => "System".to_string(),
                        };
                        println!("[{}] {}: {}", r.message_id, who, r.body);
                    }
                }
            }
            TeamCmd::Messages { team_id, limit } => {
                let msgs = client
                    .list_team_messages(team_id, Some(limit), None)
                    .await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&msgs)?);
                } else {
                    let (local_slug, local_node_id, servers) = fetch_address_context(&client).await;
                    let sessions = client.list_panes().await.unwrap_or_default();
                    for m in msgs {
                        let who = match &m.author {
                            tmate_domain::TeamMessageAuthor::User => "You".to_string(),
                            tmate_domain::TeamMessageAuthor::Member { label, .. } => {
                                format!("@{label}")
                            }
                            tmate_domain::TeamMessageAuthor::System => "System".to_string(),
                        };
                        println!("[{}] {}: {}", m.id, who, m.body);
                        for d in &m.dispatches {
                            let target_label = format_dispatch_pane_label(
                                &d.resolved_pane_id,
                                &d.resolved_server_id,
                                &sessions,
                                &local_slug,
                                &local_node_id,
                                &servers,
                            );
                            println!("    dispatch {} ({}) [{:?}]", d.id, target_label, d.status);
                            if !d.output_excerpt.is_empty() {
                                for line in d.output_excerpt.lines().take(5) {
                                    println!("      | {line}");
                                }
                            }
                        }
                    }
                }
            }
            TeamCmd::Cancel {
                dispatch_id,
                interrupt,
            } => {
                let d = client.cancel_dispatch(dispatch_id, interrupt).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&d)?);
                } else {
                    println!("Dispatch {} -> {:?}", d.id, d.status);
                }
            }
        },
    }

    Ok(())
}

async fn fetch_address_context(
    client: &tmate_client::TmateClient,
) -> (String, String, Vec<tmate_domain::ServerRecord>) {
    let status = client.status().await.ok();
    let servers = client.list_servers().await.unwrap_or_default();
    let local_node_id = status
        .as_ref()
        .map(|s| s.node_id.clone())
        .unwrap_or_default();
    let local_slug = status
        .as_ref()
        .map(|s| s.server_slug.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            servers
                .iter()
                .find(|s| s.id == "local")
                .map(|s| tmate_domain::default_local_server_slug(&s.capabilities.hostname))
        })
        .unwrap_or_else(|| "local".to_string());
    (local_slug, local_node_id, servers)
}

fn format_pane_display_addr(
    s: &tmate_domain::PaneRecord,
    all_panes: &[tmate_domain::PaneRecord],
    local_slug: &str,
    local_node_id: &str,
    servers: &[tmate_domain::ServerRecord],
) -> String {
    let is_split = all_panes
        .iter()
        .filter(|other| {
            other.status.is_live()
                && other.workspace_key() == s.workspace_key()
                && other.tab_num == s.tab_num
        })
        .count()
        > 1;
    let display_srv =
        tmate_domain::format_display_server_id(&s.server_id, local_slug, local_node_id, servers);
    s.display_addr_with_server(&display_srv, is_split)
        .to_string()
}

fn format_dispatch_pane_label(
    pane_id: &str,
    server_id: &str,
    sessions: &[tmate_domain::PaneRecord],
    local_slug: &str,
    local_node_id: &str,
    servers: &[tmate_domain::ServerRecord],
) -> String {
    if let Some(sess) = sessions.iter().find(|s| s.id == pane_id) {
        return format_pane_display_addr(sess, sessions, local_slug, local_node_id, servers);
    }
    let display_srv =
        tmate_domain::format_display_server_id(server_id, local_slug, local_node_id, servers);
    format!("{pane_id} [{display_srv}]")
}

/// Format a single `tmate team ls` member line showing its hierarchical pane address
/// (e.g. `bmg-dev/w1/t2/p1` or `<local-slug>/w1/t1`) instead of `[server:ws-…]`.
fn format_team_member_line(
    member: &tmate_domain::TeamMember,
    sessions: &[tmate_domain::PaneRecord],
    local_slug: &str,
    local_node_id: &str,
    servers: &[tmate_domain::ServerRecord],
) -> String {
    let matched_session = member
        .pane_id
        .as_deref()
        .filter(|sid| !sid.is_empty())
        .and_then(|sid| sessions.iter().find(|s| s.id == sid))
        .or_else(|| {
            sessions.iter().find(|s| {
                s.workspace_key() == member.workspace_id
                    && tmate_domain::server_id_matches_target(
                        &s.server_id,
                        &member.server_id,
                        local_slug,
                        local_node_id,
                        servers,
                    )
            })
        });
    let target_label = if let Some(sess) = matched_session {
        let display_srv = tmate_domain::format_display_server_id(
            &sess.server_id,
            local_slug,
            local_node_id,
            servers,
        );
        tmate_domain::TargetAddr::pane(
            display_srv,
            sess.workspace_num.max(1),
            sess.tab_num.max(1),
            sess.pane_num.max(1),
        )
        .to_string()
    } else {
        let display_srv = tmate_domain::format_display_server_id(
            &member.server_id,
            local_slug,
            local_node_id,
            servers,
        );
        format!("{display_srv}:{}", member.workspace_id)
    };
    let alias = if member.alias.is_empty() {
        target_label.as_str()
    } else {
        member.alias.as_str()
    };
    format!("  - @{alias}  [{target_label}]")
}

/// Pure resolver for `resolve_target_pane` so address matching (slug + legacy node-id)
/// can be unit-tested without a live daemon.
fn resolve_target_from_list(
    target: &str,
    sessions: &[tmate_domain::PaneRecord],
    local_slug: &str,
    local_node_id: &str,
    servers: &[tmate_domain::ServerRecord],
) -> anyhow::Result<String> {
    if !target.contains('/') {
        return Ok(target.to_string());
    }
    let parsed: tmate_domain::TargetAddr = target
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid target address '{target}': {e}"))?;
    let matches: Vec<_> = sessions
        .iter()
        .filter(|s| {
            if !tmate_domain::server_id_matches_target(
                &s.server_id,
                &parsed.server_id,
                local_slug,
                local_node_id,
                servers,
            ) {
                return false;
            }
            if let Some(w) = parsed.workspace_num
                && s.workspace_num != w
            {
                return false;
            }
            if let Some(t) = parsed.tab_num
                && s.tab_num != t
            {
                return false;
            }
            if let Some(p) = parsed.pane_num
                && s.pane_num != p
            {
                return false;
            }
            true
        })
        .collect();
    let live_matches: Vec<_> = matches
        .iter()
        .copied()
        .filter(|s| s.status.is_live())
        .collect();
    let effective = if !live_matches.is_empty() {
        live_matches
    } else {
        matches
    };
    match effective.len() {
        1 => Ok(effective[0].id.clone()),
        0 => anyhow::bail!("no pane matches target address '{target}'"),
        n => anyhow::bail!(
            "target address '{target}' is ambiguous ({n} panes matched); specify /tY/pZ"
        ),
    }
}

fn current_pane_id() -> Option<String> {
    std::env::var("TMATE_PANE_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Default)]
struct ChildWaitRow {
    pane_id: String,
    task_title: String,
    dispatch_id: Option<String>,
    status: String,
    output_excerpt: String,
    blocked: Option<String>,
    done: bool,
    /// The child's launch task reached a terminal state (not just an exited pane).
    task_finished: bool,
    /// Live child opened with `close_when_done`.
    close_when_done: bool,
}

impl ChildWaitRow {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "pane_id": self.pane_id,
            "task_title": self.task_title,
            "dispatch_id": self.dispatch_id,
            "status": self.status,
            "output_excerpt": self.output_excerpt,
            "blocked": self.blocked,
            "done": self.done,
        })
    }
}

fn child_wait_rows(
    parent: &str,
    panes: &[tmate_domain::PaneRecord],
    dispatches: &[tmate_domain::Dispatch],
) -> Vec<ChildWaitRow> {
    use tmate_domain::PaneStatus;
    panes
        .iter()
        .filter_map(|p| {
            let s = p.spawn.as_ref().filter(|s| s.parent_pane_id == parent)?;
            let d = s
                .launch_dispatch_id
                .as_deref()
                .and_then(|id| dispatches.iter().find(|d| d.id == id));
            let exited = !p.status.is_live() && p.status != PaneStatus::UnknownOffline;
            let terminal = d.is_some_and(|d| d.status.is_terminal());
            let done = terminal || exited;
            let status = match d {
                Some(d) if terminal || !exited => serde_json::to_value(d.status)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
                _ if exited => "exited".into(),
                _ if p.status == PaneStatus::UnknownOffline => "offline".into(),
                _ => "running".into(),
            };
            // Same rule as `tmate_await_children`: the task's blocked reason, else the pane's.
            let pane_blocked = match p.status {
                PaneStatus::NeedsApproval => Some(
                    p.active_tool
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map_or_else(
                            || "needs_approval".to_string(),
                            |t| format!("needs_approval: {t}"),
                        ),
                ),
                PaneStatus::WaitingCredential => Some("waiting_credential".to_string()),
                _ => None,
            };
            Some(ChildWaitRow {
                pane_id: p.id.clone(),
                task_title: s.task_title.clone(),
                dispatch_id: s.launch_dispatch_id.clone(),
                status,
                output_excerpt: d.map(|d| d.output_excerpt.clone()).unwrap_or_default(),
                blocked: if done {
                    None
                } else {
                    d.and_then(|d| d.blocked_reason.clone()).or(pane_blocked)
                },
                done,
                task_finished: terminal,
                close_when_done: s.close_when_done && p.status.is_live(),
            })
        })
        .collect()
}

/// Launch dispatch ids of `parent`'s children, for a point lookup that is not subject to the
/// daemon's recent-dispatch list cap.
fn child_launch_dispatch_ids(parent: &str, panes: &[tmate_domain::PaneRecord]) -> Vec<String> {
    panes
        .iter()
        .filter_map(|p| p.spawn.as_ref().filter(|s| s.parent_pane_id == parent))
        .filter_map(|s| s.launch_dispatch_id.clone())
        .collect()
}

/// `tmate wait --children` decision for one snapshot (same semantics as a first
/// `tmate_await_children` call): `all` returns once every child is done — a live child without
/// a task is done only when it exits; `any` returns every child that is done or blocked, including
/// those already done or blocked when the call started. `None` keeps waiting.
fn children_wait_ready(all: bool, rows: &[ChildWaitRow]) -> Option<Vec<ChildWaitRow>> {
    if rows.is_empty() {
        return Some(Vec::new());
    }
    if all {
        return rows.iter().all(|r| r.done).then(|| rows.to_vec());
    }
    let notable: Vec<ChildWaitRow> = rows
        .iter()
        .filter(|r| r.done || r.blocked.is_some())
        .cloned()
        .collect();
    (!notable.is_empty()).then_some(notable)
}

/// Text output of `tmate wait --children`: one row per child followed by its result excerpt, so
/// the result is delivered before any `close_when_done` child is closed.
fn format_child_wait_text(timed_out: bool, rows: &[ChildWaitRow]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if timed_out {
        out.push_str("(timed out)\n");
    }
    for r in rows {
        let _ = writeln!(
            out,
            "{:<20} {:<12} {:<28} {}",
            r.pane_id,
            r.status,
            r.blocked.as_deref().unwrap_or(""),
            r.task_title
        );
        for line in r.output_excerpt.lines() {
            let _ = writeln!(out, "    {line}");
        }
    }
    out
}

/// Children to close after their result was printed: `close_when_done` and their own launch
/// task finished (an exited child is already closed).
fn children_to_close_after_delivery(rows: &[ChildWaitRow]) -> Vec<String> {
    rows.iter()
        .filter(|r| r.close_when_done && r.task_finished && r.dispatch_id.is_some())
        .map(|r| r.pane_id.clone())
        .collect()
}

/// `tmate wait --children`: re-evaluates the children on every daemon pane/dispatch event (the
/// existing L1 subscription stream, so a child without a task that exits wakes the wait too; no
/// polling). `any` returns every child that is done or blocked.
async fn wait_for_children(
    client: &tmate_client::TmateClient,
    parent: &str,
    all: bool,
    timeout: Option<u32>,
) -> anyhow::Result<(bool, Vec<ChildWaitRow>)> {
    use tmate_client::SubscriptionMessage;
    let secs = timeout.unwrap_or(60).clamp(1, 600);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(u64::from(secs));
    let snapshot = || async {
        let panes = client.list_panes().await?;
        let dispatches = client
            .get_dispatches(child_launch_dispatch_ids(parent, &panes))
            .await?;
        anyhow::Ok(child_wait_rows(parent, &panes, &dispatches))
    };
    // Subscribe BEFORE the first snapshot so no change in between is missed.
    let status = client.status().await?;
    let mut sub = client
        .subscribe(
            status.current_revision,
            Some(status.instance_id.clone()),
            Vec::new(),
        )
        .await?;
    let mut rows = snapshot().await?;
    loop {
        if let Some(ready) = children_wait_ready(all, &rows) {
            return Ok((false, ready));
        }
        let ids: Vec<&str> = rows
            .iter()
            .flat_map(|r| std::iter::once(r.pane_id.as_str()).chain(r.dispatch_id.as_deref()))
            .collect();
        // A child's launch dispatch may be created after this snapshot.
        let awaiting_launch = rows.iter().any(|r| r.dispatch_id.is_none() && !r.done);
        loop {
            let msg = tokio::select! {
                m = sub.next() => m,
                _ = tokio::time::sleep_until(deadline) => return Ok((true, snapshot().await?)),
            };
            match msg {
                Some(SubscriptionMessage::Event(ev))
                    if ids.contains(&ev.entity_id.as_str())
                        || ev.event_type.starts_with("pane.created")
                        || (awaiting_launch && ev.event_type.starts_with("dispatch.")) =>
                {
                    break;
                }
                Some(SubscriptionMessage::Resync { .. }) => break,
                Some(SubscriptionMessage::ProtocolMismatch { message, .. })
                | Some(SubscriptionMessage::Error { message, .. }) => {
                    anyhow::bail!("event stream failed: {message}")
                }
                None => anyhow::bail!("event stream closed"),
                Some(_) => {}
            }
        }
        rows = snapshot().await?;
    }
}

/// Resolve either a hierarchical address (`server_id/wX/tY[/pZ]`) or a raw `PaneId`
/// to the concrete `PaneId` for terminal read/write/stop operations.
async fn resolve_target_pane(
    client: &tmate_client::TmateClient,
    target: &str,
) -> anyhow::Result<String> {
    if !target.contains('/') {
        return Ok(target.to_string());
    }
    let (local_slug, local_node_id, servers) = fetch_address_context(client).await;
    let sessions = client.list_panes().await?;
    resolve_target_from_list(target, &sessions, &local_slug, &local_node_id, &servers)
}

async fn run_evolve_sandbox_trial(
    candidate_daemon: PathBuf,
    source_data_dir: Option<PathBuf>,
    health_timeout_secs: u64,
) -> anyhow::Result<String> {
    use anyhow::Context as _;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir()?;
    let sb_data = tmp.path().join("data");
    let sb_cfg = tmp.path().join("config");
    std::fs::create_dir_all(&sb_data)?;
    std::fs::create_dir_all(&sb_cfg)?;

    // Snapshot production DB into the isolated sandbox without linking `tmate-storage` into CLI:
    // ask the running `tmated` over IPC for a consistent WAL checkpoint backup; if no daemon is
    // running, copy `tmated.db` (+ `-wal`/`-shm` if present) as plain files.
    if let Some(src_dir) = source_data_dir {
        let src_db = src_dir.join("tmated.db");
        if src_db.is_file() {
            let dst_db = sb_data.join("tmated.db");
            let src_client = TmateClient::new(ClientOptions {
                ipc_endpoint: default_client_ipc_endpoint(&src_dir, false),
                data_dir: Some(src_dir.clone()),
                sandbox_mode: false,
                auto_spawn: false,
                daemon_binary: None,
            });
            if src_client.backup_database(&dst_db).await.is_err() {
                std::fs::copy(&src_db, &dst_db)?;
                for sidecar in ["tmated.db-wal", "tmated.db-shm"] {
                    let s = src_dir.join(sidecar);
                    if s.is_file() {
                        let _ = std::fs::copy(&s, sb_data.join(sidecar));
                    }
                }
            }
        }
    }

    let sb_ipc = default_client_ipc_endpoint(&sb_data, true);
    let trial_log_path = sb_data.join("sandbox-trial.log");
    let (trial_stdout, trial_stderr) = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&trial_log_path)
    {
        Ok(file) => match file.try_clone() {
            Ok(dup) => (Stdio::from(file), Stdio::from(dup)),
            Err(_) => (Stdio::from(file), Stdio::null()),
        },
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    let mut child = std::process::Command::new(&candidate_daemon)
        .arg("--sandbox")
        .arg("--data-dir")
        .arg(&sb_data)
        .arg("--config-dir")
        .arg(&sb_cfg)
        .arg("--ipc")
        .arg(&sb_ipc)
        .arg("--mesh-listen")
        .arg("127.0.0.1:0")
        .stdin(Stdio::null())
        .stdout(trial_stdout)
        .stderr(trial_stderr)
        .spawn()
        .with_context(|| format!("spawning sandbox candidate {}", candidate_daemon.display()))?;

    let sb_client = TmateClient::new(ClientOptions {
        ipc_endpoint: sb_ipc,
        data_dir: Some(sb_data),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let deadline = Instant::now() + Duration::from_secs(health_timeout_secs.max(1));
    let mut healthy: Option<String> = None;
    let mut fail_reason: Option<String> = None;
    while Instant::now() < deadline {
        if let Ok(Some(exit_status)) = child.try_wait() {
            fail_reason = Some(format!("candidate daemon exited early with {exit_status}"));
            break;
        }
        if let Ok(info) = sb_client.control_hello().await
            && info.pid == child.id()
        {
            healthy = Some(info.app_version);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    match healthy {
        Some(app_version) => {
            let st = sb_client.status().await.ok();
            let servers = sb_client.list_servers().await.unwrap_or_default();
            let panes = sb_client.list_panes().await.unwrap_or_default();
            let _ = sb_client.shutdown_daemon().await;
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
        None => {
            let err = fail_reason.unwrap_or_else(|| {
                format!(
                    "timed out waiting {}s for sandbox daemon IPC health",
                    health_timeout_secs.max(1)
                )
            });
            let _ = child.kill();
            let _ = child.wait();
            let stderr = std::fs::read_to_string(&trial_log_path)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            anyhow::bail!(
                "sandbox trial FAILED ({err}); captured output for Self-Improve feedback:\n{stderr}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upgrade_action(args: &[&str]) -> anyhow::Result<upgrade::UpgradeAction> {
        let cli = Cli::try_parse_from(["tmate", "upgrade"].iter().chain(args))?;
        match cli.cmd {
            Commands::Upgrade(a) => a.into_action(),
            other => panic!("expected upgrade, got {other:?}"),
        }
    }

    #[test]
    fn upgrade_command_parses_trigger_status_and_check_forms() {
        use upgrade::{UpgradeAction, UpgradeSourceArg};
        assert_eq!(
            upgrade_action(&[]).unwrap(),
            UpgradeAction::Trigger {
                server: None,
                source: UpgradeSourceArg::Auto,
                local_bin_dir: None,
                tag: None,
                dry_run: false,
            }
        );
        assert_eq!(
            upgrade_action(&[
                "bmg-dev",
                "--source",
                "local",
                "--local-bin-dir",
                "/b",
                "--tag",
                "v0.4.1",
                "--dry-run"
            ])
            .unwrap(),
            UpgradeAction::Trigger {
                server: Some("bmg-dev".into()),
                source: UpgradeSourceArg::Local,
                local_bin_dir: Some("/b".into()),
                tag: Some("v0.4.1".into()),
                dry_run: true,
            }
        );
        for args in [&["status", "bmg-dev"][..], &["--status", "bmg-dev"]] {
            assert_eq!(
                upgrade_action(args).unwrap(),
                UpgradeAction::Status {
                    server: Some("bmg-dev".into())
                }
            );
        }
        assert_eq!(
            upgrade_action(&["status"]).unwrap(),
            UpgradeAction::Status { server: None }
        );
        for args in [&["check", "--refresh"][..], &["--check", "--refresh"]] {
            assert_eq!(
                upgrade_action(args).unwrap(),
                UpgradeAction::Check { refresh: true }
            );
        }
    }

    #[test]
    fn upgrade_command_rejects_conflicting_flags() {
        for args in [
            &["--status", "--check"][..],
            &["--status", "--dry-run"],
            &["--check", "bmg-dev"],
            &["--check", "--tag", "v1"],
            &["--refresh"],
            &["--source", "nightly"],
            &["status", "--dry-run"],
            &["--source", "github", "--local-bin-dir", "/b"],
        ] {
            assert!(upgrade_action(args).is_err(), "{args:?} must be rejected");
        }
    }

    #[test]
    fn child_wait_rows_report_task_state_per_child() {
        use tmate_domain::{Dispatch, DispatchStatus, PaneRecord, PaneSpawn, PaneStatus};
        let child = |id: &str, parent: &str, status: PaneStatus, launch: Option<&str>| PaneRecord {
            id: id.into(),
            status,
            spawn: Some(Box::new(PaneSpawn {
                parent_pane_id: parent.into(),
                launch_dispatch_id: launch.map(str::to_string),
                task_title: format!("task {id}"),
                ..Default::default()
            })),
            ..Default::default()
        };
        let panes = vec![
            child("pane-a", "pane-p", PaneStatus::Running, Some("dsp-a")),
            child("pane-b", "pane-p", PaneStatus::Completed, Some("dsp-b")),
            child("pane-c", "pane-other", PaneStatus::Running, None),
            PaneRecord {
                id: "pane-p".into(),
                ..Default::default()
            },
        ];
        let dispatches = vec![
            Dispatch {
                id: "dsp-a".into(),
                status: DispatchStatus::Running,
                blocked_reason: Some("waiting_credential".into()),
                ..Default::default()
            },
            Dispatch {
                id: "dsp-b".into(),
                status: DispatchStatus::Running,
                blocked_reason: Some("needs_approval".into()),
                ..Default::default()
            },
        ];
        let rows = child_wait_rows("pane-p", &panes, &dispatches);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].status, "running");
        assert!(!rows[0].done);
        assert_eq!(rows[0].blocked.as_deref(), Some("waiting_credential"));
        assert_eq!(
            rows[1].status, "exited",
            "exited child with unfinished task"
        );
        assert!(rows[1].done);
        assert_eq!(rows[1].blocked, None);
    }

    fn wait_row(pane: &str, done: bool, dispatch: Option<&str>) -> ChildWaitRow {
        ChildWaitRow {
            pane_id: pane.into(),
            dispatch_id: dispatch.map(Into::into),
            done,
            task_finished: done && dispatch.is_some(),
            ..Default::default()
        }
    }

    #[test]
    fn children_wait_matches_mcp_semantics() {
        // `all`: a live child without a task keeps the wait open until it exits.
        let idle = wait_row("pane-a", false, None);
        let finished = wait_row("pane-b", true, Some("dsp-b"));
        let initial = vec![idle.clone(), finished.clone()];
        assert!(children_wait_ready(true, &initial).is_none());
        let exited = vec![wait_row("pane-a", true, None), finished.clone()];
        assert_eq!(children_wait_ready(true, &exited).unwrap().len(), 2);
        // `any`: a child already finished when the call starts is returned at once, not
        // swallowed as a baseline (like MCP's first call).
        let ready = children_wait_ready(false, &initial).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].pane_id, "pane-b");
        assert!(children_wait_ready(false, std::slice::from_ref(&idle)).is_none());
        let blocked = vec![ChildWaitRow {
            blocked: Some("needs_approval: bash".into()),
            ..idle.clone()
        }];
        assert_eq!(children_wait_ready(false, &blocked).unwrap().len(), 1);
        assert_eq!(children_wait_ready(false, &exited).unwrap().len(), 2);
        assert!(children_wait_ready(true, &[]).unwrap().is_empty());
    }

    #[test]
    fn child_wait_text_prints_each_result_excerpt() {
        let rows = vec![
            ChildWaitRow {
                status: "done".into(),
                task_title: "build".into(),
                output_excerpt: "RESULT line 1\nline 2".into(),
                ..wait_row("pane-a", true, Some("dsp-a"))
            },
            wait_row("pane-b", false, None),
        ];
        let text = format_child_wait_text(false, &rows);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("pane-a") && lines[0].ends_with("build"));
        assert_eq!(lines[1], "    RESULT line 1");
        assert_eq!(lines[2], "    line 2");
        assert!(lines[3].starts_with("pane-b"));
        assert_eq!(lines.len(), 4);
        assert!(format_child_wait_text(true, &[]).starts_with("(timed out)"));
    }

    #[test]
    fn child_wait_looks_up_launch_dispatches_by_id() {
        use tmate_domain::{PaneRecord, PaneSpawn};
        let child = |id: &str, parent: &str, launch: Option<&str>| PaneRecord {
            id: id.into(),
            spawn: Some(Box::new(PaneSpawn {
                parent_pane_id: parent.into(),
                launch_dispatch_id: launch.map(str::to_string),
                ..Default::default()
            })),
            ..Default::default()
        };
        let panes = vec![
            child("pane-a", "pane-p", Some("dsp-a")),
            child("pane-b", "pane-p", None),
            child("pane-c", "pane-other", Some("dsp-c")),
        ];
        assert_eq!(child_launch_dispatch_ids("pane-p", &panes), vec!["dsp-a"]);
    }

    #[test]
    fn close_when_done_only_closes_children_whose_launch_task_finished() {
        let rows = vec![
            ChildWaitRow {
                close_when_done: true,
                ..wait_row("pane-a", true, Some("dsp-a"))
            },
            // Exited without a task: nothing to close.
            ChildWaitRow {
                close_when_done: true,
                ..wait_row("pane-b", true, None)
            },
            ChildWaitRow {
                close_when_done: true,
                ..wait_row("pane-c", false, Some("dsp-c"))
            },
            wait_row("pane-d", true, Some("dsp-d")),
        ];
        assert_eq!(children_to_close_after_delivery(&rows), vec!["pane-a"]);
    }

    #[test]
    fn panes_command_parses_and_legacy_sessions_alias_is_removed() {
        let panes_cli = Cli::try_parse_from(["tmate", "panes", "ls"]).expect("tmate panes ls");
        assert!(matches!(
            panes_cli.cmd,
            Commands::Panes {
                action: PaneCmd::Ls
            }
        ));

        assert!(
            Cli::try_parse_from(["tmate", "sessions", "ls"]).is_err(),
            "v0.4.0 breaking rename removes legacy `tmate sessions` alias"
        );
    }

    #[test]
    fn resolve_target_accepts_local_slug_local_and_legacy_node_id() {
        let servers = vec![
            tmate_domain::ServerRecord {
                id: "local".to_string(),
                node_id: Some("node-2232e8d7d1ae".to_string()),
                ..Default::default()
            },
            tmate_domain::ServerRecord {
                id: "bmg-dev".to_string(),
                node_id: Some("node-remote9988".to_string()),
                ..Default::default()
            },
        ];
        let sessions = vec![
            tmate_domain::PaneRecord {
                id: "pane-local-1".to_string(),
                server_id: "local".to_string(),
                workspace_num: 2,
                tab_num: 1,
                pane_num: 1,
                ..Default::default()
            },
            tmate_domain::PaneRecord {
                id: "pane-remote-1".to_string(),
                server_id: "bmg-dev".to_string(),
                workspace_num: 1,
                tab_num: 2,
                pane_num: 1,
                ..Default::default()
            },
        ];

        for addr in ["majian-pc/w2/t1", "local/w2/t1", "node-2232e8d7d1ae/w2/t1"] {
            let resolved = resolve_target_from_list(
                addr,
                &sessions,
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers,
            )
            .expect(addr);
            assert_eq!(resolved, "pane-local-1");
        }

        for addr in ["bmg-dev/w1/t2/p1", "node-remote9988/w1/t2/p1"] {
            let resolved = resolve_target_from_list(
                addr,
                &sessions,
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers,
            )
            .expect(addr);
            assert_eq!(resolved, "pane-remote-1");
        }
    }

    #[test]
    fn resolve_target_prefers_live_pane_over_completed_pane() {
        let servers = vec![tmate_domain::ServerRecord {
            id: "local".to_string(),
            node_id: Some("node-2232e8d7d1ae".to_string()),
            ..Default::default()
        }];
        let panes = vec![
            tmate_domain::PaneRecord {
                id: "pane-old-completed".to_string(),
                server_id: "local".to_string(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                status: tmate_domain::PaneStatus::Completed,
                ..Default::default()
            },
            tmate_domain::PaneRecord {
                id: "pane-live".to_string(),
                server_id: "local".to_string(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                status: tmate_domain::PaneStatus::Running,
                ..Default::default()
            },
        ];

        // Live pane wins over Completed pane sharing the same reused t1 address.
        let resolved = resolve_target_from_list(
            "majian-pc/w1/t1",
            &panes,
            "majian-pc",
            "node-2232e8d7d1ae",
            &servers,
        )
        .expect("live pane should resolve without ambiguity");
        assert_eq!(resolved, "pane-live");

        // When only a Completed pane exists at an address, it still resolves.
        let completed_only = vec![panes[0].clone()];
        let resolved_hist = resolve_target_from_list(
            "majian-pc/w1/t1",
            &completed_only,
            "majian-pc",
            "node-2232e8d7d1ae",
            &servers,
        )
        .expect("single completed pane should still resolve");
        assert_eq!(resolved_hist, "pane-old-completed");
    }

    #[test]
    fn cli_help_and_hook_interface_enforce_canonical_pane_terminology() {
        use clap::CommandFactory;

        fn check_cmd(cmd: &mut clap::Command, path: &str, violations: &mut Vec<String>) {
            let help = cmd.render_long_help().to_string();
            for word in help
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
            {
                let lower = word.to_ascii_lowercase();
                if matches!(lower.as_str(), "session" | "sessions") {
                    violations.push(format!("{path}: banned word '{word}' in --help"));
                }
            }
            for sub in cmd.get_subcommands_mut() {
                let name = sub.get_name().to_string();
                check_cmd(sub, &format!("{path} {name}"), violations);
            }
        }

        let mut root = Cli::command();
        let mut violations = Vec::new();
        check_cmd(&mut root, "tmate", &mut violations);
        assert!(
            violations.is_empty(),
            "CLI --help must use canonical Pane terminology:\n{}",
            violations.join("\n")
        );

        let src = include_str!("main.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        for forbidden in ["X-Tmate-Session-Id", "session=", "runner={} session="] {
            assert!(
                !prod.contains(forbidden),
                "apps/cli/src/main.rs must not contain legacy '{forbidden}'"
            );
        }
    }

    #[test]
    fn team_ls_formats_member_pane_addresses_instead_of_ws_ids() {
        let servers = vec![
            tmate_domain::ServerRecord {
                id: "local".to_string(),
                node_id: Some("node-2232e8d7d1ae".to_string()),
                ..Default::default()
            },
            tmate_domain::ServerRecord {
                id: "bmg-dev".to_string(),
                node_id: Some("node-remote9988".to_string()),
                ..Default::default()
            },
        ];
        let sessions = vec![
            tmate_domain::PaneRecord {
                id: "pane-bmg-t2".to_string(),
                server_id: "bmg-dev".to_string(),
                workspace_id: "ws-bmg-1".to_string(),
                workspace_num: 1,
                tab_num: 2,
                pane_num: 1,
                ..Default::default()
            },
            tmate_domain::PaneRecord {
                id: "pane-local-t1".to_string(),
                server_id: "node-2232e8d7d1ae".to_string(),
                workspace_id: "ws-local-2".to_string(),
                workspace_num: 2,
                tab_num: 1,
                pane_num: 1,
                ..Default::default()
            },
        ];

        let remote_member = tmate_domain::TeamMember {
            server_id: "bmg-dev".to_string(),
            workspace_id: "ws-bmg-1".to_string(),
            pane_id: Some("pane-bmg-t2".to_string()),
            alias: "bmg-dev/t2".to_string(),
            ..Default::default()
        };
        assert_eq!(
            format_team_member_line(
                &remote_member,
                &sessions,
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "  - @bmg-dev/t2  [bmg-dev/w1/t2/p1]"
        );

        let local_member = tmate_domain::TeamMember {
            server_id: "node-2232e8d7d1ae".to_string(),
            workspace_id: "ws-local-2".to_string(),
            pane_id: Some("pane-local-t1".to_string()),
            alias: "local-dev".to_string(),
            ..Default::default()
        };
        assert_eq!(
            format_team_member_line(
                &local_member,
                &sessions,
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "  - @local-dev  [majian-pc/w2/t1/p1]"
        );
    }

    #[test]
    fn format_pane_display_addr_only_counts_live_panes_for_split() {
        let servers = vec![tmate_domain::ServerRecord {
            id: "local".to_string(),
            node_id: Some("node-2232e8d7d1ae".to_string()),
            ..Default::default()
        }];
        let old_completed = tmate_domain::PaneRecord {
            id: "pane-old".to_string(),
            workspace_id: "ws-1".to_string(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "node-2232e8d7d1ae".to_string(),
            status: tmate_domain::PaneStatus::Completed,
            ..Default::default()
        };
        let live_p1 = tmate_domain::PaneRecord {
            id: "pane-live-1".to_string(),
            workspace_id: "ws-1".to_string(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            server_id: "node-2232e8d7d1ae".to_string(),
            status: tmate_domain::PaneStatus::Running,
            ..Default::default()
        };
        let unsplit_panes = vec![old_completed.clone(), live_p1.clone()];
        assert_eq!(
            format_pane_display_addr(
                &live_p1,
                &unsplit_panes,
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "majian-pc/w1/t1",
            "completed pane in same tab must not make live pane appear split"
        );

        let live_p2 = tmate_domain::PaneRecord {
            id: "pane-live-2".to_string(),
            workspace_id: "ws-1".to_string(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 2,
            server_id: "node-2232e8d7d1ae".to_string(),
            status: tmate_domain::PaneStatus::Running,
            ..Default::default()
        };
        let split_panes = vec![old_completed, live_p1.clone(), live_p2.clone()];
        assert_eq!(
            format_pane_display_addr(
                &live_p1,
                &split_panes,
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "majian-pc/w1/t1/p1"
        );
        assert_eq!(
            format_pane_display_addr(
                &live_p2,
                &split_panes,
                "majian-pc",
                "node-2232e8d7d1ae",
                &servers
            ),
            "majian-pc/w1/t1/p2"
        );
    }

    #[test]
    fn resolve_target_from_list_prefers_idle_pane_over_completed_history() {
        let servers = vec![tmate_domain::ServerRecord {
            id: "local".to_string(),
            node_id: Some("node-2232e8d7d1ae".to_string()),
            server_slug: Some("majian-mobl".to_string()),
            display_name: "majian-mobl".to_string(),
            ..Default::default()
        }];
        let mk = |id: &str, status: tmate_domain::PaneStatus| tmate_domain::PaneRecord {
            id: id.to_string(),
            workspace_id: "ws-6".to_string(),
            workspace_num: 6,
            tab_num: 1,
            pane_num: 1,
            server_id: "node-2232e8d7d1ae".to_string(),
            status,
            ..Default::default()
        };
        let panes = vec![
            mk("pane-old-1", tmate_domain::PaneStatus::Completed),
            mk("pane-old-2", tmate_domain::PaneStatus::Completed),
            mk("pane-old-3", tmate_domain::PaneStatus::Failed),
            mk("pane-live-idle", tmate_domain::PaneStatus::Idle),
        ];
        let resolved = resolve_target_from_list(
            "majian-mobl/w6/t1",
            &panes,
            "majian-mobl",
            "node-2232e8d7d1ae",
            &servers,
        )
        .expect("idle pane must resolve uniquely without ambiguity");
        assert_eq!(resolved, "pane-live-idle");
    }

    #[test]
    fn explicit_ipc_without_data_dir_disables_auto_spawn() {
        let cli = Cli::try_parse_from([
            "tmate",
            "--ipc",
            r"\\.\pipe\tmated-sandbox-deadbeef",
            "status",
        ])
        .expect("parse cli");
        let opts = build_client_options(&cli);
        assert_eq!(opts.ipc_endpoint, r"\\.\pipe\tmated-sandbox-deadbeef");
        assert!(
            !opts.auto_spawn,
            "explicit --ipc without --data-dir must not auto-spawn against production data_dir"
        );

        let sandbox_cli = Cli::try_parse_from(["tmate", "--sandbox", "status"]).expect("parse");
        let sandbox_opts = build_client_options(&sandbox_cli);
        assert!(sandbox_opts.sandbox_mode);
        assert!(sandbox_opts.auto_spawn);
        assert!(
            sandbox_opts
                .data_dir
                .as_ref()
                .is_some_and(|d| d.file_name().and_then(|n| n.to_str()) == Some("tmate-sandbox"))
        );

        let default_cli = Cli::try_parse_from(["tmate", "status"]).expect("parse");
        let default_opts = build_client_options(&default_cli);
        assert!(!default_opts.sandbox_mode);
        assert!(default_opts.auto_spawn);
    }
}
