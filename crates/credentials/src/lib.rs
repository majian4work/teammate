//! Two-Zone Credentials Manager:
//! 1. Dynamic / External credentials (`Local SSH Agent`, `GitHub CLI (gh)`):
//!    Teammate ONLY detects availability and manages On/Off + Confirmation Policy — NEVER reads,
//!    displays, edits, or stores key/token contents.
//! 2. Custom Forwarded Credentials (`HF_TOKEN`, `JIRA_TOKEN`, `WIKI_TOKEN`, ...):
//!    Full Add/Edit/Delete on trusted clients, with domain-allowlist header injection & live redaction.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use teammate_domain::{
    ConfirmationPolicy, CustomCredentialMetadata, DynamicCredentialKind, DynamicCredentialState,
};
use thiserror::Error;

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
    // Only checks exit code of `gh auth status`; never reads or captures token material.
    Command::new("gh")
        .args(["auth", "status"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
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

#[cfg(test)]
mod tests {
    use super::*;
    use teammate_domain::ForwardingMode;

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
        assert!(vault.resolve_proxy_header(&meta, "cdn.hf.co").unwrap().is_some());

        let denied = vault.resolve_proxy_header(&meta, "evil.example.com");
        assert!(matches!(denied, Err(CredentialError::DomainDenied { .. })));

        let scrubbed = vault.redact_text("Exported hf_super_secret_token_999 in stdout");
        assert_eq!(scrubbed, "Exported [REDACTED:HF_TOKEN] in stdout");
    }
}
