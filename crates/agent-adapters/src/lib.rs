//! Runtime & Agent adapters: Login Shell, `copilot-cli`, `opencode`, `claude-code`,
//! `codex-cli`, `gemini-cli`, and optional Dev Container wrapping.
//!
//! Strictly enforces live capability probing: uninstalled CLIs return a clear error directing
//! the user to open a Login Shell rather than silently auto-installing third-party binaries.

pub mod hooks;
mod safe_dir;
pub mod skills;

pub use hooks::{
    AgentControlEndpoints, AgentControlWiring, agent_kind_slug, build_codex_prepend_args,
    format_agent_hook_response, map_vendor_event_name, materialize_agent_wiring,
    parse_raw_agent_hook_payload, supports_hidden_context_injection,
};
pub use skills::{BUNDLED_SKILLS, BundledSkill, REPO_ONLY_SKILLS, SkillScope, SkillTier};

use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;
use tmate_devcontainer::{
    build_container_exec_args, build_container_run_plan, find_running_workspace_container,
    load_devcontainer_config,
};
use tmate_domain::{PathAlias, RuntimeKind, ServerCapabilities};

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error(
        "{tool} is not installed on this server; open a Login Shell to install or authenticate it"
    )]
    ToolNotInstalled { tool: &'static str },
    #[error("no running Docker or Podman daemon was probed on this server")]
    ContainerEngineUnavailable,
    #[error("devcontainer error: {0}")]
    DevContainer(#[from] tmate_devcontainer::DevContainerError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub agent_label: String,
}

pub trait AgentAdapter: Send + Sync {
    fn runtime_kind(&self) -> RuntimeKind;
    fn label(&self) -> &'static str;
    fn check_available(&self, caps: &ServerCapabilities) -> Result<(), AdapterError>;
    fn build_command(
        &self,
        caps: &ServerCapabilities,
        extra_args: &[String],
    ) -> Result<LaunchCommand, AdapterError>;
}

pub struct LoginShellAdapter;

impl AgentAdapter for LoginShellAdapter {
    fn runtime_kind(&self) -> RuntimeKind {
        RuntimeKind::LoginShell
    }

    fn label(&self) -> &'static str {
        "Login Shell"
    }

    fn check_available(&self, _caps: &ServerCapabilities) -> Result<(), AdapterError> {
        Ok(())
    }

    fn build_command(
        &self,
        caps: &ServerCapabilities,
        extra_args: &[String],
    ) -> Result<LaunchCommand, AdapterError> {
        let program = if caps.default_shell.is_empty() {
            if cfg!(windows) {
                "powershell.exe".to_string()
            } else {
                "/bin/bash".to_string()
            }
        } else {
            caps.default_shell.clone()
        };

        let mut args = Vec::new();
        let mut env = BTreeMap::new();
        let shell_stem = std::path::Path::new(&program)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if extra_args.is_empty() {
            if matches!(shell_stem.as_str(), "pwsh" | "powershell") {
                // Wrap the user's prompt (after $PROFILE loads) so every prompt emits OSC 7
                // (`file:///C:/...`) without disrupting Starship / Oh-My-Posh / custom prompts.
                const PS_OSC7_HOOK: &str = r#"$__tm_p = $function:prompt; function global:prompt { $p = $ExecutionContext.SessionState.Path.CurrentFileSystemLocation.ProviderPath; if ($p) { [Console]::Write("$([char]27)]7;file:///$($p -replace '\\','/')$([char]7)") }; if ($__tm_p) { & $__tm_p } else { "PS $($executionContext.SessionState.Path.CurrentLocation)> " } }"#;
                args.push("-NoLogo".to_string());
                args.push("-NoExit".to_string());
                args.push("-Command".to_string());
                args.push(PS_OSC7_HOOK.to_string());
            } else if !cfg!(windows) {
                args.push("-l".to_string());
                if shell_stem == "bash" {
                    env.insert(
                        "PROMPT_COMMAND".to_string(),
                        "printf '\\033]7;file://%s%s\\007' \"${HOSTNAME:-localhost}\" \"$PWD\""
                            .to_string(),
                    );
                }
            }
        } else {
            args.extend(extra_args.iter().cloned());
        }

        Ok(LaunchCommand {
            program,
            args,
            env,
            agent_label: self.label().to_string(),
        })
    }
}

pub struct CopilotCliAdapter;

impl AgentAdapter for CopilotCliAdapter {
    fn runtime_kind(&self) -> RuntimeKind {
        RuntimeKind::CopilotCli
    }

    fn label(&self) -> &'static str {
        "copilot-cli"
    }

    fn check_available(&self, caps: &ServerCapabilities) -> Result<(), AdapterError> {
        if caps.copilot_cli.installed {
            Ok(())
        } else {
            Err(AdapterError::ToolNotInstalled {
                tool: "copilot-cli",
            })
        }
    }

    fn build_command(
        &self,
        caps: &ServerCapabilities,
        extra_args: &[String],
    ) -> Result<LaunchCommand, AdapterError> {
        self.check_available(caps)?;
        let program = caps
            .copilot_cli
            .path
            .clone()
            .unwrap_or_else(|| "copilot".to_string());
        Ok(LaunchCommand {
            program,
            args: extra_args.to_vec(),
            env: BTreeMap::new(),
            agent_label: self.label().to_string(),
        })
    }
}

pub struct OpenCodeAdapter;

impl AgentAdapter for OpenCodeAdapter {
    fn runtime_kind(&self) -> RuntimeKind {
        RuntimeKind::OpenCode
    }

    fn label(&self) -> &'static str {
        "opencode"
    }

    fn check_available(&self, caps: &ServerCapabilities) -> Result<(), AdapterError> {
        if caps.opencode.installed {
            Ok(())
        } else {
            Err(AdapterError::ToolNotInstalled { tool: "opencode" })
        }
    }

    fn build_command(
        &self,
        caps: &ServerCapabilities,
        extra_args: &[String],
    ) -> Result<LaunchCommand, AdapterError> {
        self.check_available(caps)?;
        let program = caps
            .opencode
            .path
            .clone()
            .unwrap_or_else(|| "opencode".to_string());
        Ok(LaunchCommand {
            program,
            args: extra_args.to_vec(),
            env: BTreeMap::new(),
            agent_label: self.label().to_string(),
        })
    }
}

pub struct ClaudeCodeAdapter;

impl AgentAdapter for ClaudeCodeAdapter {
    fn runtime_kind(&self) -> RuntimeKind {
        RuntimeKind::ClaudeCode
    }

    fn label(&self) -> &'static str {
        "claude-code"
    }

    fn check_available(&self, caps: &ServerCapabilities) -> Result<(), AdapterError> {
        if caps.claude_cli.installed {
            Ok(())
        } else {
            Err(AdapterError::ToolNotInstalled {
                tool: "claude-code",
            })
        }
    }

    fn build_command(
        &self,
        caps: &ServerCapabilities,
        extra_args: &[String],
    ) -> Result<LaunchCommand, AdapterError> {
        self.check_available(caps)?;
        let program = caps
            .claude_cli
            .path
            .clone()
            .unwrap_or_else(|| "claude".to_string());
        Ok(LaunchCommand {
            program,
            args: extra_args.to_vec(),
            env: BTreeMap::new(),
            agent_label: self.label().to_string(),
        })
    }
}

pub struct CodexCliAdapter;

impl AgentAdapter for CodexCliAdapter {
    fn runtime_kind(&self) -> RuntimeKind {
        RuntimeKind::CodexCli
    }

    fn label(&self) -> &'static str {
        "codex-cli"
    }

    fn check_available(&self, caps: &ServerCapabilities) -> Result<(), AdapterError> {
        if caps.codex_cli.installed {
            Ok(())
        } else {
            Err(AdapterError::ToolNotInstalled { tool: "codex-cli" })
        }
    }

    fn build_command(
        &self,
        caps: &ServerCapabilities,
        extra_args: &[String],
    ) -> Result<LaunchCommand, AdapterError> {
        self.check_available(caps)?;
        let program = caps
            .codex_cli
            .path
            .clone()
            .unwrap_or_else(|| "codex".to_string());
        Ok(LaunchCommand {
            program,
            args: extra_args.to_vec(),
            env: BTreeMap::new(),
            agent_label: self.label().to_string(),
        })
    }
}

pub struct GeminiCliAdapter;

impl AgentAdapter for GeminiCliAdapter {
    fn runtime_kind(&self) -> RuntimeKind {
        RuntimeKind::GeminiCli
    }

    fn label(&self) -> &'static str {
        "gemini-cli"
    }

    fn check_available(&self, caps: &ServerCapabilities) -> Result<(), AdapterError> {
        if caps.gemini_cli.installed {
            Ok(())
        } else {
            Err(AdapterError::ToolNotInstalled { tool: "gemini-cli" })
        }
    }

    fn build_command(
        &self,
        caps: &ServerCapabilities,
        extra_args: &[String],
    ) -> Result<LaunchCommand, AdapterError> {
        self.check_available(caps)?;
        let program = caps
            .gemini_cli
            .path
            .clone()
            .unwrap_or_else(|| "gemini".to_string());
        Ok(LaunchCommand {
            program,
            args: extra_args.to_vec(),
            env: BTreeMap::new(),
            agent_label: self.label().to_string(),
        })
    }
}

/// Whether a launch runs inside a Dev Container (the host process is the container engine).
/// Single source of truth for both [`resolve_launch_command`] and
/// [`materialize_agent_wiring`], so host-side wiring never targets a container engine.
pub fn is_containerized_launch(runtime: RuntimeKind, use_devcontainer: bool) -> bool {
    use_devcontainer || runtime == RuntimeKind::DevContainer
}

/// Resolve a requested runtime + optional Dev Container security isolation into a runnable command.
pub fn resolve_launch_command(
    pane_id: &str,
    runtime: RuntimeKind,
    use_devcontainer: bool,
    workspace_root: &Path,
    aliases: &[PathAlias],
    caps: &ServerCapabilities,
    extra_args: &[String],
) -> Result<LaunchCommand, AdapterError> {
    let adapter: Box<dyn AgentAdapter> = match runtime {
        RuntimeKind::LoginShell | RuntimeKind::DevContainer => Box::new(LoginShellAdapter),
        RuntimeKind::CopilotCli => Box::new(CopilotCliAdapter),
        RuntimeKind::OpenCode => Box::new(OpenCodeAdapter),
        RuntimeKind::ClaudeCode => Box::new(ClaudeCodeAdapter),
        RuntimeKind::CodexCli => Box::new(CodexCliAdapter),
        RuntimeKind::GeminiCli => Box::new(GeminiCliAdapter),
    };

    let want_container = is_containerized_launch(runtime, use_devcontainer);

    if want_container {
        let engine = caps
            .preferred_container_engine()
            .ok_or(AdapterError::ContainerEngineUnavailable)?;
        let devcfg = load_devcontainer_config(workspace_root)?;
        let inner = match runtime {
            RuntimeKind::CopilotCli => {
                let mut v = vec!["copilot".to_string()];
                v.extend(extra_args.iter().cloned());
                v
            }
            RuntimeKind::OpenCode => {
                let mut v = vec!["opencode".to_string()];
                v.extend(extra_args.iter().cloned());
                v
            }
            RuntimeKind::ClaudeCode => {
                let mut v = vec!["claude".to_string()];
                v.extend(extra_args.iter().cloned());
                v
            }
            RuntimeKind::CodexCli => {
                let mut v = vec!["codex".to_string()];
                v.extend(extra_args.iter().cloned());
                v
            }
            RuntimeKind::GeminiCli => {
                let mut v = vec!["gemini".to_string()];
                v.extend(extra_args.iter().cloned());
                v
            }
            _ => {
                if extra_args.is_empty() {
                    vec!["/bin/bash".to_string(), "-l".to_string()]
                } else {
                    extra_args.to_vec()
                }
            }
        };
        if let Some(running) = find_running_workspace_container(engine, workspace_root) {
            let ws_folder = devcfg
                .as_ref()
                .and_then(|c| c.workspace_folder.as_deref())
                .unwrap_or("/workspace");
            let remote_user = devcfg.as_ref().and_then(|c| c.remote_user.as_deref());
            let exec_args = build_container_exec_args(
                &running,
                ws_folder,
                remote_user,
                &BTreeMap::new(),
                &inner,
            );
            return Ok(LaunchCommand {
                program: engine.to_string(),
                args: exec_args,
                env: BTreeMap::new(),
                agent_label: format!("{} (DevContainer exec)", adapter.label()),
            });
        }
        let plan = build_container_run_plan(
            engine,
            pane_id,
            workspace_root,
            aliases,
            devcfg.as_ref(),
            &inner,
        )?;
        Ok(LaunchCommand {
            program: plan.engine,
            args: plan.command_args,
            env: BTreeMap::new(),
            agent_label: format!("{} (DevContainer)", adapter.label()),
        })
    } else {
        adapter.build_command(caps, extra_args)
    }
}

/// How an extensible coding-agent CLI accepts an initial interactive bootstrap prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptInjectionMode {
    /// Pass `<flag> <prompt>` (e.g. `copilot -i "<prompt>"`, `gemini -i "<prompt>"`).
    Flag(&'static str),
    /// Pass `<prompt>` as a positional argument (e.g. `claude "<prompt>"`, `codex "<prompt>"`).
    Positional,
    /// Rely on workspace context files (`AGENTS.md`, `CLAUDE.md`, `.tm/self-evolve-brief.md`)
    /// without passing CLI prompt flags.
    ContextFileOnly,
}

/// Extensible profile describing a well-known coding agent CLI for Self-Improve panes.
/// Adding support for a new agent requires only appending an entry to [`SELF_IMPROVE_AGENT_PROFILES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfImproveAgentProfile {
    pub id: &'static str,
    pub label: &'static str,
    pub binary: &'static str,
    pub runtime_kind: RuntimeKind,
    pub prompt_injection: PromptInjectionMode,
}

pub const SELF_IMPROVE_AGENT_PROFILES: &[SelfImproveAgentProfile] = &[
    SelfImproveAgentProfile {
        id: "copilot",
        label: "Copilot",
        binary: "copilot",
        runtime_kind: RuntimeKind::CopilotCli,
        prompt_injection: PromptInjectionMode::Flag("-i"),
    },
    SelfImproveAgentProfile {
        id: "claude",
        label: "Claude",
        binary: "claude",
        runtime_kind: RuntimeKind::ClaudeCode,
        prompt_injection: PromptInjectionMode::Positional,
    },
    SelfImproveAgentProfile {
        id: "codex",
        label: "Codex",
        binary: "codex",
        runtime_kind: RuntimeKind::CodexCli,
        prompt_injection: PromptInjectionMode::Positional,
    },
    SelfImproveAgentProfile {
        id: "opencode",
        label: "OpenCode",
        binary: "opencode",
        runtime_kind: RuntimeKind::OpenCode,
        prompt_injection: PromptInjectionMode::ContextFileOnly,
    },
    SelfImproveAgentProfile {
        id: "gemini",
        label: "Gemini",
        binary: "gemini",
        runtime_kind: RuntimeKind::GeminiCli,
        prompt_injection: PromptInjectionMode::Flag("-i"),
    },
    SelfImproveAgentProfile {
        id: "aider",
        label: "Aider",
        binary: "aider",
        runtime_kind: RuntimeKind::LoginShell,
        prompt_injection: PromptInjectionMode::Flag("--message"),
    },
    SelfImproveAgentProfile {
        id: "shell",
        label: "Shell",
        binary: "",
        runtime_kind: RuntimeKind::LoginShell,
        prompt_injection: PromptInjectionMode::ContextFileOnly,
    },
];

pub fn find_self_improve_agent(profile_id: &str) -> Option<&'static SelfImproveAgentProfile> {
    let needle = profile_id.trim().to_ascii_lowercase();
    SELF_IMPROVE_AGENT_PROFILES.iter().find(|p| p.id == needle)
}

/// Build `(RuntimeKind, extra_args)` for launching an extensible Self-Improve agent profile.
///
/// For built-in adapters (`copilot`, `opencode`), uses their native `RuntimeKind`. For other
/// well-known agents (`claude`, `codex`, `gemini`, `aider`), launches inside the user's Login
/// Shell (`-l -c 'exec <binary> ...'`) so PATH managers (`nvm`, `volta`, `~/.local/bin`, etc.)
/// are loaded automatically; if the binary is missing, drops cleanly into an interactive shell
/// with a one-line notice.
pub fn build_self_improve_launch_args(
    profile: &SelfImproveAgentProfile,
    bootstrap_prompt: &str,
    caps: &ServerCapabilities,
) -> (RuntimeKind, Vec<String>) {
    if profile.binary.is_empty() {
        return (RuntimeKind::LoginShell, Vec::new());
    }

    let mut cli_args = Vec::new();
    match profile.prompt_injection {
        PromptInjectionMode::Flag(flag) => {
            cli_args.push(flag.to_string());
            cli_args.push(bootstrap_prompt.to_string());
        }
        PromptInjectionMode::Positional => {
            cli_args.push(bootstrap_prompt.to_string());
        }
        PromptInjectionMode::ContextFileOnly => {}
    }

    match profile.runtime_kind {
        RuntimeKind::CopilotCli if caps.copilot_cli.installed => {
            (RuntimeKind::CopilotCli, cli_args)
        }
        RuntimeKind::OpenCode if caps.opencode.installed => (RuntimeKind::OpenCode, cli_args),
        RuntimeKind::ClaudeCode if caps.claude_cli.installed => (RuntimeKind::ClaudeCode, cli_args),
        RuntimeKind::CodexCli if caps.codex_cli.installed => (RuntimeKind::CodexCli, cli_args),
        RuntimeKind::GeminiCli if caps.gemini_cli.installed => (RuntimeKind::GeminiCli, cli_args),
        _ => {
            // Run via interactive login shell so user PATH (nvm/cargo/local bin) is active,
            // and fall back gracefully to a shell if the requested CLI is not installed.
            let quoted_args = cli_args
                .iter()
                .map(|a| shell_single_quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            let cmd = if quoted_args.is_empty() {
                format!(
                    "if command -v {bin} >/dev/null 2>&1; then exec {bin}; else echo '[Teammate] {label} ({bin}) not found in PATH — context is ready in .tm/self-evolve-brief.md'; exec $SHELL -l; fi",
                    bin = profile.binary,
                    label = profile.label,
                )
            } else {
                format!(
                    "if command -v {bin} >/dev/null 2>&1; then exec {bin} {args}; else echo '[Teammate] {label} ({bin}) not found in PATH — context is ready in .tm/self-evolve-brief.md'; exec $SHELL -l; fi",
                    bin = profile.binary,
                    label = profile.label,
                    args = quoted_args,
                )
            };
            (RuntimeKind::LoginShell, vec!["-l".into(), "-c".into(), cmd])
        }
    }
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmate_domain::ToolProbe;

    #[test]
    fn refuses_uninstalled_opencode_and_allows_installed_copilot() {
        let caps = ServerCapabilities {
            default_shell: "/bin/bash".into(),
            copilot_cli: ToolProbe {
                installed: true,
                version: Some("1.0.80".into()),
                path: Some("/usr/local/bin/copilot".into()),
                ..Default::default()
            },
            opencode: ToolProbe::default(),
            ..Default::default()
        };

        let ok = resolve_launch_command(
            "s1",
            RuntimeKind::CopilotCli,
            false,
            Path::new("/tmp"),
            &[],
            &caps,
            &[],
        )
        .unwrap();
        assert_eq!(ok.program, "/usr/local/bin/copilot");

        let err = resolve_launch_command(
            "s2",
            RuntimeKind::OpenCode,
            false,
            Path::new("/tmp"),
            &[],
            &caps,
            &[],
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AdapterError::ToolNotInstalled { tool: "opencode" }
        ));
    }

    #[test]
    fn self_improve_agent_profiles_build_native_and_shell_launch_args() {
        let caps = ServerCapabilities {
            default_shell: "/bin/bash".into(),
            copilot_cli: ToolProbe {
                installed: true,
                version: Some("1.0.80".into()),
                path: Some("/usr/local/bin/copilot".into()),
                ..Default::default()
            },
            ..Default::default()
        };

        // Native probed Copilot CLI uses `-i <prompt>` directly.
        let copilot = find_self_improve_agent("copilot").unwrap();
        let (rt, args) = build_self_improve_launch_args(copilot, "improve debug", &caps);
        assert_eq!(rt, RuntimeKind::CopilotCli);
        assert_eq!(args, vec!["-i", "improve debug"]);

        // External well-known CLI (e.g. Claude Code) launches via LoginShell with graceful fallback.
        let claude = find_self_improve_agent("claude").unwrap();
        let (rt, args) = build_self_improve_launch_args(claude, "fix 'quote'", &caps);
        assert_eq!(rt, RuntimeKind::LoginShell);
        assert_eq!(args[0], "-l");
        assert_eq!(args[1], "-c");
        assert!(args[2].contains("command -v claude"));
        assert!(args[2].contains("exec claude"));
        assert!(args[2].contains("fix '\\''quote'\\''"));

        // Shell profile needs no wrapper args.
        let shell = find_self_improve_agent("shell").unwrap();
        let (rt, args) = build_self_improve_launch_args(shell, "ignored", &caps);
        assert_eq!(rt, RuntimeKind::LoginShell);
        assert!(args.is_empty());
    }
}
