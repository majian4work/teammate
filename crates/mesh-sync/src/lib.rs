//! Peer-to-peer Mesh membership gossip & Causal Event Log / Version Vector anti-entropy sync.
//!
//! When a new `tmated` joins any single online peer, gossip propagates membership and probed
//! capabilities across all peers so every server and every connected client sees an identical view.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tmate_domain::{
    ApprovalItem, CausalEvent, ServerCapabilities, ServerRecord, ServerSource, ServerStatus,
    VersionVector,
};
use tmate_mesh_transport::{NodeIdentity, TlsMeshTransport};
use tmate_protocol::{MeshFrame, PROTOCOL_VERSION, is_compatible_version};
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

/// Manages pairing tokens, gossip peer propagation, and Version Vector anti-entropy sync over mTLS.
#[derive(Clone)]
pub struct MeshSyncEngine {
    identity: NodeIdentity,
    local_node_id: String,
    local_display_name: String,
    daemon_version: String,
    mesh_addr: Arc<Mutex<Option<String>>>,
    valid_tokens: Arc<Mutex<HashSet<String>>>,
    peer_vvs: Arc<Mutex<BTreeMap<String, VersionVector>>>,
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
        let transport = TlsMeshTransport::new(identity.clone())?;
        Ok(Self {
            identity,
            local_node_id,
            local_display_name,
            daemon_version,
            mesh_addr: Arc::new(Mutex::new(None)),
            valid_tokens: Arc::new(Mutex::new(HashSet::new())),
            peer_vvs: Arc::new(Mutex::new(BTreeMap::new())),
            store,
            transport,
        })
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
                node_id,
                display_name,
                daemon_version,
                mesh_addr,
                capabilities,
                join_token,
            } => {
                if !is_compatible_version(protocol_version) {
                    return Ok(MeshFrame::Reject {
                        reason: format!("incompatible protocol version {protocol_version}"),
                    });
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
                if let Some(tok) = join_token {
                    let mut tokens = self.valid_tokens.lock().expect("tokens lock");
                    if !tokens.remove(&tok) {
                        return Ok(MeshFrame::Reject {
                            reason: "invalid or expired join token".to_string(),
                        });
                    }
                }
                let peer = ServerRecord {
                    id: display_name.clone(),
                    node_id: Some(node_id.clone()),
                    display_name,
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
                self.store.upsert_server(&peer)?;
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
                    self.store.upsert_server(&peer)?;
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
            | MeshFrame::CredentialProxyRelay { .. }
            | MeshFrame::CredentialProxyReply { .. }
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
            node_id: self.local_node_id.clone(),
            display_name: self.local_display_name.clone(),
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
            MeshFrame::Welcome { node_id, peers, .. } => {
                if node_id != verified_peer_node_id {
                    return Err(MeshSyncError::Rejected(format!(
                        "mTLS server certificate identity '{verified_peer_node_id}' does not match Welcome node_id '{node_id}'"
                    )));
                }
                let mut merged = 0usize;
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
                    self.store.upsert_server(&p)?;
                    merged += 1;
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
            MeshFrame::Reject { reason } => Err(MeshSyncError::Rejected(reason)),
            other => Err(MeshSyncError::Rejected(format!(
                "unexpected handshake frame: {other:?}"
            ))),
        }
    }

    /// Run one background anti-entropy + heartbeat liveness pass across all known `MeshPeer`s.
    /// Unreachable peers are marked `ServerStatus::Offline`; recovered peers transition back to
    /// `ServerStatus::Online` and immediately reconcile missed causal events bi-directionally.
    pub async fn sync_all_peers(&self) -> Result<MeshSyncSummary, MeshSyncError> {
        let peers: Vec<ServerRecord> = self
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
            })
            .collect();

        let mut summary = MeshSyncSummary::default();
        let exportable = self.exportable_mesh_peers()?;

        for mut peer in peers {
            let Some(peer_addr) = peer.mesh_addr.clone() else {
                continue;
            };
            let peer_pin = peer.node_id.clone();
            summary.peers_checked += 1;

            // 1. Gossip membership & heartbeat liveness probe (pinned mTLS!)
            let gossip_res = self
                .transport
                .send_and_recv_pinned(
                    &peer_addr,
                    peer_pin.as_deref(),
                    &MeshFrame::GossipPeers {
                        peers: exportable.clone(),
                    },
                )
                .await;

            match gossip_res {
                Ok((
                    MeshFrame::GossipPeers {
                        peers: remote_peers,
                    },
                    _,
                )) => {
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
                        let _ = self.store.upsert_server(&rp);
                    }
                    peer.status = ServerStatus::Online;
                    peer.last_seen_at = Some(Utc::now());
                    let _ = self.store.upsert_server(&peer);
                    summary.peers_online += 1;

                    // 2. Pull missing causal events from peer
                    if let Ok(local_vv) = self.store.version_vector()
                        && let Ok((MeshFrame::SyncBatch { events }, _)) = self
                            .transport
                            .send_and_recv_pinned(
                                &peer_addr,
                                peer_pin.as_deref(),
                                &MeshFrame::SyncRequest {
                                    version_vector: local_vv,
                                },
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
                        && self
                            .transport
                            .send_and_recv_pinned(
                                &peer_addr,
                                peer_pin.as_deref(),
                                &MeshFrame::SyncBatch {
                                    events: to_push.clone(),
                                },
                            )
                            .await
                            .is_ok()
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
                Ok(_) => {
                    peer.status = ServerStatus::Online;
                    peer.last_seen_at = Some(Utc::now());
                    let _ = self.store.upsert_server(&peer);
                    summary.peers_online += 1;
                }
                Err(_) => {
                    if peer.status != ServerStatus::Offline {
                        peer.status = ServerStatus::Offline;
                        let _ = self.store.upsert_server(&peer);
                    }
                    summary.peers_offline += 1;
                }
            }
        }

        Ok(summary)
    }

    pub fn apply_causal_batch(&self, events: &[CausalEvent]) -> Result<usize, MeshSyncError> {
        let mut applied = 0usize;
        for ev in events {
            if self.store.apply_remote_causal_event(ev)? {
                applied += 1;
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
                            let _ = self.store.upsert_server(&srv);
                        }
                    }
                    "workspace" => {
                        if let Ok(ws) = serde_json::from_str(&ev.payload_json) {
                            let _ = self.store.upsert_workspace(&ws);
                        }
                    }
                    "session" => {
                        if let Ok(mut sess) =
                            serde_json::from_str::<tmate_domain::SessionRecord>(&ev.payload_json)
                        {
                            // Never treat a remote runner's local socket path as local on another node.
                            sess.runner_socket = None;
                            let _ = self.store.upsert_session(&sess);
                        }
                    }
                    "pr" => {
                        if let Ok(pr) = serde_json::from_str(&ev.payload_json) {
                            let _ = self.store.upsert_pr(&pr);
                        }
                    }
                    "custom_credential" => {
                        if let Ok(cred) = serde_json::from_str(&ev.payload_json) {
                            let _ = self.store.upsert_custom_credential(&cred);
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
            "0.1.0".into(),
            store_a.clone(),
        )
        .unwrap();
        let engine_b = MeshSyncEngine::new(
            id_b.clone(),
            "server-b".into(),
            "0.1.0".into(),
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
        assert!(store_b.get_server("server-a").unwrap().is_some());
        assert!(store_a.get_server("server-b").unwrap().is_some());
    }
}
