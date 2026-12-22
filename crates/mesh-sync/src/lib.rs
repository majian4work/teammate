//! Peer-to-peer Mesh membership gossip & Causal Event Log / Version Vector anti-entropy sync.
//!
//! When a new `teammated` joins any single online peer, gossip propagates membership and probed
//! capabilities across all peers so every server and every connected client sees an identical view.

use chrono::Utc;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use teammate_domain::{
    CausalEvent, ServerCapabilities, ServerRecord, ServerSource, ServerStatus, VersionVector,
};
use teammate_mesh_transport::{MeshTransport, TcpMeshTransport};
use teammate_protocol::{MeshFrame, PROTOCOL_VERSION, is_compatible_version};
use teammate_storage::{StorageError, Store};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum MeshSyncError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("transport error: {0}")]
    Transport(#[from] teammate_mesh_transport::MeshTransportError),
    #[error("peer rejected join: {0}")]
    Rejected(String),
}

/// Manages pairing tokens, gossip peer propagation, and Version Vector anti-entropy sync.
#[derive(Clone)]
pub struct MeshSyncEngine {
    local_node_id: String,
    local_display_name: String,
    daemon_version: String,
    mesh_addr: Arc<Mutex<Option<String>>>,
    valid_tokens: Arc<Mutex<HashSet<String>>>,
    store: Store,
    transport: TcpMeshTransport,
}

impl MeshSyncEngine {
    pub fn new(
        local_node_id: String,
        local_display_name: String,
        daemon_version: String,
        store: Store,
    ) -> Self {
        Self {
            local_node_id,
            local_display_name,
            daemon_version,
            mesh_addr: Arc::new(Mutex::new(None)),
            valid_tokens: Arc::new(Mutex::new(HashSet::new())),
            store,
            transport: TcpMeshTransport,
        }
    }

    pub fn set_mesh_addr(&self, addr: String) {
        *self.mesh_addr.lock().expect("mesh_addr lock") = Some(addr);
    }

    pub fn mesh_addr(&self) -> Option<String> {
        self.mesh_addr.lock().expect("mesh_addr lock").clone()
    }

    pub fn create_join_token(&self) -> String {
        let token = format!("tmjoin-{}", Uuid::new_v4().simple());
        self.valid_tokens
            .lock()
            .expect("tokens lock")
            .insert(token.clone());
        token
    }

    pub async fn send_frame(
        &self,
        peer_addr: &str,
        frame: &MeshFrame,
    ) -> Result<MeshFrame, MeshSyncError> {
        Ok(self.transport.send_and_recv(peer_addr, frame).await?)
    }

    /// Handle an incoming peer `MeshFrame` and return the response frame.
    pub fn handle_incoming(&self, frame: MeshFrame) -> Result<MeshFrame, MeshSyncError> {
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
            | MeshFrame::ApplyWorkspaceDeltaAck { .. } => Ok(MeshFrame::Heartbeat {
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
                    if srv.mesh_addr.is_none() {
                        srv.mesh_addr = self.mesh_addr();
                    }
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
            mesh_addr: self.mesh_addr().unwrap_or_default(),
            capabilities: Box::new(local_caps),
            join_token: Some(token.to_string()),
        };

        let reply = self.transport.send_and_recv(peer_addr, &hello).await?;
        match reply {
            MeshFrame::Welcome { peers, .. } => {
                let mut merged = 0usize;
                for mut p in peers {
                    if p.node_id.as_deref() == Some(self.local_node_id.as_str()) || p.id == "local"
                    {
                        continue;
                    }
                    p.source = ServerSource::MeshPeer;
                    if p.mesh_addr.is_none() {
                        p.mesh_addr = Some(peer_addr.to_string());
                    }
                    self.store.upsert_server(&p)?;
                    merged += 1;
                }
                // Pull missing causal events via Version Vector anti-entropy.
                let local_vv: VersionVector = self.store.version_vector()?;
                let sync_reply = self
                    .transport
                    .send_and_recv(
                        peer_addr,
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

    pub fn apply_causal_batch(&self, events: &[CausalEvent]) -> Result<usize, MeshSyncError> {
        let mut applied = 0usize;
        for ev in events {
            if self.store.apply_remote_causal_event(ev)? {
                applied += 1;
                // Materialize replicated entity snapshots where recognized.
                match ev.entity_type.as_str() {
                    "server" => {
                        if let Ok(mut srv) = serde_json::from_str::<ServerRecord>(&ev.payload_json)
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
                            serde_json::from_str::<teammate_domain::SessionRecord>(&ev.payload_json)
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
                    _ => {}
                }
            }
        }
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teammate_mesh_transport::bind_mesh_listener;
    use teammate_protocol::{read_frame, write_frame};

    #[tokio::test]
    async fn two_nodes_pair_and_sync_causal_state() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();

        let engine_a = MeshSyncEngine::new(
            "node-a".into(),
            "server-a".into(),
            "0.1.0".into(),
            store_a.clone(),
        );
        let engine_b = MeshSyncEngine::new(
            "node-b".into(),
            "server-b".into(),
            "0.1.0".into(),
            store_b.clone(),
        );

        let (listener, addr) = bind_mesh_listener("127.0.0.1:0").await.unwrap();
        engine_a.set_mesh_addr(addr.to_string());
        let token = engine_a.create_join_token();

        // Seed a server record on A before B joins
        let srv_a = ServerRecord {
            id: "server-a".into(),
            node_id: Some("node-a".into()),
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
                let (mut sock, _) = listener.accept().await.unwrap();
                let frame: MeshFrame = read_frame(&mut sock).await.unwrap();
                let reply = eng_srv.handle_incoming(frame).unwrap();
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
