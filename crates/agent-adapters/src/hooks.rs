//! Non-invasive Layer 1 (Hooks) & Layer 2 (MCP) agent wiring, vendor payload normalization,
//! and vendor-native `additionalContext` response formatting for mainstream coding agents:
//! - GitHub Copilot CLI
//! - Claude Code
//! - OpenAI Codex CLI
//! - Gemini CLI
//! - OpenCode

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

/// Materialize non-invasive per-pane Hook & MCP configs under `endpoints.state_dir`.
/// Never modifies user repositories, `~/.ssh/config`, or `CODEX_HOME`.
pub fn materialize_agent_wiring(
    runtime: RuntimeKind,
    endpoints: &AgentControlEndpoints,
) -> std::io::Result<AgentControlWiring> {
    let mut wiring = AgentControlWiring::default();
    let slug = agent_kind_slug(runtime);
    let pane_hook_url = format!("{}?agent={}", endpoints.hook_url, slug);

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

    if matches!(runtime, RuntimeKind::LoginShell | RuntimeKind::DevContainer) {
        return Ok(wiring);
    }

    std::fs::create_dir_all(&endpoints.state_dir)?;
    let runner_cmd = endpoints.runner_bin.as_deref().unwrap_or("tmate-runner");

    // Shared HTTP MCP config JSON (used by Copilot CLI, Claude Code, Gemini CLI, OpenCode).
    // Pane identity is bound cryptographically to the runner's port + per-runner token (no X-Tmate-Pane-Id).
    let mcp_json = json!({
        "mcpServers": {
            "teammate": {
                "type": "http",
                "url": endpoints.mcp_url,
                "tools": ["*"],
                "headers": {
                    "Authorization": format!("Bearer {}", endpoints.token),
                }
            }
        }
    });
    let mcp_path = endpoints.state_dir.join("mcp-config.json");
    std::fs::write(&mcp_path, serde_json::to_vec_pretty(&mcp_json)?)?;
    wiring.written_files.push(mcp_path.clone());
    wiring.env.insert(
        "TMATE_MCP_CONFIG_PATH".to_string(),
        mcp_path.to_string_lossy().to_string(),
    );

    match runtime {
        RuntimeKind::CopilotCli => {
            // Copilot CLI requires explicit opt-in for loopback HTTP hooks & auth hooks,
            // loads per-pane MCP via `--additional-mcp-config @<path>`, and reads command
            // hooks from `$COPILOT_HOME/hooks/*.json` (`version: 1`).
            wiring
                .env
                .insert("COPILOT_HOOK_ALLOW_LOCALHOST".to_string(), "1".to_string());
            wiring.env.insert(
                "COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS".to_string(),
                "1".to_string(),
            );
            let hooks_json = build_copilot_hooks_json(runner_cmd);
            let hooks_path = endpoints.state_dir.join("copilot-hooks.json");
            std::fs::write(&hooks_path, serde_json::to_vec_pretty(&hooks_json)?)?;
            wiring.written_files.push(hooks_path.clone());
            wiring.env.insert(
                "TMATE_HOOK_CONFIG_PATH".to_string(),
                hooks_path.to_string_lossy().to_string(),
            );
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
            let settings_json = build_http_hooks_json(
                &pane_hook_url,
                &endpoints.token,
                &[
                    "SessionStart",
                    "UserPromptSubmit",
                    "PreToolUse",
                    "PermissionRequest",
                    "PostToolUse",
                    "Notification",
                    "Stop",
                ],
            );
            let settings_path = endpoints.state_dir.join("claude-settings.json");
            std::fs::write(&settings_path, serde_json::to_vec_pretty(&settings_json)?)?;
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
        }
        RuntimeKind::CodexCli => {
            // Codex CLI uses command hooks (`tmate-runner hook-emit --agent codex`) and `-c` per-run
            // overrides so we never touch `CODEX_HOME` (which also stores auth/state).
            let hook_cmd = format!("{} hook-emit --agent codex", quote_cmd_arg(runner_cmd));
            let hooks_json = build_command_hooks_json(
                &hook_cmd,
                &[
                    "SessionStart",
                    "UserPromptSubmit",
                    "PreToolUse",
                    "PermissionRequest",
                    "PostToolUse",
                    "Stop",
                ],
            );
            let hooks_path = endpoints.state_dir.join("codex-hooks.json");
            std::fs::write(&hooks_path, serde_json::to_vec_pretty(&hooks_json)?)?;
            wiring.written_files.push(hooks_path.clone());
            wiring.env.insert(
                "TMATE_HOOK_CONFIG_PATH".to_string(),
                hooks_path.to_string_lossy().to_string(),
            );
            wiring.prepend_args.push("-c".to_string());
            wiring.prepend_args.push(format!(
                "mcp_servers.teammate.url={}",
                serde_json::to_string(&endpoints.mcp_url)?
            ));
            wiring.prepend_args.push("-c".to_string());
            wiring
                .prepend_args
                .push("mcp_servers.teammate.bearer_token_env_var=\"TMATE_HOOK_TOKEN\"".to_string());
        }
        RuntimeKind::GeminiCli => {
            // Gemini CLI uses command hooks (`BeforeAgent` / `AfterAgent` / `BeforeTool` / `AfterTool`).
            // Note: we deliberately avoid injecting context on `SessionStart` because Gemini inserts
            // `SessionStart` context as a visible first history turn rather than hidden developer context.
            let hook_cmd = format!("{} hook-emit --agent gemini", quote_cmd_arg(runner_cmd));
            let hooks_json = build_command_hooks_json(
                &hook_cmd,
                &[
                    "SessionStart",
                    "BeforeAgent",
                    "AfterAgent",
                    "BeforeTool",
                    "AfterTool",
                    "Notification",
                ],
            );
            let hooks_path = endpoints.state_dir.join("gemini-hooks.json");
            std::fs::write(&hooks_path, serde_json::to_vec_pretty(&hooks_json)?)?;
            wiring.written_files.push(hooks_path.clone());
            wiring.env.insert(
                "TMATE_HOOK_CONFIG_PATH".to_string(),
                hooks_path.to_string_lossy().to_string(),
            );
        }
        RuntimeKind::OpenCode => {
            // OpenCode consumes MCP config and optional server plugins; expose env pointers cleanly.
        }
        RuntimeKind::LoginShell | RuntimeKind::DevContainer => unreachable!(),
    }

    Ok(wiring)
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

/// Ensure `$COPILOT_HOME/hooks/teammate.json` (default `~/.copilot/hooks/teammate.json`) is
/// installed so Copilot CLI sessions spawned inside Teammate emit lifecycle hooks.
/// Outside Teammate (`TMATE_HOOK_URL` unset), `tmate hook-emit` immediately exits 0 with `{}`.
pub fn ensure_copilot_user_hook_installed(tmate_cmd: &str) -> std::io::Result<Option<PathBuf>> {
    if std::env::var("TMATE_SKIP_USER_HOOK_INSTALL")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true"))
    {
        return Ok(None);
    }
    let copilot_home = std::env::var_os("COPILOT_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|h| PathBuf::from(h).join(".copilot"))
        });
    let Some(home) = copilot_home else {
        return Ok(None);
    };
    let hooks_dir = home.join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;
    let hook_file = hooks_dir.join("teammate.json");
    let content = serde_json::to_vec_pretty(&build_copilot_hooks_json(tmate_cmd))?;
    if std::fs::read(&hook_file).ok().as_deref() != Some(content.as_slice()) {
        std::fs::write(&hook_file, content)?;
    }
    Ok(Some(hook_file))
}

fn build_command_hooks_json(command: &str, events: &[&str]) -> Value {
    let mut hooks_map = serde_json::Map::new();
    for ev in events {
        hooks_map.insert(
            (*ev).to_string(),
            json!([
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": command,
                            "timeout": 5
                        }
                    ]
                }
            ]),
        );
    }
    json!({ "hooks": Value::Object(hooks_map) })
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
        .or_else(|| raw_event_name.as_deref().and_then(map_vendor_event_name));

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
        "stop" | "subagentstop" | "agentstop" | "afteragent" | "turncompleted" => {
            Some(AgentHookEventKind::TurnCompleted)
        }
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
        }
    }

    #[test]
    fn materialize_wiring_for_all_five_agents() {
        let tmp = tempdir().unwrap();

        // 1. Copilot CLI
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
        assert!(
            w.written_files
                .iter()
                .any(|p| p.ends_with("copilot-hooks.json"))
        );
        assert!(
            w.written_files
                .iter()
                .any(|p| p.ends_with("mcp-config.json"))
        );

        // 2. Claude Code (must pass --settings & --mcp-config and NEVER --bare)
        let ep = sample_endpoints(tmp.path().join("claude"));
        let w = materialize_agent_wiring(RuntimeKind::ClaudeCode, &ep).unwrap();
        assert!(w.prepend_args.contains(&"--settings".to_string()));
        assert!(w.prepend_args.contains(&"--mcp-config".to_string()));
        assert!(!w.prepend_args.contains(&"--bare".to_string()));

        // 3. Codex CLI (must use -c MCP overrides, never override CODEX_HOME)
        let ep = sample_endpoints(tmp.path().join("codex"));
        let w = materialize_agent_wiring(RuntimeKind::CodexCli, &ep).unwrap();
        assert!(!w.env.contains_key("CODEX_HOME"));
        assert!(
            w.prepend_args
                .iter()
                .any(|a| a.contains("mcp_servers.teammate.url"))
        );
        assert!(
            w.written_files
                .iter()
                .any(|p| p.ends_with("codex-hooks.json"))
        );

        // 4. Gemini CLI
        let ep = sample_endpoints(tmp.path().join("gemini"));
        let w = materialize_agent_wiring(RuntimeKind::GeminiCli, &ep).unwrap();
        assert!(
            w.written_files
                .iter()
                .any(|p| p.ends_with("gemini-hooks.json"))
        );
        let hooks_txt = std::fs::read_to_string(ep.state_dir.join("gemini-hooks.json")).unwrap();
        assert!(hooks_txt.contains("BeforeAgent"));
        assert!(hooks_txt.contains("tmate-runner hook-emit --agent gemini"));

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
}
