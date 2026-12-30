//! Dev Container isolation planner for `copilot-cli`, `opencode`, and isolated Login Shells.
//!
//! Enforces strict least-privilege mounts:
//! - ONLY the active Workspace / Task Folder is mounted `rw`.
//! - Selected server-local Path Aliases are mounted strictly `ro` at `/tm/<alias>`.
//! - Host `~/.ssh`, `~/.config/gh`, and OS keychains are NEVER bind-mounted.

use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use thiserror::Error;
use tmate_domain::PathAlias;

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

fn deserialize_ports<'de, D>(deserializer: D) -> Result<Vec<u16>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: Option<Vec<serde_json::Value>> = Option::deserialize(deserializer)?;
    let mut ports = Vec::new();
    for val in raw.unwrap_or_default() {
        if let Some(n) = val.as_u64()
            && let Ok(p) = u16::try_from(n)
        {
            ports.push(p);
        } else if let Some(s) = val.as_str()
            && let Ok(p) = s.trim().parse::<u16>()
        {
            ports.push(p);
        }
    }
    Ok(ports)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevContainerConfig {
    pub name: Option<String>,
    pub image: Option<String>,
    pub workspace_folder: Option<String>,
    pub remote_user: Option<String>,
    #[serde(default, deserialize_with = "deserialize_ports")]
    pub forward_ports: Vec<u16>,
    #[serde(default)]
    pub container_env: BTreeMap<String, String>,
    #[serde(default)]
    pub post_create_command: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevContainerInspection {
    pub detected: bool,
    pub config_path: Option<String>,
    pub name: Option<String>,
    pub image: String,
    pub workspace_folder: String,
    pub remote_user: Option<String>,
    pub forward_ports: Vec<u16>,
    pub container_engine: Option<String>,
    pub running_container: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRunPlan {
    pub engine: String,
    pub image: String,
    pub container_name: String,
    pub workspace_mount: String,
    pub readonly_mounts: Vec<String>,
    pub env_args: Vec<String>,
    pub port_args: Vec<String>,
    pub command_args: Vec<String>,
}

/// Strip JSONC `//` line comments and `/* ... */` block comments without corrupting quoted strings
/// (such as URLs like `https://...`).
pub fn strip_jsonc_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut in_str = false;
    let mut escape = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

pub fn find_devcontainer_config_path(workspace_root: &Path) -> Option<std::path::PathBuf> {
    let candidates = [
        workspace_root.join(".devcontainer/devcontainer.json"),
        workspace_root.join(".devcontainer.json"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

pub fn load_devcontainer_config(
    workspace_root: &Path,
) -> Result<Option<DevContainerConfig>, DevContainerError> {
    let Some(path) = find_devcontainer_config_path(workspace_root) else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(&path)?;
    let cleaned = strip_jsonc_comments(&raw);
    let parsed: DevContainerConfig = serde_json::from_str(&cleaned)?;
    Ok(Some(parsed))
}

/// Deterministic short tag for identifying a workspace's managed Dev Container.
pub fn workspace_container_label(workspace_root: &Path) -> String {
    let raw = workspace_root.to_string_lossy();
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in raw.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("tm-ws-{hash:012x}")
}

/// Query Docker/Podman for an already-running Teammate-managed container for `workspace_root`.
pub fn find_running_workspace_container(engine: &str, workspace_root: &Path) -> Option<String> {
    let label = workspace_container_label(workspace_root);
    #[allow(unused_mut)]
    let mut cmd = Command::new(engine);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd
        .args([
            "ps",
            "--filter",
            &format!("label=tmate.workspace={label}"),
            "--format",
            "{{.Names}}",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

/// Inspect a workspace directory for `devcontainer.json` and any live managed container.
pub fn inspect_workspace_devcontainer(
    workspace_root: &Path,
    engine: Option<&str>,
) -> DevContainerInspection {
    let config_path = find_devcontainer_config_path(workspace_root);
    let parsed = load_devcontainer_config(workspace_root).ok().flatten();
    let running_container =
        engine.and_then(|eng| find_running_workspace_container(eng, workspace_root));

    DevContainerInspection {
        detected: config_path.is_some(),
        config_path: config_path.map(|p| p.to_string_lossy().to_string()),
        name: parsed.as_ref().and_then(|c| c.name.clone()),
        image: parsed
            .as_ref()
            .and_then(|c| c.image.clone())
            .unwrap_or_else(|| DEFAULT_DEVCONTAINER_IMAGE.to_string()),
        workspace_folder: parsed
            .as_ref()
            .and_then(|c| c.workspace_folder.clone())
            .unwrap_or_else(|| "/workspace".to_string()),
        remote_user: parsed.as_ref().and_then(|c| c.remote_user.clone()),
        forward_ports: parsed
            .as_ref()
            .map(|c| c.forward_ports.clone())
            .unwrap_or_default(),
        container_engine: engine.map(str::to_string),
        running_container,
    }
}

/// Build `docker exec -it ...` arguments to attach directly into a running workspace Dev Container.
pub fn build_container_exec_args(
    container_name: &str,
    workspace_folder: &str,
    remote_user: Option<&str>,
    extra_env: &BTreeMap<String, String>,
    inner_command: &[String],
) -> Vec<String> {
    let mut args = vec!["exec".to_string(), "-it".to_string()];
    if let Some(u) = remote_user.filter(|s| !s.trim().is_empty()) {
        args.push("-u".to_string());
        args.push(u.to_string());
    }
    args.push("-w".to_string());
    args.push(workspace_folder.to_string());
    for (k, v) in extra_env {
        args.push("-e".to_string());
        args.push(format!("{k}={v}"));
    }
    args.push(container_name.to_string());
    args.extend(inner_command.iter().cloned());
    args
}

pub fn build_container_run_plan(
    engine: &str,
    pane_id: &str,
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
    let remote_user = config.and_then(|c| c.remote_user.clone());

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
    if let Some(cfg) = config {
        for (k, v) in &cfg.container_env {
            env_args.push(format!("{k}={v}"));
        }
    }

    let mut port_args = Vec::new();
    if let Some(cfg) = config {
        for port in &cfg.forward_ports {
            // Bind forwarded ports strictly to loopback so dev servers aren't exposed publicly.
            port_args.push(format!("127.0.0.1:{port}:{port}"));
        }
    }

    let ws_label = workspace_container_label(workspace_root);
    let container_name = format!("tm-{}", pane_id.replace('_', "-"));
    let workspace_mount = format!("{host_ws}:{container_ws}:rw");

    let mut command_args = vec![
        "run".to_string(),
        "--rm".to_string(),
        "-it".to_string(),
        "--name".to_string(),
        container_name.clone(),
        "--label".to_string(),
        "tmate.managed=true".to_string(),
        "--label".to_string(),
        format!("tmate.workspace={ws_label}"),
        "-w".to_string(),
        container_ws,
        "-v".to_string(),
        workspace_mount.clone(),
    ];
    if let Some(u) = remote_user.filter(|s| !s.trim().is_empty()) {
        command_args.push("-u".to_string());
        command_args.push(u);
    }
    for p in &port_args {
        command_args.push("-p".to_string());
        command_args.push(p.clone());
    }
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
        port_args,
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
    use tempfile::tempdir;

    #[test]
    fn rejects_mounting_host_ssh_and_mounts_aliases_read_only() {
        let alias = PathAlias {
            name: "models".into(),
            local_path: "/mnt/nvme/models".into(),
            read_only: true,
            description: "Local weights".into(),
            ..Default::default()
        };
        let cfg = DevContainerConfig {
            name: Some("Rust GPU".into()),
            image: Some("rust:1.85-bookworm".into()),
            workspace_folder: Some("/workspaces/app".into()),
            remote_user: Some("vscode".into()),
            forward_ports: vec![8080],
            container_env: BTreeMap::from([("RUST_BACKTRACE".into(), "1".into())]),
            post_create_command: None,
        };
        let plan = build_container_run_plan(
            "docker",
            "pane-1",
            Path::new("/srv/ws/rag"),
            &[alias],
            Some(&cfg),
            &["copilot".into()],
        )
        .unwrap();
        assert_eq!(plan.readonly_mounts, vec!["/mnt/nvme/models:/tm/models:ro"]);
        assert!(plan.env_args.contains(&"TM_MODELS=/tm/models".to_string()));
        assert!(plan.env_args.contains(&"RUST_BACKTRACE=1".to_string()));
        assert_eq!(plan.port_args, vec!["127.0.0.1:8080:8080"]);
        assert!(plan.command_args.contains(&"vscode".to_string()));

        let bad_alias = PathAlias {
            name: "keys".into(),
            local_path: "/home/user/.ssh".into(),
            read_only: true,
            description: "Forbidden".into(),
            ..Default::default()
        };
        assert!(matches!(
            build_container_run_plan(
                "docker",
                "pane-2",
                Path::new("/srv/ws"),
                &[bad_alias],
                None,
                &["bash".into()]
            ),
            Err(DevContainerError::ForbiddenMount(_))
        ));
    }

    #[test]
    fn parses_jsonc_devcontainer_with_comments_ports_and_urls() {
        let tmp = tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".devcontainer")).unwrap();
        std::fs::write(
            tmp.path().join(".devcontainer/devcontainer.json"),
            r#"{
                // Teammate devcontainer config
                "name": "ML Workbench",
                "image": "mcr.microsoft.com/devcontainers/python:3.12",
                /* block comment */
                "forwardPorts": [8888, "3000"],
                "containerEnv": {
                    "DOCS_URL": "https://example.com/docs"
                }
            }"#,
        )
        .unwrap();

        let info = inspect_workspace_devcontainer(tmp.path(), None);
        assert!(info.detected);
        assert_eq!(info.name.as_deref(), Some("ML Workbench"));
        assert_eq!(info.image, "mcr.microsoft.com/devcontainers/python:3.12");
        assert_eq!(info.forward_ports, vec![8888, 3000]);

        let exec = build_container_exec_args(
            "tm-existing",
            "/workspace",
            Some("vscode"),
            &BTreeMap::from([(
                "TMATE_CRED_PROXY_URL".into(),
                "http://127.0.0.1:9999".into(),
            )]),
            &["/bin/bash".into(), "-l".into()],
        );
        assert_eq!(exec[0], "exec");
        assert!(exec.contains(&"tm-existing".to_string()));
        assert!(exec.contains(&"TMATE_CRED_PROXY_URL=http://127.0.0.1:9999".to_string()));
    }
}
