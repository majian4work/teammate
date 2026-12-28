//! Peer-to-peer Mesh membership gossip & Causal Event Log / Version Vector anti-entropy sync.
//!
//! When a new `tmated` joins any single online peer, gossip propagates membership and probed
//! capabilities across all peers so every server and every connected client sees an identical view.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tmate_domain::{
    ApprovalItem, CausalEvent, ServerCapabilities, ServerRecord, ServerSource, ServerStatus,
    VersionVector,
};
use tmate_mesh_transport::{NodeIdentity, TlsMeshTransport};
use tmate_protocol::{
    CompatibilityState, IncompatiblePeerInfo, MIN_COMPAT_PROTOCOL_VERSION, MeshFrame,
    PROTOCOL_VERSION, classify_compatibility,
};
use tmate_storage::{StorageError, Store};
use uuid::Uuid;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshSyncSummary {
    pub peers_checked: usize,
    pub peers_online: usize,
    pub peers_offline: usize,
    pub events_pulled: usize,
    pub events_pushed: usize,
}

#[derive(Debug, Error)]
pub enum MeshSyncError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("transport error: {0}")]
    Transport(#[from] tmate_mesh_transport::MeshTransportError),
    #[error("peer rejected join: {0}")]
    Rejected(String),
}

/// TTL for recently removed peers so in-flight `sync_all_peers` / `GossipPeers` frames
/// cannot resurrect a removed server or re-insert its raw hostname alias during teardown.
const FORGOTTEN_PEER_TTL: Duration = Duration::from_secs(60);

/// When a mesh grows beyond this many eligible peers, each background tick probes a rotating
/// window of `GOSSIP_FANOUT_PER_TICK` peers (O(N) cluster traffic instead of O(N^2)).
const FULL_MESH_SYNC_THRESHOLD: usize = 6;
const GOSSIP_FANOUT_PER_TICK: usize = 4;
const MAX_CONCURRENT_PEER_SYNCS: usize = 4;
const PEER_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const OFFLINE_BACKOFF_BASE_SECS: u64 = 15;
const OFFLINE_BACKOFF_MAX_SHIFT: u32 = 3; // 15s -> 30s -> 60s -> 120s

/// Manages pairing tokens, gossip peer propagation, and Version Vector anti-entropy sync over mTLS.
#[derive(Clone)]
pub struct MeshSyncEngine {
    identity: NodeIdentity,
    local_node_id: String,
    local_display_name: String,
    local_server_slug: String,
    daemon_version: String,
    mesh_addr: Arc<Mutex<Option<String>>>,
    valid_tokens: Arc<Mutex<HashSet<String>>>,
    peer_vvs: Arc<Mutex<BTreeMap<String, VersionVector>>>,
    forgotten_peers: Arc<Mutex<HashMap<String, Instant>>>,
    offline_backoff: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    incompatible_peers: Arc<Mutex<Vec<IncompatiblePeerInfo>>>,
    upgrade_candidates: Arc<Mutex<Vec<String>>>,
    gossip_cursor: Arc<AtomicUsize>,
    store: Store,
    transport: TlsMeshTransport,
}

impl MeshSyncEngine {
    pub fn new(
        identity: NodeIdentity,
        local_display_name: String,
        daemon_version: String,
        store: Store,
    ) -> Result<Self, MeshSyncError> {
        let local_node_id = identity.node_id.clone();
        let local_server_slug = tmate_domain::default_local_server_slug(&local_display_name);
        let transport = TlsMeshTransport::new(identity.clone())?;
        Ok(Self {
            identity,
            local_node_id,
            local_display_name,
            local_server_slug,
            daemon_version,
            mesh_addr: Arc::new(Mutex::new(None)),
            valid_tokens: Arc::new(Mutex::new(HashSet::new())),
            peer_vvs: Arc::new(Mutex::new(BTreeMap::new())),
            forgotten_peers: Arc::new(Mutex::new(HashMap::new())),
            offline_backoff: Arc::new(Mutex::new(HashMap::new())),
            incompatible_peers: Arc::new(Mutex::new(Vec::new())),
            upgrade_candidates: Arc::new(Mutex::new(Vec::new())),
            gossip_cursor: Arc::new(AtomicUsize::new(0)),
            store,
            transport,
        })
    }

    pub fn list_incompatible_peers(&self) -> Vec<IncompatiblePeerInfo> {
        self.incompatible_peers
            .lock()
            .expect("incompatible_peers lock")
            .clone()
    }

    pub fn record_incompatible_peer(&self, info: IncompatiblePeerInfo) {
        let mut guard = self
            .incompatible_peers
            .lock()
            .expect("incompatible_peers lock");
        if let Some(existing) = guard.iter_mut().find(|p| p.node_id == info.node_id) {
            *existing = info;
        } else {
            guard.push(info);
        }
    }

    pub fn forget_incompatible_peer(&self, node_id: &str) -> bool {
        let mut guard = self
            .incompatible_peers
            .lock()
            .expect("incompatible_peers lock");
        let before = guard.len();
        guard.retain(|p| p.node_id != node_id && p.server_id != node_id);
        guard.len() != before
    }

    pub fn is_peer_incompatible(&self, server_id: &str, node_id: Option<&str>) -> bool {
        let guard = self
            .incompatible_peers
            .lock()
            .expect("incompatible_peers lock");
        guard.iter().any(|p| {
            (!server_id.is_empty() && p.server_id == server_id)
                || node_id.is_some_and(|nid| !nid.is_empty() && p.node_id == nid)
        })
    }

    fn queue_upgrade_candidate(&self, server_id: String) {
        if server_id.is_empty() || server_id == "local" {
            return;
        }
        let mut guard = self
            .upgrade_candidates
            .lock()
            .expect("upgrade_candidates lock");
        if !guard.iter().any(|id| id == &server_id) {
            guard.push(server_id);
        }
    }

    pub fn take_upgrade_candidates(&self) -> Vec<String> {
        let mut guard = self
            .upgrade_candidates
            .lock()
            .expect("upgrade_candidates lock");
        std::mem::take(&mut *guard)
    }

    /// Tombstone a peer being removed so in-flight gossip or anti-entropy sync passes cannot
    /// resurrect it or materialize its unlinked hostname alias while the remote daemon shuts down.
    pub fn forget_peer(&self, server_id: &str, node_id: Option<&str>, mesh_addr: Option<&str>) {
        let now = Instant::now();
        let mut guard = self.forgotten_peers.lock().expect("forgotten_peers lock");
        guard.retain(|_, ts| now.duration_since(*ts) < FORGOTTEN_PEER_TTL);
        let sid = tmate_domain::normalize_server_id(server_id);
        if !sid.is_empty() && sid != "local" {
            guard.insert(format!("id:{sid}"), now);
        }
        if let Some(nid) = node_id.map(str::trim).filter(|s| !s.is_empty()) {
            guard.insert(format!("node:{}", nid.to_ascii_lowercase()), now);
        }
        if let Some(addr) = mesh_addr.map(str::trim).filter(|s| !s.is_empty()) {
            guard.insert(format!("addr:{}", addr.to_ascii_lowercase()), now);
            self.peer_vvs.lock().expect("peer_vvs lock").remove(addr);
            self.offline_backoff
                .lock()
                .expect("offline_backoff lock")
                .remove(addr);
        }
    }

    /// Clear any removal tombstone when the user explicitly re-joins/bootstraps a peer.
    pub fn unforget_peer(
        &self,
        server_id: Option<&str>,
        node_id: Option<&str>,
        mesh_addr: Option<&str>,
    ) {
        let mut guard = self.forgotten_peers.lock().expect("forgotten_peers lock");
        if let Some(sid) = server_id
            .map(tmate_domain::normalize_server_id)
            .filter(|s| !s.is_empty())
        {
            guard.remove(&format!("id:{sid}"));
        }
        if let Some(nid) = node_id.map(str::trim).filter(|s| !s.is_empty()) {
            guard.remove(&format!("node:{}", nid.to_ascii_lowercase()));
        }
        if let Some(addr) = mesh_addr.map(str::trim).filter(|s| !s.is_empty()) {
            guard.remove(&format!("addr:{}", addr.to_ascii_lowercase()));
            self.offline_backoff
                .lock()
                .expect("offline_backoff lock")
                .remove(addr);
        }
    }

    fn is_in_offline_backoff(&self, peer_addr: &str) -> bool {
        let guard = self.offline_backoff.lock().expect("offline_backoff lock");
        guard
            .get(peer_addr)
            .is_some_and(|(_, next_retry)| Instant::now() < *next_retry)
    }

    fn record_peer_success(&self, peer_addr: &str) {
        self.offline_backoff
            .lock()
            .expect("offline_backoff lock")
            .remove(peer_addr);
    }

    fn record_peer_failure(&self, peer_addr: &str) {
        let mut guard = self.offline_backoff.lock().expect("offline_backoff lock");
        let failures = guard.get(peer_addr).map(|(n, _)| *n).unwrap_or(0) + 1;
        let shift = (failures - 1).min(OFFLINE_BACKOFF_MAX_SHIFT);
        let delay = Duration::from_secs(OFFLINE_BACKOFF_BASE_SECS << shift);
        guard.insert(peer_addr.to_string(), (failures, Instant::now() + delay));
    }

    fn is_peer_forgotten(&self, peer: &ServerRecord) -> bool {
        let now = Instant::now();
        let mut guard = self.forgotten_peers.lock().expect("forgotten_peers lock");
        guard.retain(|_, ts| now.duration_since(*ts) < FORGOTTEN_PEER_TTL);
        if guard.is_empty() {
            return false;
        }
        let sid = tmate_domain::normalize_server_id(&peer.id);
        if guard.contains_key(&format!("id:{sid}")) {
            return true;
        }
        if let Some(nid) = peer
            .node_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && guard.contains_key(&format!("node:{}", nid.to_ascii_lowercase()))
        {
            return true;
        }
        if let Some(addr) = peer
            .mesh_addr
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && guard.contains_key(&format!("addr:{}", addr.to_ascii_lowercase()))
        {
            return true;
        }
        false
    }

    pub fn identity(&self) -> &NodeIdentity {
        &self.identity
    }

    pub fn set_mesh_addr(&self, addr: String) {
        *self.mesh_addr.lock().expect("mesh_addr lock") = Some(addr);
    }

    pub fn mesh_addr(&self) -> Option<String> {
        self.mesh_addr.lock().expect("mesh_addr lock").clone()
    }

    /// Return a peer-reachable Mesh address to advertise in `Hello` and `GossipPeers`.
    /// When bound to a wildcard address (`0.0.0.0:<port>` or `[::]:<port>`), resolves the host's
    /// primary outbound LAN IPv4 so remote peers never dial `0.0.0.0` (themselves).
    pub fn advertised_mesh_addr(&self) -> Option<String> {
        let raw = self.mesh_addr()?;
        Some(resolve_advertisable_addr(&raw))
    }

    pub fn create_join_token(&self) -> String {
        let token = format!("tmjoin-{}", Uuid::new_v4().simple());
        self.valid_tokens
            .lock()
            .expect("tokens lock")
            .insert(token.clone());
        token
    }

    fn known_peer_node_id(&self, peer_addr: &str) -> Option<String> {
        self.store
            .list_servers()
            .ok()?
            .into_iter()
            .find(|s| {
                s.source == ServerSource::MeshPeer && s.mesh_addr.as_deref() == Some(peer_addr)
            })
            .and_then(|s| s.node_id)
    }

    /// Check whether `node_id` belongs to a paired Mesh peer already recorded in our store.
    pub fn is_paired_peer_node(&self, node_id: &str) -> bool {
        self.store
            .list_servers()
            .ok()
            .map(|list| {
                list.into_iter().any(|s| {
                    s.source == ServerSource::MeshPeer && s.node_id.as_deref() == Some(node_id)
                })
            })
            .unwrap_or(false)
    }

    /// Send one `MeshFrame` over mTLS, automatically pinning the peer's X.509 `NodeId`
    /// fingerprint whenever that peer is already known in our store.
    pub async fn send_frame(
        &self,
        peer_addr: &str,
        frame: &MeshFrame,
    ) -> Result<MeshFrame, MeshSyncError> {
        let pin = self.known_peer_node_id(peer_addr);
        let (reply, _) = self
            .transport
            .send_and_recv_pinned(peer_addr, pin.as_deref(), frame)
            .await?;
        Ok(reply)
    }

    /// Handle an incoming peer `MeshFrame` (without TLS peer identity binding; test helper).
    /// Upsert a remote Mesh peer while preserving canonical lowercase `server_id` and any
    /// already-linked SSH alias (`id`, `display_name`, `ssh`, `path_aliases`, `local_venvs`).
    fn upsert_remote_peer(&self, mut peer: ServerRecord) -> Result<ServerRecord, MeshSyncError> {
        peer.id = tmate_domain::normalize_server_id(&peer.id);
        if self.is_peer_forgotten(&peer) {
            return Ok(peer);
        }
        let existing_servers = self.store.list_servers()?;

        // 1. Prefer an existing record already linked to the same `node_id`.
        let matched = peer
            .node_id
            .as_deref()
            .and_then(|nid| {
                existing_servers
                    .iter()
                    .find(|s| s.id != "local" && s.node_id.as_deref() == Some(nid))
            })
            // 2. Otherwise match an SshConfig/Custom entry by mesh host or remote hostname.
            .or_else(|| {
                let is_loopback = |h: &str| {
                    matches!(
                        h.trim().to_ascii_lowercase().as_str(),
                        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
                    )
                };
                let peer_host = peer
                    .mesh_addr
                    .as_deref()
                    .and_then(|raw| {
                        let trimmed = raw.trim();
                        if let Ok(sock) = trimmed.parse::<std::net::SocketAddr>() {
                            return Some(sock.ip().to_string());
                        }
                        trimmed
                            .rsplit_once(':')
                            .map(|(h, _)| h.trim_matches(['[', ']']).to_string())
                            .filter(|h| !h.is_empty())
                    })
                    .filter(|h| !is_loopback(h));
                peer_host.as_ref()?;
                let peer_hostname = if !peer.capabilities.hostname.trim().is_empty() {
                    peer.capabilities.hostname.trim()
                } else {
                    peer.id.as_str()
                };
                let mut candidates: Vec<&ServerRecord> = existing_servers
                    .iter()
                    .filter(|s| matches!(s.source, ServerSource::SshConfig | ServerSource::Custom))
                    .filter(|s| {
                        let Some(ep) = s.ssh.as_ref() else {
                            return false;
                        };
                        let ssh_host = ep.hostname.trim();
                        if ssh_host.is_empty() {
                            return false;
                        }
                        if let Some(ph) = peer_host.as_deref()
                            && ssh_host.eq_ignore_ascii_case(ph)
                        {
                            return true;
                        }
                        if !peer_hostname.is_empty() {
                            if ssh_host.eq_ignore_ascii_case(peer_hostname) {
                                return true;
                            }
                            let ssh_short = ssh_host.split('.').next().unwrap_or(ssh_host);
                            let peer_short =
                                peer_hostname.split('.').next().unwrap_or(peer_hostname);
                            if !ssh_short.is_empty() && ssh_short.eq_ignore_ascii_case(peer_short) {
                                return true;
                            }
                        }
                        false
                    })
                    .collect();
                candidates.sort_by(|a, b| {
                    let rank = |src: ServerSource| match src {
                        ServerSource::SshConfig => 0u8,
                        _ => 1u8,
                    };
                    rank(a.source)
                        .cmp(&rank(b.source))
                        .then_with(|| a.id.cmp(&b.id))
                });
                candidates.into_iter().next()
            });

        if let Some(prev) = matched {
            let has_explicit_alias = prev.ssh.as_ref().is_some_and(|ep| {
                !ep.host_alias.trim().is_empty()
                    && (prev.source == ServerSource::SshConfig
                        || !ep.host_alias.eq_ignore_ascii_case(&ep.hostname))
            });
            peer.id = tmate_domain::normalize_server_id(&prev.id);
            if has_explicit_alias {
                if let Some(ep) = prev.ssh.as_ref() {
                    peer.display_name = ep.host_alias.clone();
                } else {
                    peer.display_name = prev.display_name.clone();
                }
            } else if prev.source == ServerSource::MeshPeer && !prev.display_name.trim().is_empty()
            {
                peer.display_name = prev.display_name.clone();
            }
            if peer.server_slug.is_none() {
                peer.server_slug = prev.server_slug.clone();
            }
            if peer.ssh.is_none() {
                peer.ssh = prev.ssh.clone();
            }
            if peer.custom_display_name.is_none() && prev.custom_display_name.is_some() {
                peer.custom_display_name = prev.custom_display_name.clone();
            }
            if let Some(custom) = peer
                .custom_display_name
                .as_ref()
                .filter(|s| !s.trim().is_empty())
            {
                peer.display_name = custom.clone();
            }
            if peer.default_workspace_root.is_none() {
                peer.default_workspace_root = prev.default_workspace_root.clone();
            }
            if peer.path_aliases.is_empty() {
                peer.path_aliases = prev.path_aliases.clone();
            }
            if peer.local_venvs.is_empty() {
                peer.local_venvs = prev.local_venvs.clone();
            }
        }

        self.store.upsert_server(&peer)?;
        if let Some(nid) = peer.node_id.as_deref()
            && peer.id != "local"
        {
            let _ = self.store.remap_remote_local_entities(nid, &peer.id);
        }
        Ok(peer)
    }

    pub fn handle_incoming(&self, frame: MeshFrame) -> Result<MeshFrame, MeshSyncError> {
        self.handle_incoming_authenticated(frame, None)
    }

    /// Handle an incoming peer `MeshFrame` with cryptographically verified mTLS client `NodeId`.
    pub fn handle_incoming_authenticated(
        &self,
        frame: MeshFrame,
        authenticated_peer_node_id: Option<&str>,
    ) -> Result<MeshFrame, MeshSyncError> {
        match frame {
            MeshFrame::Hello {
                protocol_version,
                min_supported_protocol,
                node_id,
                display_name,
                server_slug,
                daemon_version,
                mesh_addr,
                capabilities,
                join_token,
            } => {
                let compat = classify_compatibility(
                    protocol_version,
                    (min_supported_protocol > 0).then_some(min_supported_protocol),
                    &self.daemon_version,
                    &daemon_version,
                );
                if compat == CompatibilityState::Incompatible {
                    let reason = format!(
                        "incompatible protocol version {protocol_version} (supported: {MIN_COMPAT_PROTOCOL_VERSION}..={PROTOCOL_VERSION}; peer needs upgrade to 0.4)"
                    );
                    self.record_incompatible_peer(IncompatiblePeerInfo {
                        node_id: node_id.clone(),
                        server_id: tmate_domain::normalize_server_id(&display_name),
                        display_name: display_name.clone(),
                        mesh_addr: mesh_addr.clone(),
                        protocol_version,
                        min_supported_protocol,
                        app_version: daemon_version.clone(),
                        reason: reason.clone(),
                        detected_at_ms: Utc::now().timestamp_millis(),
                    });
                    return Ok(MeshFrame::Reject { reason });
                }
                if let Some(auth_id) = authenticated_peer_node_id
                    && auth_id != node_id
                {
                    return Ok(MeshFrame::Reject {
                        reason: format!(
                            "mTLS client certificate identity '{auth_id}' does not match claimed node_id '{node_id}'"
                        ),
                    });
                }
                let accepted_join_token = if let Some(tok) = join_token {
                    let mut tokens = self.valid_tokens.lock().expect("tokens lock");
                    if !tokens.remove(&tok) {
                        return Ok(MeshFrame::Reject {
                            reason: "invalid or expired join token".to_string(),
                        });
                    }
                    true
                } else {
                    false
                };
                self.forget_incompatible_peer(&node_id);
                let peer_id = tmate_domain::normalize_server_id(&display_name);
                if accepted_join_token {
                    self.unforget_peer(Some(&peer_id), Some(&node_id), Some(&mesh_addr));
                }
                let peer_slug = server_slug
                    .as_deref()
                    .map(tmate_domain::sanitize_server_slug)
                    .filter(|s| !s.is_empty() && !s.starts_with("node-"))
                    .or_else(|| {
                        let s = tmate_domain::default_local_server_slug(&display_name);
                        (!s.is_empty() && s != "local" && !s.starts_with("node-")).then_some(s)
                    });
                let peer = ServerRecord {
                    id: peer_id,
                    node_id: Some(node_id.clone()),
                    server_slug: peer_slug,
                    display_name,
                    custom_display_name: None,
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    ssh: None,
                    mesh_addr: Some(mesh_addr),
                    daemon_version: Some(daemon_version),
                    default_workspace_root: None,
                    capabilities: *capabilities,
                    path_aliases: Vec::new(),
                    local_venvs: Vec::new(),
                    last_seen_at: Some(Utc::now()),
                    is_local_alias: false,
                };
                let peer = self.upsert_remote_peer(peer)?;
                if compat == CompatibilityState::CompatibleUpgradeAvailable {
                    self.queue_upgrade_candidate(peer.id.clone());
                }
                let _ = self.store.append_local_causal_event(
                    &self.local_node_id,
                    "server",
                    &peer.id,
                    &serde_json::to_string(&peer).unwrap_or_default(),
                );

                let peers = self.exportable_mesh_peers()?;
                let vv = self.store.version_vector()?;
                Ok(MeshFrame::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    app_version: self.daemon_version.clone(),
                    node_id: self.local_node_id.clone(),
                    peers,
                    version_vector: vv,
                })
            }
            MeshFrame::GossipPeers { peers } => {
                for mut peer in peers {
                    if peer.node_id.as_deref() == Some(self.local_node_id.as_str())
                        || peer.id == "local"
                    {
                        continue;
                    }
                    peer.source = ServerSource::MeshPeer;
                    self.upsert_remote_peer(peer)?;
                }
                Ok(MeshFrame::GossipPeers {
                    peers: self.exportable_mesh_peers()?,
                })
            }
            MeshFrame::SyncRequest { version_vector } => {
                let events = self.store.events_missing_for(&version_vector)?;
                Ok(MeshFrame::SyncBatch { events })
            }
            MeshFrame::SyncBatch { events } => {
                self.apply_causal_batch(&events)?;
                Ok(MeshFrame::Heartbeat {
                    node_id: self.local_node_id.clone(),
                    timestamp: Utc::now(),
                })
            }
            MeshFrame::Heartbeat { .. } => Ok(MeshFrame::Heartbeat {
                node_id: self.local_node_id.clone(),
                timestamp: Utc::now(),
            }),
            MeshFrame::Welcome { .. }
            | MeshFrame::Reject { .. }
            | MeshFrame::ForwardRequest { .. }
            | MeshFrame::ForwardResponse { .. }
            | MeshFrame::ApplyWorkspaceDelta { .. }
            | MeshFrame::ApplyWorkspaceDeltaAck { .. }
            | MeshFrame::StageBinaryChunk { .. }
            | MeshFrame::StageBinaryChunkAck { .. }
            | MeshFrame::CommitBinaryUpgrade { .. }
            | MeshFrame::CommitBinaryUpgradeAck { .. } => Ok(MeshFrame::Heartbeat {
                node_id: self.local_node_id.clone(),
                timestamp: Utc::now(),
            }),
        }
    }

    fn exportable_mesh_peers(&self) -> Result<Vec<ServerRecord>, MeshSyncError> {
        let mut out = Vec::new();
        for mut srv in self.store.list_servers()? {
            match srv.source {
                ServerSource::Local => {
                    srv.id = self.local_display_name.clone();
                    srv.display_name = self.local_display_name.clone();
                    srv.server_slug = Some(self.local_server_slug.clone());
                    srv.source = ServerSource::MeshPeer;
                    srv.mesh_addr = self.advertised_mesh_addr();
                    out.push(srv);
                }
                ServerSource::MeshPeer => out.push(srv),
                ServerSource::SshConfig | ServerSource::Custom => {}
            }
        }
        Ok(out)
    }

    /// Join a remote peer using its address and pairing token, merge discovered Mesh peers,
    /// and perform immediate anti-entropy causal event sync.
    pub async fn join_peer(
        &self,
        peer_addr: &str,
        token: &str,
        local_caps: ServerCapabilities,
    ) -> Result<usize, MeshSyncError> {
        let hello = MeshFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            node_id: self.local_node_id.clone(),
            display_name: self.local_display_name.clone(),
            server_slug: Some(self.local_server_slug.clone()),
            daemon_version: self.daemon_version.clone(),
            mesh_addr: self.advertised_mesh_addr().unwrap_or_default(),
            capabilities: Box::new(local_caps),
            join_token: Some(token.to_string()),
        };

        let (reply, verified_peer_node_id) = self
            .transport
            .send_and_recv_pinned(peer_addr, None, &hello)
            .await?;
        match reply {
            MeshFrame::Welcome {
                protocol_version,
                min_supported_protocol,
                app_version,
                node_id,
                peers,
                ..
            } => {
                if node_id != verified_peer_node_id {
                    return Err(MeshSyncError::Rejected(format!(
                        "mTLS server certificate identity '{verified_peer_node_id}' does not match Welcome node_id '{node_id}'"
                    )));
                }
                let compat = classify_compatibility(
                    protocol_version,
                    (min_supported_protocol > 0).then_some(min_supported_protocol),
                    &self.daemon_version,
                    &app_version,
                );
                if compat == CompatibilityState::Incompatible {
                    let reason = format!(
                        "incompatible peer protocol version {protocol_version} (supported: {MIN_COMPAT_PROTOCOL_VERSION}..={PROTOCOL_VERSION})"
                    );
                    self.record_incompatible_peer(IncompatiblePeerInfo {
                        node_id: verified_peer_node_id.clone(),
                        server_id: verified_peer_node_id.clone(),
                        display_name: peer_addr.to_string(),
                        mesh_addr: peer_addr.to_string(),
                        protocol_version,
                        min_supported_protocol,
                        app_version,
                        reason: reason.clone(),
                        detected_at_ms: Utc::now().timestamp_millis(),
                    });
                    return Err(MeshSyncError::Rejected(reason));
                }
                self.forget_incompatible_peer(&verified_peer_node_id);
                self.unforget_peer(None, Some(&verified_peer_node_id), Some(peer_addr));
                let mut merged = 0usize;
                let mut direct_peer_id: Option<String> = None;
                for mut p in peers {
                    if p.node_id.as_deref() == Some(self.local_node_id.as_str()) || p.id == "local"
                    {
                        continue;
                    }
                    p.source = ServerSource::MeshPeer;
                    let is_direct_peer =
                        p.node_id.as_deref() == Some(verified_peer_node_id.as_str());
                    if p.mesh_addr.is_none()
                        || (is_direct_peer
                            && p.mesh_addr
                                .as_deref()
                                .is_some_and(|a| is_unroutable_for_remote(a, peer_addr)))
                    {
                        p.mesh_addr = Some(peer_addr.to_string());
                    }
                    if is_direct_peer {
                        self.unforget_peer(
                            Some(&p.id),
                            p.node_id.as_deref(),
                            p.mesh_addr.as_deref(),
                        );
                    }
                    let upserted = self.upsert_remote_peer(p)?;
                    if is_direct_peer {
                        direct_peer_id = Some(upserted.id);
                    }
                    merged += 1;
                }
                if compat == CompatibilityState::CompatibleUpgradeAvailable
                    && let Some(pid) = direct_peer_id
                {
                    self.queue_upgrade_candidate(pid);
                }
                // Pull missing causal events via Version Vector anti-entropy (now pinned!).
                let local_vv: VersionVector = self.store.version_vector()?;
                let (sync_reply, _) = self
                    .transport
                    .send_and_recv_pinned(
                        peer_addr,
                        Some(&verified_peer_node_id),
                        &MeshFrame::SyncRequest {
                            version_vector: local_vv,
                        },
                    )
                    .await?;
                if let MeshFrame::SyncBatch { events } = sync_reply {
                    self.apply_causal_batch(&events)?;
                }
                Ok(merged)
            }
            MeshFrame::Reject { reason } => {
                if reason
                    .to_ascii_lowercase()
                    .contains("incompatible protocol")
                {
                    self.record_incompatible_peer(IncompatiblePeerInfo {
                        node_id: verified_peer_node_id.clone(),
                        server_id: verified_peer_node_id.clone(),
                        display_name: peer_addr.to_string(),
                        mesh_addr: peer_addr.to_string(),
                        protocol_version: 0,
                        min_supported_protocol: 0,
                        app_version: String::new(),
                        reason: reason.clone(),
                        detected_at_ms: Utc::now().timestamp_millis(),
                    });
                }
                Err(MeshSyncError::Rejected(reason))
            }
            other => Err(MeshSyncError::Rejected(format!(
                "unexpected handshake frame: {other:?}"
            ))),
        }
    }

    /// Run one background anti-entropy + heartbeat liveness pass across known `MeshPeer`s.
    /// Applies offline exponential backoff (`15s -> 30s -> 60s -> 120s`), bounded rotating
    /// gossip fan-out (`k=4` when >6 peers, keeping cluster load O(N) instead of O(N^2)), and
    /// bounded concurrent probing so one unreachable peer never stalls healthy peers.
    pub async fn sync_all_peers(&self) -> Result<MeshSyncSummary, MeshSyncError> {
        self.sync_peers_inner(false).await
    }

    /// Force an immediate full sync across all known `MeshPeer`s (used by explicit `SyncMeshNow`),
    /// bypassing offline backoff and fan-out caps while still probing concurrently.
    pub async fn sync_all_peers_force(&self) -> Result<MeshSyncSummary, MeshSyncError> {
        self.sync_peers_inner(true).await
    }

    async fn sync_peers_inner(&self, force_all: bool) -> Result<MeshSyncSummary, MeshSyncError> {
        let mut peers: Vec<ServerRecord> = self
            .store
            .list_servers()?
            .into_iter()
            .filter(|s| {
                s.source == ServerSource::MeshPeer
                    && s.mesh_addr
                        .as_deref()
                        .map(|a| !a.trim().is_empty())
                        .unwrap_or(false)
                    && s.node_id.as_deref() != Some(self.local_node_id.as_str())
                    && !self.is_peer_forgotten(s)
                    && !self.is_peer_incompatible(&s.id, s.node_id.as_deref())
            })
            .collect();

        if !force_all {
            peers.retain(|p| {
                p.mesh_addr
                    .as_deref()
                    .map(|addr| !self.is_in_offline_backoff(addr))
                    .unwrap_or(false)
            });

            if peers.len() > FULL_MESH_SYNC_THRESHOLD {
                let len = peers.len();
                let start = self
                    .gossip_cursor
                    .fetch_add(GOSSIP_FANOUT_PER_TICK, Ordering::Relaxed)
                    % len;
                let mut selected = Vec::with_capacity(GOSSIP_FANOUT_PER_TICK);
                for offset in 0..GOSSIP_FANOUT_PER_TICK.min(len) {
                    selected.push(peers[(start + offset) % len].clone());
                }
                peers = selected;
            }
        }

        let exportable = self.exportable_mesh_peers()?;
        let mut summary = MeshSyncSummary::default();
        let mut join_set: tokio::task::JoinSet<MeshSyncSummary> = tokio::task::JoinSet::new();

        for peer in peers {
            if join_set.len() >= MAX_CONCURRENT_PEER_SYNCS
                && let Some(Ok(part)) = join_set.join_next().await
            {
                summary.peers_checked += part.peers_checked;
                summary.peers_online += part.peers_online;
                summary.peers_offline += part.peers_offline;
                summary.events_pulled += part.events_pulled;
                summary.events_pushed += part.events_pushed;
            }
            let engine = self.clone();
            let exportable_clone = exportable.clone();
            join_set.spawn(async move { engine.sync_one_peer(peer, exportable_clone).await });
        }

        while let Some(res) = join_set.join_next().await {
            if let Ok(part) = res {
                summary.peers_checked += part.peers_checked;
                summary.peers_online += part.peers_online;
                summary.peers_offline += part.peers_offline;
                summary.events_pulled += part.events_pulled;
                summary.events_pushed += part.events_pushed;
            }
        }

        Ok(summary)
    }

    async fn sync_one_peer(
        &self,
        mut peer: ServerRecord,
        exportable: Vec<ServerRecord>,
    ) -> MeshSyncSummary {
        let mut summary = MeshSyncSummary::default();
        if self.is_peer_forgotten(&peer) {
            return summary;
        }
        let Some(peer_addr) = peer.mesh_addr.clone() else {
            return summary;
        };
        let peer_pin = peer.node_id.clone();
        summary.peers_checked = 1;

        // 1. Gossip membership & heartbeat liveness probe (pinned mTLS, pooled keep-alive!)
        let gossip_res = tokio::time::timeout(
            PEER_PROBE_TIMEOUT,
            self.transport.send_and_recv_pinned(
                &peer_addr,
                peer_pin.as_deref(),
                &MeshFrame::GossipPeers { peers: exportable },
            ),
        )
        .await;

        // Never resurrect a server that was removed while the network probe was in flight.
        if self.is_peer_forgotten(&peer) || self.store.get_server(&peer.id).ok().flatten().is_none()
        {
            return summary;
        }

        match gossip_res {
            Ok(Ok((
                MeshFrame::GossipPeers {
                    peers: remote_peers,
                },
                _,
            ))) => {
                self.record_peer_success(&peer_addr);
                for mut rp in remote_peers {
                    if rp.node_id.as_deref() == Some(self.local_node_id.as_str())
                        || rp.id == "local"
                    {
                        continue;
                    }
                    rp.source = ServerSource::MeshPeer;
                    if rp.id == peer.id && rp.mesh_addr.is_none() {
                        rp.mesh_addr = Some(peer_addr.clone());
                    }
                    let _ = self.upsert_remote_peer(rp);
                }
                peer.status = ServerStatus::Online;
                peer.last_seen_at = Some(Utc::now());
                if !self.is_peer_forgotten(&peer)
                    && self.store.get_server(&peer.id).ok().flatten().is_some()
                {
                    let _ = self.store.upsert_server(&peer);
                }
                summary.peers_online = 1;

                // 2. Pull missing causal events from peer
                if let Ok(local_vv) = self.store.version_vector()
                    && let Ok(Ok((MeshFrame::SyncBatch { events }, _))) = tokio::time::timeout(
                        PEER_PROBE_TIMEOUT,
                        self.transport.send_and_recv_pinned(
                            &peer_addr,
                            peer_pin.as_deref(),
                            &MeshFrame::SyncRequest {
                                version_vector: local_vv,
                            },
                        ),
                    )
                    .await
                    && let Ok(applied) = self.apply_causal_batch(&events)
                {
                    summary.events_pulled += applied;
                }

                // 3. Push our missing local causal events to peer (incremental via `peer_vvs`)
                let peer_vv = self
                    .peer_vvs
                    .lock()
                    .expect("peer_vvs lock")
                    .get(&peer_addr)
                    .cloned()
                    .unwrap_or_default();
                if let Ok(to_push) = self.store.events_missing_for(&peer_vv)
                    && !to_push.is_empty()
                    && matches!(
                        tokio::time::timeout(
                            PEER_PROBE_TIMEOUT,
                            self.transport.send_and_recv_pinned(
                                &peer_addr,
                                peer_pin.as_deref(),
                                &MeshFrame::SyncBatch {
                                    events: to_push.clone(),
                                },
                            ),
                        )
                        .await,
                        Ok(Ok(_))
                    )
                {
                    summary.events_pushed += to_push.len();
                    let mut map = self.peer_vvs.lock().expect("peer_vvs lock");
                    let entry = map.entry(peer_addr.clone()).or_default();
                    for ev in &to_push {
                        let cur = entry.entry(ev.origin_node_id.clone()).or_insert(0);
                        if ev.origin_seq > *cur {
                            *cur = ev.origin_seq;
                        }
                    }
                }
            }
            Ok(Ok(_)) => {
                self.record_peer_success(&peer_addr);
                peer.status = ServerStatus::Online;
                peer.last_seen_at = Some(Utc::now());
                if !self.is_peer_forgotten(&peer)
                    && self.store.get_server(&peer.id).ok().flatten().is_some()
                {
                    let _ = self.store.upsert_server(&peer);
                }
                summary.peers_online = 1;
            }
            Ok(Err(_)) | Err(_) => {
                self.record_peer_failure(&peer_addr);
                if peer.status != ServerStatus::Offline
                    && !self.is_peer_forgotten(&peer)
                    && self.store.get_server(&peer.id).ok().flatten().is_some()
                {
                    peer.status = ServerStatus::Offline;
                    let _ = self.store.upsert_server(&peer);
                }
                summary.peers_offline = 1;
            }
        }

        summary
    }

    fn resolve_origin_server_id(&self, origin_node_id: &str) -> Option<String> {
        self.store.list_servers().ok().and_then(|servers| {
            servers
                .into_iter()
                .find(|s| s.id != "local" && s.node_id.as_deref() == Some(origin_node_id))
                .map(|s| s.id)
        })
    }

    pub fn apply_causal_batch(&self, events: &[CausalEvent]) -> Result<usize, MeshSyncError> {
        let mut applied = 0usize;
        // Apply `"server"` events first so remote `origin_node_id -> server_id` mappings are
        // available before materializing `"workspace"` / `"pane"` events in the same batch.
        let ordered = events
            .iter()
            .filter(|ev| ev.entity_type == "server")
            .chain(events.iter().filter(|ev| ev.entity_type != "server"));
        for ev in ordered {
            if self.store.apply_remote_causal_event(ev)? {
                applied += 1;
                let is_remote = ev.origin_node_id != self.local_node_id;
                // Materialize replicated entity snapshots where recognized.
                match ev.entity_type.as_str() {
                    "server" => {
                        if let Ok(mut srv) = serde_json::from_str::<ServerRecord>(&ev.payload_json)
                            && srv.id != "local"
                            && srv.node_id.as_deref() != Some(self.local_node_id.as_str())
                        {
                            if srv.source == ServerSource::Local {
                                srv.source = ServerSource::MeshPeer;
                            }
                            let _ = self.upsert_remote_peer(srv);
                        }
                    }
                    "workspace" => {
                        if let Ok(mut ws) =
                            serde_json::from_str::<tmate_domain::WorkspaceRecord>(&ev.payload_json)
                        {
                            if is_remote && ws.primary_server_id == "local" {
                                ws.primary_server_id = self
                                    .resolve_origin_server_id(&ev.origin_node_id)
                                    .unwrap_or_else(|| ev.origin_node_id.clone());
                            }
                            let _ = self.store.upsert_workspace(&ws);
                        }
                    }
                    "pane" => {
                        if let Ok(mut pane) =
                            serde_json::from_str::<tmate_domain::PaneRecord>(&ev.payload_json)
                        {
                            if is_remote && pane.server_id == "local" {
                                pane.server_id = self
                                    .resolve_origin_server_id(&ev.origin_node_id)
                                    .unwrap_or_else(|| ev.origin_node_id.clone());
                            }
                            // Never treat a remote runner's local socket path as local on another node.
                            pane.runner_socket = None;
                            // N-1 compatibility: an older remote daemon omits workspace_id /
                            // wX/tY/pZ (deserialized as "" / 0). Preserve locally assigned
                            // hierarchy numbers instead of wiping them back to 0.
                            if (pane.workspace_id.is_empty()
                                || pane.workspace_num == 0
                                || pane.tab_num == 0
                                || pane.pane_num == 0)
                                && let Ok(Some(existing)) = self.store.get_pane(&pane.id)
                            {
                                if pane.workspace_id.is_empty() {
                                    pane.workspace_id = existing.workspace_id;
                                }
                                if pane.workspace_num == 0 {
                                    pane.workspace_num = existing.workspace_num;
                                }
                                if pane.tab_num == 0 {
                                    pane.tab_num = existing.tab_num;
                                }
                                if pane.pane_num == 0 {
                                    pane.pane_num = existing.pane_num;
                                }
                            }
                            let _ = self.store.upsert_pane(&pane);
                        }
                    }
                    "pr" => {
                        if let Ok(pr) = serde_json::from_str(&ev.payload_json) {
                            let _ = self.store.upsert_pr(&pr);
                        }
                    }
                    "bot_rule" => {
                        if let Ok(rule) = serde_json::from_str(&ev.payload_json) {
                            let _ = self.store.upsert_bot_rule(&rule);
                        }
                    }
                    "approval" => {
                        if let Ok(apr) = serde_json::from_str::<ApprovalItem>(&ev.payload_json) {
                            let current_ver = self
                                .store
                                .list_approvals()
                                .ok()
                                .and_then(|list| list.into_iter().find(|a| a.id == apr.id))
                                .map(|a| a.version)
                                .unwrap_or(0);
                            if apr.version >= current_ver {
                                let _ = self.store.upsert_approval(&apr);
                            }
                        }
                    }
                    "team" => {
                        if let Ok(team) =
                            serde_json::from_str::<tmate_domain::Team>(&ev.payload_json)
                        {
                            let should_apply = self
                                .store
                                .get_team(&team.id)
                                .ok()
                                .flatten()
                                .is_none_or(|cur| team.updated_at_ms >= cur.updated_at_ms);
                            if should_apply {
                                let _ = self.store.upsert_team(&team);
                            }
                        }
                    }
                    "team_deleted" => {
                        let _ = self.store.delete_team(&ev.entity_id);
                    }
                    "team_message" => {
                        if let Ok(msg) =
                            serde_json::from_str::<tmate_domain::TeamMessage>(&ev.payload_json)
                        {
                            let _ = self.store.upsert_team_message(&msg);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(applied)
    }
}

fn detect_primary_lan_ipv4() -> Option<std::net::IpAddr> {
    for target in [
        "8.8.8.8:80",
        "1.1.1.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "192.168.0.1:80",
    ] {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
            && sock.connect(target).is_ok()
            && let Ok(local) = sock.local_addr()
            && !local.ip().is_loopback()
            && !local.ip().is_unspecified()
        {
            return Some(local.ip());
        }
    }
    None
}

fn resolve_advertisable_addr(raw: &str) -> String {
    if let Ok(sock) = raw.parse::<std::net::SocketAddr>()
        && sock.ip().is_unspecified()
        && let Some(lan_ip) = detect_primary_lan_ipv4()
    {
        return std::net::SocketAddr::new(lan_ip, sock.port()).to_string();
    }
    raw.to_string()
}

fn is_unroutable_for_remote(candidate: &str, connected_peer_addr: &str) -> bool {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Ok(cand_sock) = trimmed.parse::<std::net::SocketAddr>() else {
        return false;
    };
    if cand_sock.ip().is_unspecified() {
        return true;
    }
    if cand_sock.ip().is_loopback() {
        // Loopback is only valid when we also connected to the peer over loopback (e.g. sandbox tests).
        let peer_is_loopback = connected_peer_addr
            .parse::<std::net::SocketAddr>()
            .map(|s| s.ip().is_loopback())
            .unwrap_or(false);
        return !peer_is_loopback;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmate_mesh_transport::bind_tls_mesh_listener;
    use tmate_protocol::{read_frame, write_frame};

    #[tokio::test]
    async fn two_nodes_pair_and_sync_causal_state() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();

        let id_a = NodeIdentity::generate_ephemeral().unwrap();
        let id_b = NodeIdentity::generate_ephemeral().unwrap();

        let engine_a = MeshSyncEngine::new(
            id_a.clone(),
            "server-a".into(),
            "0.4.0".into(),
            store_a.clone(),
        )
        .unwrap();
        let engine_b = MeshSyncEngine::new(
            id_b.clone(),
            "server-b".into(),
            "0.4.0".into(),
            store_b.clone(),
        )
        .unwrap();

        let (listener, addr) = bind_tls_mesh_listener("127.0.0.1:0", &id_a).await.unwrap();
        engine_a.set_mesh_addr(addr.to_string());
        let token = engine_a.create_join_token();

        // Seed a server record on A before B joins
        let srv_a = ServerRecord {
            id: "server-a".into(),
            node_id: Some(id_a.node_id.clone()),
            display_name: "server-a".into(),
            source: ServerSource::Local,
            status: ServerStatus::Online,
            mesh_addr: Some(addr.to_string()),
            ..Default::default()
        };
        store_a.upsert_server(&srv_a).unwrap();

        let eng_srv = engine_a.clone();
        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, peer_node_id) = listener.accept().await.unwrap();
                let frame: MeshFrame = read_frame(&mut sock).await.unwrap();
                let reply = eng_srv
                    .handle_incoming_authenticated(frame, Some(&peer_node_id))
                    .unwrap();
                write_frame(&mut sock, &reply).await.unwrap();
            }
        });

        let merged = engine_b
            .join_peer(&addr.to_string(), &token, ServerCapabilities::default())
            .await
            .unwrap();
        server_task.await.unwrap();

        assert!(merged >= 1);
        let peer_a_on_b = store_b.get_server("server-a").unwrap().unwrap();
        let peer_b_on_a = store_a.get_server("server-b").unwrap().unwrap();
        assert_eq!(peer_a_on_b.server_slug.as_deref(), Some("server-a"));
        assert_eq!(peer_b_on_a.server_slug.as_deref(), Some("server-b"));
    }

    #[test]
    fn hello_preserves_peer_canonical_server_slug_alongside_local_ssh_alias() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "majian-pc".into(), "0.4.0".into(), store.clone()).unwrap();

        // Pre-seed a local SSH config alias `bmg-dev` pointing to 10.0.0.5.
        store
            .upsert_server(&ServerRecord {
                id: "bmg-dev".into(),
                display_name: "bmg-dev".into(),
                source: ServerSource::SshConfig,
                status: ServerStatus::NotInitialized,
                ssh: Some(tmate_domain::SshEndpoint {
                    host_alias: "bmg-dev".into(),
                    hostname: "10.0.0.5".into(),
                    user: Some("majian".into()),
                    port: Some(22),
                    identity_file: None,
                    proxy_jump: None,
                }),
                ..Default::default()
            })
            .unwrap();

        // Remote peer connects via Mesh Hello declaring canonical `server_slug = "jf-bmg-01"`.
        let reply = engine
            .handle_incoming(MeshFrame::Hello {
                protocol_version: PROTOCOL_VERSION,
                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                node_id: "node-bmg-01".into(),
                display_name: "jf-bmg-01".into(),
                server_slug: Some("jf-bmg-01".into()),
                daemon_version: "0.4.0".into(),
                mesh_addr: "10.0.0.5:9876".into(),
                capabilities: Box::default(),
                join_token: None,
            })
            .unwrap();
        assert!(matches!(reply, MeshFrame::Welcome { .. }));

        // Storage keeps the linked SSH alias `id = "bmg-dev"` while recording canonical `server_slug = "jf-bmg-01"`.
        let saved = store.get_server("bmg-dev").unwrap().unwrap();
        assert_eq!(saved.server_slug.as_deref(), Some("jf-bmg-01"));
        assert_eq!(saved.display_name, "bmg-dev");
        let servers = store.list_servers().unwrap();
        assert_eq!(
            tmate_domain::format_display_server_id("bmg-dev", "majian-pc", "node-local", &servers),
            "jf-bmg-01"
        );
        assert!(tmate_domain::server_id_matches_target(
            "bmg-dev",
            "jf-bmg-01",
            "majian-pc",
            "node-local",
            &servers
        ));
    }

    #[test]
    fn forget_peer_blocks_gossip_resurrection_and_hostname_alias() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        engine.forget_peer("dvt02", Some("node-remote-1"), Some("10.0.0.2:9876"));

        // Incoming GossipPeers advertising raw hostname `jf-aifw2` with the same node_id/mesh_addr
        // must be ignored instead of spawning a ghost node.
        let gossip = MeshFrame::GossipPeers {
            peers: vec![ServerRecord {
                id: "jf-aifw2".into(),
                node_id: Some("node-remote-1".into()),
                display_name: "jf-aifw2".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some("10.0.0.2:9876".into()),
                ..Default::default()
            }],
        };
        engine.handle_incoming(gossip).unwrap();
        assert!(store.get_server("jf-aifw2").unwrap().is_none());
        assert!(store.get_server("dvt02").unwrap().is_none());

        // Explicitly re-adding clears the tombstone.
        engine.unforget_peer(Some("dvt02"), Some("node-remote-1"), Some("10.0.0.2:9876"));
        let gossip2 = MeshFrame::GossipPeers {
            peers: vec![ServerRecord {
                id: "dvt02".into(),
                node_id: Some("node-remote-1".into()),
                display_name: "dvt02".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some("10.0.0.2:9876".into()),
                ..Default::default()
            }],
        };
        engine.handle_incoming(gossip2).unwrap();
        assert!(store.get_server("dvt02").unwrap().is_some());
    }

    #[tokio::test]
    async fn offline_backoff_skips_background_sync_until_forced() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        // Point at a closed local port so connection fails immediately.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = listener.local_addr().unwrap().to_string();
        drop(listener);

        store
            .upsert_server(&ServerRecord {
                id: "dead-peer".into(),
                node_id: Some("node-dead".into()),
                display_name: "dead-peer".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(closed_addr.clone()),
                ..Default::default()
            })
            .unwrap();

        // First background pass probes it, marks it Offline, and enters backoff.
        let first = engine.sync_all_peers().await.unwrap();
        assert_eq!(first.peers_checked, 1);
        assert_eq!(first.peers_offline, 1);
        assert_eq!(
            store.get_server("dead-peer").unwrap().unwrap().status,
            ServerStatus::Offline
        );

        // Immediate second background pass skips it due to exponential backoff.
        let second = engine.sync_all_peers().await.unwrap();
        assert_eq!(second.peers_checked, 0);

        // Explicit SyncMeshNow (`sync_all_peers_force`) bypasses backoff.
        let forced = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(forced.peers_checked, 1);
        assert_eq!(forced.peers_offline, 1);
    }
}
