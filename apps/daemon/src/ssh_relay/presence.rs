use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use tmate_domain::{
    DynamicCredSetting, DynamicCredentialKind, NodeCredPresence, ServerRecord, ServerStatus,
    SharedUserSettingsPatch, SshHostKeyMapping,
};

use super::{agent, host_keys, proto};
use crate::TmatedEngine;

/// `SSH_AUTH_SOCK` values this data dir's daemon may ever have exported, as
/// `(exact endpoint, prefix)`: Unix has one fixed socket; Windows rotates `<base>-<random>`.
/// Known before any activation so a restarted daemon still restores shells on an old endpoint.
pub(crate) fn managed_relay_marker(data_dir: &Path) -> (Option<String>, String) {
    #[cfg(windows)]
    {
        (None, format!("{}-", super::win_pipe::pipe_name(data_dir)))
    }
    #[cfg(not(windows))]
    {
        let sock = data_dir
            .join("ssh-agent")
            .join("agent.sock")
            .to_string_lossy()
            .to_string();
        (Some(sock.clone()), sock)
    }
}

impl TmatedEngine {
    /// Test/diagnostic override of local credential availability (`None` = auto-detect).
    pub fn set_local_cred_availability_override(
        &self,
        kind: DynamicCredentialKind,
        available: Option<bool>,
    ) {
        let mut g = self.ssh_relay.overrides.write().expect("ssh relay lock");
        match available {
            Some(v) => g.insert(kind, v),
            None => g.remove(&kind),
        };
    }

    /// Override the local SSH agent endpoint (defaults to the daemon's `SSH_AUTH_SOCK`).
    pub fn set_local_ssh_agent_path(&self, path: Option<PathBuf>) {
        *self.ssh_relay.agent_path.write().expect("ssh relay lock") = path;
        self.ssh_relay
            .agent_path_initialized
            .store(true, Ordering::SeqCst);
        self.ssh_relay.host_keys.lock().expect("ssh relay lock").key = None;
    }

    /// Aggregating agent endpoint exposed to local panes while the consumer is active: a
    /// `0600` Unix socket, or on Windows the owner-only named pipe of the current activation
    /// (a fresh random name each time; the never-listened base while inactive).
    pub fn ssh_relay_sock_path(&self) -> PathBuf {
        #[cfg(windows)]
        {
            self.ssh_relay
                .consumer
                .lock()
                .expect("ssh relay lock")
                .endpoint
                .clone()
                .unwrap_or_else(|| PathBuf::from(super::win_pipe::pipe_name(&self.config.data_dir)))
        }
        #[cfg(not(windows))]
        {
            self.config.data_dir.join("ssh-agent").join("agent.sock")
        }
    }

    /// Prefix matching every endpoint this instance ever exposed (all Windows activations share
    /// `<base>-`); an `SSH_AUTH_SOCK` with it is Teammate's own, never a user value to restore.
    pub fn ssh_relay_sock_prefix(&self) -> String {
        managed_relay_marker(&self.config.data_dir).1
    }

    pub(crate) fn local_ssh_agent_path(&self) -> Option<PathBuf> {
        if !self
            .ssh_relay
            .agent_path_initialized
            .swap(true, Ordering::SeqCst)
        {
            let detected = agent::default_agent_path(&self.ssh_relay_sock_path());
            let mut g = self.ssh_relay.agent_path.write().expect("ssh relay lock");
            if g.is_none() {
                *g = detected;
            }
        }
        self.ssh_relay
            .agent_path
            .read()
            .expect("ssh relay lock")
            .clone()
    }

    pub(crate) fn local_cred_available(&self, kind: DynamicCredentialKind) -> bool {
        if let Some(v) = self
            .ssh_relay
            .overrides
            .read()
            .expect("ssh relay lock")
            .get(&kind)
        {
            return *v;
        }
        match kind {
            DynamicCredentialKind::SshAgent => self
                .local_ssh_agent_path()
                .is_some_and(|p| agent::agent_path_available(&p)),
            DynamicCredentialKind::GithubCli => self
                .store
                .list_dynamic_credentials()
                .unwrap_or_default()
                .into_iter()
                .any(|c| c.kind == kind && c.detected_locally),
        }
    }

    pub(crate) fn node_online_in(&self, node_id: &str, servers: &[ServerRecord]) -> bool {
        node_id == self.node_id
            || servers
                .iter()
                .any(|s| s.node_id.as_deref() == Some(node_id) && s.status == ServerStatus::Online)
    }

    /// Forget the cached host → key mapping so the next presence publish re-reads
    /// `~/.ssh/config` and the agent's identities (e.g. when Settings opens).
    pub(crate) fn invalidate_ssh_host_keys_cache(&self) {
        self.ssh_relay.host_keys.lock().expect("ssh relay lock").key = None;
    }

    async fn compute_ssh_host_keys(&self, enabled: bool) -> Vec<SshHostKeyMapping> {
        let agent_path = self.local_ssh_agent_path();
        if !enabled || !self.local_cred_available(DynamicCredentialKind::SshAgent) {
            *self.ssh_relay.host_keys.lock().expect("ssh relay lock") = Default::default();
            return Vec::new();
        }
        let Some(home) = dirs::home_dir() else {
            return Vec::new();
        };
        let config_path = home.join(".ssh").join("config");
        let mtime = std::fs::metadata(&config_path)
            .and_then(|m| m.modified())
            .ok();
        let key = (mtime, agent_path.clone());
        {
            let cache = self.ssh_relay.host_keys.lock().expect("ssh relay lock");
            if cache.key.as_ref() == Some(&key) {
                return cache.value.clone();
            }
        }
        let text = std::fs::read_to_string(&config_path).unwrap_or_default();
        let agent_keys: BTreeSet<String> = match &agent_path {
            Some(p) if !text.trim().is_empty() => {
                agent::list_identities(p, super::IDENTITIES_TIMEOUT)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(blob, _)| proto::base64_encode(&blob))
                    .collect()
            }
            _ => BTreeSet::new(),
        };
        let value = host_keys::build_mappings(&text, &home, &agent_keys);
        let mut cache = self.ssh_relay.host_keys.lock().expect("ssh relay lock");
        cache.key = Some(key);
        cache.value = value.clone();
        value
    }

    /// Publish this node's credential presence into the shared settings document and, while a
    /// credential is enabled without any preferred provider, default the preference to this
    /// node when it can provide it. Returns `true` when the document changed.
    pub(crate) async fn publish_local_cred_presence(&self) -> bool {
        let ssh_enabled = self
            .user_settings
            .read()
            .expect("user_settings lock")
            .doc
            .dynamic_cred(DynamicCredentialKind::SshAgent)
            .is_some_and(|s| s.enabled);
        let ssh_host_keys = self.compute_ssh_host_keys(ssh_enabled).await;
        let available: BTreeMap<DynamicCredentialKind, bool> = [
            DynamicCredentialKind::SshAgent,
            DynamicCredentialKind::GithubCli,
        ]
        .into_iter()
        .map(|k| (k, self.local_cred_available(k)))
        .collect();
        let presence = NodeCredPresence {
            available: available.clone(),
            ssh_host_keys,
            ..Default::default()
        };
        let editor_label = self.local_editor_label();
        let changed = {
            let mut guard = self.user_settings.write().expect("user_settings lock");
            let mut changed = false;
            if guard.doc.node_presence(&self.node_id) != Some(&presence) {
                // Past the current entry even when it was re-stamped over a peer's copy.
                let floor = guard
                    .doc
                    .node_creds
                    .get(&self.node_id)
                    .map(|e| e.stamp.clone());
                if let Some(stamp) =
                    guard.own_presence_stamp(&self.node_id, &editor_label, floor.as_ref())
                {
                    changed |= guard.doc.set_node_presence(presence, stamp);
                }
            }
            let mut patch = SharedUserSettingsPatch::default();
            for (kind, avail) in &available {
                if let Some(s) = guard.doc.dynamic_cred(*kind)
                    && s.enabled
                    && *avail
                    && s.effective_preferred().is_none()
                {
                    patch.dynamic_creds.insert(
                        *kind,
                        DynamicCredSetting {
                            preferred_node_id: Some(self.node_id.clone()),
                            source_node_id: Some(self.node_id.clone()),
                            source_label: Some(editor_label.clone()),
                            ..s.clone()
                        },
                    );
                }
            }
            if !patch.dynamic_creds.is_empty() {
                let stamp = guard.next_stamp(&self.node_id, &editor_label);
                changed |= guard.doc.apply_patch(patch, stamp);
            }
            if changed {
                self.persist_user_settings_if_holder(&guard);
            }
            changed
        };
        if changed {
            self.on_dynamic_cred_state_changed();
        }
        changed
    }

    /// React to credential settings / presence changes without blocking the caller.
    pub(crate) fn on_dynamic_cred_state_changed(&self) {
        if let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) {
            tokio::spawn(async move {
                engine.reconcile_ssh_relay().await;
            });
        }
    }
}
