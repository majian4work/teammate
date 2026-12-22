//! Read-only `~/.ssh/config` host discovery, Teammate-owned `servers.toml`,
//! live host capability probing (never auto-installing third-party CLIs),
//! and GitHub Releases server bootstrap with copyable manual fallback commands.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use teammate_domain::{
    GpuInfo, LocalVenv, PathAlias, ServerCapabilities, ServerRecord, ServerSource, ServerStatus,
    SshEndpoint, ToolProbe,
};
use thiserror::Error;

pub const DEFAULT_GITHUB_REPO: &str = "majian4work/teammate";

#[derive(Debug, Error)]
pub enum BootstrapError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml parse error: {0}")]
    TomlDe(#[from] toml::de::Error),
    #[error("toml serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("invalid server id: {0}")]
    InvalidServerId(String),
}

/// Read-only parser for OpenSSH client config (`~/.ssh/config`).
/// Never modifies any user SSH file; skips wildcard patterns (`*`, `?`, `!`).
pub fn discover_ssh_config_hosts() -> Vec<ServerRecord> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let config_path = home.join(".ssh").join("config");
    if !config_path.exists() {
        return Vec::new();
    }
    parse_ssh_config_file(&config_path).unwrap_or_default()
}

pub fn parse_ssh_config_file(path: &Path) -> Result<Vec<ServerRecord>, BootstrapError> {
    let mut visited = Vec::new();
    let mut endpoints = BTreeMap::new();
    parse_ssh_config_recursive(path, &mut visited, &mut endpoints)?;
    Ok(endpoints
        .into_values()
        .map(|ssh| ServerRecord {
            id: ssh.host_alias.clone(),
            node_id: None,
            display_name: ssh.host_alias.clone(),
            source: ServerSource::SshConfig,
            status: ServerStatus::NotInitialized,
            ssh: Some(ssh),
            mesh_addr: None,
            daemon_version: None,
            default_workspace_root: None,
            capabilities: ServerCapabilities::default(),
            path_aliases: Vec::new(),
            local_venvs: Vec::new(),
            last_seen_at: None,
        })
        .collect())
}

fn parse_ssh_config_recursive(
    path: &Path,
    visited: &mut Vec<PathBuf>,
    out: &mut BTreeMap<String, SshEndpoint>,
) -> Result<(), BootstrapError> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if visited.contains(&canonical) {
        return Ok(());
    }
    visited.push(canonical);

    let content = std::fs::read_to_string(path)?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut active_hosts: Vec<String> = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Strip inline comments conservatively if preceded by whitespace.
        let line = line.split(" #").next().unwrap_or(line).trim();
        let Some((keyword, rest)) = split_ssh_directive(line) else {
            continue;
        };
        match keyword.to_ascii_lowercase().as_str() {
            "include" => {
                for pattern in rest.split_whitespace() {
                    let expanded = expand_tilde_or_relative(pattern, base_dir);
                    if let Ok(paths) = glob::glob(&expanded.to_string_lossy()) {
                        for entry in paths.flatten() {
                            if entry.is_file() {
                                let _ = parse_ssh_config_recursive(&entry, visited, out);
                            }
                        }
                    }
                }
            }
            "host" => {
                active_hosts.clear();
                for token in rest.split_whitespace() {
                    if is_concrete_host_pattern(token) {
                        active_hosts.push(token.to_string());
                        out.entry(token.to_string()).or_insert_with(|| SshEndpoint {
                            host_alias: token.to_string(),
                            hostname: token.to_string(),
                            ..Default::default()
                        });
                    }
                }
            }
            "match" => {
                active_hosts.clear();
            }
            "hostname" => {
                for host in &active_hosts {
                    if let Some(ep) = out.get_mut(host) {
                        ep.hostname = rest.to_string();
                    }
                }
            }
            "user" => {
                for host in &active_hosts {
                    if let Some(ep) = out.get_mut(host) {
                        ep.user = Some(rest.to_string());
                    }
                }
            }
            "port" => {
                if let Ok(port) = rest.parse::<u16>() {
                    for host in &active_hosts {
                        if let Some(ep) = out.get_mut(host) {
                            ep.port = Some(port);
                        }
                    }
                }
            }
            "identityfile" => {
                for host in &active_hosts {
                    if let Some(ep) = out.get_mut(host) {
                        ep.identity_file = Some(rest.to_string());
                    }
                }
            }
            "proxyjump" => {
                for host in &active_hosts {
                    if let Some(ep) = out.get_mut(host) {
                        ep.proxy_jump = Some(rest.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn split_ssh_directive(line: &str) -> Option<(&str, &str)> {
    let idx = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = line[..idx].trim();
    let val = line[idx + 1..].trim_start_matches([' ', '\t', '=']).trim();
    if key.is_empty() || val.is_empty() {
        return None;
    }
    Some((key, val.trim_matches('"')))
}

fn is_concrete_host_pattern(token: &str) -> bool {
    !token.is_empty() && !token.contains('*') && !token.contains('?') && !token.starts_with('!')
}

fn expand_tilde_or_relative(pattern: &str, base_dir: &Path) -> PathBuf {
    if let Some(stripped) = pattern.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(stripped);
    }
    let p = PathBuf::from(pattern);
    if p.is_absolute() {
        p
    } else {
        base_dir.join(p)
    }
}

/// Teammate-owned `servers.toml` file (stores custom servers + server-local Path Aliases & Venvs).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CustomServersFile {
    #[serde(default)]
    pub servers: Vec<CustomServerEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomServerEntry {
    pub id: String,
    pub display_name: String,
    pub hostname: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub identity_file: Option<String>,
    #[serde(default)]
    pub default_workspace_root: Option<String>,
    #[serde(default)]
    pub path_aliases: Vec<PathAlias>,
    #[serde(default)]
    pub local_venvs: Vec<LocalVenv>,
}

impl CustomServerEntry {
    pub fn into_server_record(self) -> ServerRecord {
        ServerRecord {
            id: self.id.clone(),
            node_id: None,
            display_name: self.display_name,
            source: ServerSource::Custom,
            status: ServerStatus::NotInitialized,
            ssh: Some(SshEndpoint {
                host_alias: self.id,
                hostname: self.hostname,
                user: self.user,
                port: self.port,
                identity_file: self.identity_file,
                proxy_jump: None,
            }),
            mesh_addr: None,
            daemon_version: None,
            default_workspace_root: self.default_workspace_root,
            capabilities: ServerCapabilities::default(),
            path_aliases: self.path_aliases,
            local_venvs: self.local_venvs,
            last_seen_at: None,
        }
    }
}

pub fn load_custom_servers(path: &Path) -> Result<CustomServersFile, BootstrapError> {
    if !path.exists() {
        return Ok(CustomServersFile::default());
    }
    let content = std::fs::read_to_string(path)?;
    Ok(toml::from_str(&content)?)
}

pub fn save_custom_servers(path: &Path, file: &CustomServersFile) -> Result<(), BootstrapError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let content = toml::to_string_pretty(file)?;
    std::fs::write(path, content)?;
    Ok(())
}

/// Live local host capability prober (strictly read-only; never installs third-party tools).
pub fn probe_local_capabilities() -> ServerCapabilities {
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let hostname = hostname_best_effort();
    let default_shell = default_shell_best_effort();

    let git = probe_tool("git", &["--version"], &[]);
    let gh = probe_tool("gh", &["--version"], &[]);
    let copilot_cli = probe_tool("copilot", &["--version"], &extra_user_bin_dirs());
    let opencode = probe_tool("opencode", &["--version"], &extra_user_bin_dirs());
    let docker = probe_tool("docker", &["--version"], &[]);
    let docker_daemon_running =
        docker.installed && command_succeeds(docker.path.as_deref().unwrap_or("docker"), &["info"]);
    let podman = probe_tool("podman", &["--version"], &[]);
    let podman_daemon_running =
        podman.installed && command_succeeds(podman.path.as_deref().unwrap_or("podman"), &["info"]);
    let cargo = probe_tool("cargo", &["--version"], &extra_user_bin_dirs());
    let gpus = probe_nvidia_gpus();

    ServerCapabilities {
        os,
        arch,
        hostname,
        default_shell,
        git,
        gh,
        copilot_cli,
        opencode,
        docker,
        docker_daemon_running,
        podman,
        podman_daemon_running,
        cargo,
        gpus,
        probed_at: Some(Utc::now()),
    }
}

fn extra_user_bin_dirs() -> Vec<PathBuf> {
    let mut dirs_list = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs_list.push(home.join(".local/bin"));
        dirs_list.push(home.join(".cargo/bin"));
        dirs_list.push(home.join(".npm-global/bin"));
        dirs_list.push(home.join(".opencode/bin"));
    }
    dirs_list
}

fn find_in_path_or_extras(binary: &str, extras: &[PathBuf]) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) && !binary.ends_with(".exe") {
        format!("{binary}.exe")
    } else {
        binary.to_string()
    };

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
            #[cfg(windows)]
            {
                let cmd_candidate = dir.join(format!("{binary}.cmd"));
                if cmd_candidate.is_file() {
                    return Some(cmd_candidate);
                }
            }
        }
    }
    for dir in extras {
        let candidate = dir.join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn probe_tool(binary: &str, version_args: &[&str], extras: &[PathBuf]) -> ToolProbe {
    let Some(path) = find_in_path_or_extras(binary, extras) else {
        return ToolProbe::default();
    };
    let version = Command::new(&path)
        .args(version_args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            text.lines().next().map(|l| l.trim().to_string())
        })
        .filter(|s| !s.is_empty());

    ToolProbe {
        installed: true,
        version,
        path: Some(path.to_string_lossy().to_string()),
    }
}

fn command_succeeds(binary: &str, args: &[&str]) -> bool {
    Command::new(binary)
        .args(args)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn probe_nvidia_gpus() -> Vec<GpuInfo> {
    let output = Command::new("nvidia-smi")
        .args([
            "--query-gpu=index,name,memory.total,memory.used,utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .output();
    let Ok(out) = output else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut gpus = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
        if parts.len() >= 5
            && let (Ok(index), Ok(total), Ok(used), Ok(util)) = (
                parts[0].parse::<u32>(),
                parts[2].parse::<u64>(),
                parts[3].parse::<u64>(),
                parts[4].parse::<u8>(),
            )
        {
            gpus.push(GpuInfo {
                index,
                name: parts[1].to_string(),
                memory_total_mb: total,
                memory_used_mb: used,
                utilization_pct: util,
            });
        }
    }
    gpus
}

fn hostname_best_effort() -> String {
    if let Ok(h) = std::env::var("HOSTNAME")
        && !h.is_empty()
    {
        return h;
    }
    if let Ok(h) = std::env::var("COMPUTERNAME")
        && !h.is_empty()
    {
        return h;
    }
    Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

fn default_shell_best_effort() -> String {
    #[cfg(windows)]
    {
        if find_in_path_or_extras("pwsh", &[]).is_some() {
            return "pwsh".to_string();
        }
        "powershell.exe".to_string()
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string())
    }
}

/// Planned GitHub Releases bootstrap + copyable manual fallback commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseBootstrapPlan {
    pub server_id: String,
    pub ssh_target: String,
    pub target_os: String,
    pub target_arch: String,
    pub release_tag: String,
    pub archive_filename: String,
    pub archive_url: String,
    pub checksums_url: String,
    pub auto_ssh_command: String,
    pub manual_desktop_scp_commands: Vec<String>,
    pub manual_direct_commands: Vec<String>,
}

pub fn build_github_release_plan(
    server_id: &str,
    ssh: Option<&SshEndpoint>,
    target_os: &str,
    target_arch: &str,
    release_tag: &str,
    join_peer_addr: &str,
    join_token: &str,
) -> ReleaseBootstrapPlan {
    let norm_os = match target_os.to_ascii_lowercase().as_str() {
        "windows" | "win32" | "win64" => "windows",
        "darwin" | "macos" => "macos",
        _ => "linux",
    };
    let lower_arch = target_arch.to_ascii_lowercase();
    let norm_arch = match lower_arch.as_str() {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        other => other,
    };

    let ext = if norm_os == "windows" { "zip" } else { "tar.gz" };
    let archive_filename = format!("teammate-server-{release_tag}-{norm_os}-{norm_arch}.{ext}");
    let base_url = if release_tag == "latest" {
        format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases/latest/download")
    } else {
        format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases/download/{release_tag}")
    };
    let archive_url = format!("{base_url}/{archive_filename}");
    let checksums_url = format!("{base_url}/SHA256SUMS.txt");

    let ssh_target = match ssh {
        Some(ep) if !ep.host_alias.is_empty() => ep.host_alias.clone(),
        Some(ep) => match &ep.user {
            Some(u) => format!("{u}@{}", ep.hostname),
            None => ep.hostname.clone(),
        },
        None => server_id.to_string(),
    };

    let (auto_ssh_command, manual_desktop_scp_commands, manual_direct_commands) =
        if norm_os == "windows" {
            let remote_ps = format!(
                "powershell -NoProfile -Command \"New-Item -ItemType Directory -Force $env:LOCALAPPDATA\\teammate\\bin | Out-Null; Invoke-WebRequest '{archive_url}' -OutFile $env:TEMP\\{archive_filename}; Expand-Archive -Force $env:TEMP\\{archive_filename} $env:LOCALAPPDATA\\teammate\\bin; & $env:LOCALAPPDATA\\teammate\\bin\\tmate.exe join {join_peer_addr} --token {join_token}\""
            );
            (
                format!("ssh {ssh_target} {remote_ps}"),
                vec![
                    "# Option A (air-gapped / blocked GitHub on server): download on your desktop and scp".to_string(),
                    format!("curl -fL \"{archive_url}\" -o \"{archive_filename}\""),
                    format!("curl -fL \"{checksums_url}\" -o SHA256SUMS.txt && sha256sum -c --ignore-missing SHA256SUMS.txt"),
                    format!("scp \"{archive_filename}\" {ssh_target}:~/{archive_filename}"),
                    format!("ssh {ssh_target} \"powershell -NoProfile -Command \\\"Expand-Archive -Force ~/{archive_filename} $env:LOCALAPPDATA\\teammate\\bin; & $env:LOCALAPPDATA\\teammate\\bin\\tmate.exe join {join_peer_addr} --token {join_token}\\\"\""),
                ],
                vec![
                    format!("# Option B (run directly on {server_id} PowerShell)"),
                    format!("Invoke-WebRequest \"{archive_url}\" -OutFile \"$env:TEMP\\{archive_filename}\""),
                    format!("Expand-Archive -Force \"$env:TEMP\\{archive_filename}\" \"$env:LOCALAPPDATA\\teammate\\bin\""),
                    format!("& \"$env:LOCALAPPDATA\\teammate\\bin\\tmate.exe\" join {join_peer_addr} --token {join_token}"),
                ],
            )
        } else {
            let remote_sh = format!(
                "set -euo pipefail; mkdir -p ~/.local/bin; tmp=$(mktemp -d); trap 'rm -rf \"$tmp\"' EXIT; curl -fsSL '{archive_url}' -o \"$tmp/{archive_filename}\"; curl -fsSL '{checksums_url}' -o \"$tmp/SHA256SUMS.txt\"; (cd \"$tmp\" && sha256sum -c --ignore-missing SHA256SUMS.txt); tar -xzf \"$tmp/{archive_filename}\" -C ~/.local/bin; ~/.local/bin/tmate join '{join_peer_addr}' --token '{join_token}'"
            );
            (
                format!("ssh {ssh_target} bash -lc \"{}\"", remote_sh.replace('"', "\\\"")),
                vec![
                    format!("# Option A (if {server_id} cannot reach GitHub Releases): download locally & scp"),
                    format!("curl -fL \"{archive_url}\" -o \"{archive_filename}\""),
                    format!("curl -fL \"{checksums_url}\" -o SHA256SUMS.txt && sha256sum -c --ignore-missing SHA256SUMS.txt"),
                    format!("scp \"{archive_filename}\" {ssh_target}:/tmp/{archive_filename}"),
                    format!("ssh {ssh_target} \"mkdir -p ~/.local/bin && tar -xzf /tmp/{archive_filename} -C ~/.local/bin && ~/.local/bin/tmate join '{join_peer_addr}' --token '{join_token}'\""),
                ],
                vec![
                    format!("# Option B (run directly on {server_id})"),
                    "mkdir -p ~/.local/bin".to_string(),
                    format!("curl -fL \"{archive_url}\" -o /tmp/{archive_filename}"),
                    format!("curl -fL \"{checksums_url}\" -o /tmp/SHA256SUMS.txt && (cd /tmp && sha256sum -c --ignore-missing SHA256SUMS.txt)"),
                    format!("tar -xzf /tmp/{archive_filename} -C ~/.local/bin"),
                    format!("~/.local/bin/tmate join '{join_peer_addr}' --token '{join_token}'"),
                ],
            )
        };

    ReleaseBootstrapPlan {
        server_id: server_id.to_string(),
        ssh_target,
        target_os: norm_os.to_string(),
        target_arch: norm_arch.to_string(),
        release_tag: release_tag.to_string(),
        archive_filename,
        archive_url,
        checksums_url,
        auto_ssh_command,
        manual_desktop_scp_commands,
        manual_direct_commands,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_ssh_config_read_only_and_skips_wildcards() {
        let dir = tempdir().unwrap();
        let cfg = dir.path().join("config");
        std::fs::write(
            &cfg,
            r#"
# Global defaults must be skipped
Host *
    ServerAliveInterval 60

Host gpu-01
    HostName 10.0.0.11
    User mlops
    Port 2222
    IdentityFile ~/.ssh/id_ed25519

Host gpu-02 gpu-03 *.internal
    HostName 10.0.0.22
    User alice
"#,
        )
        .unwrap();

        let hosts = parse_ssh_config_file(&cfg).unwrap();
        let ids: Vec<&str> = hosts.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["gpu-01", "gpu-02", "gpu-03"]);

        let g1 = &hosts[0];
        assert_eq!(g1.source, ServerSource::SshConfig);
        assert_eq!(g1.status, ServerStatus::NotInitialized);
        let ssh1 = g1.ssh.as_ref().unwrap();
        assert_eq!(ssh1.hostname, "10.0.0.11");
        assert_eq!(ssh1.user.as_deref(), Some("mlops"));
        assert_eq!(ssh1.port, Some(2222));
    }

    #[test]
    fn custom_servers_roundtrip_in_teammate_toml() {
        let dir = tempdir().unwrap();
        let toml_path = dir.path().join("servers.toml");
        let file = CustomServersFile {
            servers: vec![CustomServerEntry {
                id: "lab-box".into(),
                display_name: "Lab Box".into(),
                hostname: "192.168.1.99".into(),
                user: Some("dev".into()),
                port: Some(22),
                identity_file: None,
                default_workspace_root: Some("/srv/workspaces".into()),
                path_aliases: vec![PathAlias {
                    name: "models".into(),
                    local_path: "/data/models".into(),
                    read_only: true,
                    description: "Weights".into(),
                }],
                local_venvs: vec![LocalVenv {
                    name: "cuda124".into(),
                    local_path: "/opt/venvs/cu124".into(),
                    python_version: Some("3.12".into()),
                }],
            }],
        };
        save_custom_servers(&toml_path, &file).unwrap();
        let loaded = load_custom_servers(&toml_path).unwrap();
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].path_aliases[0].name, "models");
    }

    #[test]
    fn github_release_plan_generates_fallback_instructions() {
        let plan = build_github_release_plan(
            "gpu-03",
            None,
            "linux",
            "x86_64",
            "v0.1.0",
            "10.0.0.1:47200",
            "tok-abc",
        );
        assert!(plan.archive_url.contains("teammate-server-v0.1.0-linux-x86_64.tar.gz"));
        assert!(plan.manual_desktop_scp_commands.iter().any(|l| l.contains("scp")));
        assert!(plan.manual_direct_commands.iter().any(|l| l.contains("tmate join")));
    }

    #[test]
    fn live_local_probe_reports_os_and_arch() {
        let caps = probe_local_capabilities();
        assert!(!caps.os.is_empty());
        assert!(!caps.arch.is_empty());
        assert!(caps.probed_at.is_some());
    }
}
