//! Dev Container isolation planner for `copilot-cli`, `opencode`, and isolated Login Shells.
//!
//! Enforces strict least-privilege mounts:
//! - ONLY the active Workspace / Task Folder is mounted `rw`.
//! - Selected server-local Path Aliases are mounted strictly `ro` at `/tm/<alias>`.
//! - Host `~/.ssh`, `~/.config/gh`, and OS keychains are NEVER bind-mounted.

use serde::{Deserialize, Serialize};
use std::path::Path;
use teammate_domain::PathAlias;
use thiserror::Error;

pub const DEFAULT_DEVCONTAINER_IMAGE: &str = "mcr.microsoft.com/devcontainers/base:ubuntu";

#[derive(Debug, Error)]
pub enum DevContainerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid devcontainer.json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("forbidden host credential mount rejected: {0}")]
    ForbiddenMount(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevContainerConfig {
    pub name: Option<String>,
    pub image: Option<String>,
    pub workspace_folder: Option<String>,
    pub remote_user: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRunPlan {
    pub engine: String,
    pub image: String,
    pub container_name: String,
    pub workspace_mount: String,
    pub readonly_mounts: Vec<String>,
    pub env_args: Vec<String>,
    pub command_args: Vec<String>,
}

pub fn load_devcontainer_config(workspace_root: &Path) -> Result<Option<DevContainerConfig>, DevContainerError> {
    let candidates = [
        workspace_root.join(".devcontainer/devcontainer.json"),
        workspace_root.join(".devcontainer.json"),
    ];
    for path in candidates {
        if path.is_file() {
            let raw = std::fs::read_to_string(&path)?;
            // Strip simple `//` comment lines allowed in devcontainer.json (JSONC).
            let cleaned: String = raw
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            let parsed: DevContainerConfig = serde_json::from_str(&cleaned)?;
            return Ok(Some(parsed));
        }
    }
    Ok(None)
}

pub fn build_container_run_plan(
    engine: &str,
    session_id: &str,
    workspace_root: &Path,
    aliases: &[PathAlias],
    config: Option<&DevContainerConfig>,
    inner_command: &[String],
) -> Result<ContainerRunPlan, DevContainerError> {
    let image = config
        .and_then(|c| c.image.clone())
        .unwrap_or_else(|| DEFAULT_DEVCONTAINER_IMAGE.to_string());
    let container_ws = config
        .and_then(|c| c.workspace_folder.clone())
        .unwrap_or_else(|| "/workspace".to_string());

    let host_ws = workspace_root.to_string_lossy().to_string();
    validate_not_host_secret_dir(&host_ws)?;

    let mut readonly_mounts = Vec::new();
    let mut env_args = Vec::new();
    for alias in aliases {
        validate_not_host_secret_dir(&alias.local_path)?;
        let container_path = format!("/tm/{}", alias.name);
        readonly_mounts.push(format!("{}:{}:ro", alias.local_path, container_path));
        env_args.push(format!("{}={}", alias.env_var_name(), container_path));
    }

    let container_name = format!("tm-{}", session_id.replace('_', "-"));
    let workspace_mount = format!("{host_ws}:{container_ws}:rw");

    let mut command_args = vec![
        "run".to_string(),
        "--rm".to_string(),
        "-it".to_string(),
        "--name".to_string(),
        container_name.clone(),
        "-w".to_string(),
        container_ws,
        "-v".to_string(),
        workspace_mount.clone(),
    ];
    for ro in &readonly_mounts {
        command_args.push("-v".to_string());
        command_args.push(ro.clone());
    }
    for env in &env_args {
        command_args.push("-e".to_string());
        command_args.push(env.clone());
    }
    command_args.push(image.clone());
    command_args.extend(inner_command.iter().cloned());

    Ok(ContainerRunPlan {
        engine: engine.to_string(),
        image,
        container_name,
        workspace_mount,
        readonly_mounts,
        env_args,
        command_args,
    })
}

fn validate_not_host_secret_dir(path: &str) -> Result<(), DevContainerError> {
    let norm = path.replace('\\', "/");
    for forbidden in ["/.ssh", "/.config/gh", "/.gnupg", "/.aws"] {
        if norm.ends_with(forbidden) || norm.contains(&format!("{forbidden}/")) {
            return Err(DevContainerError::ForbiddenMount(path.to_string()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_mounting_host_ssh_and_mounts_aliases_read_only() {
        let alias = PathAlias {
            name: "models".into(),
            local_path: "/mnt/nvme/models".into(),
            read_only: true,
            description: "Local weights".into(),
        };
        let plan = build_container_run_plan(
            "docker",
            "sess-1",
            Path::new("/srv/ws/rag"),
            &[alias],
            None,
            &["copilot".into()],
        )
        .unwrap();
        assert_eq!(plan.readonly_mounts, vec!["/mnt/nvme/models:/tm/models:ro"]);
        assert!(plan.env_args.contains(&"TM_MODELS=/tm/models".to_string()));

        let bad_alias = PathAlias {
            name: "keys".into(),
            local_path: "/home/user/.ssh".into(),
            read_only: true,
            description: "Forbidden".into(),
        };
        assert!(matches!(
            build_container_run_plan("docker", "sess-2", Path::new("/srv/ws"), &[bad_alias], None, &["bash".into()]),
            Err(DevContainerError::ForbiddenMount(_))
        ));
    }
}
