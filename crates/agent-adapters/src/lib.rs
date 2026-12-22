//! Runtime & Agent adapters: Login Shell, `copilot-cli`, `opencode`, and optional Dev Container wrapping.
//!
//! Strictly enforces live capability probing: uninstalled CLIs return a clear error directing
//! the user to open a Login Shell rather than silently auto-installing third-party binaries.

use std::collections::BTreeMap;
use std::path::Path;
use teammate_devcontainer::{
    build_container_exec_args, build_container_run_plan, find_running_workspace_container,
    load_devcontainer_config,
};
use teammate_domain::{PathAlias, RuntimeKind, ServerCapabilities};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error(
        "{tool} is not installed on this server; open a Login Shell to install or authenticate it"
    )]
    ToolNotInstalled { tool: &'static str },
    #[error("no running Docker or Podman daemon was probed on this server")]
    ContainerEngineUnavailable,
    #[error("devcontainer error: {0}")]
    DevContainer(#[from] teammate_devcontainer::DevContainerError),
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
        if !cfg!(windows) && extra_args.is_empty() {
            args.push("-l".to_string());
        } else {
            args.extend(extra_args.iter().cloned());
        }

        Ok(LaunchCommand {
            program,
            args,
            env: BTreeMap::new(),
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

/// Resolve a requested runtime + optional Dev Container security isolation into a runnable command.
pub fn resolve_launch_command(
    session_id: &str,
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
    };

    let want_container = use_devcontainer || runtime == RuntimeKind::DevContainer;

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
            session_id,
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

#[cfg(test)]
mod tests {
    use super::*;
    use teammate_domain::ToolProbe;

    #[test]
    fn refuses_uninstalled_opencode_and_allows_installed_copilot() {
        let caps = ServerCapabilities {
            default_shell: "/bin/bash".into(),
            copilot_cli: ToolProbe {
                installed: true,
                version: Some("1.0.80".into()),
                path: Some("/usr/local/bin/copilot".into()),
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
}
