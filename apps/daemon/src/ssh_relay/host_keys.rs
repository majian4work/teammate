//! Read-only `~/.ssh/config` scan producing `Host` → public key mappings for keys held by the
//! local agent. Only `<IdentityFile>.pub` files are read; private keys are never opened.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use tmate_domain::SshHostKeyMapping;

/// `(host patterns, IdentityFile)` pairs from top-level `Host` blocks. `Match` blocks and
/// `Include` directives are skipped (best-effort, read-only).
pub fn parse_ssh_config(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k, v.trim().trim_start_matches('=').trim()),
            None => continue,
        };
        match key.to_ascii_lowercase().as_str() {
            "host" => {
                let pats: Vec<&str> = value.split_whitespace().collect();
                current = (!pats.is_empty()).then(|| pats.join(" "));
            }
            "match" => current = None,
            "identityfile" => {
                if let Some(host) = &current {
                    let path = value.trim_matches('"').to_string();
                    if !path.is_empty() && !path.eq_ignore_ascii_case("none") {
                        out.push((host.clone(), path));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

pub fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        home.to_path_buf()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(path)
    }
}

fn pub_path(identity: &Path) -> PathBuf {
    if identity.extension().and_then(|e| e.to_str()) == Some("pub") {
        identity.to_path_buf()
    } else {
        let mut s = identity.as_os_str().to_os_string();
        s.push(".pub");
        PathBuf::from(s)
    }
}

/// Build mappings whose `.pub` key is held by the agent (`agent_keys_b64` = base64 key blobs).
pub fn build_mappings(
    config_text: &str,
    home: &Path,
    agent_keys_b64: &BTreeSet<String>,
) -> Vec<SshHostKeyMapping> {
    let mut out: Vec<SshHostKeyMapping> = Vec::new();
    for (host, identity) in parse_ssh_config(config_text) {
        let path = pub_path(&expand_tilde(&identity, home));
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) else {
            continue;
        };
        let mut parts = line.split_whitespace();
        let (Some(kind), Some(b64)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !agent_keys_b64.contains(b64) {
            continue;
        }
        let public_key = format!("{kind} {b64}");
        if out
            .iter()
            .any(|m| m.host_pattern == host && m.public_key == public_key)
        {
            continue;
        }
        out.push(SshHostKeyMapping {
            host_pattern: host,
            public_key,
            ..Default::default()
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_blocks_and_skips_match() {
        let cfg = "Host gh github.com\n  IdentityFile ~/.ssh/gh_key\nMatch host x\n  IdentityFile ~/.ssh/m\nHost=work\n IdentityFile=\"/k/work\"\n";
        assert_eq!(
            parse_ssh_config(cfg),
            vec![
                ("gh github.com".to_string(), "~/.ssh/gh_key".to_string()),
                ("work".to_string(), "/k/work".to_string()),
            ]
        );
    }

    #[test]
    fn mappings_read_only_pub_files_and_filter_by_agent_keys() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        // Private key file deliberately contains a recognizable marker; it must never be read
        // into the mapping.
        std::fs::write(home.join(".ssh/a"), "PRIVATE-KEY-MATERIAL").unwrap();
        std::fs::write(home.join(".ssh/a.pub"), "ssh-ed25519 AAAAkeyA user@a\n").unwrap();
        std::fs::write(home.join(".ssh/b.pub"), "ssh-ed25519 AAAAkeyB user@b\n").unwrap();
        let cfg = "Host one\n IdentityFile ~/.ssh/a\nHost two\n IdentityFile ~/.ssh/b\nHost three\n IdentityFile ~/.ssh/missing\n";
        let agent = BTreeSet::from(["AAAAkeyA".to_string()]);
        let maps = build_mappings(cfg, home, &agent);
        assert_eq!(maps.len(), 1);
        assert_eq!(maps[0].host_pattern, "one");
        assert_eq!(maps[0].public_key, "ssh-ed25519 AAAAkeyA");
        assert!(!format!("{maps:?}").contains("PRIVATE"));
    }
}
