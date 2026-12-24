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

pub fn detect_gh_cli_authenticated() -> bool {
    // Purely local metadata check (zero network calls, never reads token material)
    // so `tmated` startup never blocks on firewalled/intranet servers.
    if std::env::var_os("GH_TOKEN").is_some_and(|v| !v.is_empty())
        || std::env::var_os("GITHUB_TOKEN").is_some_and(|v| !v.is_empty())
    {
        return true;
    }
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("GH_CONFIG_DIR") {
        candidates.push(PathBuf::from(dir).join("hosts.yml"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(xdg).join("gh").join("hosts.yml"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join("gh")
                .join("hosts.yml"),
        );
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(appdata).join("GitHub CLI").join("hosts.yml"));
    }
    candidates
        .into_iter()
        .any(|p| std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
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
    /// Union of all keys ever managed by dotenv during this daemon's lifetime so removed keys
    /// or toggled-off config cleanly `unset` in already-running shells.
    pub dotenv_known_keys: BTreeSet<String>,
    pub dotenv_generation: u64,
    /// Per-daemon ephemeral bearer token guarding `GET /_tmate/env.sh` on loopback.
    pub dotenv_token: String,
}

impl Default for CredentialProxyStore {
    fn default() -> Self {
        Self {
            dotenv_enabled: true,
            dotenv_vars: BTreeMap::new(),
            dotenv_known_keys: BTreeSet::new(),
            dotenv_generation: 0,
            dotenv_token: tmate_domain::new_id("tmenv"),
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

    /// Render a POSIX `sh`/`bash`/`zsh`-compatible script that applies current dotenv variables
    /// and unsets any previously managed keys that were removed or disabled.
    pub fn render_dotenv_shell_script(&self) -> String {
        let mut out = String::new();
        for key in &self.dotenv_known_keys {
            if !self.dotenv_vars.contains_key(key) && tmate_domain::is_valid_env_key(key) {
                out.push_str("unset ");
                out.push_str(key);
                out.push('\n');
            }
        }
        for (key, val) in &self.dotenv_vars {
            if tmate_domain::is_valid_env_key(key) {
                out.push_str("export ");
                out.push_str(key);
                out.push('=');
                out.push_str(&tmate_domain::shell_single_quote(val));
                out.push('\n');
            }
        }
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

    if !method_str.eq_ignore_ascii_case("GET") || raw_target != "/_tmate/env.sh" {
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
            Some(guard.render_dotenv_shell_script())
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
}
