//! Dynamic Credentials Detector & Loopback `.env` Hook Server:
//! 1. Dynamic / External credentials (`Local SSH Agent`, `GitHub CLI (gh)`):
//!    Teammate ONLY detects availability and manages On/Off toggles — NEVER reads,
//!    displays, edits, or stores key/token contents.
//! 2. Loopback `GET /_tmate/env.sh` endpoint authenticated by an ephemeral per-daemon token
//!    so active Login Shells pick up `.env` updates live without writing secrets to disk.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use thiserror::Error;
use tmate_domain::{DynamicCredentialKind, DynamicCredentialState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

/// Detect dynamic credential sources without ever reading private key or token values.
pub fn detect_default_dynamic_credentials(local_client_id: &str) -> Vec<DynamicCredentialState> {
    let ssh_detected = detect_ssh_agent_available();
    let gh_detected = detect_gh_cli_authenticated();

    vec![
        DynamicCredentialState {
            id: "dyn-ssh-agent".to_string(),
            kind: DynamicCredentialKind::SshAgent,
            display_name: "Local SSH Agent".to_string(),
            enabled: ssh_detected,
            detected_locally: ssh_detected,
            provider_clients: if ssh_detected {
                vec![local_client_id.to_string()]
            } else {
                Vec::new()
            },
        },
        DynamicCredentialState {
            id: "dyn-gh-cli".to_string(),
            kind: DynamicCredentialKind::GithubCli,
            display_name: "GitHub CLI (gh)".to_string(),
            enabled: gh_detected,
            detected_locally: gh_detected,
            provider_clients: if gh_detected {
                vec![local_client_id.to_string()]
            } else {
                Vec::new()
            },
        },
    ]
}

pub fn detect_ssh_agent_available() -> bool {
    #[cfg(unix)]
    {
        std::env::var("SSH_AUTH_SOCK")
            .ok()
            .map(|p| Path::new(&p).exists())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        Path::new(r"\\.\pipe\openssh-ssh-agent").exists()
    }
}

/// Return candidate paths for GitHub CLI's `hosts.yml` in priority order,
/// respecting `GH_CONFIG_DIR` first, then standard XDG/Unix and Windows paths.
pub fn gh_hosts_yml_candidates() -> Vec<PathBuf> {
    gh_hosts_yml_candidates_from_env(
        std::env::var_os("GH_CONFIG_DIR"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        std::env::var_os("APPDATA"),
    )
}

fn gh_hosts_yml_candidates_from_env(
    gh_config_dir: Option<std::ffi::OsString>,
    xdg_config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    userprofile: Option<std::ffi::OsString>,
    appdata: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = gh_config_dir
        && !dir.is_empty()
    {
        candidates.push(PathBuf::from(dir).join("hosts.yml"));
    }
    if let Some(xdg) = xdg_config_home
        && !xdg.is_empty()
    {
        candidates.push(PathBuf::from(xdg).join("gh").join("hosts.yml"));
    }
    if let Some(home) = home
        && !home.is_empty()
    {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join("gh")
                .join("hosts.yml"),
        );
    }
    if let Some(profile) = userprofile
        && !profile.is_empty()
    {
        candidates.push(
            PathBuf::from(profile)
                .join(".config")
                .join("gh")
                .join("hosts.yml"),
        );
    }
    if let Some(appdata) = appdata
        && !appdata.is_empty()
    {
        candidates.push(PathBuf::from(appdata).join("GitHub CLI").join("hosts.yml"));
    }
    candidates
}

/// Lightweight `stat`-only probe of `gh` CLI `hosts.yml` modification time
/// (spawns zero subprocesses and reads zero file contents).
pub fn stat_gh_hosts_mtime() -> Option<std::time::SystemTime> {
    stat_gh_hosts_mtime_from_paths(&gh_hosts_yml_candidates())
}

fn stat_gh_hosts_mtime_from_paths(paths: &[PathBuf]) -> Option<std::time::SystemTime> {
    paths
        .iter()
        .filter_map(|p| {
            let meta = std::fs::metadata(p).ok()?;
            if meta.len() == 0 {
                return None;
            }
            meta.modified().ok()
        })
        .max()
}

/// Decide whether the background `gh` token sync loop should invoke `gh auth token`.
/// Returns `true` when `hosts.yml` mtime changed (created/modified/deleted) or when
/// the periodic full-check fallback interval (e.g. 10 minutes) has elapsed.
pub fn should_refresh_gh_token(
    prev_mtime: Option<std::time::SystemTime>,
    cur_mtime: Option<std::time::SystemTime>,
    elapsed_since_full_check: std::time::Duration,
    full_check_interval: std::time::Duration,
) -> bool {
    cur_mtime != prev_mtime || elapsed_since_full_check >= full_check_interval
}

pub fn detect_gh_cli_authenticated() -> bool {
    // Purely local metadata check (zero network calls, never reads token material)
    // so `tmated` startup never blocks on firewalled/intranet servers.
    if std::env::var_os("GH_TOKEN").is_some_and(|v| !v.is_empty())
        || std::env::var_os("GITHUB_TOKEN").is_some_and(|v| !v.is_empty())
    {
        return true;
    }
    if resolve_gh_cli_binary().is_none() {
        return false;
    }
    gh_hosts_yml_candidates()
        .into_iter()
        .any(|p| std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
}

/// Locate the `gh` CLI executable on `PATH` or standard OS install directories
/// (covers newly installed `gh` before an existing daemon inherits an updated `PATH`).
pub fn resolve_gh_cli_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) { "gh.exe" } else { "gh" };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    #[cfg(windows)]
    {
        for env_key in ["ProgramFiles", "LOCALAPPDATA", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(env_key) {
                let p = if env_key == "LOCALAPPDATA" {
                    PathBuf::from(base)
                        .join("Programs")
                        .join("GitHub CLI")
                        .join("gh.exe")
                } else {
                    PathBuf::from(base).join("GitHub CLI").join("gh.exe")
                };
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    #[cfg(unix)]
    {
        for p in ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"] {
            let cand = PathBuf::from(p);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Read the active GitHub CLI auth token strictly into memory (`gh auth token`).
/// Never writes to disk, never logs token material, and never flashes a console window on Windows.
pub fn read_ephemeral_gh_token() -> Option<String> {
    if let Some(gh_bin) = resolve_gh_cli_binary() {
        let mut cmd = std::process::Command::new(gh_bin);
        cmd.args(["auth", "token"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(output) = cmd.output()
            && output.status.success()
        {
            let tok = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    for key in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Merge ephemeral dynamic credential vars (e.g. `GH_TOKEN`) with user `.env` config for a remote
/// peer. Explicit `.env` entries always take precedence over dynamic defaults, and dynamic vars
/// still sync when `.env` is disabled for that peer.
pub fn merge_peer_env_vars(
    dotenv: &tmate_domain::DotenvConfig,
    server_id: &str,
    dynamic_vars: &BTreeMap<String, String>,
) -> (bool, BTreeMap<String, String>) {
    let mut merged = dynamic_vars.clone();
    let dotenv_enabled_for_peer = dotenv.is_enabled_for_server(server_id);
    if dotenv_enabled_for_peer {
        merged.extend(dotenv.effective_vars_for(server_id));
    }
    let effective_enabled = dotenv_enabled_for_peer || !merged.is_empty();
    (effective_enabled, merged)
}

// ============================================================================
// Live Loopback `.env` Hook Server (`GET /_tmate/env.sh`)
// ============================================================================

/// Shared runtime state backing the loopback `CredentialForwardingProxy` (`.env` shell hook server).
#[derive(Debug)]
pub struct CredentialProxyStore {
    /// Live in-memory dotenv variables active for Login Shells on this daemon.
    pub dotenv_enabled: bool,
    pub dotenv_vars: BTreeMap<String, String>,
    /// Separate in-memory slot for ephemeral dynamic credential variables (e.g. `GH_TOKEN`)
    /// pushed exclusively by the designated `source_node_id`. Never clobbered by `.env` updates.
    pub dynamic_vars: BTreeMap<String, String>,
    /// Union of all keys ever managed by dotenv or dynamic vars during this daemon's lifetime so
    /// removed keys or toggled-off config cleanly `unset` in already-running shells.
    pub dotenv_known_keys: BTreeSet<String>,
    pub dotenv_generation: u64,
    /// Per-daemon ephemeral bearer token guarding `GET /_tmate/env.sh` on loopback.
    pub dotenv_token: String,
    /// Aggregating SSH agent socket exported to Login Shells while the relay consumer is active.
    pub ssh_agent_sock: Option<String>,
    /// Last relay socket ever exported, so deactivation can restore shells that still point at it.
    pub ssh_agent_managed_sock: Option<String>,
    /// Prefix shared by every relay endpoint this daemon may have exported (Windows rotates the
    /// pipe name per activation); `None` means exactly `ssh_agent_managed_sock`.
    pub ssh_agent_managed_prefix: Option<String>,
}

impl Default for CredentialProxyStore {
    fn default() -> Self {
        Self {
            dotenv_enabled: true,
            dotenv_vars: BTreeMap::new(),
            dynamic_vars: BTreeMap::new(),
            dotenv_known_keys: BTreeSet::new(),
            dotenv_generation: 0,
            dotenv_token: tmate_domain::new_id("tmenv"),
            ssh_agent_sock: None,
            ssh_agent_managed_sock: None,
            ssh_agent_managed_prefix: None,
        }
    }
}

impl CredentialProxyStore {
    /// Update the live in-memory dotenv map for this daemon and record all known keys so
    /// removed/disabled keys emit `unset KEY` on the next shell prompt refresh.
    pub fn set_dotenv_vars(&mut self, vars: BTreeMap<String, String>, generation: u64) {
        for k in self.dotenv_vars.keys() {
            self.dotenv_known_keys.insert(k.clone());
        }
        for k in vars.keys() {
            self.dotenv_known_keys.insert(k.clone());
        }
        self.dotenv_vars = vars;
        self.dotenv_generation = generation;
    }

    /// Update the dedicated in-memory dynamic credential variable slot (e.g. `GH_TOKEN`) without
    /// modifying `dotenv_vars`.
    pub fn set_dynamic_vars(&mut self, vars: BTreeMap<String, String>, generation: u64) {
        for k in self.dynamic_vars.keys() {
            self.dotenv_known_keys.insert(k.clone());
        }
        for k in vars.keys() {
            self.dotenv_known_keys.insert(k.clone());
        }
        self.dynamic_vars = vars;
        self.dotenv_generation = generation;
    }

    /// Activate (`Some(sock)`) or deactivate (`None`) the SSH agent relay for Login Shells.
    pub fn set_ssh_agent_relay(&mut self, sock: Option<String>) {
        if let Some(s) = &sock {
            self.ssh_agent_managed_sock = Some(s.clone());
        }
        self.ssh_agent_sock = sock;
    }

    /// [`Self::set_ssh_agent_relay`] where any `SSH_AUTH_SOCK` starting with `prefix` counts as
    /// Teammate's own (older activations included): never captured as the user's original, and
    /// restored on deactivation.
    pub fn set_ssh_agent_relay_with_prefix(&mut self, sock: Option<String>, prefix: String) {
        self.set_ssh_agent_relay(sock);
        self.ssh_agent_managed_prefix = Some(prefix);
    }

    /// Records which `SSH_AUTH_SOCK` values are Teammate's own without activating the relay
    /// (daemon start): shells still holding an endpoint from before a restart are restored even
    /// if the relay never comes back on. `sock` is an exact endpoint (Unix), `prefix` covers
    /// every rotated one (Windows `<base>-`).
    pub fn mark_ssh_agent_managed(&mut self, sock: Option<String>, prefix: String) {
        if sock.is_some() {
            self.ssh_agent_managed_sock = sock;
        }
        self.ssh_agent_managed_prefix = Some(prefix);
    }

    /// POSIX `case` pattern matching Teammate-managed `SSH_AUTH_SOCK` values (`None` when
    /// nothing was ever managed).
    fn managed_sock_case_pattern(&self, sock: Option<&str>) -> Option<String> {
        match (self.ssh_agent_managed_prefix.as_deref(), sock) {
            (Some(p), s) if s != Some(p) => {
                Some(format!("{}*", tmate_domain::shell_single_quote(p)))
            }
            (_, Some(s)) => Some(tmate_domain::shell_single_quote(s)),
            _ => None,
        }
    }

    /// PowerShell condition true when `$env:SSH_AUTH_SOCK` is Teammate-managed.
    fn managed_sock_pwsh_test(&self, sock: Option<&str>) -> Option<String> {
        let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
        match (self.ssh_agent_managed_prefix.as_deref(), sock) {
            (Some(p), s) if s != Some(p) => Some(format!(
                "\"$env:SSH_AUTH_SOCK\".StartsWith({}, [System.StringComparison]::OrdinalIgnoreCase)",
                quote(p)
            )),
            (_, Some(s)) => Some(format!("$env:SSH_AUTH_SOCK -eq {}", quote(s))),
            _ => None,
        }
    }

    /// POSIX lines for the SSH agent relay. Active: point `SSH_AUTH_SOCK` at the relay socket and
    /// idempotently prepend the pane's `$TMATE_SSH_BIN_DIR` wrappers. Inactive: restore the
    /// original `SSH_AUTH_SOCK` (only if it still points at the relay) and drop the wrappers.
    fn render_ssh_agent_relay_lines(&self) -> String {
        if let Some(sock) = &self.ssh_agent_sock {
            // Capture the value the user has right now (it may have changed since launch) unless
            // it already is one of ours, so deactivation restores the latest user choice.
            return format!(
                "case \"${{SSH_AUTH_SOCK:-}}\" in {}) ;; *) if [ -n \"${{SSH_AUTH_SOCK:-}}\" ]; then export TMATE_ORIG_SSH_AUTH_SOCK=\"$SSH_AUTH_SOCK\"; else unset TMATE_ORIG_SSH_AUTH_SOCK; fi ;; esac\nexport SSH_AUTH_SOCK={}\nif [ -n \"${{TMATE_SSH_BIN_DIR:-}}\" ]; then case \":$PATH:\" in *\":$TMATE_SSH_BIN_DIR:\"*) ;; *) export PATH=\"$TMATE_SSH_BIN_DIR:$PATH\" ;; esac; fi\n",
                self.managed_sock_case_pattern(Some(sock))
                    .unwrap_or_default(),
                tmate_domain::shell_single_quote(sock)
            );
        }
        let Some(pattern) = self.managed_sock_case_pattern(self.ssh_agent_managed_sock.as_deref())
        else {
            return String::new();
        };
        format!(
            "case \"${{SSH_AUTH_SOCK:-}}\" in {}) if [ -n \"${{TMATE_ORIG_SSH_AUTH_SOCK:-}}\" ]; then export SSH_AUTH_SOCK=\"$TMATE_ORIG_SSH_AUTH_SOCK\"; else unset SSH_AUTH_SOCK; fi ;; esac\nif [ -n \"${{TMATE_SSH_BIN_DIR:-}}\" ]; then case \":$PATH:\" in *\":$TMATE_SSH_BIN_DIR:\"*) PATH=\":$PATH:\"; PATH=\"${{PATH//:$TMATE_SSH_BIN_DIR:/:}}\"; PATH=\"${{PATH#:}}\"; export PATH=\"${{PATH%:}}\" ;; esac; fi\n",
            pattern
        )
    }

    /// PowerShell counterpart of [`Self::render_ssh_agent_relay_lines`]. `PATH` is never touched
    /// (the `ssh`/`scp`/`sftp` `-F` functions are driven by `$env:TMATE_SSH_CONFIG`); inactive
    /// restores the original agent only while `SSH_AUTH_SOCK` still points at the relay pipe.
    fn render_ssh_agent_relay_pwsh_lines(&self) -> String {
        let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
        if let Some(sock) = &self.ssh_agent_sock {
            return format!(
                "if (-not ({})) {{ if ($env:SSH_AUTH_SOCK) {{ $env:TMATE_ORIG_SSH_AUTH_SOCK = $env:SSH_AUTH_SOCK }} else {{ Remove-Item -Path 'Env:TMATE_ORIG_SSH_AUTH_SOCK' -ErrorAction SilentlyContinue }} }}\n$env:SSH_AUTH_SOCK = {}\n",
                self.managed_sock_pwsh_test(Some(sock)).unwrap_or_default(),
                quote(sock)
            );
        }
        let Some(test) = self.managed_sock_pwsh_test(self.ssh_agent_managed_sock.as_deref()) else {
            return String::new();
        };
        format!(
            "if ({}) {{ if ($env:TMATE_ORIG_SSH_AUTH_SOCK) {{ $env:SSH_AUTH_SOCK = $env:TMATE_ORIG_SSH_AUTH_SOCK }} else {{ Remove-Item -Path 'Env:SSH_AUTH_SOCK' -ErrorAction SilentlyContinue }} }}\n",
            test
        )
    }

    /// Effective variables injected into Login Shells: `.env` vars (when enabled) plus ephemeral
    /// dynamic credential vars (explicit `.env` keys win over dynamic vars).
    pub fn effective_vars(&self) -> BTreeMap<String, String> {
        let mut merged = self.dynamic_vars.clone();
        if self.dotenv_enabled {
            for (k, v) in &self.dotenv_vars {
                merged.insert(k.clone(), v.clone());
            }
        }
        merged
    }

    /// Render a POSIX `sh`/`bash`/`zsh`-compatible script that applies current dotenv variables
    /// and unsets any previously managed keys that were removed or disabled.
    pub fn render_dotenv_shell_script(&self) -> String {
        let active = self.effective_vars();
        let mut out = String::new();
        for key in &self.dotenv_known_keys {
            if !active.contains_key(key) && tmate_domain::is_valid_env_key(key) {
                out.push_str("unset ");
                out.push_str(key);
                out.push('\n');
            }
        }
        for (key, val) in &active {
            if tmate_domain::is_valid_env_key(key) {
                out.push_str("export ");
                out.push_str(key);
                out.push('=');
                out.push_str(&tmate_domain::shell_single_quote(val));
                out.push('\n');
            }
        }
        out.push_str(&self.render_ssh_agent_relay_lines());
        out
    }

    /// Render a PowerShell (`pwsh` / Windows PowerShell) script that applies current dotenv
    /// variables and removes any previously managed keys that were removed or disabled.
    pub fn render_dotenv_pwsh_script(&self) -> String {
        let active = self.effective_vars();
        let mut out = String::new();
        for key in &self.dotenv_known_keys {
            if !active.contains_key(key) && tmate_domain::is_valid_env_key(key) {
                out.push_str("Remove-Item -Path 'Env:");
                out.push_str(key);
                out.push_str("' -ErrorAction SilentlyContinue\n");
            }
        }
        for (key, val) in &active {
            if tmate_domain::is_valid_env_key(key) {
                let escaped = val.replace('\'', "''");
                out.push_str("$env:");
                out.push_str(key);
                out.push_str(" = '");
                out.push_str(&escaped);
                out.push_str("'\n");
            }
        }
        out.push_str(&self.render_ssh_agent_relay_pwsh_lines());
        out
    }
}

/// Localhost-only HTTP server serving authenticated `GET /_tmate/env.sh` scripts for live
/// Login Shell `.env` refresh.
pub struct CredentialForwardingProxy {
    pub addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
}

impl CredentialForwardingProxy {
    pub async fn start(state: Arc<RwLock<CredentialProxyStore>>) -> Result<Self, CredentialError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            continue;
                        };
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            let _ = handle_dotenv_connection(stream, st).await;
                        });
                    }
                }
            }
        });

        Ok(Self { addr, shutdown_tx })
    }

    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn handle_dotenv_connection(
    mut stream: TcpStream,
    state: Arc<RwLock<CredentialProxyStore>>,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > 16 * 1024 {
            write_simple_http_error(&mut stream, 431, "Headers Too Large").await?;
            return Ok(());
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        return Ok(());
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method_str), Some(raw_target)) = (parts.next(), parts.next()) else {
        write_simple_http_error(&mut stream, 400, "Bad Request").await?;
        return Ok(());
    };

    if !method_str.eq_ignore_ascii_case("GET")
        || !matches!(raw_target, "/_tmate/env.sh" | "/_tmate/env.ps1")
    {
        write_simple_http_error(&mut stream, 404, "Not Found").await?;
        return Ok(());
    }

    let auth_hdr = lines.find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("authorization")
            .then(|| v.trim())
    });

    let script_opt = {
        let guard = state.read().expect("dotenv server state poisoned");
        let expected = format!("Bearer {}", guard.dotenv_token);
        if auth_hdr == Some(expected.as_str()) {
            let body = if raw_target == "/_tmate/env.ps1" {
                guard.render_dotenv_pwsh_script()
            } else {
                guard.render_dotenv_shell_script()
            };
            Some(body)
        } else {
            None
        }
    };

    if let Some(script) = script_opt {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            script.len(),
            script
        );
        stream.write_all(resp.as_bytes()).await?;
    } else {
        write_simple_http_error(&mut stream, 401, "Unauthorized").await?;
    }
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_simple_http_error(
    stream: &mut TcpStream,
    code: u16,
    msg: &str,
) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {code} {msg}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
        msg.len()
    );
    stream.write_all(resp.as_bytes()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn http_get(addr: SocketAddr, path: &str, auth: Option<&str>) -> (u16, String) {
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(token) = auth {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        req.push_str("\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        sock.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, body.to_string())
    }

    #[tokio::test]
    async fn proxy_serves_authenticated_dotenv_shell_script_and_unsets_removed_keys() {
        let mut store = CredentialProxyStore::default();
        let token = store.dotenv_token.clone();
        store.set_dotenv_vars(
            BTreeMap::from([
                ("HTTP_PROXY".into(), "http://127.0.0.1:7890".into()),
                ("GREETING".into(), "it's live".into()),
            ]),
            1,
        );
        let shared = Arc::new(RwLock::new(store));
        let proxy = CredentialForwardingProxy::start(Arc::clone(&shared))
            .await
            .unwrap();

        // Missing/wrong token must be rejected with 401.
        let (status, _) = http_get(proxy.addr, "/_tmate/env.sh", None).await;
        assert_eq!(status, 401);

        // Valid Bearer token returns properly escaped export script.
        let (status, body) = http_get(proxy.addr, "/_tmate/env.sh", Some(&token)).await;
        assert_eq!(status, 200);
        assert!(body.contains("export HTTP_PROXY='http://127.0.0.1:7890'"));
        assert!(body.contains("export GREETING='it'\\''s live'"));

        // Removing GREETING emits `unset GREETING` while keeping HTTP_PROXY.
        {
            let mut guard = shared.write().unwrap();
            guard.set_dotenv_vars(
                BTreeMap::from([("HTTP_PROXY".into(), "http://127.0.0.1:7890".into())]),
                2,
            );
        }
        let (status, body2) = http_get(proxy.addr, "/_tmate/env.sh", Some(&token)).await;
        assert_eq!(status, 200);
        assert!(body2.contains("unset GREETING"));
        assert!(body2.contains("export HTTP_PROXY='http://127.0.0.1:7890'"));

        // Disabling globally emits unset for all previously managed keys.
        {
            let mut guard = shared.write().unwrap();
            guard.set_dotenv_vars(BTreeMap::new(), 3);
        }
        let (status, body3) = http_get(proxy.addr, "/_tmate/env.sh", Some(&token)).await;
        assert_eq!(status, 200);
        assert!(body3.contains("unset HTTP_PROXY"));
        assert!(body3.contains("unset GREETING"));

        proxy.shutdown();
    }

    #[test]
    fn merge_peer_env_vars_merges_dynamic_gh_token_and_respects_explicit_dotenv_override() {
        let mut cfg = tmate_domain::DotenvConfig {
            enabled: true,
            raw_dotenv: "HTTP_PROXY=http://proxy:914\n".to_string(),
            ..Default::default()
        };
        let dyn_vars = BTreeMap::from([("GH_TOKEN".to_string(), "gho_dynamic_v1".to_string())]);

        // 1. Dynamic GH_TOKEN merges alongside .env vars.
        let (en, merged) = merge_peer_env_vars(&cfg, "bmg-dev", &dyn_vars);
        assert!(en);
        assert_eq!(
            merged.get("HTTP_PROXY").map(String::as_str),
            Some("http://proxy:914")
        );
        assert_eq!(
            merged.get("GH_TOKEN").map(String::as_str),
            Some("gho_dynamic_v1")
        );

        // 2. Explicit GH_TOKEN in .env overrides forwarded dynamic GH_TOKEN.
        cfg.raw_dotenv = "HTTP_PROXY=http://proxy:914\nGH_TOKEN=ghp_explicit_override\n".into();
        let (en2, merged2) = merge_peer_env_vars(&cfg, "bmg-dev", &dyn_vars);
        assert!(en2);
        assert_eq!(
            merged2.get("GH_TOKEN").map(String::as_str),
            Some("ghp_explicit_override")
        );

        // 3. Even if .env is disabled for bmg-dev, dynamic GH_TOKEN still syncs.
        cfg.disabled_servers.push("bmg-dev".to_string());
        let (en3, merged3) = merge_peer_env_vars(&cfg, "bmg-dev", &dyn_vars);
        assert!(en3);
        assert!(!merged3.contains_key("HTTP_PROXY"));
        assert_eq!(
            merged3.get("GH_TOKEN").map(String::as_str),
            Some("gho_dynamic_v1")
        );

        // 4. Toggling dynamic GH_TOKEN off when .env is disabled yields empty + disabled.
        let (en4, merged4) = merge_peer_env_vars(&cfg, "bmg-dev", &BTreeMap::new());
        assert!(!en4);
        assert!(merged4.is_empty());
    }

    #[test]
    fn dynamic_gh_token_rotation_and_unset_renders_clean_shell_script() {
        let mut store = CredentialProxyStore::default();
        store.set_dotenv_vars(
            BTreeMap::from([("GH_TOKEN".into(), "gho_scope_v1".into())]),
            1,
        );
        let s1 = store.render_dotenv_shell_script();
        assert!(s1.contains("export GH_TOKEN='gho_scope_v1'"));
        assert!(!s1.contains("unset GH_TOKEN"));

        // User runs `gh auth refresh -s workflow` -> rotated token replaces old one.
        store.set_dotenv_vars(
            BTreeMap::from([("GH_TOKEN".into(), "gho_scope_v2_workflow".into())]),
            2,
        );
        let s2 = store.render_dotenv_shell_script();
        assert!(s2.contains("export GH_TOKEN='gho_scope_v2_workflow'"));
        assert!(!s2.contains("gho_scope_v1"));

        // User toggles GitHub CLI OFF or runs `gh auth logout` -> emits `unset GH_TOKEN`.
        store.set_dotenv_vars(BTreeMap::new(), 3);
        let s3 = store.render_dotenv_shell_script();
        assert!(s3.contains("unset GH_TOKEN"));
        assert!(!s3.contains("export GH_TOKEN"));
    }

    /// Run the rendered script in each available hook shell and print the resulting variables.
    fn eval_in_shells(script: &str, env: &[(&str, &str)]) -> Vec<(String, String)> {
        #[cfg(not(unix))]
        {
            let _ = (script, env);
            Vec::new()
        }
        #[cfg(unix)]
        {
            let mut out = Vec::new();
            for shell in ["bash", "zsh"] {
                let mut cmd = std::process::Command::new(shell);
                cmd.arg("-c")
                    .arg(format!(
                        "{script}\nprintf '%s|%s' \"${{SSH_AUTH_SOCK-<unset>}}\" \"$PATH\""
                    ))
                    .env_clear();
                for (k, v) in env {
                    cmd.env(k, v);
                }
                if let Ok(o) = cmd.output() {
                    out.push((
                        shell.to_string(),
                        String::from_utf8_lossy(&o.stdout).into_owned(),
                    ));
                }
            }
            out
        }
    }

    #[test]
    fn ssh_agent_relay_lines_point_shells_at_relay_and_restore_original_agent() {
        let mut store = CredentialProxyStore::default();
        assert!(!store.render_dotenv_shell_script().contains("SSH_AUTH_SOCK"));

        store.set_ssh_agent_relay(Some("/d/ssh-agent/agent.sock".into()));
        let on = store.render_dotenv_shell_script();
        assert!(on.contains("export SSH_AUTH_SOCK='/d/ssh-agent/agent.sock'"));
        let env_on = [
            ("PATH", "/usr/bin:/bin"),
            ("SSH_AUTH_SOCK", "/orig.sock"),
            ("TMATE_ORIG_SSH_AUTH_SOCK", "/orig.sock"),
            ("TMATE_SSH_BIN_DIR", "/d/pane/ssh/bin"),
        ];
        for (shell, res) in eval_in_shells(&on, &env_on) {
            assert_eq!(
                res, "/d/ssh-agent/agent.sock|/d/pane/ssh/bin:/usr/bin:/bin",
                "{shell}"
            );
        }
        // Re-applying is idempotent.
        for (shell, res) in eval_in_shells(&format!("{on}\n{on}"), &env_on) {
            assert_eq!(
                res, "/d/ssh-agent/agent.sock|/d/pane/ssh/bin:/usr/bin:/bin",
                "{shell}"
            );
        }

        store.set_ssh_agent_relay(None);
        let off = store.render_dotenv_shell_script();
        assert!(!off.contains("export SSH_AUTH_SOCK='"));
        let env_relayed = [
            ("PATH", "/d/pane/ssh/bin:/usr/bin:/bin"),
            ("SSH_AUTH_SOCK", "/d/ssh-agent/agent.sock"),
            ("TMATE_ORIG_SSH_AUTH_SOCK", "/orig.sock"),
            ("TMATE_SSH_BIN_DIR", "/d/pane/ssh/bin"),
        ];
        for (shell, res) in eval_in_shells(&off, &env_relayed) {
            assert_eq!(res, "/orig.sock|/usr/bin:/bin", "{shell}");
        }
        // No original agent: unset rather than leave a dead socket behind.
        for (shell, res) in eval_in_shells(&off, &env_relayed[..2]) {
            assert_eq!(res, "<unset>|/d/pane/ssh/bin:/usr/bin:/bin", "{shell}");
        }
        // A socket the user switched to on purpose is left alone.
        let env_user = [
            ("PATH", "/usr/bin"),
            ("SSH_AUTH_SOCK", "/user-chosen.sock"),
            ("TMATE_ORIG_SSH_AUTH_SOCK", "/orig.sock"),
        ];
        for (shell, res) in eval_in_shells(&off, &env_user) {
            assert_eq!(res, "/user-chosen.sock|/usr/bin", "{shell}");
        }
    }

    /// Run the rendered PowerShell script and return `SSH_AUTH_SOCK` (or `<unset>`).
    ///
    /// Returns `None` only when PowerShell is not installed. Once it started, any failure
    /// (wait error, non-zero exit, no result file) panics so assertions are never skipped.
    /// The result goes through a file, not stdout: `pwsh` on CI runners may emit terminal
    /// escape sequences (e.g. DECCKM `ESC[?1h`) on stdout.
    fn eval_in_pwsh(script: &str, env: &[(&str, &str)]) -> Option<String> {
        let shell = if cfg!(windows) { "powershell" } else { "pwsh" };
        let dir = tempfile::tempdir().expect("tempdir");
        let out_path = dir.path().join("ssh_auth_sock.txt");
        let mut cmd = std::process::Command::new(shell);
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .env("TERM", "dumb")
            .env("TMATE_TEST_PWSH_OUT", &out_path)
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("TMATE_ORIG_SSH_AUTH_SOCK");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("failed to start {shell}: {e}"),
        };
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().expect("piped stdin");
            writeln!(
                stdin,
                "{script}\n$r = if ($null -eq $env:SSH_AUTH_SOCK) {{ '<unset>' }} else {{ $env:SSH_AUTH_SOCK }}\n[System.IO.File]::WriteAllText($env:TMATE_TEST_PWSH_OUT, $r)"
            )
            .unwrap_or_else(|e| panic!("write script to {shell}: {e}"));
        }
        let status = child
            .wait()
            .unwrap_or_else(|e| panic!("wait for {shell}: {e}"));
        assert!(status.success(), "{shell} exited with {status}");
        let out = std::fs::read_to_string(&out_path)
            .unwrap_or_else(|e| panic!("{shell} wrote no result file: {e}"));
        Some(out.trim().to_string())
    }

    #[test]
    fn ssh_agent_relay_pwsh_lines_set_pipe_and_restore_only_managed_value() {
        let pipe = r"\\.\pipe\tmate-ssh-agent-abc";
        let mut store = CredentialProxyStore::default();
        assert!(!store.render_dotenv_pwsh_script().contains("SSH_AUTH_SOCK"));

        store.set_ssh_agent_relay(Some(pipe.into()));
        let on = store.render_dotenv_pwsh_script();
        assert!(on.contains(r"$env:SSH_AUTH_SOCK = '\\.\pipe\tmate-ssh-agent-abc'"));
        assert!(!on.contains("PATH"));
        if let Some(res) = eval_in_pwsh(&on, &[("SSH_AUTH_SOCK", "orig")]) {
            assert_eq!(res, pipe);
        }

        store.set_ssh_agent_relay(None);
        let off = store.render_dotenv_pwsh_script();
        assert!(!off.contains("$env:SSH_AUTH_SOCK = '"));
        let Some(restored) = eval_in_pwsh(
            &off,
            &[
                ("SSH_AUTH_SOCK", &pipe.to_uppercase()),
                ("TMATE_ORIG_SSH_AUTH_SOCK", r"\\.\pipe\openssh-ssh-agent"),
            ],
        ) else {
            return;
        };
        assert_eq!(restored, r"\\.\pipe\openssh-ssh-agent");
        // No original agent: drop the variable so OpenSSH falls back to its native pipe.
        assert_eq!(
            eval_in_pwsh(&off, &[("SSH_AUTH_SOCK", pipe)]).unwrap(),
            "<unset>"
        );
        // A value the user switched to on purpose is left alone.
        assert_eq!(
            eval_in_pwsh(
                &off,
                &[
                    ("SSH_AUTH_SOCK", "user-chosen"),
                    ("TMATE_ORIG_SSH_AUTH_SOCK", "orig")
                ]
            )
            .unwrap(),
            "user-chosen"
        );
    }

    #[test]
    fn ssh_agent_relay_pwsh_takeover_captures_latest_user_value_and_restores_any_generation() {
        let prefix = r"\\.\pipe\tmate-ssh-agent-abc-";
        let old_gen = r"\\.\pipe\tmate-ssh-agent-abc-1111";
        let new_gen = r"\\.\pipe\tmate-ssh-agent-abc-2222";
        let mut store = CredentialProxyStore::default();
        store.set_ssh_agent_relay_with_prefix(Some(new_gen.into()), prefix.into());
        let on = store.render_dotenv_pwsh_script();
        store.set_ssh_agent_relay_with_prefix(None, prefix.into());
        let off = store.render_dotenv_pwsh_script();
        let on_off = format!("{on}\n{off}");
        // While the relay was off the user switched to X: turning it on and off again lands on X,
        // not on the stale launch-time snapshot.
        let Some(res) = eval_in_pwsh(
            &on_off,
            &[
                ("SSH_AUTH_SOCK", "user-x"),
                ("TMATE_ORIG_SSH_AUTH_SOCK", "launch-time"),
            ],
        ) else {
            return;
        };
        assert_eq!(res, "user-x");
        // The user cleared it while off: stays cleared.
        assert_eq!(
            eval_in_pwsh(&on_off, &[("TMATE_ORIG_SSH_AUTH_SOCK", "launch-time")]).unwrap(),
            "<unset>"
        );
        // A pane still on an older activation's pipe is ours: never captured, and restored.
        let env_old = [
            ("SSH_AUTH_SOCK", &old_gen.to_uppercase()[..]),
            ("TMATE_ORIG_SSH_AUTH_SOCK", r"\\.\pipe\openssh-ssh-agent"),
        ];
        assert_eq!(
            eval_in_pwsh(&on_off, &env_old).unwrap(),
            r"\\.\pipe\openssh-ssh-agent"
        );
        assert_eq!(
            eval_in_pwsh(&off, &env_old).unwrap(),
            r"\\.\pipe\openssh-ssh-agent"
        );
        assert_eq!(eval_in_pwsh(&on, &env_old).unwrap(), new_gen);
    }

    #[test]
    fn restarted_daemon_that_never_activates_still_restores_old_relay_pipes() {
        // A fresh store (daemon restart) that only knows the managed prefix, never a socket.
        let mut store = CredentialProxyStore::default();
        store.mark_ssh_agent_managed(None, r"\\.\pipe\tmate-ssh-agent-abc-".into());
        let off = store.render_dotenv_pwsh_script();
        assert!(
            !off.contains("$env:SSH_AUTH_SOCK = '"),
            "never points shells at a pipe"
        );
        let old = r"\\.\pipe\tmate-ssh-agent-abc-5f0e1d2c3b4a596877665544";
        let Some(res) = eval_in_pwsh(
            &off,
            &[
                ("SSH_AUTH_SOCK", old),
                ("TMATE_ORIG_SSH_AUTH_SOCK", r"\\.\pipe\openssh-ssh-agent"),
            ],
        ) else {
            return;
        };
        assert_eq!(res, r"\\.\pipe\openssh-ssh-agent");
        assert_eq!(
            eval_in_pwsh(&off, &[("SSH_AUTH_SOCK", old)]).unwrap(),
            "<unset>"
        );
        assert_eq!(
            eval_in_pwsh(&off, &[("SSH_AUTH_SOCK", "user-x")]).unwrap(),
            "user-x",
            "a user value is never touched"
        );

        let sock = "/d/ssh-agent/agent.sock";
        let mut store = CredentialProxyStore::default();
        store.mark_ssh_agent_managed(Some(sock.into()), sock.into());
        let off = store.render_dotenv_shell_script();
        for (shell, res) in eval_in_shells(
            &off,
            &[
                ("PATH", "/usr/bin"),
                ("SSH_AUTH_SOCK", sock),
                ("TMATE_ORIG_SSH_AUTH_SOCK", "/user.sock"),
            ],
        ) {
            assert_eq!(res, "/user.sock|/usr/bin", "{shell}");
        }
        for (shell, res) in eval_in_shells(
            &off,
            &[
                ("PATH", "/usr/bin"),
                ("SSH_AUTH_SOCK", "/d/ssh-agent/agent.sock.user"),
            ],
        ) {
            assert_eq!(
                res, "/d/ssh-agent/agent.sock.user|/usr/bin",
                "{shell}: exact on Unix"
            );
        }
    }

    #[test]
    fn ssh_agent_relay_posix_takeover_captures_latest_user_value() {
        let sock = "/d/ssh-agent/agent.sock";
        let mut store = CredentialProxyStore::default();
        store.set_ssh_agent_relay_with_prefix(Some(sock.into()), sock.into());
        let on = store.render_dotenv_shell_script();
        store.set_ssh_agent_relay_with_prefix(None, sock.into());
        let off = store.render_dotenv_shell_script();
        let on_off = format!("{on}\n{off}");
        for (shell, res) in eval_in_shells(
            &on_off,
            &[
                ("PATH", "/usr/bin"),
                ("SSH_AUTH_SOCK", "/user-x.sock"),
                ("TMATE_ORIG_SSH_AUTH_SOCK", "/launch.sock"),
            ],
        ) {
            assert_eq!(res, "/user-x.sock|/usr/bin", "{shell}");
        }
        for (shell, res) in eval_in_shells(
            &on_off,
            &[
                ("PATH", "/usr/bin"),
                ("SSH_AUTH_SOCK", sock),
                ("TMATE_ORIG_SSH_AUTH_SOCK", "/launch.sock"),
            ],
        ) {
            assert_eq!(res, "/launch.sock|/usr/bin", "{shell}");
        }
    }

    #[tokio::test]
    async fn dotenv_proxy_serves_pwsh_script_with_quoting_and_unset() {
        let state = Arc::new(RwLock::new(CredentialProxyStore::default()));
        let token = {
            let mut g = state.write().unwrap();
            g.set_dotenv_vars(
                BTreeMap::from([
                    ("GH_TOKEN".into(), "gho_v1'quote".into()),
                    ("OLD_KEY".into(), "legacy".into()),
                ]),
                1,
            );
            g.set_dotenv_vars(BTreeMap::from([("GH_TOKEN".into(), "gho_v2".into())]), 2);
            g.dotenv_token.clone()
        };

        let proxy = CredentialForwardingProxy::start(Arc::clone(&state))
            .await
            .unwrap();
        let (status, body) = http_get(proxy.addr, "/_tmate/env.ps1", Some(&token)).await;
        proxy.shutdown();

        assert_eq!(status, 200);
        assert!(body.contains("$env:GH_TOKEN = 'gho_v2'"));
        assert!(body.contains("Remove-Item -Path 'Env:OLD_KEY' -ErrorAction SilentlyContinue"));

        // Verify single-quote escaping in PowerShell script rendering.
        let mut s = CredentialProxyStore::default();
        s.set_dotenv_vars(BTreeMap::from([("A".into(), "it's ok".into())]), 1);
        assert!(
            s.render_dotenv_pwsh_script()
                .contains("$env:A = 'it''s ok'")
        );
    }

    #[test]
    fn gh_hosts_yml_candidates_respects_gh_config_dir_and_platform_defaults() {
        let paths = gh_hosts_yml_candidates_from_env(
            Some(std::ffi::OsString::from("/custom/gh")),
            Some(std::ffi::OsString::from("/xdg")),
            Some(std::ffi::OsString::from("/home/alice")),
            Some(std::ffi::OsString::from(r"C:\Users\alice")),
            Some(std::ffi::OsString::from(r"C:\Users\alice\AppData\Roaming")),
        );
        assert_eq!(paths[0], PathBuf::from("/custom/gh").join("hosts.yml"));
        assert_eq!(paths[1], PathBuf::from("/xdg").join("gh").join("hosts.yml"));
        assert_eq!(
            paths[2],
            PathBuf::from("/home/alice")
                .join(".config")
                .join("gh")
                .join("hosts.yml")
        );
        assert_eq!(
            paths[4],
            PathBuf::from(r"C:\Users\alice\AppData\Roaming")
                .join("GitHub CLI")
                .join("hosts.yml")
        );

        // Empty env vars are ignored.
        let empty = gh_hosts_yml_candidates_from_env(
            Some(std::ffi::OsString::new()),
            None,
            None,
            None,
            None,
        );
        assert!(empty.is_empty());
    }

    #[test]
    fn stat_gh_hosts_mtime_and_should_refresh_gate_subprocess() {
        let tmp = std::env::temp_dir().join(format!("tmate-gh-stat-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let hosts = tmp.join("hosts.yml");
        let fallback = std::time::Duration::from_secs(600);

        // Missing file -> None
        assert!(stat_gh_hosts_mtime_from_paths(std::slice::from_ref(&hosts)).is_none());

        // Empty file -> None
        std::fs::write(&hosts, b"").unwrap();
        assert!(stat_gh_hosts_mtime_from_paths(std::slice::from_ref(&hosts)).is_none());

        // Non-empty file -> Some(t1)
        std::fs::write(&hosts, b"github.com:\n  user: alice\n").unwrap();
        let t1 = stat_gh_hosts_mtime_from_paths(std::slice::from_ref(&hosts));
        assert!(t1.is_some());

        // Unchanged mtime + <10m elapsed -> do NOT spawn gh
        assert!(!should_refresh_gh_token(
            t1,
            t1,
            std::time::Duration::from_secs(30),
            fallback,
        ));
        // Unchanged mtime + >=10m elapsed -> full-check fallback triggers
        assert!(should_refresh_gh_token(t1, t1, fallback, fallback));
        // File appeared or disappeared -> triggers immediately
        assert!(should_refresh_gh_token(
            None,
            t1,
            std::time::Duration::from_secs(1),
            fallback,
        ));
        assert!(should_refresh_gh_token(
            t1,
            None,
            std::time::Duration::from_secs(1),
            fallback,
        ));
        // mtime changed -> triggers immediately
        let t2 = t1.map(|t| t + std::time::Duration::from_secs(5));
        assert!(should_refresh_gh_token(
            t1,
            t2,
            std::time::Duration::from_secs(1),
            fallback,
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
