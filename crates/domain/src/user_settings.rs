use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{DotenvConfig, DynamicCredentialKind, HlcTimestamp, parse_dotenv};

/// Deterministic per-key Last-Write-Wins stamp ordered by `(wall_ms, logical, node_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LwwStamp {
    pub hlc: HlcTimestamp,
    pub node_id: String,
    pub editor_label: String,
}

impl LwwStamp {
    pub fn new(
        hlc: HlcTimestamp,
        node_id: impl Into<String>,
        editor_label: impl Into<String>,
    ) -> Self {
        Self {
            hlc,
            node_id: node_id.into(),
            editor_label: editor_label.into(),
        }
    }

    pub fn cmp_order(&self, other: &Self) -> Ordering {
        (self.hlc.wall_ms, self.hlc.logical, self.node_id.as_str()).cmp(&(
            other.hlc.wall_ms,
            other.hlc.logical,
            other.node_id.as_str(),
        ))
    }

    pub fn supersedes(&self, other: &Self) -> bool {
        self.cmp_order(other) == Ordering::Greater
    }
}

/// Generic per-key LWW register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LwwEntry<T> {
    pub value: T,
    pub stamp: LwwStamp,
    #[serde(default)]
    pub deleted: bool,
}

impl<T> LwwEntry<T> {
    pub fn set(value: T, stamp: LwwStamp) -> Self {
        Self {
            value,
            stamp,
            deleted: false,
        }
    }

    pub fn tombstone(value: T, stamp: LwwStamp) -> Self {
        Self {
            value,
            stamp,
            deleted: true,
        }
    }
}

/// Explicit 3-state per-server `.env` override semantics (A3):
/// - `Set { value }`: override/set variable to `value` on this server.
/// - `Unset`: explicitly suppress a global variable on this server.
/// - `Inherit`: remove the server-specific override so this server inherits global again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EnvOverrideValue {
    Set { value: String },
    Unset,
    Inherit,
}

/// Mesh-wide toggle & pinned preferred provider for a dynamic credential (`GH_TOKEN`,
/// `SSH Agent`). Contains ZERO secret material.
///
/// The switch only means "enabled across the Mesh"; each node picks its provider
/// deterministically (local → `preferred_node_id` → other online available nodes by node id).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DynamicCredSetting {
    pub enabled: bool,
    // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 peers still read/write the single source node; new nodes read it as the initial preferred_node_id and mirror preferred_node_id into it)
    pub source_node_id: Option<String>,
    pub source_label: Option<String>,
    /// Pinned preferred provider node (user-selectable; defaults to the first available node).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_node_id: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl DynamicCredSetting {
    /// Effective preferred provider: `preferred_node_id`, falling back to the legacy
    /// `source_node_id` written by N-1 peers.
    pub fn effective_preferred(&self) -> Option<&str> {
        self.preferred_node_id
            .as_deref()
            .or(self.source_node_id.as_deref())
            .filter(|s| !s.is_empty())
    }
}

/// One `~/.ssh/config` host → public-key mapping published by an SSH agent provider.
/// Public data only: the host pattern and an OpenSSH one-line public key (`<type> <base64> [comment]`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SshHostKeyMapping {
    pub host_pattern: String,
    pub public_key: String,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Per-node dynamic credential presence (L3 presence-style state written only by that node):
/// whether each credential is available locally, plus the SSH host → public key mapping.
/// Never carries key or token material.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeCredPresence {
    pub available: BTreeMap<DynamicCredentialKind, bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ssh_host_keys: Vec<SshHostKeyMapping>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl NodeCredPresence {
    pub fn is_available(&self, kind: DynamicCredentialKind) -> bool {
        self.available.get(&kind).copied().unwrap_or(false)
    }
}

/// Availability status of `SharedUserSettingsDoc` on the local daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserSettingsAvailability {
    #[default]
    Available,
    /// Non-editing node restarted and no online peer carrying the document has synced yet.
    WaitingForClient,
}

/// Mesh-wide shared user settings document (global `.env`, per-server overrides keyed by
/// `server_node_id`, and dynamic credential toggles with source node).
///
/// Merged per-key via `LwwStamp`. On non-editing nodes this document is held strictly in memory
/// and never persisted to SQLite (`meta` or `causal_events`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SharedUserSettingsDoc {
    pub master_enabled: Option<LwwEntry<bool>>,
    pub global_vars: BTreeMap<String, LwwEntry<String>>,
    pub server_overrides: BTreeMap<String, BTreeMap<String, LwwEntry<EnvOverrideValue>>>,
    pub server_disabled: BTreeMap<String, LwwEntry<bool>>,
    pub dynamic_creds: BTreeMap<DynamicCredentialKind, LwwEntry<DynamicCredSetting>>,
    /// Per-node credential presence keyed by node id. Only entries stamped by the keyed node
    /// itself are accepted on merge. Presence is not a user-authored setting.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub node_creds: BTreeMap<String, LwwEntry<NodeCredPresence>>,
    /// Local monotonic view counter (not compared across nodes during merge).
    pub revision: u64,
}

/// Targeted per-key update patch submitted by a Desktop/CLI client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SharedUserSettingsPatch {
    pub master_enabled: Option<bool>,
    /// `Some(val)` sets key in `global_vars`; `None` tombstones (deletes) key from `global_vars`.
    pub global_vars: BTreeMap<String, Option<String>>,
    /// `server_node_id -> (var_name -> EnvOverrideValue)`.
    pub server_overrides: BTreeMap<String, BTreeMap<String, EnvOverrideValue>>,
    /// `server_node_id -> disabled`.
    pub server_disabled: BTreeMap<String, bool>,
    /// `kind -> DynamicCredSetting`.
    pub dynamic_creds: BTreeMap<DynamicCredentialKind, DynamicCredSetting>,
}

/// L1 view returned to Desktop/CLI clients.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SharedUserSettingsView {
    pub doc: SharedUserSettingsDoc,
    pub availability: UserSettingsAvailability,
    pub has_local_backup: bool,
    pub source_online: BTreeMap<DynamicCredentialKind, bool>,
}

fn merge_lww_opt<T: Clone + PartialEq>(
    dst: &mut Option<LwwEntry<T>>,
    incoming: &Option<LwwEntry<T>>,
) -> bool {
    let Some(inc) = incoming else {
        return false;
    };
    match dst {
        None => {
            *dst = Some(inc.clone());
            true
        }
        Some(cur) if inc.stamp.supersedes(&cur.stamp) => {
            *cur = inc.clone();
            true
        }
        _ => false,
    }
}

fn merge_lww_map<K: Ord + Clone, T: Clone + PartialEq>(
    dst: &mut BTreeMap<K, LwwEntry<T>>,
    incoming: &BTreeMap<K, LwwEntry<T>>,
) -> bool {
    let mut changed = false;
    for (k, inc) in incoming {
        match dst.get_mut(k) {
            None => {
                dst.insert(k.clone(), inc.clone());
                changed = true;
            }
            Some(cur) if inc.stamp.supersedes(&cur.stamp) => {
                *cur = inc.clone();
                changed = true;
            }
            _ => {}
        }
    }
    changed
}

impl SharedUserSettingsDoc {
    pub fn is_empty(&self) -> bool {
        self.master_enabled.is_none()
            && self.global_vars.is_empty()
            && self.server_overrides.is_empty()
            && self.server_disabled.is_empty()
            && self.dynamic_creds.is_empty()
    }

    /// True if the document contains at least one real user-authored entry (`hlc.wall_ms > 0`),
    /// distinguishing real settings from ephemeral minimal-stamp auto-binds (`HlcTimestamp::default()`).
    pub fn has_user_authored_entries(&self) -> bool {
        if self
            .master_enabled
            .as_ref()
            .is_some_and(|e| e.stamp.hlc.wall_ms > 0)
        {
            return true;
        }
        if self.global_vars.values().any(|e| e.stamp.hlc.wall_ms > 0) {
            return true;
        }
        if self
            .server_overrides
            .values()
            .flat_map(|m| m.values())
            .any(|e| e.stamp.hlc.wall_ms > 0)
        {
            return true;
        }
        if self
            .server_disabled
            .values()
            .any(|e| e.stamp.hlc.wall_ms > 0)
        {
            return true;
        }
        self.dynamic_creds.values().any(|e| e.stamp.hlc.wall_ms > 0)
    }

    /// Return the maximum `HlcTimestamp` across the document's settings, if any. Used by
    /// receivers to advance their local HLC (`HlcTimestamp::merge`) so subsequent edits on a
    /// clock-skewed node strictly supersede previously observed stamps. Presence is left out:
    /// each entry is only ever written by its owner (who stamps it past its own entry), and an
    /// owner may stamp it past its clock to supersede a stale copy, which must not drag the
    /// clock of every setting on the nodes it reaches.
    pub fn max_settings_hlc(&self) -> Option<HlcTimestamp> {
        fn consider<'a>(best: &mut Option<&'a HlcTimestamp>, hlc: &'a HlcTimestamp) {
            if best.is_none_or(|cur| hlc > cur) {
                *best = Some(hlc);
            }
        }
        let mut best: Option<&HlcTimestamp> = None;
        if let Some(e) = &self.master_enabled {
            consider(&mut best, &e.stamp.hlc);
        }
        for e in self.global_vars.values() {
            consider(&mut best, &e.stamp.hlc);
        }
        for m in self.server_overrides.values() {
            for e in m.values() {
                consider(&mut best, &e.stamp.hlc);
            }
        }
        for e in self.server_disabled.values() {
            consider(&mut best, &e.stamp.hlc);
        }
        for e in self.dynamic_creds.values() {
            consider(&mut best, &e.stamp.hlc);
        }
        best.cloned()
    }

    pub fn is_master_enabled(&self) -> bool {
        self.master_enabled
            .as_ref()
            .map(|e| e.value)
            .unwrap_or(true)
    }

    pub fn is_server_disabled(&self, server_node_id: &str) -> bool {
        self.server_disabled
            .get(server_node_id)
            .map(|e| e.value && !e.deleted)
            .unwrap_or(false)
    }

    pub fn dynamic_cred(&self, kind: DynamicCredentialKind) -> Option<&DynamicCredSetting> {
        self.dynamic_creds
            .get(&kind)
            .filter(|e| !e.deleted)
            .map(|e| &e.value)
    }

    /// Presence published by `node_id`, if any.
    pub fn node_presence(&self, node_id: &str) -> Option<&NodeCredPresence> {
        self.node_creds
            .get(node_id)
            .filter(|e| !e.deleted)
            .map(|e| &e.value)
    }

    /// Publish this node's own presence. Returns `true` when the value changed (only then is the
    /// stamp applied, so republishing identical presence never churns the document).
    pub fn set_node_presence(&mut self, presence: NodeCredPresence, stamp: LwwStamp) -> bool {
        let node_id = stamp.node_id.clone();
        if self
            .node_creds
            .get(&node_id)
            .is_some_and(|e| !e.deleted && e.value == presence)
        {
            return false;
        }
        self.node_creds
            .insert(node_id, LwwEntry::set(presence, stamp));
        self.revision += 1;
        true
    }

    /// Whether `node_id` advertises `kind` as locally available. A node that never published
    /// presence (N-1 peer) counts as available only when it is the legacy `source_node_id`.
    pub fn node_cred_available(&self, node_id: &str, kind: DynamicCredentialKind) -> bool {
        match self.node_presence(node_id) {
            Some(p) => p.is_available(kind),
            // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 peers publish no presence; trust their legacy source_node_id)
            None => {
                self.dynamic_cred(kind)
                    .and_then(|s| s.source_node_id.as_deref())
                    == Some(node_id)
            }
        }
    }

    /// Remote providers for `kind` as seen by `consumer_node_id`, in deterministic order:
    /// the preferred node first, then other available nodes by ascending node id. Excludes the
    /// consumer itself and nodes for which `is_online` is false. Empty when the switch is off.
    pub fn ordered_remote_providers(
        &self,
        kind: DynamicCredentialKind,
        consumer_node_id: &str,
        is_online: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        let Some(setting) = self.dynamic_cred(kind).filter(|s| s.enabled) else {
            return Vec::new();
        };
        let mut candidates: BTreeSet<String> = self
            .node_creds
            .keys()
            .filter(|n| self.node_cred_available(n, kind))
            .cloned()
            .collect();
        if let Some(src) = setting.source_node_id.as_deref()
            && self.node_cred_available(src, kind)
        {
            candidates.insert(src.to_string());
        }
        candidates.remove(consumer_node_id);
        let mut ordered: Vec<String> = Vec::new();
        if let Some(pref) = setting.effective_preferred()
            && candidates.remove(pref)
        {
            ordered.push(pref.to_string());
        }
        ordered.extend(candidates);
        ordered.retain(|n| is_online(n));
        ordered
    }

    /// Keep only the authenticated sender's own presence entry (owner-stamped). Presence is
    /// owner-authored and only used for directly connected providers, so an entry about another
    /// node relayed by the sender is never trusted (it could forge availability or host keys).
    pub fn retain_sender_node_creds(&mut self, sender_node_id: Option<&str>) {
        self.node_creds.retain(|node_id, e| {
            Some(node_id.as_str()) == sender_node_id && e.stamp.node_id == *node_id
        });
    }

    /// Merge another peer's document into `self` per-key by `LwwStamp`.
    /// Returns `true` if any key changed.
    pub fn merge_from(&mut self, other: &Self) -> bool {
        let mut changed = false;
        changed |= merge_lww_opt(&mut self.master_enabled, &other.master_enabled);
        changed |= merge_lww_map(&mut self.global_vars, &other.global_vars);
        changed |= merge_lww_map(&mut self.server_disabled, &other.server_disabled);
        changed |= merge_lww_map(&mut self.dynamic_creds, &other.dynamic_creds);
        let owner_stamped: BTreeMap<String, LwwEntry<NodeCredPresence>> = other
            .node_creds
            .iter()
            .filter(|(node_id, e)| e.stamp.node_id == **node_id)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        changed |= merge_lww_map(&mut self.node_creds, &owner_stamped);
        for (srv_node_id, inc_map) in &other.server_overrides {
            let dst_map = self
                .server_overrides
                .entry(srv_node_id.clone())
                .or_default();
            changed |= merge_lww_map(dst_map, inc_map);
        }
        if changed {
            self.revision = self.revision.saturating_add(1).max(1);
        }
        changed
    }

    /// Apply a targeted client patch, stamping ONLY keys included in the patch.
    pub fn apply_patch(&mut self, patch: SharedUserSettingsPatch, stamp: LwwStamp) -> bool {
        let mut changed = false;
        if let Some(enabled) = patch.master_enabled {
            self.master_enabled = Some(LwwEntry::set(enabled, stamp.clone()));
            changed = true;
        }
        for (key, val_opt) in patch.global_vars {
            let entry = match val_opt {
                Some(val) => LwwEntry::set(val, stamp.clone()),
                None => LwwEntry::tombstone(String::new(), stamp.clone()),
            };
            self.global_vars.insert(key, entry);
            changed = true;
        }
        for (srv_node_id, ov_map) in patch.server_overrides {
            let dst = self.server_overrides.entry(srv_node_id).or_default();
            for (key, ov_val) in ov_map {
                dst.insert(key, LwwEntry::set(ov_val, stamp.clone()));
                changed = true;
            }
        }
        for (srv_node_id, disabled) in patch.server_disabled {
            self.server_disabled
                .insert(srv_node_id, LwwEntry::set(disabled, stamp.clone()));
            changed = true;
        }
        for (kind, setting) in patch.dynamic_creds {
            self.dynamic_creds
                .insert(kind, LwwEntry::set(setting, stamp.clone()));
            changed = true;
        }
        if changed {
            self.revision = self.revision.saturating_add(1).max(1);
        }
        changed
    }

    /// Materialize the effective `.env` variables for a specific target `server_node_id`.
    /// Returns `(enabled_for_server, effective_vars)`.
    pub fn materialize_env_for_node(
        &self,
        server_node_id: &str,
    ) -> (bool, BTreeMap<String, String>) {
        if !self.is_master_enabled() || self.is_server_disabled(server_node_id) {
            return (false, BTreeMap::new());
        }
        let mut vars = BTreeMap::new();
        for (k, entry) in &self.global_vars {
            if !entry.deleted {
                vars.insert(k.clone(), entry.value.clone());
            }
        }
        if let Some(overrides) = self.server_overrides.get(server_node_id) {
            for (k, entry) in overrides {
                if entry.deleted {
                    continue;
                }
                match &entry.value {
                    EnvOverrideValue::Set { value } => {
                        vars.insert(k.clone(), value.clone());
                    }
                    EnvOverrideValue::Unset => {
                        vars.remove(k);
                    }
                    EnvOverrideValue::Inherit => {}
                }
            }
        }
        (true, vars)
    }

    /// Diff-only adapter for legacy `SaveDotenvConfig` (A4): compares `incoming` against the
    /// current document and assigns `stamp` **only** to keys/flags whose effective value actually
    /// changed — unchanged keys keep their existing stamps so N-1 saves never clobber concurrent
    /// edits from other clients.
    pub fn apply_legacy_dotenv_diff(
        &mut self,
        incoming: &DotenvConfig,
        resolve_node_id: impl Fn(&str) -> String,
        stamp: LwwStamp,
    ) -> bool {
        let mut changed = false;

        // 1. Master enabled
        if self.is_master_enabled() != incoming.enabled {
            self.master_enabled = Some(LwwEntry::set(incoming.enabled, stamp.clone()));
            changed = true;
        }

        // 2. Global vars diff
        let incoming_global = parse_dotenv(&incoming.raw_dotenv);
        for (k, v) in &incoming_global {
            let same = self
                .global_vars
                .get(k)
                .is_some_and(|e| !e.deleted && e.value == *v);
            if !same {
                self.global_vars
                    .insert(k.clone(), LwwEntry::set(v.clone(), stamp.clone()));
                changed = true;
            }
        }
        let existing_live_globals: Vec<String> = self
            .global_vars
            .iter()
            .filter(|(_, e)| !e.deleted)
            .map(|(k, _)| k.clone())
            .collect();
        for k in existing_live_globals {
            if !incoming_global.contains_key(&k) {
                self.global_vars
                    .insert(k, LwwEntry::tombstone(String::new(), stamp.clone()));
                changed = true;
            }
        }

        // 3. Server disabled diff
        let incoming_disabled_nodes: BTreeSet<String> = incoming
            .disabled_servers
            .iter()
            .map(|sid| resolve_node_id(sid))
            .collect();
        let all_disabled_candidates: BTreeSet<String> = self
            .server_disabled
            .keys()
            .cloned()
            .chain(incoming_disabled_nodes.iter().cloned())
            .collect();
        for node_id in all_disabled_candidates {
            let want_disabled = incoming_disabled_nodes.contains(&node_id);
            if self.is_server_disabled(&node_id) != want_disabled {
                self.server_disabled
                    .insert(node_id, LwwEntry::set(want_disabled, stamp.clone()));
                changed = true;
            }
        }

        // 4. Per-server overrides + disabled keys diff (mapped to explicit 3-state EnvOverrideValue)
        let mut incoming_per_node: BTreeMap<String, BTreeMap<String, EnvOverrideValue>> =
            BTreeMap::new();
        for (sid, raw) in &incoming.server_overrides {
            let node_id = resolve_node_id(sid);
            let parsed = parse_dotenv(raw);
            let entry = incoming_per_node.entry(node_id).or_default();
            for (k, v) in parsed {
                entry.insert(k, EnvOverrideValue::Set { value: v });
            }
        }
        for (sid, keys) in &incoming.server_disabled_keys {
            let node_id = resolve_node_id(sid);
            let entry = incoming_per_node.entry(node_id).or_default();
            for k in keys {
                entry.insert(k.clone(), EnvOverrideValue::Unset);
            }
        }

        let all_override_nodes: BTreeSet<String> = self
            .server_overrides
            .keys()
            .cloned()
            .chain(incoming_per_node.keys().cloned())
            .collect();
        for node_id in all_override_nodes {
            let inc_map = incoming_per_node.get(&node_id);
            let cur_keys: BTreeSet<String> = self
                .server_overrides
                .get(&node_id)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            let all_keys: BTreeSet<String> = cur_keys
                .into_iter()
                .chain(inc_map.into_iter().flat_map(|m| m.keys().cloned()))
                .collect();
            for key in all_keys {
                let desired = inc_map
                    .and_then(|m| m.get(&key))
                    .cloned()
                    .unwrap_or(EnvOverrideValue::Inherit);
                let current = self
                    .server_overrides
                    .get(&node_id)
                    .and_then(|m| m.get(&key))
                    .filter(|e| !e.deleted)
                    .map(|e| e.value.clone())
                    .unwrap_or(EnvOverrideValue::Inherit);
                if current != desired {
                    self.server_overrides
                        .entry(node_id.clone())
                        .or_default()
                        .insert(key, LwwEntry::set(desired, stamp.clone()));
                    changed = true;
                }
            }
        }

        if changed {
            self.revision = self.revision.saturating_add(1).max(1);
        }
        changed
    }

    /// Project the shared document into a legacy `DotenvConfig` for backward-compatible
    /// `GetDotenvConfig` callers.
    pub fn to_legacy_dotenv_config(
        &self,
        resolve_server_id: impl Fn(&str) -> String,
    ) -> DotenvConfig {
        let mut raw_lines = Vec::new();
        for (k, entry) in &self.global_vars {
            if !entry.deleted {
                raw_lines.push(format_dotenv_line(k, &entry.value));
            }
        }
        let mut disabled_servers = Vec::new();
        for (node_id, entry) in &self.server_disabled {
            if !entry.deleted && entry.value {
                disabled_servers.push(resolve_server_id(node_id));
            }
        }
        disabled_servers.sort();
        disabled_servers.dedup();

        let mut server_overrides = BTreeMap::new();
        let mut server_disabled_keys: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (node_id, ov_map) in &self.server_overrides {
            let sid = resolve_server_id(node_id);
            let mut set_lines = Vec::new();
            let mut unset_keys = Vec::new();
            for (k, entry) in ov_map {
                if entry.deleted {
                    continue;
                }
                match &entry.value {
                    EnvOverrideValue::Set { value } => {
                        set_lines.push(format_dotenv_line(k, value));
                    }
                    EnvOverrideValue::Unset => {
                        unset_keys.push(k.clone());
                    }
                    EnvOverrideValue::Inherit => {}
                }
            }
            if !set_lines.is_empty() {
                server_overrides.insert(sid.clone(), set_lines.join("\n"));
            }
            if !unset_keys.is_empty() {
                unset_keys.sort();
                server_disabled_keys.insert(sid, unset_keys);
            }
        }

        DotenvConfig {
            enabled: self.is_master_enabled(),
            disabled_servers,
            raw_dotenv: raw_lines.join("\n"),
            server_overrides,
            server_disabled_keys,
            generation: self.revision,
        }
    }
}

fn format_dotenv_line(key: &str, value: &str) -> String {
    if value.contains(['\n', '\r', '"', ' ', '#', '\'']) || value.is_empty() {
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        format!("{key}=\"{escaped}\"")
    } else {
        format!("{key}={value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(wall_ms: i64, logical: u32, node_id: &str) -> LwwStamp {
        LwwStamp::new(
            HlcTimestamp {
                wall_ms,
                logical,
                node_id: node_id.to_string(),
            },
            node_id,
            node_id,
        )
    }

    fn presence(gh: bool, ssh: bool) -> NodeCredPresence {
        NodeCredPresence {
            available: BTreeMap::from([
                (DynamicCredentialKind::GithubCli, gh),
                (DynamicCredentialKind::SshAgent, ssh),
            ]),
            ..Default::default()
        }
    }

    fn enable(doc: &mut SharedUserSettingsDoc, preferred: Option<&str>, source: Option<&str>) {
        doc.dynamic_creds.insert(
            DynamicCredentialKind::SshAgent,
            LwwEntry::set(
                DynamicCredSetting {
                    enabled: true,
                    source_node_id: source.map(str::to_string),
                    preferred_node_id: preferred.map(str::to_string),
                    ..Default::default()
                },
                stamp(1, 0, "node-a"),
            ),
        );
    }

    #[test]
    fn node_presence_merge_accepts_only_owner_stamped_entries() {
        let mut remote = SharedUserSettingsDoc::default();
        assert!(remote.set_node_presence(presence(true, true), stamp(10, 0, "node-b")));
        assert!(!remote.set_node_presence(presence(true, true), stamp(11, 0, "node-b")));
        // A forged entry for node-c written by node-b must be ignored.
        remote.node_creds.insert(
            "node-c".into(),
            LwwEntry::set(presence(true, true), stamp(12, 0, "node-b")),
        );
        let mut local = SharedUserSettingsDoc::default();
        assert!(local.merge_from(&remote));
        assert!(local.node_presence("node-b").is_some());
        assert!(local.node_presence("node-c").is_none());
        assert!(local.is_empty() || !local.has_user_authored_entries());
        assert!(!local.has_user_authored_entries());
        assert_eq!(
            local.max_settings_hlc(),
            None,
            "presence never drives the clock"
        );
    }

    #[test]
    fn sender_may_only_publish_its_own_presence() {
        let mut doc = SharedUserSettingsDoc::default();
        assert!(doc.set_node_presence(presence(true, true), stamp(10, 0, "node-b")));
        // node-b forging an owner-stamped entry for node-c.
        doc.node_creds.insert(
            "node-c".into(),
            LwwEntry::set(presence(true, true), stamp(99, 0, "node-c")),
        );
        let mut relayed = doc.clone();
        relayed.retain_sender_node_creds(Some("node-b"));
        assert!(relayed.node_presence("node-b").is_some());
        assert!(relayed.node_presence("node-c").is_none());
        assert_eq!(relayed.max_settings_hlc(), None);
        doc.retain_sender_node_creds(None);
        assert!(doc.node_creds.is_empty());
    }

    #[test]
    fn ordered_remote_providers_put_preferred_first_then_node_id_order() {
        let mut doc = SharedUserSettingsDoc::default();
        let kind = DynamicCredentialKind::SshAgent;
        assert!(
            doc.ordered_remote_providers(kind, "node-a", |_| true)
                .is_empty()
        );
        for n in ["node-a", "node-b", "node-c", "node-d"] {
            doc.set_node_presence(presence(true, n != "node-d"), stamp(5, 0, n));
        }
        enable(&mut doc, Some("node-c"), None);
        assert_eq!(
            doc.ordered_remote_providers(kind, "node-a", |_| true),
            vec!["node-c".to_string(), "node-b".to_string()]
        );
        assert_eq!(
            doc.ordered_remote_providers(kind, "node-a", |n| n != "node-c"),
            vec!["node-b".to_string()]
        );
        // Preferred falls back to the legacy source written by N-1 peers.
        enable(&mut doc, None, Some("node-b"));
        assert_eq!(
            doc.ordered_remote_providers(kind, "node-c", |_| true),
            vec!["node-b".to_string(), "node-a".to_string()]
        );
    }

    #[test]
    fn legacy_source_without_presence_counts_as_available() {
        let mut doc = SharedUserSettingsDoc::default();
        let kind = DynamicCredentialKind::SshAgent;
        enable(&mut doc, None, Some("node-old"));
        assert!(doc.node_cred_available("node-old", kind));
        assert!(!doc.node_cred_available("node-x", kind));
        assert_eq!(
            doc.ordered_remote_providers(kind, "node-a", |_| true),
            vec!["node-old".to_string()]
        );
        doc.set_node_presence(presence(true, false), stamp(9, 0, "node-old"));
        assert!(!doc.node_cred_available("node-old", kind));
    }

    #[test]
    fn dynamic_cred_setting_preserves_unknown_fields_and_reads_minimal_json() {
        let s: DynamicCredSetting =
            serde_json::from_str(r#"{"enabled":true,"source_node_id":"n1","future":1}"#).unwrap();
        assert_eq!(s.effective_preferred(), Some("n1"));
        assert!(s.preferred_node_id.is_none());
        let out = serde_json::to_value(&s).unwrap();
        assert_eq!(out["future"], 1);
        assert!(out.get("preferred_node_id").is_none());
    }

    #[test]
    fn per_key_lww_merge_preserves_concurrent_edits_and_breaks_ties_deterministically() {
        let mut doc_a = SharedUserSettingsDoc::default();
        doc_a.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([
                    ("API_KEY".into(), Some("from-a".into())),
                    ("SHARED".into(), Some("a-val".into())),
                ]),
                ..Default::default()
            },
            stamp(1000, 0, "node-a"),
        );

        let mut doc_b = SharedUserSettingsDoc::default();
        doc_b.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([
                    ("OTHER_KEY".into(), Some("from-b".into())),
                    ("SHARED".into(), Some("b-val".into())),
                ]),
                ..Default::default()
            },
            stamp(1000, 0, "node-b"),
        );

        let mut merged_ab = doc_a.clone();
        merged_ab.merge_from(&doc_b);
        let mut merged_ba = doc_b.clone();
        merged_ba.merge_from(&doc_a);

        // Both orders converge to identical state; tie on SHARED broken by node_id ("node-b" > "node-a").
        let (_, vars_ab) = merged_ab.materialize_env_for_node("node-x");
        let (_, vars_ba) = merged_ba.materialize_env_for_node("node-x");
        assert_eq!(vars_ab, vars_ba);
        assert_eq!(vars_ab.get("API_KEY").map(String::as_str), Some("from-a"));
        assert_eq!(vars_ab.get("OTHER_KEY").map(String::as_str), Some("from-b"));
        assert_eq!(vars_ab.get("SHARED").map(String::as_str), Some("b-val"));
    }

    #[test]
    fn three_state_override_distinguishes_set_unset_and_inherit() {
        let mut doc = SharedUserSettingsDoc::default();
        doc.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([
                    ("A".into(), Some("global-a".into())),
                    ("B".into(), Some("global-b".into())),
                    ("C".into(), Some("global-c".into())),
                ]),
                server_overrides: BTreeMap::from([(
                    "node-gpu".into(),
                    BTreeMap::from([
                        (
                            "A".into(),
                            EnvOverrideValue::Set {
                                value: "gpu-a".into(),
                            },
                        ),
                        ("B".into(), EnvOverrideValue::Unset),
                    ]),
                )]),
                ..Default::default()
            },
            stamp(1000, 0, "node-client"),
        );

        let (enabled, gpu_vars) = doc.materialize_env_for_node("node-gpu");
        assert!(enabled);
        assert_eq!(gpu_vars.get("A").map(String::as_str), Some("gpu-a"));
        assert!(!gpu_vars.contains_key("B"));
        assert_eq!(gpu_vars.get("C").map(String::as_str), Some("global-c"));

        // Now change B back to Inherit -> B reappears with global-b!
        doc.apply_patch(
            SharedUserSettingsPatch {
                server_overrides: BTreeMap::from([(
                    "node-gpu".into(),
                    BTreeMap::from([("B".into(), EnvOverrideValue::Inherit)]),
                )]),
                ..Default::default()
            },
            stamp(2000, 0, "node-client"),
        );
        let (_, gpu_vars_after) = doc.materialize_env_for_node("node-gpu");
        assert_eq!(
            gpu_vars_after.get("B").map(String::as_str),
            Some("global-b")
        );
    }

    #[test]
    fn legacy_save_dotenv_diff_stamps_only_changed_keys() {
        let mut doc = SharedUserSettingsDoc::default();
        doc.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([
                    ("K1".into(), Some("v1".into())),
                    ("K2".into(), Some("v2".into())),
                ]),
                ..Default::default()
            },
            stamp(1000, 0, "node-a"),
        );

        // Legacy client saves with K1 unchanged and K2 updated to v2-new.
        let legacy = DotenvConfig {
            enabled: true,
            raw_dotenv: "K1=v1\nK2=v2-new".into(),
            ..Default::default()
        };
        let changed = doc.apply_legacy_dotenv_diff(
            &legacy,
            |sid| sid.to_string(),
            stamp(2000, 0, "node-legacy"),
        );
        assert!(changed);
        // K1 MUST retain its original stamp (1000, node-a), NOT get restamped to 2000!
        assert_eq!(doc.global_vars["K1"].stamp.hlc.wall_ms, 1000);
        assert_eq!(doc.global_vars["K1"].stamp.node_id, "node-a");
        // K2 gets the new stamp (2000, node-legacy).
        assert_eq!(doc.global_vars["K2"].stamp.hlc.wall_ms, 2000);
        assert_eq!(doc.global_vars["K2"].stamp.node_id, "node-legacy");

        // Concurrent edit to K1 from node-b at t=1500 still wins over original 1000!
        let mut concurrent = SharedUserSettingsDoc::default();
        concurrent.apply_patch(
            SharedUserSettingsPatch {
                global_vars: BTreeMap::from([("K1".into(), Some("v1-from-b".into()))]),
                ..Default::default()
            },
            stamp(1500, 0, "node-b"),
        );
        doc.merge_from(&concurrent);
        assert_eq!(doc.global_vars["K1"].value, "v1-from-b");
        assert_eq!(doc.global_vars["K2"].value, "v2-new");
    }
}
