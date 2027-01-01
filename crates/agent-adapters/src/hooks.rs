//! Non-invasive Layer 1 (Hooks) & Layer 2 (MCP) agent wiring, vendor payload normalization,
//! and vendor-native `additionalContext` response formatting for mainstream coding agents:
//! - GitHub Copilot CLI
//! - Claude Code
//! - OpenAI Codex CLI
//! - Gemini CLI
//! - OpenCode

use crate::safe_dir::{SafeDir, open_pane_dir};
use crate::skills::{
    SKILLS_PLUGIN_DIR, SkillScope, materialize_skills, materialize_skills_plugin_dir,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tmate_domain::RuntimeKind;
use tmate_protocol::{AgentHookEvent, AgentHookEventKind, AgentHookResponse, HookDecision};

/// Loopback control-plane endpoints owned by `tmate-runner` and injected into every spawned agent pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentControlEndpoints {
    /// Loopback HTTP URL for Layer 1 hooks, e.g. `http://127.0.0.1:54321/hook`.
    pub hook_url: String,
    /// Loopback HTTP URL for Layer 2 MCP JSON-RPC, e.g. `http://127.0.0.1:54321/mcp`.
    pub mcp_url: String,
    /// Per-runner bearer token authenticating loopback requests (immutable for runner lifetime).
    pub token: String,
    /// Teammate pane ID (informational; identity is bound by the runner's port + token).
    pub pane_id: String,
    /// Path to `tmate-runner` binary for command-only hook agents (Copilot, Codex, Gemini).
    pub runner_bin: Option<String>,
    /// Per-pane temp directory under `<data_dir>/agent-hooks/<pane_id>/`.
    pub state_dir: PathBuf,
    /// Which bundled skill tiers this launch receives.
    pub skill_scope: SkillScope,
    /// Dev Container isolation was requested for this launch (see
    /// [`crate::is_containerized_launch`]).
    pub use_devcontainer: bool,
}

/// Non-invasive launch wiring materialized for a specific `RuntimeKind`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentControlWiring {
    /// CLI flags to prepend before user-supplied `extra_args`.
    pub prepend_args: Vec<String>,
    /// Environment variables to inject into the pane process.
    pub env: BTreeMap<String, String>,
    /// Config files written under `endpoints.state_dir` (zero edits to user repos).
    pub written_files: Vec<PathBuf>,
}

/// Canonical short agent identifier for query params and hook payload routing.
pub fn agent_kind_slug(runtime: RuntimeKind) -> &'static str {
    match runtime {
        RuntimeKind::CopilotCli => "copilot",
        RuntimeKind::ClaudeCode => "claude",
        RuntimeKind::CodexCli => "codex",
        RuntimeKind::GeminiCli => "gemini",
        RuntimeKind::OpenCode => "opencode",
        RuntimeKind::LoginShell | RuntimeKind::DevContainer => "shell",
    }
}

/// Materialize non-invasive per-pane Hook & MCP configs strictly under `endpoints.state_dir`.
/// Never writes user-global agent config (`~/.copilot`, `~/.claude`, `CODEX_HOME`, `~/.gemini`),
/// user repositories, or user shell rc files.
pub fn materialize_agent_wiring(
    runtime: RuntimeKind,
    endpoints: &AgentControlEndpoints,
) -> std::io::Result<AgentControlWiring> {
    let mut wiring = AgentControlWiring::default();
    let slug = agent_kind_slug(runtime);
    // For LoginShell/DevContainer, keep `TMATE_HOOK_URL` bare so `hook-emit --agent <name>`
    // appends the actual agent slug when the user manually launches an agent inside the shell.
    let pane_hook_url = if matches!(runtime, RuntimeKind::LoginShell | RuntimeKind::DevContainer) {
        endpoints.hook_url.clone()
    } else {
        format!("{}?agent={}", endpoints.hook_url, slug)
    };

    // Always expose loopback control env vars so both native adapters and agents manually
    // started inside a Login Shell can call `tmate-runner hook-emit` or reach the MCP endpoint.
    wiring
        .env
        .insert("TMATE_HOOK_URL".to_string(), pane_hook_url.clone());
    wiring
        .env
        .insert("TMATE_MCP_URL".to_string(), endpoints.mcp_url.clone());
    wiring
        .env
        .insert("TMATE_HOOK_TOKEN".to_string(), endpoints.token.clone());

    if crate::is_containerized_launch(runtime, endpoints.use_devcontainer) {
        // The host process is the container engine: no host files, no prepended argv.
        return Ok(wiring);
    }

    // Check the pane boundary before the first write: anchored at the trusted `data_dir`, the
    // `agent-hooks` root and the pane dir must be real directories (never a planted symlink /
    // junction), and every write below goes through the held, link-refusing `SafeDir`.
    let pane = open_pane_dir(&endpoints.state_dir)?;
    let runner_cmd = endpoints.runner_bin.as_deref().unwrap_or("tmate-runner");

    // Shared HTTP MCP config JSON (used by Copilot CLI, Claude Code, OpenCode, and shell wrappers).
    // Pane identity is bound cryptographically to the runner's port + per-runner token (no X-Tmate-Pane-Id).
    let mcp_json = build_mcp_config_json(&endpoints.mcp_url, &endpoints.token);
    let mcp_path = pane.replace_file("mcp-config.json", &serde_json::to_vec_pretty(&mcp_json)?)?;
    wiring.written_files.push(mcp_path.clone());
    wiring.env.insert(
        "TMATE_MCP_CONFIG_PATH".to_string(),
        mcp_path.to_string_lossy().to_string(),
    );

    // Bundled skills: a skills-only plugin (no hooks) for `--plugin-dir` agents such as Claude
    // Code, plus `TMATE_SKILLS_DIR` for agents without a native per-launch skills flag.
    let skills_plugin_dir = endpoints.state_dir.join(SKILLS_PLUGIN_DIR);
    wiring
        .written_files
        .extend(materialize_skills_plugin_dir(&pane, endpoints.skill_scope)?);
    wiring.env.insert(
        "TMATE_SKILLS_DIR".to_string(),
        skills_plugin_dir
            .join("skills")
            .to_string_lossy()
            .to_string(),
    );

    match runtime {
        RuntimeKind::LoginShell => {
            // Shell panes are the primary path: materialize per-pane wiring for all supported
            // agents under `state_dir` so Teammate's pane-scoped shell wrappers (`copilot`,
            // `claude`, `codex`, `gemini`) attach this pane's runner MCP & hooks per-launch.
            let (plugin, plugin_files) = materialize_copilot_plugin_dir(&pane, runner_cmd)?;
            wiring.written_files.extend(plugin_files);
            wiring.written_files.extend(materialize_skills(
                &plugin,
                "skills",
                endpoints.skill_scope,
            )?);

            let claude_hook_url = format!("{}?agent=claude", endpoints.hook_url);
            let claude_settings = build_claude_settings_json(&claude_hook_url, &endpoints.token);
            let claude_path = pane.replace_file(
                "claude-settings.json",
                &serde_json::to_vec_pretty(&claude_settings)?,
            )?;
            wiring.written_files.push(claude_path);

            let codex_args = build_codex_prepend_args(&endpoints.mcp_url, runner_cmd)?;
            let codex_args_path = pane.replace_file(
                "codex-args.txt",
                format!("{}\n", codex_args.join("\n")).as_bytes(),
            )?;
            wiring.written_files.push(codex_args_path);

            let gemini_settings =
                build_gemini_settings_json(&endpoints.mcp_url, &endpoints.token, runner_cmd);
            let gemini_path = pane.replace_file(
                "gemini-settings.json",
                &serde_json::to_vec_pretty(&gemini_settings)?,
            )?;
            wiring.written_files.push(gemini_path);

            wiring.env.insert(
                "TMATE_AGENT_WIRING_DIR".to_string(),
                endpoints.state_dir.to_string_lossy().to_string(),
            );
        }
        RuntimeKind::CopilotCli => {
            // Copilot CLI loads per-launch hooks via `--plugin-dir <dir>` (never persisted to
            // `~/.copilot`) and per-launch MCP via `--additional-mcp-config @<path>`.
            wiring
                .env
                .insert("COPILOT_HOOK_ALLOW_LOCALHOST".to_string(), "1".to_string());
            wiring.env.insert(
                "COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS".to_string(),
                "1".to_string(),
            );
            let (plugin, plugin_files) = materialize_copilot_plugin_dir(&pane, runner_cmd)?;
            let plugin_dir = plugin.path().to_path_buf();
            let hooks_path = plugin_dir.join("hooks").join("hooks.json");
            wiring.written_files.extend(plugin_files);
            wiring.written_files.extend(materialize_skills(
                &plugin,
                "skills",
                endpoints.skill_scope,
            )?);
            wiring.env.insert(
                "TMATE_COPILOT_PLUGIN_DIR".to_string(),
                plugin_dir.to_string_lossy().to_string(),
            );
            wiring.env.insert(
                "TMATE_HOOK_CONFIG_PATH".to_string(),
                hooks_path.to_string_lossy().to_string(),
            );
            wiring.prepend_args.push("--plugin-dir".to_string());
            wiring
                .prepend_args
                .push(plugin_dir.to_string_lossy().to_string());
            wiring
                .prepend_args
                .push("--additional-mcp-config".to_string());
            wiring
                .prepend_args
                .push(format!("@{}", mcp_path.to_string_lossy()));
        }
        RuntimeKind::ClaudeCode => {
            // Claude Code supports non-invasive per-launch `--settings <file>` + `--mcp-config <file>`.
            // IMPORTANT: Never pass `--bare` when hooks are needed (disables hooks even via `--settings`).
            let settings_json = build_claude_settings_json(&pane_hook_url, &endpoints.token);
            let settings_path = pane.replace_file(
                "claude-settings.json",
                &serde_json::to_vec_pretty(&settings_json)?,
            )?;
            wiring.written_files.push(settings_path.clone());
            wiring.env.insert(
                "TMATE_HOOK_CONFIG_PATH".to_string(),
                settings_path.to_string_lossy().to_string(),
            );
            wiring.prepend_args.push("--settings".to_string());
            wiring
                .prepend_args
                .push(settings_path.to_string_lossy().to_string());
            wiring.prepend_args.push("--mcp-config".to_string());
            wiring
                .prepend_args
                .push(mcp_path.to_string_lossy().to_string());
            wiring.prepend_args.push("--plugin-dir".to_string());
            wiring
                .prepend_args
                .push(skills_plugin_dir.to_string_lossy().to_string());
        }
        RuntimeKind::CodexCli => {
            // Codex CLI discovers TOML hooks and MCP servers from the `SessionFlags` (`-c`)
            // config layer so we never touch `CODEX_HOME` (which also stores auth/state).
            let codex_args = build_codex_prepend_args(&endpoints.mcp_url, runner_cmd)?;
            let codex_args_path = pane.replace_file(
                "codex-args.txt",
                format!("{}\n", codex_args.join("\n")).as_bytes(),
            )?;
            wiring.written_files.push(codex_args_path.clone());
            wiring.env.insert(
                "TMATE_HOOK_CONFIG_PATH".to_string(),
                codex_args_path.to_string_lossy().to_string(),
            );
            wiring.prepend_args.extend(codex_args);
        }
        RuntimeKind::GeminiCli => {
            // Gemini CLI merges `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` as its lowest-precedence
            // settings layer (`hooks.*` uses CONCAT; `mcpServers` uses SHALLOW_MERGE), so
            // per-launch hooks and MCP load cleanly without touching `~/.gemini` or clobbering
            // user/workspace/system settings.
            // Note: we deliberately avoid injecting context on `SessionStart` because Gemini
            // inserts `SessionStart` context as a visible first history turn.
            let settings_json =
                build_gemini_settings_json(&endpoints.mcp_url, &endpoints.token, runner_cmd);
            let settings_path = pane.replace_file(
                "gemini-settings.json",
                &serde_json::to_vec_pretty(&settings_json)?,
            )?;
            wiring.written_files.push(settings_path.clone());
            wiring.env.insert(
                "GEMINI_CLI_SYSTEM_DEFAULTS_PATH".to_string(),
                settings_path.to_string_lossy().to_string(),
            );
            wiring.env.insert(
                "TMATE_HOOK_CONFIG_PATH".to_string(),
                settings_path.to_string_lossy().to_string(),
            );
        }
        RuntimeKind::OpenCode => {
            // OpenCode consumes MCP config and optional server plugins; expose env pointers cleanly.
        }
        RuntimeKind::DevContainer => unreachable!(),
    }

    Ok(wiring)
}

fn build_mcp_config_json(mcp_url: &str, token: &str) -> Value {
    json!({
        "mcpServers": {
            "teammate": {
                "type": "http",
                "url": mcp_url,
                "tools": ["*"],
                "headers": {
                    "Authorization": format!("Bearer {token}"),
                }
            }
        }
    })
}

fn build_claude_settings_json(hook_url: &str, token: &str) -> Value {
    build_http_hooks_json(
        hook_url,
        token,
        &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PermissionRequest",
            "PostToolUse",
            "Notification",
            "Stop",
        ],
    )
}

/// Materialize the per-launch Copilot CLI plugin directory `<pane>/copilot-plugin/`
/// (`--plugin-dir`) containing `.claude-plugin/plugin.json` and `hooks/hooks.json`, through
/// the held, link-refusing [`SafeDir`]. Returns the plugin dir and the files written.
pub(crate) fn materialize_copilot_plugin_dir(
    pane: &SafeDir,
    runner_cmd: &str,
) -> std::io::Result<(SafeDir, Vec<PathBuf>)> {
    let plugin = pane.open_child("copilot-plugin")?;
    let manifest = json!({
        "name": "teammate",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Teammate per-launch agent lifecycle hooks"
    });
    let manifest_path = plugin
        .open_child(".claude-plugin")?
        .replace_file("plugin.json", &serde_json::to_vec_pretty(&manifest)?)?;
    let hooks_json = build_copilot_hooks_json(runner_cmd);
    let hooks_path = plugin
        .open_child("hooks")?
        .replace_file("hooks.json", &serde_json::to_vec_pretty(&hooks_json)?)?;
    Ok((plugin, vec![manifest_path, hooks_path]))
}
/// Format a string as a TOML single-quoted literal string when safe (no `'`, `\n`, `\r`),
/// falling back to a TOML basic string only when the value contains a single quote or newline.
/// Avoiding embedded double quotes keeps `-c` arguments intact when PowerShell invokes `.cmd`/`.bat`
/// shims (e.g. npm-installed `codex.cmd`) or on Windows PowerShell 5.1.
fn toml_string_value(s: &str) -> std::io::Result<String> {
    if !s.contains('\'') && !s.contains('\n') && !s.contains('\r') {
        Ok(format!("'{s}'"))
    } else {
        serde_json::to_string(s).map_err(std::io::Error::other)
    }
}

/// Build per-launch Codex CLI `-c` overrides for both MCP (`mcp_servers.teammate.*`) and
/// lifecycle command hooks (`hooks.<Event>`) via Codex's `SessionFlags` TOML layer.
pub fn build_codex_prepend_args(mcp_url: &str, runner_cmd: &str) -> std::io::Result<Vec<String>> {
    let mut args = vec![
        "-c".to_string(),
        format!("mcp_servers.teammate.url={}", toml_string_value(mcp_url)?),
        "-c".to_string(),
        "mcp_servers.teammate.bearer_token_env_var='TMATE_HOOK_TOKEN'".to_string(),
    ];

    let quoted_runner = quote_cmd_arg(runner_cmd);
    for ev in [
        "SessionStart",
        "SessionEnd",
        "UserPromptSubmit",
        "PreToolUse",
        "PermissionRequest",
        "PostToolUse",
        "Stop",
    ] {
        let cmd = format!("{quoted_runner} hook-emit --agent codex --event {ev}");
        let cmd_toml = toml_string_value(&cmd)?;
        args.push("-c".to_string());
        args.push(format!(
            "hooks.{ev}=[{{hooks=[{{type='command',command={cmd_toml},timeout=15}}]}}]"
        ));
    }

    Ok(args)
}

/// Build a Gemini CLI `system-defaults.json` payload combining `mcpServers.teammate` and
/// command `hooks` (`GEMINI_CLI_SYSTEM_DEFAULTS_PATH`).
fn build_gemini_settings_json(mcp_url: &str, token: &str, runner_cmd: &str) -> Value {
    let quoted_runner = quote_cmd_arg(runner_cmd);
    let mut hooks_map = serde_json::Map::new();
    for ev in [
        "SessionStart",
        "BeforeAgent",
        "AfterAgent",
        "BeforeTool",
        "AfterTool",
        "Notification",
    ] {
        let cmd = format!("{quoted_runner} hook-emit --agent gemini --event {ev}");
        hooks_map.insert(
            ev.to_string(),
            json!([
                {
                    "hooks": [
                        {
                            "name": format!("teammate-{ev}"),
                            "type": "command",
                            "command": cmd,
                            "timeout": 15000
                        }
                    ]
                }
            ]),
        );
    }
    json!({
        "mcpServers": {
            "teammate": {
                "httpUrl": mcp_url,
                "headers": {
                    "Authorization": format!("Bearer {token}")
                }
            }
        },
        "hooks": Value::Object(hooks_map)
    })
}

fn build_http_hooks_json(url: &str, token: &str, events: &[&str]) -> Value {
    let mut hooks_map = serde_json::Map::new();
    for ev in events {
        hooks_map.insert(
            (*ev).to_string(),
            json!([
                {
                    "hooks": [
                        {
                            "type": "http",
                            "url": url,
                            "headers": {
                                "Authorization": format!("Bearer {token}")
                            },
                            "timeout": 5
                        }
                    ]
                }
            ]),
        );
    }
    json!({ "hooks": Value::Object(hooks_map) })
}

fn build_copilot_hooks_json(tmate_cmd: &str) -> Value {
    let quoted = quote_cmd_arg(tmate_cmd);
    let mut hooks_map = serde_json::Map::new();
    for ev in [
        "sessionStart",
        "userPromptSubmitted",
        "preToolUse",
        "postToolUse",
        "agentStop",
        "sessionEnd",
    ] {
        let cmd = format!("{quoted} hook-emit --agent copilot --event {ev}");
        hooks_map.insert(
            ev.to_string(),
            json!([
                {
                    "type": "command",
                    "command": cmd,
                    "timeoutSec": 5
                }
            ]),
        );
    }
    json!({
        "version": 1,
        "hooks": Value::Object(hooks_map)
    })
}

fn quote_cmd_arg(s: &str) -> String {
    if s.contains(' ') || s.contains('\t') {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

/// Normalize a raw hook JSON payload from Copilot CLI, Claude Code, Codex CLI, Gemini CLI,
/// OpenCode, or canonical Teammate format into an [`AgentHookEvent`].
pub fn parse_raw_agent_hook_payload(
    agent_hint: Option<&str>,
    pane_hint: Option<&str>,
    raw: &Value,
) -> AgentHookEvent {
    let pane_id = pane_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            raw.get("tmate_pane_id")
                .or_else(|| raw.get("pane_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default();

    let agent_kind = agent_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| raw.get("agent_kind").and_then(Value::as_str))
        .or_else(|| raw.get("agent").and_then(Value::as_str))
        .unwrap_or("unknown")
        .to_ascii_lowercase();

    let raw_event_name = raw
        .get("hook_event_name")
        .or_else(|| raw.get("hookEventName"))
        .or_else(|| raw.get("event"))
        .or_else(|| raw.get("event_name"))
        .or_else(|| raw.get("type"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    // Prefer explicit canonical `kind` field when supplied, otherwise map vendor event name.
    let kind = raw
        .get("kind")
        .and_then(|v| serde_json::from_value::<AgentHookEventKind>(v.clone()).ok())
        .or_else(|| {
            raw_event_name
                .as_deref()
                .and_then(map_vendor_event_name)
                .map(|kind| match kind {
                    // Vendors also fire SessionStart inside a running session (e.g. Claude after
                    // context compaction); only a genuinely new session resets turn state.
                    AgentHookEventKind::SessionStarted if !vendor_session_start_is_new(raw) => {
                        AgentHookEventKind::Notification
                    }
                    other => other,
                })
        });

    let agent_session_id = raw
        .get("agent_session_id")
        .or_else(|| raw.get("sessionId"))
        .or_else(|| raw.get("session_id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let model = raw
        .get("model")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let tool_name = raw
        .get("tool_name")
        .or_else(|| raw.get("toolName"))
        .or_else(|| raw.get("tool").and_then(|t| t.get("name")))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let summary = raw
        .get("summary")
        .or_else(|| raw.get("prompt"))
        .or_else(|| raw.get("user_prompt"))
        .or_else(|| raw.get("message"))
        .and_then(Value::as_str)
        .map(|s| truncate_chars(s.trim(), 240));

    let stop_reason = raw
        .get("stop_reason")
        .or_else(|| raw.get("stopReason"))
        .or_else(|| raw.get("reason"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    AgentHookEvent {
        pane_id,
        agent_kind,
        kind,
        raw_event_name,
        agent_session_id,
        model,
        tool_name,
        summary,
        stop_reason,
    }
}

/// True when a vendor `SessionStart` payload opens a new agent session that cannot be inside a
/// running turn: Copilot `source: new|resume`, Claude `startup|resume|clear`, Codex
/// `startup|resume`, Gemini `startup|resume|clear`. Claude's `compact` (which can fire mid-turn),
/// a missing source, or an unknown value are not treated as a new session.
fn vendor_session_start_is_new(raw: &Value) -> bool {
    raw.get("source")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .is_some_and(|s| matches!(s.as_str(), "new" | "startup" | "resume" | "clear"))
}

/// Map vendor-specific hook event names across Copilot, Claude, Codex, and Gemini to canonical kinds.
pub fn map_vendor_event_name(name: &str) -> Option<AgentHookEventKind> {
    let norm = name.trim().to_ascii_lowercase().replace(['_', '-'], "");
    match norm.as_str() {
        "sessionstart" | "sessionstarted" => Some(AgentHookEventKind::SessionStarted),
        "userpromptsubmit" | "userpromptsubmitted" | "beforeagent" | "turnstarted" => {
            Some(AgentHookEventKind::TurnStarted)
        }
        "pretooluse" | "beforetool" | "toolstarted" => Some(AgentHookEventKind::ToolStarted),
        "posttooluse" | "aftertool" | "toolfinished" => Some(AgentHookEventKind::ToolFinished),
        "permissionrequest" | "approvalrequested" => Some(AgentHookEventKind::ApprovalRequested),
        "stop" | "agentstop" | "afteragent" | "turncompleted" => {
            Some(AgentHookEventKind::TurnCompleted)
        }
        // A subagent finishing is not the end of the main agent's turn.
        "subagentstop" => None,
        "sessionend" | "sessionended" => Some(AgentHookEventKind::SessionEnded),
        "notification" => Some(AgentHookEventKind::Notification),
        _ => None,
    }
}

/// Returns true if injecting `additionalContext` on this `(agent_kind, event_kind)` is safe
/// and hidden from the user's visible chat history.
pub fn supports_hidden_context_injection(
    agent_kind: &str,
    event_kind: Option<AgentHookEventKind>,
) -> bool {
    let Some(kind) = event_kind else {
        return false;
    };
    match agent_kind.to_ascii_lowercase().as_str() {
        // Gemini CLI inserts SessionStart context as a visible first history turn; only inject
        // on BeforeAgent (TurnStarted) or AfterTool (ToolFinished).
        "gemini" => matches!(
            kind,
            AgentHookEventKind::TurnStarted | AgentHookEventKind::ToolFinished
        ),
        _ => matches!(
            kind,
            AgentHookEventKind::TurnStarted | AgentHookEventKind::ToolFinished
        ),
    }
}

/// Format a canonical [`AgentHookResponse`] into the target agent's expected JSON schema.
pub fn format_agent_hook_response(
    agent_kind: &str,
    event_kind: Option<AgentHookEventKind>,
    raw_event_name: Option<&str>,
    resp: &AgentHookResponse,
) -> Value {
    let agent = agent_kind.to_ascii_lowercase();
    let decision_str = resp.decision.map(|d| match d {
        HookDecision::Allow => "allow",
        HookDecision::Deny => "deny",
        HookDecision::Ask => "ask",
    });

    match agent.as_str() {
        "copilot" => {
            let mut obj = serde_json::Map::new();
            if let Some(ctx) = &resp.additional_context {
                obj.insert("additionalContext".to_string(), json!(ctx));
            }
            if let Some(dec) = decision_str {
                obj.insert("permissionDecision".to_string(), json!(dec));
            }
            if let Some(reason) = &resp.reason {
                obj.insert("permissionDecisionReason".to_string(), json!(reason));
            }
            Value::Object(obj)
        }
        "claude" | "codex" | "gemini" => {
            let mut obj = serde_json::Map::new();
            let mut specific = serde_json::Map::new();
            if let Some(ev_name) =
                raw_event_name.or_else(|| default_hook_event_name(&agent, event_kind))
            {
                specific.insert("hookEventName".to_string(), json!(ev_name));
            }
            if let Some(ctx) = &resp.additional_context {
                specific.insert("additionalContext".to_string(), json!(ctx));
            }
            if let Some(dec) = decision_str {
                specific.insert("permissionDecision".to_string(), json!(dec));
                if let Some(reason) = &resp.reason {
                    specific.insert("permissionDecisionReason".to_string(), json!(reason));
                }
            }
            if !specific.is_empty() && (resp.additional_context.is_some() || decision_str.is_some())
            {
                obj.insert("hookSpecificOutput".to_string(), Value::Object(specific));
            }
            Value::Object(obj)
        }
        _ => serde_json::to_value(resp).unwrap_or_else(|_| json!({ "ok": resp.ok })),
    }
}

fn default_hook_event_name(agent: &str, kind: Option<AgentHookEventKind>) -> Option<&'static str> {
    let kind = kind?;
    match (agent, kind) {
        ("gemini", AgentHookEventKind::TurnStarted) => Some("BeforeAgent"),
        ("gemini", AgentHookEventKind::TurnCompleted) => Some("AfterAgent"),
        ("gemini", AgentHookEventKind::ToolStarted) => Some("BeforeTool"),
        ("gemini", AgentHookEventKind::ToolFinished) => Some("AfterTool"),
        (_, AgentHookEventKind::SessionStarted) => Some("SessionStart"),
        (_, AgentHookEventKind::TurnStarted) => Some("UserPromptSubmit"),
        (_, AgentHookEventKind::ToolStarted) => Some("PreToolUse"),
        (_, AgentHookEventKind::ToolFinished) => Some("PostToolUse"),
        (_, AgentHookEventKind::ApprovalRequested) => Some("PermissionRequest"),
        (_, AgentHookEventKind::TurnCompleted) => Some("Stop"),
        (_, AgentHookEventKind::SessionEnded) => Some("SessionEnd"),
        (_, AgentHookEventKind::Notification) => Some("Notification"),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_endpoints(dir: PathBuf) -> AgentControlEndpoints {
        AgentControlEndpoints {
            hook_url: "http://127.0.0.1:41234/hook".to_string(),
            mcp_url: "http://127.0.0.1:41234/mcp".to_string(),
            token: "tok-secret-123".to_string(),
            pane_id: "pane-abc".to_string(),
            runner_bin: Some("/usr/local/bin/tmate-runner".to_string()),
            state_dir: dir,
            skill_scope: SkillScope::Standard,
            use_devcontainer: false,
        }
    }

    fn skill_names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn bundled_skills_follow_scope_per_launch_and_stay_in_state_dir() {
        let tmp = tempdir().unwrap();
        let tier1 = vec!["teammate".to_string()];
        let tier12 = vec![
            "self-evolve".to_string(),
            "teammate".to_string(),
            "ui-craft".to_string(),
        ];

        for (scope, expected) in [
            (SkillScope::Standard, &tier1),
            (SkillScope::SelfImprove, &tier12),
        ] {
            for runtime in [
                RuntimeKind::CopilotCli,
                RuntimeKind::ClaudeCode,
                RuntimeKind::LoginShell,
                RuntimeKind::CodexCli,
                RuntimeKind::GeminiCli,
                RuntimeKind::OpenCode,
            ] {
                let mut ep = sample_endpoints(tmp.path().join(format!("{runtime:?}-{scope:?}")));
                ep.skill_scope = scope;
                let w = materialize_agent_wiring(runtime, &ep).unwrap();
                let skills_dir = ep.state_dir.join(SKILLS_PLUGIN_DIR).join("skills");
                assert_eq!(
                    w.env.get("TMATE_SKILLS_DIR").map(String::as_str),
                    Some(skills_dir.to_string_lossy().as_ref())
                );
                assert_eq!(&skill_names(&skills_dir), expected, "{runtime:?}");
                if matches!(runtime, RuntimeKind::CopilotCli | RuntimeKind::LoginShell) {
                    let copilot_skills = ep.state_dir.join("copilot-plugin").join("skills");
                    assert_eq!(&skill_names(&copilot_skills), expected, "{runtime:?}");
                }
                if runtime == RuntimeKind::ClaudeCode {
                    let pos = w
                        .prepend_args
                        .iter()
                        .position(|a| a == "--plugin-dir")
                        .expect("Claude Code must load bundled skills via --plugin-dir");
                    let dir = ep.state_dir.join(SKILLS_PLUGIN_DIR);
                    assert_eq!(
                        w.prepend_args.get(pos + 1).map(String::as_str),
                        Some(dir.to_string_lossy().as_ref())
                    );
                    // Skills-only plugin: Copilot command hooks must not leak into Claude.
                    assert!(!dir.join("hooks").exists());
                }
                for name in crate::skills::REPO_ONLY_SKILLS {
                    assert!(w.written_files.iter().all(|p| {
                        !p.components()
                            .any(|c| c.as_os_str() == std::ffi::OsStr::new(name))
                    }));
                }
                assert!(w.written_files.iter().all(|p| p.starts_with(&ep.state_dir)));
            }
        }

        // DevContainer panes get no host-side files.
        let ep = sample_endpoints(tmp.path().join("devcontainer"));
        let w = materialize_agent_wiring(RuntimeKind::DevContainer, &ep).unwrap();
        assert!(w.written_files.is_empty());
        assert!(!ep.state_dir.exists());
    }

    /// Review P1: an agent launched with the Dev Container toggle runs as the container engine
    /// on the host, exactly like `RuntimeKind::DevContainer`: no host skill/hook files and no
    /// agent flags (e.g. Claude `--plugin-dir`) prepended to the engine's argv.
    #[test]
    fn container_toggle_matches_launch_resolution_for_every_runtime() {
        let tmp = tempdir().unwrap();
        for runtime in [
            RuntimeKind::LoginShell,
            RuntimeKind::DevContainer,
            RuntimeKind::CopilotCli,
            RuntimeKind::ClaudeCode,
            RuntimeKind::CodexCli,
            RuntimeKind::GeminiCli,
            RuntimeKind::OpenCode,
        ] {
            for use_devcontainer in [false, true] {
                let mut ep =
                    sample_endpoints(tmp.path().join(format!("{runtime:?}-{use_devcontainer}")));
                ep.skill_scope = SkillScope::SelfImprove;
                ep.use_devcontainer = use_devcontainer;
                let w = materialize_agent_wiring(runtime, &ep).unwrap();
                let contained = crate::is_containerized_launch(runtime, use_devcontainer);
                assert_eq!(
                    contained,
                    use_devcontainer || runtime == RuntimeKind::DevContainer
                );
                let ctx = format!("{runtime:?} use_devcontainer={use_devcontainer}");
                if contained {
                    assert!(w.written_files.is_empty(), "{ctx}");
                    assert!(w.prepend_args.is_empty(), "{ctx}: {:?}", w.prepend_args);
                    assert!(!w.env.contains_key("TMATE_SKILLS_DIR"), "{ctx}");
                    assert!(!ep.state_dir.exists(), "{ctx}");
                } else {
                    assert!(
                        ep.state_dir.join(SKILLS_PLUGIN_DIR).join("skills").is_dir(),
                        "{ctx}"
                    );
                }
            }
        }
    }

    #[test]
    fn materialize_wiring_for_all_five_agents() {
        let tmp = tempdir().unwrap();

        // 1. Copilot CLI: per-launch `--plugin-dir` + `--additional-mcp-config`, strictly in state_dir
        let ep = sample_endpoints(tmp.path().join("copilot"));
        let w = materialize_agent_wiring(RuntimeKind::CopilotCli, &ep).unwrap();
        assert_eq!(
            w.env
                .get("COPILOT_HOOK_ALLOW_LOCALHOST")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            w.env
                .get("COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS")
                .map(String::as_str),
            Some("1")
        );
        let expected_plugin_dir = ep.state_dir.join("copilot-plugin");
        let plugin_pos = w
            .prepend_args
            .iter()
            .position(|a| a == "--plugin-dir")
            .expect("Copilot CLI must pass --plugin-dir");
        assert_eq!(
            w.prepend_args.get(plugin_pos + 1).map(String::as_str),
            Some(expected_plugin_dir.to_string_lossy().as_ref())
        );
        assert!(
            w.prepend_args
                .contains(&"--additional-mcp-config".to_string())
        );
        let manifest_path = expected_plugin_dir
            .join(".claude-plugin")
            .join("plugin.json");
        let hooks_path = expected_plugin_dir.join("hooks").join("hooks.json");
        assert!(manifest_path.is_file());
        assert!(hooks_path.is_file());
        let manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["name"], "teammate");
        let hooks_val: Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(hooks_val["version"], 1);
        assert!(hooks_val["hooks"]["sessionStart"].is_array());
        assert!(
            hooks_val["hooks"]["preToolUse"][0]["command"]
                .as_str()
                .unwrap()
                .contains("hook-emit --agent copilot --event preToolUse")
        );
        assert!(w.written_files.iter().all(|p| p.starts_with(&ep.state_dir)));

        // 2. Claude Code (must pass --settings & --mcp-config and NEVER --bare)
        let ep = sample_endpoints(tmp.path().join("claude"));
        let w = materialize_agent_wiring(RuntimeKind::ClaudeCode, &ep).unwrap();
        assert!(w.prepend_args.contains(&"--settings".to_string()));
        assert!(w.prepend_args.contains(&"--mcp-config".to_string()));
        assert!(!w.prepend_args.contains(&"--bare".to_string()));
        assert!(w.written_files.iter().all(|p| p.starts_with(&ep.state_dir)));

        // 3. Codex CLI (must use -c MCP & hooks overrides with single-quoted TOML literals,
        // never override CODEX_HOME, and avoid embedded double quotes for Windows .cmd/PS 5.1 safety)
        let ep = sample_endpoints(tmp.path().join("codex"));
        let w = materialize_agent_wiring(RuntimeKind::CodexCli, &ep).unwrap();
        assert!(!w.env.contains_key("CODEX_HOME"));
        assert!(
            w.prepend_args.iter().all(|a| !a.contains('"')),
            "Codex -c overrides without spaces/single-quotes must not contain embedded double quotes: {:?}",
            w.prepend_args
        );
        assert!(
            w.prepend_args
                .iter()
                .any(|a| a == "mcp_servers.teammate.url='http://127.0.0.1:41234/mcp'")
        );
        assert!(
            w.prepend_args
                .iter()
                .any(|a| a == "mcp_servers.teammate.bearer_token_env_var='TMATE_HOOK_TOKEN'")
        );
        assert!(w.prepend_args.iter().any(|a| {
            a.starts_with("hooks.SessionStart=[{hooks=[{type='command',command='")
                && a.contains("hook-emit --agent codex --event SessionStart'")
        }));
        assert!(w.prepend_args.iter().any(|a| {
            a.starts_with("hooks.PreToolUse=[{hooks=[{type='command',command='")
                && a.contains("hook-emit --agent codex --event PreToolUse'")
        }));
        assert!(w.prepend_args.iter().any(|a| {
            a.starts_with("hooks.Stop=[{hooks=[{type='command',command='")
                && a.contains("hook-emit --agent codex --event Stop'")
        }));
        assert!(
            w.written_files
                .iter()
                .any(|p| p.ends_with("codex-args.txt"))
        );
        assert!(w.written_files.iter().all(|p| p.starts_with(&ep.state_dir)));

        // Single quote in runner path falls back cleanly to TOML basic string escaping.
        let quoted_args =
            build_codex_prepend_args("http://127.0.0.1:41234/mcp", "/tmp/o'brien/tmate-runner")
                .unwrap();
        assert!(quoted_args.iter().any(|a| {
            a.contains("command=\"/tmp/o'brien/tmate-runner hook-emit --agent codex --event Stop\"")
        }));

        // 4. Gemini CLI (must wire per-launch GEMINI_CLI_SYSTEM_DEFAULTS_PATH with MCP + hooks)
        let ep = sample_endpoints(tmp.path().join("gemini"));
        let w = materialize_agent_wiring(RuntimeKind::GeminiCli, &ep).unwrap();
        let gemini_settings_path = ep.state_dir.join("gemini-settings.json");
        assert_eq!(
            w.env
                .get("GEMINI_CLI_SYSTEM_DEFAULTS_PATH")
                .map(String::as_str),
            Some(gemini_settings_path.to_string_lossy().as_ref())
        );
        let gemini_val: Value =
            serde_json::from_str(&std::fs::read_to_string(&gemini_settings_path).unwrap()).unwrap();
        assert_eq!(
            gemini_val["mcpServers"]["teammate"]["httpUrl"],
            "http://127.0.0.1:41234/mcp"
        );
        assert!(
            gemini_val["hooks"]["BeforeAgent"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("hook-emit --agent gemini --event BeforeAgent")
        );
        assert!(w.written_files.iter().all(|p| p.starts_with(&ep.state_dir)));

        // 5. OpenCode (also verify mcp-config.json never emits X-Tmate-Pane-Id)
        let ep = sample_endpoints(tmp.path().join("opencode"));
        let w = materialize_agent_wiring(RuntimeKind::OpenCode, &ep).unwrap();
        assert!(
            w.written_files
                .iter()
                .any(|p| p.ends_with("mcp-config.json"))
        );
        let mcp_txt = std::fs::read_to_string(ep.state_dir.join("mcp-config.json")).unwrap();
        assert!(!mcp_txt.contains("X-Tmate-Pane-Id"));
        assert!(mcp_txt.contains("Bearer tok-secret-123"));
        assert!(w.written_files.iter().all(|p| p.starts_with(&ep.state_dir)));

        // 6. LoginShell (primary path: per-pane wiring for copilot, claude, codex, gemini)
        let ep = sample_endpoints(tmp.path().join("shell"));
        let w = materialize_agent_wiring(RuntimeKind::LoginShell, &ep).unwrap();
        assert!(w.prepend_args.is_empty());
        assert_eq!(
            w.env.get("TMATE_HOOK_URL").map(String::as_str),
            Some("http://127.0.0.1:41234/hook"),
            "LoginShell TMATE_HOOK_URL must stay bare so hook-emit --agent <name> tags the actual agent"
        );
        assert_eq!(
            w.env.get("TMATE_AGENT_WIRING_DIR").map(String::as_str),
            Some(ep.state_dir.to_string_lossy().as_ref())
        );
        assert!(ep.state_dir.join("mcp-config.json").is_file());
        assert!(
            ep.state_dir
                .join("copilot-plugin")
                .join(".claude-plugin")
                .join("plugin.json")
                .is_file()
        );
        assert!(
            ep.state_dir
                .join("copilot-plugin")
                .join("hooks")
                .join("hooks.json")
                .is_file()
        );
        assert!(ep.state_dir.join("claude-settings.json").is_file());
        assert!(ep.state_dir.join("codex-args.txt").is_file());
        assert!(ep.state_dir.join("gemini-settings.json").is_file());
        let claude_txt =
            std::fs::read_to_string(ep.state_dir.join("claude-settings.json")).unwrap();
        assert!(claude_txt.contains("http://127.0.0.1:41234/hook?agent=claude"));
        assert!(w.written_files.iter().all(|p| p.starts_with(&ep.state_dir)));
    }

    #[test]
    fn parses_vendor_hook_payloads_across_all_agents() {
        // Copilot camelCase
        let ev = parse_raw_agent_hook_payload(
            Some("copilot"),
            Some("pane-1"),
            &json!({ "hookEventName": "userPromptSubmitted", "prompt": "fix build" }),
        );
        assert_eq!(ev.kind, Some(AgentHookEventKind::TurnStarted));
        assert_eq!(ev.summary.as_deref(), Some("fix build"));

        // Claude PascalCase tool + permission
        let ev = parse_raw_agent_hook_payload(
            Some("claude"),
            Some("pane-2"),
            &json!({ "hook_event_name": "PermissionRequest", "tool_name": "Bash" }),
        );
        assert_eq!(ev.kind, Some(AgentHookEventKind::ApprovalRequested));
        assert_eq!(ev.tool_name.as_deref(), Some("Bash"));

        // Gemini BeforeAgent / AfterAgent
        let ev = parse_raw_agent_hook_payload(
            Some("gemini"),
            Some("pane-3"),
            &json!({ "hook_event_name": "AfterAgent", "stop_reason": "end_turn" }),
        );
        assert_eq!(ev.kind, Some(AgentHookEventKind::TurnCompleted));
        assert_eq!(ev.stop_reason.as_deref(), Some("end_turn"));

        // Codex Stop
        let ev = parse_raw_agent_hook_payload(
            Some("codex"),
            Some("pane-4"),
            &json!({ "hook_event_name": "Stop" }),
        );
        assert_eq!(ev.kind, Some(AgentHookEventKind::TurnCompleted));
    }

    #[test]
    fn formats_vendor_responses_with_additional_context() {
        let resp = AgentHookResponse {
            ok: true,
            additional_context: Some("Team Chat @mention: check PR #42".to_string()),
            decision: Some(HookDecision::Allow),
            reason: None,
        };

        let copilot = format_agent_hook_response(
            "copilot",
            Some(AgentHookEventKind::TurnStarted),
            Some("userPromptSubmitted"),
            &resp,
        );
        assert_eq!(
            copilot["additionalContext"],
            "Team Chat @mention: check PR #42"
        );
        assert_eq!(copilot["permissionDecision"], "allow");

        let claude = format_agent_hook_response(
            "claude",
            Some(AgentHookEventKind::TurnStarted),
            Some("UserPromptSubmit"),
            &resp,
        );
        assert_eq!(
            claude["hookSpecificOutput"]["hookEventName"],
            "UserPromptSubmit"
        );
        assert_eq!(
            claude["hookSpecificOutput"]["additionalContext"],
            "Team Chat @mention: check PR #42"
        );

        let gemini = format_agent_hook_response(
            "gemini",
            Some(AgentHookEventKind::TurnStarted),
            None,
            &resp,
        );
        assert_eq!(gemini["hookSpecificOutput"]["hookEventName"], "BeforeAgent");
        assert!(!supports_hidden_context_injection(
            "gemini",
            Some(AgentHookEventKind::SessionStarted)
        ));
        assert!(supports_hidden_context_injection(
            "gemini",
            Some(AgentHookEventKind::TurnStarted)
        ));
    }

    #[test]
    fn subagent_stop_does_not_complete_main_turn() {
        for main_stop in ["Stop", "agentStop", "AfterAgent"] {
            assert_eq!(
                map_vendor_event_name(main_stop),
                Some(AgentHookEventKind::TurnCompleted)
            );
        }
        assert_eq!(map_vendor_event_name("SubagentStop"), None);
        assert_eq!(map_vendor_event_name("subagentStop"), None);
    }

    #[test]
    fn only_a_genuinely_new_session_start_resets_turn_state() {
        let kind =
            |raw: serde_json::Value| parse_raw_agent_hook_payload(None, Some("p"), &raw).kind;
        for source in ["new", "startup", "resume", "clear", "Startup"] {
            assert_eq!(
                kind(serde_json::json!({ "hook_event_name": "SessionStart", "source": source })),
                Some(AgentHookEventKind::SessionStarted),
                "source {source}"
            );
        }
        // Copilot camelCase payload as captured from Copilot CLI 1.0.129.
        assert_eq!(
            kind(serde_json::json!({ "hookEventName": "sessionStart", "source": "new" })),
            Some(AgentHookEventKind::SessionStarted)
        );
        // Mid-session SessionStart (Claude after compaction), missing or unknown source: no reset.
        for raw in [
            serde_json::json!({ "hook_event_name": "SessionStart", "source": "compact" }),
            serde_json::json!({ "hook_event_name": "SessionStart" }),
            serde_json::json!({ "hook_event_name": "SessionStart", "source": "future" }),
        ] {
            let ev = parse_raw_agent_hook_payload(None, Some("p"), &raw);
            assert_eq!(ev.kind, Some(AgentHookEventKind::Notification), "{raw}");
            assert_eq!(ev.raw_event_name.as_deref(), Some("SessionStart"));
        }
        // An explicit canonical kind is trusted as-is.
        assert_eq!(
            kind(serde_json::json!({ "kind": "session_started" })),
            Some(AgentHookEventKind::SessionStarted)
        );
    }
}
