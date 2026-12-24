//! Two-Zone Credentials Manager:
//! 1. Dynamic / External credentials (`Local SSH Agent`, `GitHub CLI (gh)`):
//!    Teammate ONLY detects availability and manages On/Off + Confirmation Policy — NEVER reads,
//!    displays, edits, or stores key/token contents.
//! 2. Custom Forwarded Credentials (`HF_TOKEN`, `JIRA_TOKEN`, `WIKI_TOKEN`, ...):
//!    Full Add/Edit/Delete on trusted clients, with domain-allowlist header injection & live redaction.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use thiserror::Error;
use tmate_domain::{
    ConfirmationPolicy, CustomCredentialMetadata, DynamicCredentialKind, DynamicCredentialState,
    ForwardingMode,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("domain {domain} is not in allowlist for credential {credential}")]
    DomainDenied { credential: String, domain: String },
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
            policy: ConfirmationPolicy::ConfirmEveryUse,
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
            policy: ConfirmationPolicy::AllowForSession,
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

/// Client-local secret vault (kept strictly on user client machines; never replicated to servers).
#[derive(Debug, Default)]
pub struct LocalSecretVault {
    secrets: BTreeMap<String, String>,
}

impl LocalSecretVault {
    pub fn set(&mut self, name: impl Into<String>, secret: impl Into<String>) {
        self.secrets.insert(name.into(), secret.into());
    }

    pub fn remove(&mut self, name: &str) -> bool {
        self.secrets.remove(name).is_some()
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.secrets.get(name).map(String::as_str)
    }

    pub fn has_secret(&self, name: &str) -> bool {
        self.secrets
            .get(name)
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    }

    /// Build memory-only process environment variables for enabled credentials explicitly
    /// configured with `ForwardingMode::EphemeralEnvMemory` (never written to disk).
    pub fn ephemeral_env_vars(
        &self,
        metas: &[CustomCredentialMetadata],
    ) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for meta in metas {
            if meta.enabled
                && meta.mode == ForwardingMode::EphemeralEnvMemory
                && let Some(val) = self.secrets.get(&meta.name)
            {
                out.insert(meta.name.clone(), val.clone());
            }
        }
        out
    }

    /// Resolve all HTTP proxy headers applicable to `target_host` (domain-allowlisted & enabled).
    pub fn resolve_all_proxy_headers(
        &self,
        metas: &[CustomCredentialMetadata],
        target_host: &str,
    ) -> Vec<(String, String, String)> {
        let mut injected = Vec::new();
        for meta in metas {
            if !meta.enabled || meta.mode != ForwardingMode::HttpProxyHeader {
                continue;
            }
            if domain_matches_allowlist(target_host, &meta.domain_allowlist)
                && let Some(secret) = self.secrets.get(&meta.name)
            {
                injected.push((
                    meta.name.clone(),
                    meta.header_name.clone(),
                    format!("{}{}", meta.header_prefix, secret),
                ));
            }
        }
        injected
    }

    /// Scrub any known secret values from raw UTF-8/terminal byte streams before returning to clients.
    pub fn redact_bytes(&self, raw: &[u8]) -> Vec<u8> {
        if self.secrets.is_empty() || raw.is_empty() {
            return raw.to_vec();
        }
        let lossy = String::from_utf8_lossy(raw);
        let scrubbed = self.redact_text(&lossy);
        if scrubbed == lossy {
            raw.to_vec()
        } else {
            scrubbed.into_bytes()
        }
    }

    /// Resolve an HTTP header injection ONLY when the target host matches the credential's
    /// explicit domain allowlist (zero plaintext ever written to remote server disk).
    pub fn resolve_proxy_header(
        &self,
        meta: &CustomCredentialMetadata,
        target_host: &str,
    ) -> Result<Option<(String, String)>, CredentialError> {
        if !meta.enabled {
            return Ok(None);
        }
        if !domain_matches_allowlist(target_host, &meta.domain_allowlist) {
            return Err(CredentialError::DomainDenied {
                credential: meta.name.clone(),
                domain: target_host.to_string(),
            });
        }
        let Some(secret) = self.secrets.get(&meta.name) else {
            return Ok(None);
        };
        Ok(Some((
            meta.header_name.clone(),
            format!("{}{}", meta.header_prefix, secret),
        )))
    }

    /// Scrub any known secret values from terminal output or logs before persisting/streaming.
    pub fn redact_text(&self, input: &str) -> String {
        let mut out = input.to_string();
        for (name, secret) in &self.secrets {
            if secret.len() >= 6 && out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), &format!("[REDACTED:{name}]"));
            }
        }
        out
    }

    /// Persist vault strictly with owner-only permissions (`0600` on Unix) on the client machine.
    pub fn save_file(&self, path: &Path) -> Result<(), CredentialError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_vec_pretty(&self.secrets)?;
        std::fs::write(path, json)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn load_file(path: &Path) -> Result<Self, CredentialError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read(path)?;
        let secrets = serde_json::from_slice(&raw)?;
        Ok(Self { secrets })
    }
}

pub fn domain_matches_allowlist(host: &str, allowlist: &[String]) -> bool {
    let host_lc = host.trim().to_ascii_lowercase();
    if host_lc.is_empty() {
        return false;
    }
    allowlist.iter().any(|pattern| {
        let pat = pattern.trim().to_ascii_lowercase();
        if let Some(suffix) = pat.strip_prefix("*.") {
            host_lc == suffix || host_lc.ends_with(&format!(".{suffix}"))
        } else {
            host_lc == pat
        }
    })
}

// ============================================================================
// Live Loopback HTTP Credential Forwarding Proxy (Zero-Plaintext on Remote Disk)
// ============================================================================

/// Shared runtime state backing the loopback `CredentialForwardingProxy`.
#[derive(Debug)]
pub struct CredentialProxyStore {
    pub vault: LocalSecretVault,
    pub metadata: Vec<CustomCredentialMetadata>,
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
            vault: LocalSecretVault::default(),
            metadata: Vec::new(),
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

/// Portable outbound HTTP request passed to a remote trusted credential-provider peer.
#[derive(Debug, Clone)]
pub struct RelayHttpRequest {
    pub method: String,
    pub target_url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RelayHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Dependency-injected Mesh relay hook: when a remote server needs an allowlisted credential
/// whose plaintext lives strictly in a trusted client's `0600` vault, the request is relayed
/// to that provider node so plaintext tokens NEVER leave the trusted client machine.
pub trait CredentialRemoteRelay: Send + Sync {
    fn relay<'a>(
        &'a self,
        provider_node_id: &'a str,
        req: RelayHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<RelayHttpResponse, String>> + Send + 'a>>;
}

/// Execute an outbound HTTP request injecting ONLY allowlisted headers from `state`'s local vault.
/// Shared by both local loopback forwarding and incoming Mesh `CredentialProxyRelay` requests.
pub async fn execute_outbound_http_with_default_client(
    state: &Arc<RwLock<CredentialProxyStore>>,
    req: RelayHttpRequest,
) -> Result<RelayHttpResponse, String> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap_or_default();
    execute_outbound_http_with_local_vault(&http, state, req).await
}

pub async fn execute_outbound_http_with_local_vault(
    http: &reqwest::Client,
    state: &Arc<RwLock<CredentialProxyStore>>,
    req: RelayHttpRequest,
) -> Result<RelayHttpResponse, String> {
    let parsed_url =
        reqwest::Url::parse(&req.target_url).map_err(|e| format!("invalid target url: {e}"))?;
    let target_host = parsed_url
        .host_str()
        .ok_or_else(|| "target url has no host".to_string())?;
    let method = reqwest::Method::from_bytes(req.method.as_bytes())
        .map_err(|e| format!("unsupported http method: {e}"))?;

    let injected = {
        let guard = state.read().expect("credential proxy state poisoned");
        guard
            .vault
            .resolve_all_proxy_headers(&guard.metadata, target_host)
    };

    let mut out_req = http.request(method, parsed_url);
    for (k, v) in req.headers {
        if !k.eq_ignore_ascii_case("host") {
            out_req = out_req.header(&k, &v);
        }
    }
    for (_cred_name, header_name, header_val) in injected {
        out_req = out_req.header(&header_name, &header_val);
    }
    if !req.body.is_empty() {
        out_req = out_req.body(req.body);
    }

    let resp = out_req
        .send()
        .await
        .map_err(|e| format!("upstream error: {e}"))?;
    let status = resp.status().as_u16();
    let mut headers = Vec::new();
    for (k, v) in resp.headers().iter() {
        let name = k.as_str();
        if name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        if let Ok(val) = v.to_str() {
            headers.push((name.to_string(), val.to_string()));
        }
    }
    let body = resp.bytes().await.unwrap_or_default().to_vec();
    Ok(RelayHttpResponse {
        status,
        headers,
        body,
    })
}

/// Localhost-only HTTP forwarding proxy injected into agent sessions via `TMATE_CRED_PROXY_URL`.
///
/// Agents send requests either as:
/// - Standard HTTP proxy requests (`GET http://host/path HTTP/1.1`), OR
/// - Gateway requests with an explicit `X-Tmate-Target: https://api.example.com/v1/...` header.
///
/// The proxy checks every enabled `HttpProxyHeader` credential's `domain_allowlist`; only matching
/// target domains receive the configured header (`Authorization: Bearer <secret>`), so plaintext
/// tokens never touch remote disks or untrusted domains.
pub struct CredentialForwardingProxy {
    pub addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
}

impl CredentialForwardingProxy {
    pub async fn start(state: Arc<RwLock<CredentialProxyStore>>) -> Result<Self, CredentialError> {
        Self::start_with_relay(state, None).await
    }

    pub async fn start_with_relay(
        state: Arc<RwLock<CredentialProxyStore>>,
        remote_relay: Option<Arc<dyn CredentialRemoteRelay>>,
    ) -> Result<Self, CredentialError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default();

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
                        let client = http.clone();
                        let relay = remote_relay.clone();
                        tokio::spawn(async move {
                            let _ = handle_proxy_connection(stream, st, client, relay).await;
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

async fn handle_proxy_connection(
    mut stream: TcpStream,
    state: Arc<RwLock<CredentialProxyStore>>,
    http: reqwest::Client,
    remote_relay: Option<Arc<dyn CredentialRemoteRelay>>,
) -> std::io::Result<()> {
    // Read HTTP request headers + optional Content-Length body (capped at 4 MiB).
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            write_simple_http_error(&mut stream, 431, "Headers Too Large").await?;
            return Ok(());
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        return Ok(());
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method_str), Some(raw_target)) = (
        parts.next().map(str::to_string),
        parts.next().map(str::to_string),
    ) else {
        write_simple_http_error(&mut stream, 400, "Bad Request").await?;
        return Ok(());
    };

    let mut req_headers: Vec<(String, String)> = Vec::new();
    let mut content_length: usize = 0;
    let mut explicit_target: Option<String> = None;
    let mut host_header: Option<String> = None;

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            let key_lc = key.to_ascii_lowercase();
            if key_lc == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0).min(4 * 1024 * 1024);
            } else if key_lc == "x-tmate-target" {
                explicit_target = Some(val);
                continue;
            } else if key_lc == "host" {
                host_header = Some(val.clone());
            } else if key_lc == "proxy-connection" || key_lc == "connection" {
                continue;
            }
            req_headers.push((key, val));
        }
    }

    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }

    // Internal loopback endpoint for live Login Shell dotenv refresh (`GET /_tmate/env.sh`).
    // Authenticated by the per-daemon ephemeral `TMATE_ENV_TOKEN`; secrets never touch disk.
    if method_str.eq_ignore_ascii_case("GET") && raw_target == "/_tmate/env.sh" {
        let auth_hdr = req_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.as_str());
        let script_opt = {
            let guard = state.read().expect("credential proxy state poisoned");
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
        return Ok(());
    }

    let body = buf[body_start..(body_start + content_length).min(buf.len())].to_vec();

    // Resolve final target URL.
    let target_url = if let Some(t) = explicit_target {
        t
    } else if raw_target.starts_with("http://") || raw_target.starts_with("https://") {
        raw_target
    } else if let Some(h) = host_header.as_deref() {
        format!("http://{h}{raw_target}")
    } else {
        write_simple_http_error(&mut stream, 400, "Missing target URL or X-Tmate-Target").await?;
        return Ok(());
    };

    let Ok(parsed_url) = reqwest::Url::parse(&target_url) else {
        write_simple_http_error(&mut stream, 400, "Invalid target URL").await?;
        return Ok(());
    };
    let Some(target_host) = parsed_url.host_str() else {
        write_simple_http_error(&mut stream, 400, "Target URL has no host").await?;
        return Ok(());
    };

    // Check if an allowlisted credential for `target_host` is hosted on a remote trusted client.
    let remote_provider = {
        let guard = state.read().expect("credential proxy state poisoned");
        let local_hits = guard
            .vault
            .resolve_all_proxy_headers(&guard.metadata, target_host);
        if local_hits.is_empty() {
            guard
                .metadata
                .iter()
                .find(|m| {
                    m.enabled
                        && m.mode == ForwardingMode::HttpProxyHeader
                        && domain_matches_allowlist(target_host, &m.domain_allowlist)
                        && !guard.vault.has_secret(&m.name)
                })
                .and_then(|m| m.provider_clients.first().cloned())
        } else {
            None
        }
    };

    let relay_req = RelayHttpRequest {
        method: method_str,
        target_url,
        headers: req_headers,
        body,
    };

    let relay_resp = if let (Some(provider_id), Some(relay)) = (remote_provider, remote_relay) {
        relay.relay(&provider_id, relay_req).await
    } else {
        execute_outbound_http_with_local_vault(&http, &state, relay_req).await
    };

    let resp = match relay_resp {
        Ok(r) => r,
        Err(e) => {
            write_simple_http_error(&mut stream, 502, &e).await?;
            return Ok(());
        }
    };

    let reason = reqwest::StatusCode::from_u16(resp.status)
        .ok()
        .and_then(|c| c.canonical_reason())
        .unwrap_or("OK");
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason);
    for (name, val) in resp.headers {
        head.push_str(&format!("{name}: {val}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        resp.body.len()
    ));
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&resp.body).await?;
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

    #[test]
    fn proxy_header_enforces_domain_allowlist_and_redacts_output() {
        let mut vault = LocalSecretVault::default();
        vault.set("HF_TOKEN", "hf_super_secret_token_999");

        let meta = CustomCredentialMetadata {
            id: "cred-1".into(),
            name: "HF_TOKEN".into(),
            enabled: true,
            mode: ForwardingMode::HttpProxyHeader,
            domain_allowlist: vec!["huggingface.co".into(), "*.hf.co".into()],
            header_name: "Authorization".into(),
            header_prefix: "Bearer ".into(),
            ..Default::default()
        };

        let ok = vault.resolve_proxy_header(&meta, "huggingface.co").unwrap();
        assert_eq!(
            ok,
            Some((
                "Authorization".to_string(),
                "Bearer hf_super_secret_token_999".to_string()
            ))
        );
        assert!(
            vault
                .resolve_proxy_header(&meta, "cdn.hf.co")
                .unwrap()
                .is_some()
        );

        let denied = vault.resolve_proxy_header(&meta, "evil.example.com");
        assert!(matches!(denied, Err(CredentialError::DomainDenied { .. })));

        let scrubbed = vault.redact_text("Exported hf_super_secret_token_999 in stdout");
        assert_eq!(scrubbed, "Exported [REDACTED:HF_TOKEN] in stdout");
    }

    #[tokio::test]
    async fn live_http_proxy_injects_header_only_for_allowlisted_domains() {
        // Mock upstream server that echoes back whether Authorization header was present.
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = upstream.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let auth_line = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or("NO_AUTH")
                    .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    auth_line.len(),
                    auth_line
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let mut store = CredentialProxyStore::default();
        store.vault.set("HF_TOKEN", "hf_live_proxy_secret_12345");
        store.metadata.push(CustomCredentialMetadata {
            id: "c1".into(),
            name: "HF_TOKEN".into(),
            enabled: true,
            mode: ForwardingMode::HttpProxyHeader,
            domain_allowlist: vec!["127.0.0.1".into()],
            header_name: "Authorization".into(),
            header_prefix: "Bearer ".into(),
            ..Default::default()
        });
        let shared = Arc::new(RwLock::new(store));
        let proxy = CredentialForwardingProxy::start(Arc::clone(&shared))
            .await
            .unwrap();

        // 1. Request targeting allowlisted host `127.0.0.1` -> proxy injects Authorization header!
        let http = reqwest::Client::new();
        let ok_body = http
            .get(format!("{}/v1/models", proxy.proxy_url()))
            .header(
                "X-Tmate-Target",
                format!("http://{upstream_addr}/v1/models"),
            )
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            ok_body.contains("Bearer hf_live_proxy_secret_12345"),
            "expected injected header, got: {ok_body}"
        );

        // 2. Now change allowlist to `huggingface.co` only -> `127.0.0.1` MUST NOT receive secret!
        {
            let mut guard = shared.write().unwrap();
            guard.metadata[0].domain_allowlist = vec!["huggingface.co".into()];
        }
        let blocked_body = http
            .get(format!("{}/v1/models", proxy.proxy_url()))
            .header(
                "X-Tmate-Target",
                format!("http://{upstream_addr}/v1/models"),
            )
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(blocked_body, "NO_AUTH");

        proxy.shutdown();
        upstream_task.await.unwrap();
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
        let http = reqwest::Client::new();
        let url = format!("{}/_tmate/env.sh", proxy.proxy_url());

        // Missing/wrong token must be rejected with 401.
        let unauth = http.get(&url).send().await.unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Valid Bearer token returns properly escaped export script.
        let body = http
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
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
        let body2 = http
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(body2.contains("unset GREETING"));
        assert!(body2.contains("export HTTP_PROXY='http://127.0.0.1:7890'"));

        // Disabling globally emits unset for all previously managed keys.
        {
            let mut guard = shared.write().unwrap();
            guard.set_dotenv_vars(BTreeMap::new(), 3);
        }
        let body3 = http
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(body3.contains("unset HTTP_PROXY"));
        assert!(body3.contains("unset GREETING"));

        proxy.shutdown();
    }
}
