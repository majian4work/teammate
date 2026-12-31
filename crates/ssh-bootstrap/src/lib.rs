//! Read-only `~/.ssh/config` host discovery, Teammate-owned `servers.toml`,
//! live host capability probing (never auto-installing third-party CLIs),
//! and GitHub Releases server bootstrap with copyable manual fallback commands.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;
use tmate_domain::{
    GpuInfo, LocalVenv, PathAlias, ServerCapabilities, ServerRecord, ServerSource, ServerStatus,
    SshEndpoint, ToolProbe,
};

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
            id: tmate_domain::normalize_server_id(&ssh.host_alias),
            node_id: None,
            server_slug: None,
            server_slug_claimed: false,
            name_updated_at_ms: 0,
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
            is_local_alias: false,
            superseded: false,
            extra: Default::default(),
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
    if p.is_absolute() { p } else { base_dir.join(p) }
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
            id: tmate_domain::normalize_server_id(&self.id),
            node_id: None,
            server_slug: None,
            server_slug_claimed: false,
            name_updated_at_ms: 0,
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
                extra: Default::default(),
            }),
            mesh_addr: None,
            daemon_version: None,
            default_workspace_root: self.default_workspace_root,
            capabilities: ServerCapabilities::default(),
            path_aliases: self.path_aliases,
            local_venvs: self.local_venvs,
            last_seen_at: None,
            is_local_alias: false,
            superseded: false,
            extra: Default::default(),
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

/// Fast, zero-subprocess local host metadata used during daemon startup so IPC becomes
/// reachable immediately (full tool/GPU probing runs asynchronously in the background).
pub fn quick_local_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        hostname: hostname_best_effort(),
        default_shell: default_shell_best_effort(),
        mesh_capabilities: tmate_domain::default_mesh_capabilities(),
        ..ServerCapabilities::default()
    }
}

/// Build a `Command` that suppresses console window flashes on Windows (`CREATE_NO_WINDOW`).
fn hidden_command<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Live local host capability prober (strictly read-only; never installs third-party tools).
pub fn probe_local_capabilities() -> ServerCapabilities {
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let hostname = hostname_best_effort();
    let default_shell = default_shell_best_effort();

    let extras = extra_user_bin_dirs();
    let git = probe_tool("git", &["--version"], &[]);
    let gh = probe_tool("gh", &["--version"], &[]);
    let copilot_cli = probe_tool("copilot", &["--version"], &extras);
    let opencode = probe_tool("opencode", &["--version"], &extras);
    let claude_cli = probe_tool("claude", &["--version"], &extras);
    let codex_cli = probe_tool("codex", &["--version"], &extras);
    let gemini_cli = probe_tool("gemini", &["--version"], &extras);
    let mut detected_agents = Vec::new();
    if copilot_cli.installed {
        detected_agents.push("copilot".to_string());
    }
    if claude_cli.installed {
        detected_agents.push("claude".to_string());
    }
    if codex_cli.installed {
        detected_agents.push("codex".to_string());
    }
    if opencode.installed {
        detected_agents.push("opencode".to_string());
    }
    if gemini_cli.installed {
        detected_agents.push("gemini".to_string());
    }
    if find_in_path_or_extras("aider", &extras).is_some() {
        detected_agents.push("aider".to_string());
    }
    let docker = probe_tool("docker", &["--version"], &[]);
    let docker_daemon_running =
        docker.installed && command_succeeds(docker.path.as_deref().unwrap_or("docker"), &["info"]);
    let podman = probe_tool("podman", &["--version"], &[]);
    let podman_daemon_running =
        podman.installed && command_succeeds(podman.path.as_deref().unwrap_or("podman"), &["info"]);
    let cargo = probe_tool("cargo", &["--version"], &extras);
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
        claude_cli,
        codex_cli,
        gemini_cli,
        detected_agents,
        docker,
        docker_daemon_running,
        podman,
        podman_daemon_running,
        cargo,
        gpus,
        probed_at: Some(Utc::now()),
        mesh_capabilities: tmate_domain::default_mesh_capabilities(),
        extra: Default::default(),
    }
}

fn extra_user_bin_dirs() -> Vec<PathBuf> {
    let mut dirs_list = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs_list.push(home.join(".local/bin"));
        dirs_list.push(home.join(".cargo/bin"));
        dirs_list.push(home.join(".npm-global/bin"));
        dirs_list.push(home.join(".opencode/bin"));
        dirs_list.push(home.join(".volta/bin"));
        dirs_list.push(home.join(".bun/bin"));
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
    let version = hidden_command(&path)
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
        extra: Default::default(),
    }
}

fn command_succeeds(binary: &str, args: &[&str]) -> bool {
    hidden_command(binary)
        .args(args)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn probe_nvidia_gpus() -> Vec<GpuInfo> {
    let output = hidden_command("nvidia-smi")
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
                extra: Default::default(),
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
    hidden_command("hostname")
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
    #[serde(default)]
    pub join_peer_addr: String,
    #[serde(default)]
    pub join_token: String,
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

    let (archive_url, checksums_url, archive_filename) =
        tmate_domain::server_release_urls(DEFAULT_GITHUB_REPO, release_tag, norm_os, norm_arch)
            .unwrap_or_else(|_| {
                let ext = if norm_os == "windows" {
                    "zip"
                } else {
                    "tar.gz"
                };
                let filename = format!("tmate-server-{release_tag}-{norm_os}-{norm_arch}.{ext}");
                let base_url = if release_tag == "latest" {
                    format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases/latest/download")
                } else {
                    format!(
                        "https://github.com/{DEFAULT_GITHUB_REPO}/releases/download/{release_tag}"
                    )
                };
                (
                    format!("{base_url}/{filename}"),
                    format!("{base_url}/SHA256SUMS.txt"),
                    filename,
                )
            });

    let ssh_target = match ssh {
        Some(ep) if !ep.host_alias.is_empty() => ep.host_alias.clone(),
        Some(ep) => match &ep.user {
            Some(u) => format!("{u}@{}", ep.hostname),
            None => ep.hostname.clone(),
        },
        None => server_id.to_string(),
    };

    let (auto_ssh_command, manual_desktop_scp_commands, manual_direct_commands) = if norm_os
        == "windows"
    {
        let remote_ps = format!(
            "powershell -NoProfile -Command \"New-Item -ItemType Directory -Force $env:LOCALAPPDATA\\tmate\\bin | Out-Null; Invoke-WebRequest '{archive_url}' -OutFile $env:TEMP\\{archive_filename}; Expand-Archive -Force $env:TEMP\\{archive_filename} $env:LOCALAPPDATA\\tmate\\bin; & $env:LOCALAPPDATA\\tmate\\bin\\tmate.exe join {join_peer_addr} --token {join_token}\""
        );
        (
                format!("ssh {ssh_target} {remote_ps}"),
                vec![
                    "# Option A (air-gapped / blocked GitHub on server): download on your desktop and scp".to_string(),
                    format!("curl -fL \"{archive_url}\" -o \"{archive_filename}\""),
                    format!("curl -fL \"{checksums_url}\" -o SHA256SUMS.txt && sha256sum -c --ignore-missing SHA256SUMS.txt"),
                    format!("scp \"{archive_filename}\" {ssh_target}:~/{archive_filename}"),
                    format!("ssh {ssh_target} \"powershell -NoProfile -Command \\\"Expand-Archive -Force ~/{archive_filename} $env:LOCALAPPDATA\\tmate\\bin; & $env:LOCALAPPDATA\\tmate\\bin\\tmate.exe join {join_peer_addr} --token {join_token}\\\"\""),
                ],
                vec![
                    format!("# Option B (run directly on {server_id} PowerShell)"),
                    format!("Invoke-WebRequest \"{archive_url}\" -OutFile \"$env:TEMP\\{archive_filename}\""),
                    format!("Expand-Archive -Force \"$env:TEMP\\{archive_filename}\" \"$env:LOCALAPPDATA\\tmate\\bin\""),
                    format!("& \"$env:LOCALAPPDATA\\tmate\\bin\\tmate.exe\" join {join_peer_addr} --token {join_token}"),
                ],
            )
    } else {
        let remote_sh = format!(
            "set -eu; mkdir -p \"$HOME/.local/bin\"; tmp=$(mktemp -d); trap 'rm -rf \"$tmp\"' EXIT; curl -fsSL '{archive_url}' -o \"$tmp/{archive_filename}\"; curl -fsSL '{checksums_url}' -o \"$tmp/SHA256SUMS.txt\"; (cd \"$tmp\" && sha256sum -c --ignore-missing SHA256SUMS.txt); tar -xzf \"$tmp/{archive_filename}\" -C \"$HOME/.local/bin\"; \"$HOME/.local/bin/tmate\" join '{join_peer_addr}' --token '{join_token}'"
        );
        // Quote the `sh -c '...'` wrapper for the user's local shell so OpenSSH
        // receives it as one remote command string instead of splitting on spaces.
        let remote_wrapped = wrap_posix_sh(&remote_sh);
        let local_quoted_remote = format!("'{}'", remote_wrapped.replace('\'', r"'\''"));
        (
            format!("ssh {ssh_target} {local_quoted_remote}"),
            vec![
                format!(
                    "# Option A (if {server_id} cannot reach GitHub Releases): download locally & scp"
                ),
                format!("curl -fL \"{archive_url}\" -o \"{archive_filename}\""),
                format!(
                    "curl -fL \"{checksums_url}\" -o SHA256SUMS.txt && sha256sum -c --ignore-missing SHA256SUMS.txt"
                ),
                format!("scp \"{archive_filename}\" {ssh_target}:/tmp/{archive_filename}"),
                format!(
                    "ssh {ssh_target} \"mkdir -p ~/.local/bin && tar -xzf /tmp/{archive_filename} -C ~/.local/bin && ~/.local/bin/tmate join '{join_peer_addr}' --token '{join_token}'\""
                ),
            ],
            vec![
                format!("# Option B (run directly on {server_id})"),
                "mkdir -p ~/.local/bin".to_string(),
                format!("curl -fL \"{archive_url}\" -o /tmp/{archive_filename}"),
                format!(
                    "curl -fL \"{checksums_url}\" -o /tmp/SHA256SUMS.txt && (cd /tmp && sha256sum -c --ignore-missing SHA256SUMS.txt)"
                ),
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
        join_peer_addr: join_peer_addr.to_string(),
        join_token: join_token.to_string(),
        auto_ssh_command,
        manual_desktop_scp_commands,
        manual_direct_commands,
    }
}

/// Result of a non-destructive read-only SSH OS/arch/daemon probe against an uninitialized server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSshProbe {
    pub server_id: String,
    pub ssh_target: String,
    pub reachable: bool,
    pub detected_os: Option<String>,
    pub detected_arch: Option<String>,
    pub hostname: Option<String>,
    pub tmated_installed: bool,
    pub tmate_installed: bool,
    pub detail: String,
}

/// Outcome of attempting automatic GitHub Releases installation over SSH.
/// Whenever automatic download fails (blocked GitHub, air-gapped, auth issue),
/// `fallback_required` is `true` and `plan` carries copyable manual fallback commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteBootstrapExecution {
    pub succeeded: bool,
    pub fallback_required: bool,
    pub stdout: String,
    pub stderr: String,
    pub plan: ReleaseBootstrapPlan,
}

fn format_ssh_target(ep: &SshEndpoint) -> String {
    let host = if !ep.host_alias.is_empty() && ep.hostname == ep.host_alias {
        ep.host_alias.as_str()
    } else if !ep.hostname.is_empty() {
        ep.hostname.as_str()
    } else {
        ep.host_alias.as_str()
    };
    if let Some(u) = ep.user.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        format!("{u}@{host}")
    } else {
        host.to_string()
    }
}

/// Build safe non-interactive `ssh` arguments honoring either an `~/.ssh/config` host alias
/// or an explicit custom server endpoint from Teammate's `servers.toml`.
pub fn build_ssh_base_args(
    server_id: &str,
    ssh: Option<&SshEndpoint>,
    connect_timeout_secs: u64,
) -> (String, Vec<String>) {
    let mut args = vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ConnectionAttempts=1".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={}", connect_timeout_secs.clamp(2, 30)),
        "-o".to_string(),
        "StrictHostKeyChecking=accept-new".to_string(),
    ];

    let target = match ssh {
        Some(ep) => {
            if let Some(port) = ep.port {
                args.push("-p".to_string());
                args.push(port.to_string());
            }
            if let Some(id_file) = ep.identity_file.as_deref()
                && !id_file.trim().is_empty()
            {
                args.push("-i".to_string());
                args.push(id_file.to_string());
            }
            if let Some(jump) = ep.proxy_jump.as_deref()
                && !jump.trim().is_empty()
            {
                args.push("-J".to_string());
                args.push(jump.to_string());
            }
            format_ssh_target(ep)
        }
        None => server_id.to_string(),
    };

    args.push(target.clone());
    (target, args)
}

/// Normalize raw `uname -s` / `uname -m` output from a remote SSH probe.
pub fn parse_remote_probe_output(
    server_id: &str,
    ssh_target: &str,
    stdout: &str,
) -> RemoteSshProbe {
    let mut os = None;
    let mut arch = None;
    let mut hostname = None;
    let mut tmated_installed = false;
    let mut tmate_installed = false;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("TM_OS=") {
            let lc = val.trim().to_ascii_lowercase();
            os = Some(if lc.contains("linux") {
                "linux".to_string()
            } else if lc.contains("darwin") {
                "macos".to_string()
            } else if lc.contains("mingw")
                || lc.contains("msys")
                || lc.contains("cygwin")
                || lc.contains("windows")
            {
                "windows".to_string()
            } else {
                lc
            });
        } else if let Some(val) = trimmed.strip_prefix("TM_ARCH=") {
            let lc = val.trim().to_ascii_lowercase();
            arch = Some(match lc.as_str() {
                "x86_64" | "amd64" => "x86_64".to_string(),
                "aarch64" | "arm64" => "aarch64".to_string(),
                other => other.to_string(),
            });
        } else if let Some(val) = trimmed.strip_prefix("TM_HOST=") {
            if !val.trim().is_empty() {
                hostname = Some(val.trim().to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("TM_DAEMON=") {
            tmated_installed = !val.trim().is_empty();
        } else if let Some(val) = trimmed.strip_prefix("TM_CLI=") {
            tmate_installed = !val.trim().is_empty();
        }
    }

    let detail = format!(
        "SSH reachable: os={} arch={} host={} tmated={} tmate={}",
        os.as_deref().unwrap_or("unknown"),
        arch.as_deref().unwrap_or("unknown"),
        hostname.as_deref().unwrap_or(ssh_target),
        tmated_installed,
        tmate_installed
    );

    RemoteSshProbe {
        server_id: server_id.to_string(),
        ssh_target: ssh_target.to_string(),
        reachable: true,
        detected_os: os,
        detected_arch: arch,
        hostname,
        tmated_installed,
        tmate_installed,
        detail,
    }
}

/// Wrap a POSIX shell script in single-line `sh -c '...'` (escaping embedded single quotes
/// as `'\''`) so remote execution never depends on the remote user's login shell (zsh, fish,
/// csh/tcsh, etc.). Normalizing to a single line avoids `Unmatched '` errors under csh/tcsh
/// where literal newlines inside single quotes are rejected.
pub(crate) fn wrap_posix_sh(script: &str) -> String {
    // 1. Join backslash-newline line continuations into a single line.
    let mut joined_lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for raw_line in script.replace("\r\n", "\n").split('\n') {
        let trimmed = raw_line.trim();
        if current.is_empty() && (trimmed.is_empty() || trimmed.starts_with('#')) {
            continue;
        }
        if let Some(prefix) = trimmed.strip_suffix('\\') {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(prefix.trim_end());
        } else {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(trimmed);
            if !current.is_empty() {
                joined_lines.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        joined_lines.push(current);
    }

    // 2. Join POSIX statements on one line without inserting `;` after keywords/operators.
    let mut single_line = String::new();
    for stmt in joined_lines {
        if !single_line.is_empty() {
            let needs_space_only = single_line.ends_with(';')
                || single_line.ends_with('{')
                || single_line.ends_with('(')
                || single_line.ends_with('|')
                || single_line.ends_with('&')
                || ["then", "do", "else"].iter().any(|kw| {
                    single_line == *kw
                        || single_line.ends_with(&format!(" {kw}"))
                        || single_line.ends_with(&format!(";{kw}"))
                });
            if needs_space_only {
                single_line.push(' ');
            } else {
                single_line.push_str("; ");
            }
        }
        single_line.push_str(&stmt);
    }

    let escaped = single_line.replace('\'', r"'\''");
    format!("sh -c '{escaped}'")
}

pub fn build_ssh_probe_remote_cmd() -> String {
    wrap_posix_sh(
        r#"printf 'TM_OS=%s\nTM_ARCH=%s\nTM_HOST=%s\nTM_DAEMON=%s\nTM_CLI=%s\n' \
  "$(uname -s 2>/dev/null || echo unknown)" \
  "$(uname -m 2>/dev/null || echo unknown)" \
  "$(hostname 2>/dev/null || echo unknown)" \
  "$(command -v tmated 2>/dev/null || { [ -x "$HOME/.local/bin/tmated" ] && echo "$HOME/.local/bin/tmated"; } || true)" \
  "$(command -v tmate 2>/dev/null || { [ -x "$HOME/.local/bin/tmate" ] && echo "$HOME/.local/bin/tmate"; } || true)""#,
    )
}

/// Unescape byte sequences emitted by OpenSSH's `vis()`/`strnvis(VIS_SAFE|VIS_OCTAL)`
/// when formatting stderr messages. Scans left-to-right: doubled `\\` produces a single
/// literal `\`, and a fresh `\` followed by a high-bit octal sequence (`\200`..`\377`)
/// decodes to that raw byte. Low-bit numeric components (`< 0o200`) and escaped Windows
/// paths like `C:\\keys\\2024\\300_x\\id` are preserved intact.
pub(crate) fn unescape_openssh_octal(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() && raw[i + 1] == b'\\' {
            out.push(b'\\');
            i += 2;
        } else if raw[i] == b'\\'
            && i + 3 < raw.len()
            && matches!(raw[i + 1], b'2' | b'3')
            && (b'0'..=b'7').contains(&raw[i + 2])
            && (b'0'..=b'7').contains(&raw[i + 3])
        {
            let b = ((raw[i + 1] - b'0') << 6) | ((raw[i + 2] - b'0') << 3) | (raw[i + 3] - b'0');
            out.push(b);
            i += 4;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

#[cfg(windows)]
pub(crate) fn decode_bytes_with_win_codepage(
    bytes: &[u8],
    code_page: u32,
    strict: bool,
) -> Option<String> {
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }

    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    let flags = if strict { 0x0000_0008 } else { 0 }; // MB_ERR_INVALID_CHARS
    // SAFETY: `bytes` is a valid non-empty slice and `len` matches its byte length.
    let needed = unsafe {
        MultiByteToWideChar(
            code_page,
            flags,
            bytes.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
        )
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    // SAFETY: `wide` has capacity `needed` UTF-16 code units as returned by the first call.
    let written = unsafe {
        MultiByteToWideChar(
            code_page,
            flags,
            bytes.as_ptr(),
            len,
            wide.as_mut_ptr(),
            needed,
        )
    };
    if written <= 0 {
        return None;
    }
    wide.truncate(written as usize);
    Some(String::from_utf16_lossy(&wide))
}

/// Decode `ssh`/`scp` output bytes into UTF-8 text.
///
/// Windows OpenSSH formats localized Win32 error messages in the system ANSI/OEM code page
/// (e.g. CP936/GBK on Simplified Chinese Windows) and escapes non-ASCII bytes as octal
/// sequences (`\262\273...`). This unescapes high-bit octal escapes and decodes UTF-8 first,
/// falling back on Windows to `CP_ACP` and `CP_OEMCP` via `MultiByteToWideChar`.
pub fn decode_ssh_output(raw: &[u8]) -> String {
    let unescaped = unescape_openssh_octal(raw);
    if let Ok(text) = std::str::from_utf8(&unescaped) {
        return text.trim().to_string();
    }
    #[cfg(windows)]
    {
        const CP_ACP: u32 = 0;
        const CP_OEMCP: u32 = 1;
        if let Some(s) = decode_bytes_with_win_codepage(&unescaped, CP_ACP, true)
            .or_else(|| decode_bytes_with_win_codepage(&unescaped, CP_OEMCP, true))
            .or_else(|| decode_bytes_with_win_codepage(&unescaped, CP_ACP, false))
        {
            return s.trim().to_string();
        }
    }
    String::from_utf8_lossy(&unescaped).trim().to_string()
}

/// Probe a remote host's OS, CPU architecture, and existing Teammate binaries read-only over SSH.
pub fn probe_remote_ssh_host(
    server_id: &str,
    ssh: Option<&SshEndpoint>,
    timeout_secs: u64,
) -> RemoteSshProbe {
    let (target, mut args) = build_ssh_base_args(server_id, ssh, timeout_secs);
    args.push(build_ssh_probe_remote_cmd());

    match hidden_command("ssh").args(&args).output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_remote_probe_output(server_id, &target, &stdout)
        }
        Ok(out) => {
            let stderr = decode_ssh_output(&out.stderr);
            RemoteSshProbe {
                server_id: server_id.to_string(),
                ssh_target: target,
                reachable: false,
                detected_os: None,
                detected_arch: None,
                hostname: None,
                tmated_installed: false,
                tmate_installed: false,
                detail: if stderr.is_empty() {
                    format!("ssh exited with status {:?}", out.status.code())
                } else {
                    stderr
                },
            }
        }
        Err(e) => RemoteSshProbe {
            server_id: server_id.to_string(),
            ssh_target: target,
            reachable: false,
            detected_os: None,
            detected_arch: None,
            hostname: None,
            tmated_installed: false,
            tmate_installed: false,
            detail: format!("failed to invoke local ssh client: {e}"),
        },
    }
}

pub fn build_ssh_bootstrap_remote_cmd(plan: &ReleaseBootstrapPlan) -> String {
    let join_step = if !plan.join_peer_addr.is_empty() && !plan.join_token.is_empty() {
        format!(
            "; \"$HOME/.local/bin/tmate\" join '{}' --token '{}'",
            plan.join_peer_addr, plan.join_token
        )
    } else {
        String::new()
    };
    let script = format!(
        "set -eu; \
         TM_DATA_DIR=\"${{XDG_DATA_HOME:-$HOME/.local/share}}/tmate\"; \
         mkdir -p \"$HOME/.local/bin\" \"$TM_DATA_DIR\"; \
         tmp=$(mktemp -d); trap 'rm -rf \"$tmp\"' EXIT; \
         curl -fsSL --connect-timeout 10 --max-time 60 '{}' -o \"$tmp/{}\"; \
         curl -fsSL --connect-timeout 10 --max-time 30 '{}' -o \"$tmp/SHA256SUMS.txt\"; \
         (cd \"$tmp\" && sha256sum -c --ignore-missing SHA256SUMS.txt); \
         mkdir -p \"$tmp/bin\"; \
         tar -xzf \"$tmp/{}\" -C \"$tmp/bin\"; \
         find \"$tmp/bin\" -maxdepth 1 -type f | while IFS= read -r f; do \
           chmod +x \"$f\"; \
           err=$(\"$f\" --version 2>&1 >/dev/null) || {{ \
             req=$(printf '%s' \"$err\" | grep -oE 'GLIBC_[0-9]+\\.[0-9]+' | sed 's/^GLIBC_//' | sort -t. -k1,1n -k2,2n | tail -n1 || true); \
             host_glibc=$(command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | head -n1 | awk '{{if (tolower($0) ~ /musl/) print \"\"; else if ($NF ~ /^[0-9]+\\.[0-9]+$/) print $NF}}' || true); \
             if [ -n \"$req\" ] && [ -n \"$host_glibc\" ]; then \
               echo \"refusing to install $(basename \"$f\"): target glibc $host_glibc < required $req ($err)\" >&2; \
             else \
               echo \"refusing to install $(basename \"$f\"): binary failed to execute: $err\" >&2; \
             fi; \
             exit 1; \
           }}; \
         done; \
         find \"$tmp/bin\" -maxdepth 1 -type f -exec mv -f {{}} \"$HOME/.local/bin/\" ';'; \
         pkill -x tmated 2>/dev/null || true; \
         sleep 0.3; \
         rm -f \"$TM_DATA_DIR/tmated.sock\"; \
         if command -v setsid >/dev/null 2>&1; then \
           setsid -f \"$HOME/.local/bin/tmated\" --data-dir \"$TM_DATA_DIR\" --ipc \"$TM_DATA_DIR/tmated.sock\" \
             </dev/null >> \"$TM_DATA_DIR/tmated.log\" 2>&1; \
         else \
           nohup \"$HOME/.local/bin/tmated\" --data-dir \"$TM_DATA_DIR\" --ipc \"$TM_DATA_DIR/tmated.sock\" \
             </dev/null >> \"$TM_DATA_DIR/tmated.log\" 2>&1 & \
         fi; \
         for i in $(seq 1 75); do [ -S \"$TM_DATA_DIR/tmated.sock\" ] && break; sleep 0.2; done; \
         if [ ! -S \"$TM_DATA_DIR/tmated.sock\" ]; then \
           echo 'tmated socket did not become ready within 15s:' >&2; \
           tail -n 20 \"$TM_DATA_DIR/tmated.log\" >&2 || true; \
           exit 1; \
         fi{}; \
         echo 'BOOTSTRAP_INSTALLED_OK'",
        plan.archive_url,
        plan.archive_filename,
        plan.checksums_url,
        plan.archive_filename,
        join_step
    );
    wrap_posix_sh(&script)
}

/// Build the Windows PowerShell remote command used by `execute_remote_github_bootstrap`.
///
/// Enforces `$ErrorActionPreference='Stop'`, downloads `SHA256SUMS.txt`, verifies the archive's
/// SHA-256 digest via `Get-FileHash -Algorithm SHA256` before `Expand-Archive` (`exit 1` on
/// missing entry or mismatch), optionally runs `tmate.exe join`, and emits `BOOTSTRAP_INSTALLED_OK`.
pub fn build_ssh_bootstrap_windows_cmd(plan: &ReleaseBootstrapPlan) -> String {
    let join_step = if !plan.join_peer_addr.is_empty() && !plan.join_token.is_empty() {
        format!(
            "; & (Join-Path $bin 'tmate.exe') join '{}' --token '{}'; if ($LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}",
            plan.join_peer_addr, plan.join_token
        )
    } else {
        String::new()
    };
    format!(
        "powershell -NoProfile -Command \"$ErrorActionPreference='Stop'; \
         $bin = Join-Path $env:LOCALAPPDATA 'tmate\\bin'; \
         New-Item -ItemType Directory -Force $bin | Out-Null; \
         $archive = Join-Path $env:TEMP '{}'; \
         $sums = Join-Path $env:TEMP 'SHA256SUMS.txt'; \
         Invoke-WebRequest '{}' -OutFile $archive; \
         Invoke-WebRequest '{}' -OutFile $sums; \
         $line = Select-String -Path $sums -Pattern ('(^|\\s|\\*)' + [regex]::Escape('{}') + '$') | Select-Object -First 1; \
         if (-not $line) {{ Write-Error 'SHA256 entry missing for {}'; exit 1 }}; \
         $expected = ($line.Line.Trim() -split '\\s+')[0].ToLowerInvariant(); \
         $actual = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLowerInvariant(); \
         if ($actual -ne $expected) {{ Write-Error ('SHA256 mismatch for {}: expected ' + $expected + ', got ' + $actual); exit 1 }}; \
         Expand-Archive -Force $archive $bin{}; \
         Write-Output 'BOOTSTRAP_INSTALLED_OK'\"",
        plan.archive_filename,
        plan.archive_url,
        plan.checksums_url,
        plan.archive_filename,
        plan.archive_filename,
        plan.archive_filename,
        join_step
    )
}

/// Attempt automatic GitHub Releases download, SHA-256 verification, install, and `tmate join` over SSH.
/// On any failure (firewalled/air-gapped host or missing release asset), returns `fallback_required = true`
/// alongside copyable Option A (Desktop + SCP) and Option B (Direct) manual commands.
pub fn execute_remote_github_bootstrap(
    ssh: Option<&SshEndpoint>,
    plan: ReleaseBootstrapPlan,
    timeout_secs: u64,
) -> RemoteBootstrapExecution {
    let (_, mut args) = build_ssh_base_args(&plan.server_id, ssh, timeout_secs);
    let remote_cmd = if plan.target_os == "windows" {
        build_ssh_bootstrap_windows_cmd(&plan)
    } else {
        build_ssh_bootstrap_remote_cmd(&plan)
    };
    args.push(remote_cmd);

    match hidden_command("ssh").args(&args).output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let mut stderr = decode_ssh_output(&out.stderr);
            let marker_ok = stdout.contains("BOOTSTRAP_INSTALLED_OK");
            let ok = out.status.success() && marker_ok;
            if out.status.success() && !marker_ok {
                if !stderr.is_empty() {
                    stderr.push_str("; ");
                }
                stderr.push_str("remote bootstrap exited 0 without BOOTSTRAP_INSTALLED_OK marker");
            }
            RemoteBootstrapExecution {
                succeeded: ok,
                fallback_required: !ok,
                stdout,
                stderr,
                plan,
            }
        }
        Err(e) => RemoteBootstrapExecution {
            succeeded: false,
            fallback_required: true,
            stdout: String::new(),
            stderr: format!("failed to execute ssh bootstrap: {e}"),
            plan,
        },
    }
}

/// Build the POSIX `sh -c` command to start/join an existing remote installation.
pub fn build_ssh_existing_join_remote_cmd(plan: &ReleaseBootstrapPlan) -> String {
    let join_step = if !plan.join_peer_addr.is_empty() && !plan.join_token.is_empty() {
        format!(
            "; \"$ctl\" --ipc \"$TM_DATA_DIR/tmated.sock\" join '{}' --token '{}'",
            plan.join_peer_addr, plan.join_token
        )
    } else {
        String::new()
    };
    let script = format!(
        "set -eu; \
         TM_DATA_DIR=\"${{XDG_DATA_HOME:-$HOME/.local/share}}/tmate\"; \
         mkdir -p \"$TM_DATA_DIR\"; \
         tmated=$(command -v tmated 2>/dev/null || {{ [ -x \"$HOME/.local/bin/tmated\" ] && echo \"$HOME/.local/bin/tmated\"; }} || true); \
         ctl=$(command -v tmate 2>/dev/null || {{ [ -x \"$HOME/.local/bin/tmate\" ] && echo \"$HOME/.local/bin/tmate\"; }} || true); \
         if [ -z \"$tmated\" ] || [ -z \"$ctl\" ]; then echo 'existing binaries not found' >&2; exit 1; fi; \
         if ! \"$ctl\" --ipc \"$TM_DATA_DIR/tmated.sock\" status >/dev/null 2>&1; then \
           rm -f \"$TM_DATA_DIR/tmated.sock\"; \
           if command -v setsid >/dev/null 2>&1; then \
             setsid -f \"$tmated\" --data-dir \"$TM_DATA_DIR\" --ipc \"$TM_DATA_DIR/tmated.sock\" \
               </dev/null >> \"$TM_DATA_DIR/tmated.log\" 2>&1; \
           else \
             nohup \"$tmated\" --data-dir \"$TM_DATA_DIR\" --ipc \"$TM_DATA_DIR/tmated.sock\" \
               </dev/null >> \"$TM_DATA_DIR/tmated.log\" 2>&1 & \
           fi; \
           for i in $(seq 1 50); do [ -S \"$TM_DATA_DIR/tmated.sock\" ] && break; sleep 0.2; done; \
           if [ ! -S \"$TM_DATA_DIR/tmated.sock\" ]; then \
             echo 'existing tmated socket did not become ready' >&2; exit 1; \
           fi; \
         fi{}; \
         echo 'EXISTING_JOIN_OK'",
        join_step
    );
    wrap_posix_sh(&script)
}

/// Build the Windows PowerShell command to start/join an existing remote installation.
pub fn build_ssh_existing_join_windows_cmd(plan: &ReleaseBootstrapPlan) -> String {
    let join_step = if !plan.join_peer_addr.is_empty() && !plan.join_token.is_empty() {
        format!(
            "; & $ctl join '{}' --token '{}'; if ($LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}",
            plan.join_peer_addr, plan.join_token
        )
    } else {
        String::new()
    };
    format!(
        "powershell -NoProfile -Command \"$ErrorActionPreference='Stop'; \
         $bin = Join-Path $env:LOCALAPPDATA 'tmate\\bin'; \
         $tmated = (Get-Command tmated -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source); \
         if (-not $tmated) {{ $tmated = Join-Path $bin 'tmated.exe' }}; \
         $ctl = (Get-Command tmate -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source); \
         if (-not $ctl) {{ $ctl = Join-Path $bin 'tmate.exe' }}; \
         if (-not (Test-Path $tmated) -or -not (Test-Path $ctl)) {{ throw 'existing binaries not found' }}; \
         $running = Get-Process -Name tmated -ErrorAction SilentlyContinue; \
         if (-not $running) {{ Start-Process -WindowStyle Hidden -FilePath $tmated; Start-Sleep -Seconds 2 }}{}; \
         Write-Output 'EXISTING_JOIN_OK'\"",
        join_step
    )
}

/// Attempt to connect/join a remote host that already has `tmated` and `tmate` (or legacy `tmate-ctl`) installed,
/// without downloading or replacing any binaries. Ensures `tmated` is running and runs `tmate join`.
pub fn execute_remote_existing_join(
    ssh: Option<&SshEndpoint>,
    plan: ReleaseBootstrapPlan,
    timeout_secs: u64,
) -> RemoteBootstrapExecution {
    let (_target, mut args) = build_ssh_base_args(&plan.server_id, ssh, timeout_secs);
    let remote_cmd = if plan.target_os == "windows" {
        build_ssh_existing_join_windows_cmd(&plan)
    } else {
        build_ssh_existing_join_remote_cmd(&plan)
    };
    args.push(remote_cmd);

    match hidden_command("ssh").args(&args).output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = decode_ssh_output(&out.stderr);
            let ok = out.status.success();
            RemoteBootstrapExecution {
                succeeded: ok,
                fallback_required: !ok,
                stdout,
                stderr,
                plan,
            }
        }
        Err(e) => RemoteBootstrapExecution {
            succeeded: false,
            fallback_required: true,
            stdout: String::new(),
            stderr: format!("failed to execute ssh join: {e}"),
            plan,
        },
    }
}

fn build_scp_base_args(
    server_id: &str,
    ssh: Option<&SshEndpoint>,
    connect_timeout_secs: u64,
) -> (String, Vec<String>) {
    let mut args = vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ConnectionAttempts=1".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={}", connect_timeout_secs.clamp(2, 30)),
        "-o".to_string(),
        "StrictHostKeyChecking=accept-new".to_string(),
    ];

    let target = match ssh {
        Some(ep) => {
            if let Some(port) = ep.port {
                args.push("-P".to_string());
                args.push(port.to_string());
            }
            if let Some(id_file) = ep.identity_file.as_deref()
                && !id_file.trim().is_empty()
            {
                args.push("-i".to_string());
                args.push(id_file.to_string());
            }
            if let Some(jump) = ep.proxy_jump.as_deref()
                && !jump.trim().is_empty()
            {
                args.push("-J".to_string());
                args.push(jump.to_string());
            }
            format_ssh_target(ep)
        }
        None => server_id.to_string(),
    };

    (target, args)
}

/// Push local compiled binaries (`tmated`, `tmate-runner`, `tmate`) to a remote Linux host
/// over `scp`, start/restart `tmated` detached, and join it to `peer_mesh_addr`.
pub fn execute_remote_local_binary_bootstrap(
    ssh: Option<&SshEndpoint>,
    plan: ReleaseBootstrapPlan,
    local_binaries: &[PathBuf],
    peer_mesh_addr: &str,
    join_token: &str,
    timeout_secs: u64,
) -> RemoteBootstrapExecution {
    execute_remote_local_binary_bootstrap_with_progress(
        ssh,
        plan,
        local_binaries,
        peer_mesh_addr,
        join_token,
        timeout_secs,
        |_| {},
    )
}

/// Same as [`execute_remote_local_binary_bootstrap`], invoking `on_stage` with `"installing"`
/// before staging/uploading binaries and `"starting"` before starting remote `tmated` and waiting
/// for its IPC socket to become ready.
pub fn execute_remote_local_binary_bootstrap_with_progress(
    ssh: Option<&SshEndpoint>,
    plan: ReleaseBootstrapPlan,
    local_binaries: &[PathBuf],
    peer_mesh_addr: &str,
    join_token: &str,
    timeout_secs: u64,
    on_stage: impl FnMut(&'static str),
) -> RemoteBootstrapExecution {
    execute_remote_local_binary_bootstrap_with_options(
        ssh,
        plan,
        local_binaries,
        peer_mesh_addr,
        join_token,
        None,
        timeout_secs,
        on_stage,
    )
}

/// Same as [`execute_remote_local_binary_bootstrap_with_progress`], with an optional secondary
/// best-effort Mesh peer `(mesh_addr, join_token)` to also join after the primary join succeeds
/// (used when a delegated peer joins the target directly to the initiator and best-effort to itself).
#[allow(clippy::too_many_arguments)]
pub fn execute_remote_local_binary_bootstrap_with_options(
    ssh: Option<&SshEndpoint>,
    plan: ReleaseBootstrapPlan,
    local_binaries: &[PathBuf],
    peer_mesh_addr: &str,
    join_token: &str,
    extra_join: Option<(&str, &str)>,
    timeout_secs: u64,
    mut on_stage: impl FnMut(&'static str),
) -> RemoteBootstrapExecution {
    if local_binaries.is_empty() {
        return RemoteBootstrapExecution {
            succeeded: false,
            fallback_required: true,
            stdout: String::new(),
            stderr: "no local binaries found to push".to_string(),
            plan,
        };
    }

    on_stage("installing");

    // 1. Ensure clean remote staging and data directories exist (never overwrite running binaries
    //    in-place, and never use bare `/*` globs that fail under zsh `nomatch`).
    let (_, mut prep_args) = build_ssh_base_args(&plan.server_id, ssh, timeout_secs);
    prep_args.push(build_ssh_scp_prep_remote_cmd());
    match hidden_command("ssh").args(&prep_args).output() {
        Ok(out) if !out.status.success() => {
            return RemoteBootstrapExecution {
                succeeded: false,
                fallback_required: true,
                stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
                stderr: format!("ssh mkdir failed: {}", decode_ssh_output(&out.stderr)),
                plan,
            };
        }
        Err(e) => {
            return RemoteBootstrapExecution {
                succeeded: false,
                fallback_required: true,
                stdout: String::new(),
                stderr: format!("failed to run ssh prep: {e}"),
                plan,
            };
        }
        _ => {}
    }

    // 2. SCP local binaries into the staging directory (avoids ETXTBSY on running tmated/tmate-runner).
    let (target, mut scp_args) = build_scp_base_args(&plan.server_id, ssh, timeout_secs);
    for bin in local_binaries {
        scp_args.push(bin.to_string_lossy().to_string());
    }
    scp_args.push(format!("{target}:~/.local/bin/.tmate-scp-stage/"));

    match hidden_command("scp").args(&scp_args).output() {
        Ok(out) if !out.status.success() => {
            return RemoteBootstrapExecution {
                succeeded: false,
                fallback_required: true,
                stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
                stderr: format!("scp failed: {}", decode_ssh_output(&out.stderr)),
                plan,
            };
        }
        Err(e) => {
            return RemoteBootstrapExecution {
                succeeded: false,
                fallback_required: true,
                stdout: String::new(),
                stderr: format!("failed to run scp: {e}"),
                plan,
            };
        }
        _ => {}
    }

    // 3. Atomically mv staged binaries into ~/.local/bin/, restart tmated (preserving tmate-runner),
    //    wait for IPC socket, and join Mesh.
    on_stage("starting");
    let (_, mut start_args) = build_ssh_base_args(&plan.server_id, ssh, timeout_secs);
    start_args.push(build_ssh_scp_install_remote_cmd_with_extra(
        peer_mesh_addr,
        join_token,
        extra_join,
    ));

    match hidden_command("ssh").args(&start_args).output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = decode_ssh_output(&out.stderr);
            let ok = out.status.success();
            RemoteBootstrapExecution {
                succeeded: ok,
                fallback_required: !ok,
                stdout,
                stderr,
                plan,
            }
        }
        Err(e) => RemoteBootstrapExecution {
            succeeded: false,
            fallback_required: true,
            stdout: String::new(),
            stderr: format!("failed to start remote tmated: {e}"),
            plan,
        },
    }
}

pub fn build_ssh_scp_prep_remote_cmd() -> String {
    wrap_posix_sh(
        r#"set -eu
TM_DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/tmate"
rm -rf "$HOME/.local/bin/.tmate-scp-stage"
mkdir -p "$HOME/.local/bin/.tmate-scp-stage" "$TM_DATA_DIR""#,
    )
}

#[cfg(test)]
pub(crate) fn build_ssh_scp_install_remote_cmd(peer_mesh_addr: &str, join_token: &str) -> String {
    build_ssh_scp_install_remote_cmd_with_extra(peer_mesh_addr, join_token, None)
}

pub fn build_ssh_scp_install_remote_cmd_with_extra(
    peer_mesh_addr: &str,
    join_token: &str,
    extra_join: Option<(&str, &str)>,
) -> String {
    let extra_cmd = match extra_join {
        Some((addr, tok)) if !addr.trim().is_empty() && !tok.trim().is_empty() => format!(
            "; \"$HOME/.local/bin/tmate\" --ipc \"$TM_DATA_DIR/tmated.sock\" join '{}' --token '{}' || true",
            addr, tok
        ),
        _ => String::new(),
    };
    let script = format!(
        "set -eu; \
         TM_DATA_DIR=\"${{XDG_DATA_HOME:-$HOME/.local/share}}/tmate\"; \
         find \"$HOME/.local/bin/.tmate-scp-stage\" -maxdepth 1 -type f | while IFS= read -r f; do \
           chmod +x \"$f\"; \
           err=$(\"$f\" --version 2>&1 >/dev/null) || {{ \
             req=$(printf '%s' \"$err\" | grep -oE 'GLIBC_[0-9]+\\.[0-9]+' | sed 's/^GLIBC_//' | sort -t. -k1,1n -k2,2n | tail -n1 || true); \
             host_glibc=$(command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | head -n1 | awk '{{if (tolower($0) ~ /musl/) print \"\"; else if ($NF ~ /^[0-9]+\\.[0-9]+$/) print $NF}}' || true); \
             rm -rf \"$HOME/.local/bin/.tmate-scp-stage\" 2>/dev/null || true; \
             if [ -n \"$req\" ] && [ -n \"$host_glibc\" ]; then \
               echo \"refusing to install $(basename \"$f\"): target glibc $host_glibc < required $req ($err)\" >&2; \
             else \
               echo \"refusing to install $(basename \"$f\"): binary failed to execute: $err\" >&2; \
             fi; \
             exit 1; \
           }}; \
         done; \
         find \"$HOME/.local/bin/.tmate-scp-stage\" -maxdepth 1 -type f -exec mv -f {{}} \"$HOME/.local/bin/\" ';'; \
         rmdir \"$HOME/.local/bin/.tmate-scp-stage\" 2>/dev/null || true; \
         pkill -x tmated 2>/dev/null || true; \
         for i in $(seq 1 15); do pgrep -x tmated >/dev/null 2>&1 || break; sleep 0.2; done; \
         if pgrep -x tmated >/dev/null 2>&1; then pkill -9 -x tmated 2>/dev/null || true; sleep 0.2; fi; \
         rm -f \"$TM_DATA_DIR/tmated.sock\"; \
         if command -v setsid >/dev/null 2>&1; then \
           setsid -f \"$HOME/.local/bin/tmated\" --data-dir \"$TM_DATA_DIR\" --ipc \"$TM_DATA_DIR/tmated.sock\" \
             </dev/null >> \"$TM_DATA_DIR/tmated.log\" 2>&1; \
         else \
           nohup \"$HOME/.local/bin/tmated\" --data-dir \"$TM_DATA_DIR\" --ipc \"$TM_DATA_DIR/tmated.sock\" \
             </dev/null >> \"$TM_DATA_DIR/tmated.log\" 2>&1 & \
         fi; \
         for i in $(seq 1 75); do [ -S \"$TM_DATA_DIR/tmated.sock\" ] && break; sleep 0.2; done; \
         if [ ! -S \"$TM_DATA_DIR/tmated.sock\" ]; then \
           echo 'tmated socket did not become ready within 15s:' >&2; \
           tail -n 20 \"$TM_DATA_DIR/tmated.log\" >&2 || true; \
           exit 1; \
         fi; \
         \"$HOME/.local/bin/tmate\" --ipc \"$TM_DATA_DIR/tmated.sock\" join '{}' --token '{}'{}",
        peer_mesh_addr, join_token, extra_cmd
    );
    wrap_posix_sh(&script)
}

/// Build the POSIX remote shell script used by `restart_remote_daemon_via_ssh`.
///
/// Records `OLD_PID` before attempting any restart, invokes only the `tmate` CLI
/// binary sitting next to `tmated` (never an unrelated `tmate.io` binary on `PATH`),
/// and requires exit 0 + a **different** live `tmated` PID before reporting `TM_RESTART_OK`.
pub fn build_ssh_restart_remote_cmd() -> String {
    wrap_posix_sh(
        r#"set -e
export PATH="$HOME/.local/bin:/usr/local/bin:$PATH"
OLD_PID="$(pgrep -n -x tmated 2>/dev/null || true)"
TMATED_BIN="$(command -v tmated 2>/dev/null || true)"
if [ -z "$TMATED_BIN" ] && [ -x "$HOME/.local/bin/tmated" ]; then
  TMATED_BIN="$HOME/.local/bin/tmated"
fi
if [ -n "$TMATED_BIN" ]; then
  TMATE_CLI="$(dirname "$TMATED_BIN")/tmate"
  if [ -x "$TMATE_CLI" ]; then
    if OUT="$("$TMATE_CLI" daemon restart 2>&1)"; then
      PID="$(pgrep -n -x tmated 2>/dev/null || true)"
      if [ -n "$PID" ] && [ "$PID" != "$OLD_PID" ]; then
        echo "TM_RESTART_OK pid=$PID via=tmate_cli $OUT"
        exit 0
      fi
    fi
  fi
fi
if command -v systemctl >/dev/null 2>&1 && systemctl --user list-unit-files tmated.service 2>/dev/null | grep -q tmated.service; then
  if systemctl --user restart tmated.service; then
    sleep 0.5
    PID="$(pgrep -n -x tmated 2>/dev/null || true)"
    if [ -n "$PID" ] && [ "$PID" != "$OLD_PID" ]; then
      echo "TM_RESTART_OK pid=$PID via=systemd"
      exit 0
    fi
  fi
fi
if [ -z "$TMATED_BIN" ]; then
  echo "tmated binary not found on remote host" >&2
  exit 127
fi
pkill -x tmated 2>/dev/null || true
sleep 0.4
if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then
  pkill -9 -x tmated 2>/dev/null || true
  sleep 0.3
fi
nohup "$TMATED_BIN" >/dev/null 2>&1 </dev/null &
for _ in 1 2 3 4 5 6 7 8 9 10; do
  PID="$(pgrep -n -x tmated 2>/dev/null || true)"
  if [ -n "$PID" ] && [ "$PID" != "$OLD_PID" ]; then
    echo "TM_RESTART_OK pid=$PID via=nohup"
    exit 0
  fi
  sleep 0.3
done
echo "tmated did not come up with a new PID after SSH restart (old_pid=${OLD_PID:-none})" >&2
exit 1"#,
    )
}

/// Restart (or start if offline) `tmated` on a remote host over SSH without touching
/// detached `tmate-runner` panes or `~/.ssh/config`.
///
/// Strategy order on the remote POSIX host:
/// 1. Sibling `tmate daemon restart` next to `tmated` (must exit 0 AND yield a new PID)
/// 2. `systemctl --user restart tmated.service` (must yield a new PID)
/// 3. Stop `tmated` (`pkill -x tmated`, escalating to `-9` if hung) and relaunch via `nohup`
pub fn restart_remote_daemon_via_ssh(
    server_id: &str,
    ssh: &SshEndpoint,
    timeout_secs: u64,
) -> Result<(Option<u32>, String), String> {
    let (_, mut args) = build_ssh_base_args(server_id, Some(ssh), timeout_secs);
    args.push(build_ssh_restart_remote_cmd().to_string());

    match hidden_command("ssh").args(&args).output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let pid = stdout
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("pid="))
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&p| p > 0);
            Ok((pid, stdout))
        }
        Ok(out) => {
            let stderr = decode_ssh_output(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Err(format!("ssh restart exited {}: {}", out.status, detail))
        }
        Err(e) => Err(format!("failed to invoke ssh restart: {e}")),
    }
}

pub fn build_ssh_teardown_remote_cmd() -> String {
    wrap_posix_sh(
        r#"TM_DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/tmate"
systemctl --user stop tmated.service 2>/dev/null || true
pkill -x tmated 2>/dev/null || true
pkill -x tmate-runner 2>/dev/null || true
sleep 0.3
pkill -9 -x tmated 2>/dev/null || true
pkill -9 -x tmate-runner 2>/dev/null || true
rm -rf "$TM_DATA_DIR/runners" \
       "$TM_DATA_DIR/tmated.db" \
       "$TM_DATA_DIR/tmated.db-wal" \
       "$TM_DATA_DIR/tmated.db-shm" \
       "$TM_DATA_DIR/tmated.sock" 2>/dev/null || true
echo TM_TEARDOWN_OK"#,
    )
}

/// Best-effort remote teardown when removing a server from Teammate:
/// stops all remote Teammate daemon/runner processes and clears Teammate's
/// workspace/pane/runner state on the remote host without touching user projects
/// or `~/.ssh/config`.
pub fn teardown_remote_server(
    server_id: &str,
    ssh: &SshEndpoint,
    timeout_secs: u64,
) -> Result<String, String> {
    let host_lc = ssh.hostname.trim().to_ascii_lowercase();
    if matches!(
        host_lc.as_str(),
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
    ) {
        return Err("refusing remote teardown on loopback host".to_string());
    }

    let (_, mut args) = build_ssh_base_args(server_id, Some(ssh), timeout_secs);
    args.push(build_ssh_teardown_remote_cmd());

    match hidden_command("ssh").args(&args).output() {
        Ok(out) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Ok(out) => Err(format!(
            "ssh teardown exited {}: {}",
            out.status,
            decode_ssh_output(&out.stderr)
        )),
        Err(e) => Err(format!("failed to invoke ssh teardown: {e}")),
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
                    ..Default::default()
                }],
                local_venvs: vec![LocalVenv {
                    name: "cuda124".into(),
                    local_path: "/opt/venvs/cu124".into(),
                    python_version: Some("3.12".into()),
                    ..Default::default()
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
            "10.0.0.1:9876",
            "tok-abc",
        );
        assert!(
            plan.archive_url
                .contains("tmate-server-v0.1.0-linux-x86_64.tar.gz")
        );
        assert!(
            plan.manual_desktop_scp_commands
                .iter()
                .any(|l| l.contains("scp"))
        );
        assert!(
            plan.manual_direct_commands
                .iter()
                .any(|l| l.contains("tmate join"))
        );
    }

    #[test]
    fn live_local_probe_reports_os_and_arch() {
        let caps = probe_local_capabilities();
        assert!(!caps.os.is_empty());
        assert!(!caps.arch.is_empty());
        assert!(caps.probed_at.is_some());
    }

    #[test]
    fn parses_remote_ssh_probe_output_and_builds_safe_ssh_args() {
        let parsed = parse_remote_probe_output(
            "gpu-03",
            "gpu-03",
            "TM_OS=Linux\nTM_ARCH=x86_64\nTM_HOST=gpu-node-03\nTM_DAEMON=/home/ml/.local/bin/tmated\nTM_CLI=\n",
        );
        assert!(parsed.reachable);
        assert_eq!(parsed.detected_os.as_deref(), Some("linux"));
        assert_eq!(parsed.detected_arch.as_deref(), Some("x86_64"));
        assert_eq!(parsed.hostname.as_deref(), Some("gpu-node-03"));
        assert!(parsed.tmated_installed);
        assert!(!parsed.tmate_installed);

        let ep = SshEndpoint {
            host_alias: "gpu-03".into(),
            hostname: "10.0.0.33".into(),
            user: Some("mlops".into()),
            port: Some(2222),
            identity_file: Some("~/.ssh/id_ed25519".into()),
            proxy_jump: Some("bastion".into()),
            ..Default::default()
        };
        let (target, args) = build_ssh_base_args("gpu-03", Some(&ep), 5);
        assert_eq!(target, "mlops@10.0.0.33");
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"2222".to_string()));
        assert!(args.contains(&"-J".to_string()));
        let (scp_target, scp_args) = build_scp_base_args("gpu-03", Some(&ep), 5);
        assert_eq!(scp_target, "mlops@10.0.0.33");
        assert!(scp_args.contains(&"-P".to_string()));

        // Regression: when host_alias == hostname (e.g. `ssh -p 2224 tmtest@10.238.4.56`),
        // ep.user MUST still be emitted in both ssh and scp targets.
        let ep_same_alias = SshEndpoint {
            host_alias: "10.238.4.56".into(),
            hostname: "10.238.4.56".into(),
            user: Some("tmtest".into()),
            port: Some(2224),
            identity_file: None,
            proxy_jump: None,
            ..Default::default()
        };
        let (t_same, a_same) = build_ssh_base_args("10.238.4.56", Some(&ep_same_alias), 5);
        assert_eq!(t_same, "tmtest@10.238.4.56");
        assert_eq!(
            a_same.last().map(String::as_str),
            Some("tmtest@10.238.4.56")
        );
        let (scp_same, _) = build_scp_base_args("10.238.4.56", Some(&ep_same_alias), 5);
        assert_eq!(scp_same, "tmtest@10.238.4.56");

        // No user: bare host/alias is emitted without `@`.
        let ep_no_user = SshEndpoint {
            host_alias: "bmg-dev".into(),
            hostname: "bmg-dev".into(),
            user: None,
            port: None,
            identity_file: None,
            proxy_jump: None,
            ..Default::default()
        };
        let (t_no_user, _) = build_ssh_base_args("bmg-dev", Some(&ep_no_user), 5);
        assert_eq!(t_no_user, "bmg-dev");
        let (scp_no_user, _) = build_scp_base_args("bmg-dev", Some(&ep_no_user), 5);
        assert_eq!(scp_no_user, "bmg-dev");
    }

    /// R5 L0 contract: release artifact names, SHA256SUMS.txt format, and archive layout
    /// must remain in sync with `.github/workflows/release.yml` so L0 self-upgrade never breaks.
    #[test]
    fn r5_release_artifact_contract_matches_workflow() {
        let linux_x64 = build_github_release_plan(
            "gpu-1",
            None,
            "linux",
            "x86_64",
            "v0.4.0",
            "10.0.0.1:41931",
            "tok",
        );
        assert_eq!(
            linux_x64.archive_filename,
            "tmate-server-v0.4.0-linux-x86_64.tar.gz"
        );
        assert!(
            linux_x64
                .checksums_url
                .ends_with("/releases/download/v0.4.0/SHA256SUMS.txt")
        );

        let linux_arm64 = build_github_release_plan(
            "arm-1",
            None,
            "linux",
            "aarch64",
            "v0.4.0",
            "10.0.0.1:41931",
            "tok",
        );
        assert_eq!(
            linux_arm64.archive_filename,
            "tmate-server-v0.4.0-linux-aarch64.tar.gz"
        );

        let win_x64 = build_github_release_plan(
            "win-1",
            None,
            "windows",
            "x86_64",
            "v0.4.0",
            "10.0.0.1:41931",
            "tok",
        );
        assert_eq!(
            win_x64.archive_filename,
            "tmate-server-v0.4.0-windows-x86_64.zip"
        );

        let workflow = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.github/workflows/release.yml"),
        )
        .expect("read .github/workflows/release.yml");
        assert!(
            workflow.contains("tmate-server-${TAG}-linux-${{ matrix.arch }}.tar.gz"),
            "release.yml must publish tmate-server-${{TAG}}-linux-<arch>.tar.gz"
        );
        assert!(
            workflow.contains("tmate-server-$TAG-windows-${{ matrix.arch }}.zip"),
            "release.yml must publish tmate-server-$TAG-windows-<arch>.zip"
        );
        assert!(
            workflow.contains("SHA256SUMS.txt"),
            "release.yml must publish SHA256SUMS.txt"
        );
    }

    #[test]
    fn v3_ssh_restart_script_checks_new_pid_and_uses_sibling_tmate() {
        let script = build_ssh_restart_remote_cmd();
        assert!(
            script.contains("OLD_PID=\"$(pgrep -n -x tmated"),
            "must record OLD_PID before attempting restart"
        );
        assert!(
            script.contains("TMATE_CLI=\"$(dirname \"$TMATED_BIN\")/tmate\""),
            "must invoke sibling tmate next to tmated rather than arbitrary PATH tmate"
        );
        assert!(
            !script.contains("tmate daemon restart 2>&1 || true"),
            "must not swallow tmate daemon restart failures with || true"
        );
        assert_eq!(
            script.matches("\"$PID\" != \"$OLD_PID\"").count(),
            3,
            "all three restart branches must verify a new PID != OLD_PID"
        );
        assert!(
            script.contains("pkill -9 -x tmated"),
            "fallback branch must escalate to SIGKILL if OLD_PID is hung"
        );
    }

    #[test]
    fn r3_all_remote_posix_ssh_commands_wrapped_in_sh_without_bare_globs_or_pipefail() {
        let plan = build_github_release_plan(
            "bmg-dev",
            None,
            "linux",
            "x86_64",
            "v0.4.0",
            "10.0.0.1:47200",
            "tok-123",
        );
        let cmds = [
            ("probe", build_ssh_probe_remote_cmd()),
            ("bootstrap", build_ssh_bootstrap_remote_cmd(&plan)),
            ("existing_join", build_ssh_existing_join_remote_cmd(&plan)),
            ("scp_prep", build_ssh_scp_prep_remote_cmd()),
            (
                "scp_install",
                build_ssh_scp_install_remote_cmd("10.0.0.1:47200", "tok-123"),
            ),
            ("restart", build_ssh_restart_remote_cmd()),
            ("teardown", build_ssh_teardown_remote_cmd()),
        ];

        for (name, cmd) in cmds {
            assert!(
                cmd.starts_with("sh -c '") && cmd.ends_with('\''),
                "remote command `{name}` must be wrapped in POSIX `sh -c '...'`, got: {cmd}"
            );
            assert!(
                !cmd.contains("/*"),
                "remote command `{name}` must not contain bare `/*` glob (fails under zsh nomatch): {cmd}"
            );
            assert!(
                !cmd.contains("/\"*"),
                "remote command `{name}` must not contain quoted `\"/*` glob: {cmd}"
            );
            assert!(
                !cmd.contains("pipefail"),
                "remote command `{name}` must not use bashism `pipefail` inside POSIX sh: {cmd}"
            );
            assert!(
                !cmd.contains('\n') && !cmd.contains('\r'),
                "remote command `{name}` must be single-line (no literal newlines inside single quotes for csh/tcsh): {cmd}"
            );
            #[cfg(unix)]
            {
                // Verify POSIX sh syntax check (`sh -n`) passes on the unwrapped script.
                let out = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(format!("sh -n -c {}", &cmd["sh -c ".len()..]))
                    .output()
                    .expect("run sh -n syntax check");
                assert!(
                    out.status.success(),
                    "remote command `{name}` failed `sh -n` syntax check: stderr={}\ncmd={cmd}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }

        // Copy-pasteable auto_ssh_command must quote the `sh -c '...'` wrapper for the local shell
        // so OpenSSH receives it as a single remote command string.
        let plan = build_github_release_plan(
            "bmg-dev",
            None,
            "linux",
            "x86_64",
            "v0.4.0",
            "10.0.0.1:47200",
            "tok-123",
        );
        assert!(
            plan.auto_ssh_command.contains(" 'sh -c '\\''set -eu;")
                && plan.auto_ssh_command.ends_with('\''),
            "auto_ssh_command must single-quote `sh -c '...'` for local shell: {}",
            plan.auto_ssh_command
        );
        assert!(
            !plan.auto_ssh_command.contains("pipefail")
                && !plan.auto_ssh_command.contains("/*")
                && !plan.auto_ssh_command.contains('\n')
                && !plan.auto_ssh_command.contains('\r'),
            "auto_ssh_command must be single-line POSIX-safe without bare globs: {}",
            plan.auto_ssh_command
        );
    }

    #[test]
    fn unescape_openssh_octal_decodes_high_bytes_and_preserves_windows_paths() {
        let raw = br"ssh: Could not resolve hostname foreign-024: \262\273\326\252\265\300\325\342\321\371\265\304\326\367\273\372\241\243";
        let bytes = unescape_openssh_octal(raw);
        let prefix = b"ssh: Could not resolve hostname foreign-024: ";
        assert!(bytes.starts_with(prefix));
        // CP936/GBK bytes for "不知道这样的主机。"
        assert_eq!(
            &bytes[prefix.len()..],
            &[
                0xB2, 0xBB, 0xD6, 0xAA, 0xB5, 0xC0, 0xD5, 0xE2, 0xD1, 0xF9, 0xB5, 0xC4, 0xD6, 0xF7,
                0xBB, 0xFA, 0xA1, 0xA3
            ]
        );

        // OpenSSH strnvis doubles literal backslashes (`\\`); numeric directory components
        // starting with 2xx/3xx (e.g. `2024`, `300_x`) must NOT be misdecoded as octal escapes.
        let win_path = br"Load key C:\\keys\\2024\\300_x\\123\\id_ed25519: Permission denied";
        assert_eq!(
            decode_ssh_output(win_path),
            r"Load key C:\keys\2024\300_x\123\id_ed25519: Permission denied"
        );

        // A literal backslash (`\\`) immediately followed by a fresh octal escape (`\346...`)
        // decodes both cleanly.
        let slash_then_octal = br"path C:\\dir\\\346\234\252\347\237\245";
        assert_eq!(decode_ssh_output(slash_then_octal), r"path C:\dir\未知");

        // UTF-8 octal escapes decode cleanly on all platforms.
        let utf8_octal = br"ssh: \346\234\252\347\237\245\344\270\273\346\234\272";
        assert_eq!(decode_ssh_output(utf8_octal), "ssh: 未知主机");
    }

    #[cfg(windows)]
    #[test]
    fn decode_windows_cp936_octal_ssh_stderr_produces_chinese_text() {
        let raw = br"ssh: Could not resolve hostname foreign-024: \262\273\326\252\265\300\325\342\321\371\265\304\326\367\273\372\241\243";
        let bytes = unescape_openssh_octal(raw);
        let decoded = decode_bytes_with_win_codepage(&bytes, 936, true)
            .expect("CP936 should decode GBK bytes on Windows");
        assert_eq!(
            decoded,
            "ssh: Could not resolve hostname foreign-024: 不知道这样的主机。"
        );
    }
}
