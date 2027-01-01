//! Peer-to-peer Mesh membership gossip & Causal Event Log / Version Vector anti-entropy sync.
//!
//! When a new `tmated` joins any single online peer, gossip propagates membership and probed
//! capabilities across all peers so every server and every connected client sees an identical view.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tmate_domain::{
    ApprovalItem, CausalEvent, ServerCapabilities, ServerRecord, ServerSource, ServerStatus,
    VersionVector,
};
use tmate_mesh_transport::{NodeIdentity, TlsMeshTransport};
use tmate_protocol::{
    CompatibilityState, EPOCH, IncompatiblePeerInfo, L0_SUPPORTED, L0_VERSION,
    MIN_COMPAT_PROTOCOL_VERSION, MIN_COMPAT_VERSION, MeshFrame, PROTOCOL_VERSION,
    classify_compatibility, default_control_capabilities, negotiate_l0_version,
};
use tmate_storage::{StorageError, Store};
use uuid::Uuid;

mod sync_batch;
use sync_batch::{Direction, SyncSlots, chunk_may_be_truncated};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshSyncSummary {
    pub peers_checked: usize,
    pub peers_online: usize,
    pub peers_offline: usize,
    #[serde(default)]
    pub peers_foreign: usize,
    #[serde(default)]
    pub status_changed: bool,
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

impl MeshSyncError {
    /// The peer at the dialed address proved a different `NodeId` than the pinned one.
    pub fn is_peer_identity_mismatch(&self) -> bool {
        matches!(
            self,
            Self::Transport(tmate_mesh_transport::MeshTransportError::PeerPinMismatch { .. })
        )
    }
}

/// Failure classification for [`MeshSyncEngine::send_frame_phased`].
#[derive(Debug)]
pub enum PhasedFrameError {
    /// Timed out before Hello/mTLS handshake and request frame delivery completed.
    DeliveryTimedOut,
    /// Request frame was delivered over authenticated mTLS, then timed out waiting for reply.
    ResponseTimedOut,
    /// Request frame was delivered over authenticated mTLS, then the connection failed (EOF/reset)
    /// before a reply was received.
    ResponseFailed(MeshSyncError),
    /// Definite pre-delivery sync/transport/rejection error.
    Other(MeshSyncError),
}

impl From<tmate_mesh_transport::PhasedSendError> for PhasedFrameError {
    fn from(e: tmate_mesh_transport::PhasedSendError) -> Self {
        use tmate_mesh_transport::PhasedSendError as E;
        match e {
            E::DeliveryTimeout => Self::DeliveryTimedOut,
            E::ResponseTimeout => Self::ResponseTimedOut,
            E::DeliveryFailed(te) => Self::Other(MeshSyncError::Transport(te)),
            E::ResponseFailed(te) => Self::ResponseFailed(MeshSyncError::Transport(te)),
            E::HandshakeRejected(reason) => Self::Other(MeshSyncError::Rejected(reason)),
        }
    }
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
/// Bounded `SyncBatch` chunks exchanged per direction with one peer in one anti-entropy round;
/// anything left continues in the next round.
const MAX_SYNC_CHUNKS_PER_ROUND: usize = 8;
const OFFLINE_BACKOFF_BASE_SECS: u64 = 15;
const OFFLINE_BACKOFF_MAX_SHIFT: u32 = 3; // 15s -> 30s -> 60s -> 120s

fn capabilities_are_empty(caps: &ServerCapabilities) -> bool {
    caps.os.trim().is_empty()
        && caps.arch.trim().is_empty()
        && caps.hostname.trim().is_empty()
        && caps.probed_at.is_none()
        && caps.mesh_capabilities.is_empty()
}

/// Produce a wire-safe `ServerRecord` copy for L3 Mesh replication (`GossipPeers`, `Welcome`,
/// and `"server"` causal events).
///
/// - Machine-local SSH endpoints (`hostname`, `user`, `port`, `identity_file`, `proxy_jump`,
///   local alias) are ALWAYS stripped (`ssh = None`, `id` normalized to `server_slug`).
/// - Server-local paths (`path_aliases`, `local_venvs`, `default_workspace_root`) are preserved
///   ONLY when `preserve_server_local_paths` is `true` (i.e. the record describes the sender /
///   causal event origin itself, so remote Desktop UIs can pick that server's aliases/venvs/cwd).
///   For records describing other servers (local overlays), those fields are cleared.
pub fn sanitize_server_for_wire(
    mut srv: ServerRecord,
    preserve_server_local_paths: bool,
) -> ServerRecord {
    if srv.id != "local"
        && let Some(slug) = srv
            .server_slug
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        srv.id = slug.to_string();
    }
    srv.source = ServerSource::MeshPeer;
    srv.ssh = None;
    if !preserve_server_local_paths {
        srv.path_aliases.clear();
        srv.local_venvs.clear();
        srv.default_workspace_root = None;
    }
    srv.is_local_alias = false;
    srv
}

/// Sanitize a `"server"` `CausalEvent` payload so local SSH endpoints and `Custom`/`SshConfig`
/// sources are stripped before persisting to `causal_events` or relaying over `SyncBatch`.
/// Preserves `path_aliases` / `local_venvs` / `default_workspace_root` only when the record
/// describes the event's `origin_node_id` itself.
fn sanitize_causal_event_for_wire(ev: &CausalEvent) -> CausalEvent {
    if ev.entity_type != "server" {
        return ev.clone();
    }
    let Ok(srv) = serde_json::from_str::<ServerRecord>(&ev.payload_json) else {
        return ev.clone();
    };
    let is_origin_self =
        srv.id == "local" || srv.node_id.as_deref() == Some(ev.origin_node_id.as_str());
    let wire_srv = sanitize_server_for_wire(srv, is_origin_self);
    let mut sanitized = ev.clone();
    if wire_srv.id != "local" {
        sanitized.entity_id = wire_srv.id.clone();
    }
    if let Ok(json) = serde_json::to_string(&wire_srv) {
        sanitized.payload_json = json;
    }
    sanitized
}

/// Manages pairing tokens, gossip peer propagation, and Version Vector anti-entropy sync over mTLS.
#[derive(Clone)]
pub struct MeshSyncEngine {
    identity: NodeIdentity,
    local_node_id: String,
    local_server_slug: Arc<Mutex<String>>,
    local_server_slug_claimed: Arc<AtomicBool>,
    daemon_version: String,
    mesh_addr: Arc<Mutex<Option<String>>>,
    /// Active join tokens mapped to an optional desired canonical name pushed by the adder.
    valid_tokens: Arc<Mutex<HashMap<String, Option<String>>>>,
    peer_vvs: Arc<Mutex<BTreeMap<String, VersionVector>>>,
    forgotten_peers: Arc<Mutex<HashMap<String, Instant>>>,
    offline_backoff: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    incompatible_peers: Arc<Mutex<Vec<IncompatiblePeerInfo>>>,
    /// Authenticated peer `node_id`s that have completed a compatible L0/L1 `Hello` handshake
    /// during this process lifetime. Enforces per-identity `control_only` across all connections.
    compatible_peers: Arc<Mutex<HashSet<String>>>,
    upgrade_candidates: Arc<Mutex<Vec<String>>>,
    gossip_cursor: Arc<AtomicUsize>,
    /// Set when an owner's mirror-deleting tombstone was recorded but deleting the mirror
    /// failed; cleared by [`Self::retry_dirty_mirror_deletes`].
    mirror_reconcile_dirty: Arc<AtomicBool>,
    /// Ids of Todos whose projection changed from an inbound causal event (any path).
    todo_changes: tokio::sync::broadcast::Sender<String>,
    /// Oversized and deferred stored slots learned by earlier sync chunks.
    sync_slots: SyncSlots,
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
        let existing_local = store.get_server("local").ok().flatten();
        let (initial_slug, initial_claimed) = if let Some(ref local_srv) = existing_local
            && let Some(slug) = local_srv
                .server_slug
                .as_deref()
                .map(tmate_domain::sanitize_server_slug)
                .filter(|s| !s.is_empty() && !tmate_domain::is_reserved_server_name(s))
        {
            (slug, local_srv.server_slug_claimed)
        } else {
            (
                tmate_domain::default_local_server_slug(&local_display_name),
                false,
            )
        };
        let transport = TlsMeshTransport::new(identity.clone())?;
        Ok(Self {
            identity,
            local_node_id,
            local_server_slug: Arc::new(Mutex::new(initial_slug)),
            local_server_slug_claimed: Arc::new(AtomicBool::new(initial_claimed)),
            daemon_version,
            mesh_addr: Arc::new(Mutex::new(None)),
            valid_tokens: Arc::new(Mutex::new(HashMap::new())),
            peer_vvs: Arc::new(Mutex::new(BTreeMap::new())),
            forgotten_peers: Arc::new(Mutex::new(HashMap::new())),
            offline_backoff: Arc::new(Mutex::new(HashMap::new())),
            incompatible_peers: Arc::new(Mutex::new(Vec::new())),
            compatible_peers: Arc::new(Mutex::new(HashSet::new())),
            upgrade_candidates: Arc::new(Mutex::new(Vec::new())),
            gossip_cursor: Arc::new(AtomicUsize::new(0)),
            mirror_reconcile_dirty: Arc::new(AtomicBool::new(false)),
            todo_changes: tokio::sync::broadcast::channel(256).0,
            sync_slots: SyncSlots::default(),
            store,
            transport,
        })
    }

    /// Subscribe to ids of Todos changed by replicated events (after their transaction commits).
    pub fn subscribe_todo_changes(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.todo_changes.subscribe()
    }

    pub fn local_server_slug(&self) -> String {
        self.local_server_slug
            .lock()
            .expect("local_server_slug lock")
            .clone()
    }

    pub fn is_local_server_slug_claimed(&self) -> bool {
        self.local_server_slug_claimed.load(Ordering::Relaxed)
    }

    pub fn set_local_server_slug(&self, slug: String, claimed: bool) {
        let clean = tmate_domain::sanitize_server_slug(&slug);
        if !clean.is_empty() && !tmate_domain::is_reserved_server_name(&clean) {
            *self
                .local_server_slug
                .lock()
                .expect("local_server_slug lock") = clean;
            self.local_server_slug_claimed
                .store(claimed, Ordering::Relaxed);
        }
    }

    pub fn list_incompatible_peers(&self) -> Vec<IncompatiblePeerInfo> {
        self.incompatible_peers
            .lock()
            .expect("incompatible_peers lock")
            .clone()
    }

    pub fn record_incompatible_peer(&self, info: IncompatiblePeerInfo) {
        self.compatible_peers
            .lock()
            .expect("compatible_peers lock")
            .remove(&info.node_id);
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

    /// Record that `node_id` completed a compatible `Hello` handshake in this process lifetime.
    pub fn mark_peer_compatible(&self, node_id: &str) {
        if node_id.is_empty() {
            return;
        }
        self.forget_incompatible_peer(node_id);
        self.compatible_peers
            .lock()
            .expect("compatible_peers lock")
            .insert(node_id.to_string());
    }

    /// Returns `true` iff `auth_id` is NOT recorded as incompatible AND has completed a
    /// compatible `Hello` handshake during this process lifetime.
    pub fn is_peer_business_allowed(&self, auth_id: &str) -> bool {
        if self.is_peer_incompatible("", Some(auth_id)) {
            return false;
        }
        self.compatible_peers
            .lock()
            .expect("compatible_peers lock")
            .contains(auth_id)
    }

    pub fn forget_incompatible_peer(&self, node_id: &str) -> bool {
        self.forget_incompatible_peer_matching(Some(node_id), Some(node_id), None)
    }

    pub fn forget_incompatible_peer_matching(
        &self,
        server_id: Option<&str>,
        node_id: Option<&str>,
        mesh_addr: Option<&str>,
    ) -> bool {
        let mut guard = self
            .incompatible_peers
            .lock()
            .expect("incompatible_peers lock");
        let before = guard.len();
        guard.retain(|p| {
            let match_sid = server_id.is_some_and(|sid| !sid.is_empty() && p.server_id == sid);
            let match_nid = node_id.is_some_and(|nid| !nid.is_empty() && p.node_id == nid);
            let match_addr = mesh_addr.is_some_and(|addr| !addr.is_empty() && p.mesh_addr == addr);
            !(match_sid || match_nid || match_addr)
        });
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

    pub fn is_peer_foreign(
        &self,
        server_id: &str,
        node_id: Option<&str>,
        mesh_addr: Option<&str>,
    ) -> bool {
        let guard = self
            .incompatible_peers
            .lock()
            .expect("incompatible_peers lock");
        guard.iter().any(|p| {
            p.foreign
                && ((!server_id.is_empty() && p.server_id == server_id)
                    || node_id.is_some_and(|nid| !nid.is_empty() && p.node_id == nid)
                    || mesh_addr.is_some_and(|addr| !addr.is_empty() && p.mesh_addr == addr))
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
        self.create_join_token_for(None)
    }

    /// Issue a one-time Mesh join token optionally bound to the adder's chosen canonical name
    /// (e.g. SSH alias or custom server ID) to push to an unclaimed joining peer.
    pub fn create_join_token_for(&self, desired_server_slug: Option<String>) -> String {
        let token = format!("tmjoin-{}", Uuid::new_v4().simple());
        let cleaned = desired_server_slug
            .as_deref()
            .map(tmate_domain::sanitize_server_slug)
            .filter(|s| !s.is_empty() && !tmate_domain::is_reserved_server_name(s));
        self.valid_tokens
            .lock()
            .expect("tokens lock")
            .insert(token.clone(), cleaned);
        token
    }

    /// Collect all canonical names currently occupied by servers other than `exclude_node_id` /
    /// `exclude_server_id` so new or joining servers never collide.
    /// When `reclaim_existing_id` is `true` (a verified one-time join token bound to
    /// `exclude_server_id`), an existing record with that ID/slug (such as a reinstalled Foreign
    /// server whose `node_id` changed) is excluded so it can be updated in place without `-2`.
    fn occupied_server_names(
        &self,
        exclude_node_id: Option<&str>,
        exclude_server_id: Option<&str>,
        reclaim_existing_id: bool,
    ) -> Vec<String> {
        let mut used = Vec::new();
        let local_slug = self.local_server_slug();
        if exclude_node_id != Some(self.local_node_id.as_str())
            && exclude_server_id != Some("local")
            && !local_slug.is_empty()
        {
            used.push(local_slug);
        }
        if let Ok(servers) = self.store.list_servers() {
            for s in servers {
                let same_node = exclude_node_id.is_some_and(|nid| {
                    s.node_id.as_deref() == Some(nid)
                        || (s.id == "local" && nid == self.local_node_id)
                });
                let matches_excluded_id = exclude_server_id.is_some_and(|sid| {
                    let norm_sid = tmate_domain::normalize_server_id(sid);
                    tmate_domain::normalize_server_id(&s.id) == norm_sid
                        || s.server_slug
                            .as_deref()
                            .map(tmate_domain::normalize_server_id)
                            .as_deref()
                            == Some(norm_sid.as_str())
                });
                let same_unlinked_id = s.node_id.is_none() && matches_excluded_id;
                let reclaimed_id = reclaim_existing_id && matches_excluded_id;
                if same_node || same_unlinked_id || reclaimed_id {
                    continue;
                }
                if let Some(slug) = s.server_slug.filter(|v| !v.trim().is_empty()) {
                    used.push(slug);
                } else if s.id != "local" && !s.id.starts_with("node-") {
                    used.push(s.id);
                }
            }
        }
        used
    }

    /// Persist a canonical name onto our local `"local"` `ServerRecord` and update in-memory state.
    fn apply_local_server_name(
        &self,
        new_slug: &str,
        claimed: bool,
        name_updated_at_ms: i64,
    ) -> Result<(), MeshSyncError> {
        let clean = tmate_domain::sanitize_server_slug(new_slug);
        if clean.is_empty() || tmate_domain::is_reserved_server_name(&clean) {
            return Ok(());
        }
        // Decided inside the write's transaction: of concurrent deliveries of the same rename
        // (a Push racing a Pull) exactly one sees a change and announces it. The rename and its
        // announcement commit together: a retry after a failed write sees the old record
        // (still a change) and announces it then, never a silently lost echo.
        let local_node_id = self.local_node_id.clone();
        let written = self
            .store
            .update_server_with_local_event("local", |current| {
                let mut local_srv = current.unwrap_or_else(|| ServerRecord {
                    id: "local".to_string(),
                    node_id: Some(local_node_id.clone()),
                    source: ServerSource::Local,
                    status: ServerStatus::Online,
                    ..Default::default()
                });
                if name_updated_at_ms > 0 && local_srv.name_updated_at_ms > name_updated_at_ms {
                    return Ok(None);
                }
                let changed = local_srv.server_slug.as_deref() != Some(clean.as_str())
                    || (claimed && !local_srv.server_slug_claimed)
                    || name_updated_at_ms > local_srv.name_updated_at_ms;
                local_srv.server_slug = Some(clean.clone());
                local_srv.display_name = clean.clone();
                local_srv.server_slug_claimed = claimed || local_srv.server_slug_claimed;
                if name_updated_at_ms > local_srv.name_updated_at_ms {
                    local_srv.name_updated_at_ms = name_updated_at_ms;
                }
                let echo = if changed {
                    let wire = sanitize_server_for_wire(local_srv.clone(), true);
                    Some(tmate_storage::LocalCausalEvent {
                        origin_node_id: local_node_id.clone(),
                        entity_type: "server".into(),
                        entity_id: "local".into(),
                        payload_json: serde_json::to_string(&wire)?,
                    })
                } else {
                    None
                };
                Ok(Some((local_srv, echo)))
            })?;
        let Some(local_srv) = written else {
            return Ok(());
        };
        self.set_local_server_slug(clean.clone(), local_srv.server_slug_claimed);
        // Prune only nameless or same-node_id stale MeshPeer ghosts that collide with our
        // canonical local slug. Never remove an Online or distinct-node_id paired peer —
        // real peer name collisions are resolved via the `-2` suffix path.
        let _bindings = self.store.lock_server_bindings();
        {
            for srv in self.store.list_servers()? {
                let is_unpaired_or_same_node = srv.node_id.is_none()
                    || srv.node_id.as_deref() == Some(self.local_node_id.as_str());
                if srv.source == ServerSource::MeshPeer
                    && srv.id != "local"
                    && srv.status != ServerStatus::Online
                    && is_unpaired_or_same_node
                    && (srv.id.eq_ignore_ascii_case(&clean)
                        || srv
                            .server_slug
                            .as_deref()
                            .is_some_and(|s| s.eq_ignore_ascii_case(&clean)))
                {
                    self.store.remove_server(&srv.id)?;
                }
            }
        }
        Ok(())
    }

    /// Return `true` if `srv` refers to this local daemon itself — by `"local"` id,
    /// by `node_id == local_node_id`, or by matching this daemon's claimed canonical
    /// `local_server_slug` when the record cannot be another live/paired peer (i.e.
    /// `node_id` is `None`, or it is Offline/Foreign and neither currently connected
    /// nor already paired in our store).
    fn is_self_server_record(&self, srv: &ServerRecord) -> bool {
        if srv.id == "local" || srv.node_id.as_deref() == Some(self.local_node_id.as_str()) {
            return true;
        }
        if !self.is_local_server_slug_claimed() {
            return false;
        }
        let local_slug = self.local_server_slug();
        if local_slug.is_empty() || local_slug == "local" {
            return false;
        }
        let slug_matches = srv.id.eq_ignore_ascii_case(&local_slug)
            || srv
                .server_slug
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&local_slug));
        if !slug_matches {
            return false;
        }
        match srv.node_id.as_deref() {
            None => true,
            Some(nid) => {
                let inactive = matches!(srv.status, ServerStatus::Offline | ServerStatus::Foreign);
                inactive && !self.is_peer_business_allowed(nid) && !self.is_paired_peer_node(nid)
            }
        }
    }

    /// Returns `true` if `s` represents a paired remote Mesh peer — either a pure `MeshPeer`
    /// or a user-managed `Custom` server that has completed Mesh pairing (`node_id.is_some()`).
    fn is_paired_mesh_record(s: &ServerRecord) -> bool {
        match s.source {
            ServerSource::MeshPeer => true,
            ServerSource::Custom => s.node_id.is_some(),
            ServerSource::Local | ServerSource::SshConfig => false,
        }
    }

    fn known_peer_node_id(&self, peer_addr: &str) -> Option<String> {
        self.store
            .list_servers()
            .ok()?
            .into_iter()
            .find(|s| Self::is_paired_mesh_record(s) && s.mesh_addr.as_deref() == Some(peer_addr))
            .and_then(|s| s.node_id)
    }

    /// Check whether `node_id` belongs to a paired Mesh peer already recorded in our store.
    pub fn is_paired_peer_node(&self, node_id: &str) -> bool {
        self.store
            .list_servers()
            .ok()
            .map(|list| {
                list.into_iter().any(|s| {
                    Self::is_paired_mesh_record(&s) && s.node_id.as_deref() == Some(node_id)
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
        self.send_frame_to_node(peer_addr, None, frame).await
    }

    /// [`Self::send_frame`] pinned to the caller's `expected_node_id` (falling back to the peer
    /// known at `peer_addr` when `None`): the mTLS handshake must prove `expected_node_id` before
    /// the frame is written, whatever peer `peer_addr` now maps to, otherwise this fails with
    /// [`MeshSyncError::is_peer_identity_mismatch`]. Passing `Some("")` (an unknown recipient)
    /// sends nothing and never falls back to the address pin.
    pub async fn send_frame_to_node(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
        frame: &MeshFrame,
    ) -> Result<MeshFrame, MeshSyncError> {
        let pin = match expected_node_id.map(str::trim) {
            Some("") => {
                return Err(MeshSyncError::Transport(
                    tmate_mesh_transport::MeshTransportError::PeerPinMismatch {
                        expected: String::new(),
                    },
                ));
            }
            Some(nid) => Some(nid.to_string()),
            None => self.known_peer_node_id(peer_addr),
        };
        let (reply, _verified) = self.send_frame_with_pin(peer_addr, pin, frame).await?;
        Ok(reply)
    }

    async fn send_frame_with_pin(
        &self,
        peer_addr: &str,
        pin: Option<String>,
        frame: &MeshFrame,
    ) -> Result<(MeshFrame, String), MeshSyncError> {
        if !frame.is_l0_control_frame() {
            let already_compatible = pin
                .as_deref()
                .is_some_and(|nid| self.is_peer_business_allowed(nid));
            if !already_compatible && !self.ensure_peer_hello(peer_addr, pin.as_deref()).await? {
                return Err(MeshSyncError::Rejected(format!(
                    "peer {peer_addr} is incompatible with local protocol v{PROTOCOL_VERSION}"
                )));
            }
        }
        let (reply, verified) = self
            .transport
            .send_and_recv_pinned(peer_addr, pin.as_deref(), frame)
            .await?;
        Self::ensure_verified_pin(pin.as_deref(), &verified)?;
        if !frame.is_l0_control_frame()
            && matches!(reply, MeshFrame::Unsupported { .. })
            && self
                .ensure_peer_hello(peer_addr, pin.as_deref())
                .await
                .unwrap_or(false)
        {
            let (retry_reply, verified) = self
                .transport
                .send_and_recv_pinned(peer_addr, pin.as_deref(), frame)
                .await?;
            Self::ensure_verified_pin(pin.as_deref(), &verified)?;
            return Ok((retry_reply, verified));
        }
        Ok((reply, verified))
    }

    fn ensure_verified_pin(pin: Option<&str>, verified: &str) -> Result<(), MeshSyncError> {
        match pin {
            Some(expected) if expected != verified => Err(MeshSyncError::Transport(
                tmate_mesh_transport::MeshTransportError::PeerPinMismatch {
                    expected: expected.to_string(),
                },
            )),
            _ => Ok(()),
        }
    }

    /// Two-phase variant of [`send_frame`] separating delivery (`ensure_peer_hello` + mTLS
    /// handshake + writing the request frame, bounded by `deliver_timeout`) from waiting for
    /// the peer's reply frame (bounded by `response_timeout`).
    pub async fn send_frame_phased(
        &self,
        peer_addr: &str,
        frame: &MeshFrame,
        deliver_timeout: Duration,
        response_timeout: Duration,
    ) -> Result<MeshFrame, PhasedFrameError> {
        self.send_frame_phased_to_node(peer_addr, None, frame, deliver_timeout, response_timeout)
            .await
    }

    /// [`Self::send_frame_phased`] pinned to `expected_node_id` (falling back to the peer known
    /// at `peer_addr` when `None`), so the frame is only delivered to that proven NodeId.
    pub async fn send_frame_phased_to_node(
        &self,
        peer_addr: &str,
        expected_node_id: Option<&str>,
        frame: &MeshFrame,
        deliver_timeout: Duration,
        response_timeout: Duration,
    ) -> Result<MeshFrame, PhasedFrameError> {
        let deliver_deadline = Instant::now() + deliver_timeout;
        let pin = match expected_node_id.map(str::trim) {
            Some("") => {
                return Err(PhasedFrameError::Other(MeshSyncError::Transport(
                    tmate_mesh_transport::MeshTransportError::PeerPinMismatch {
                        expected: String::new(),
                    },
                )));
            }
            Some(nid) => Some(nid.to_string()),
            None => self.known_peer_node_id(peer_addr),
        };
        if !frame.is_l0_control_frame() {
            let already_compatible = pin
                .as_deref()
                .is_some_and(|nid| self.is_peer_business_allowed(nid));
            if !already_compatible {
                let remaining = deliver_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(PhasedFrameError::DeliveryTimedOut);
                }
                match tokio::time::timeout(
                    remaining,
                    self.ensure_peer_hello(peer_addr, pin.as_deref()),
                )
                .await
                {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) => {
                        return Err(PhasedFrameError::Other(MeshSyncError::Rejected(format!(
                            "peer {peer_addr} is incompatible with local protocol v{PROTOCOL_VERSION}"
                        ))));
                    }
                    Ok(Err(e)) => return Err(PhasedFrameError::Other(e)),
                    Err(_) => return Err(PhasedFrameError::DeliveryTimedOut),
                }
            }
        }
        let remaining = deliver_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PhasedFrameError::DeliveryTimedOut);
        }
        let (reply, _) = self
            .transport
            .send_and_recv_pinned_phased(
                peer_addr,
                pin.as_deref(),
                frame,
                remaining,
                response_timeout,
            )
            .await
            .map_err(PhasedFrameError::from)?;
        if !frame.is_l0_control_frame() && matches!(reply, MeshFrame::Unsupported { .. }) {
            let rehello_ok = tokio::time::timeout(
                deliver_timeout,
                self.ensure_peer_hello(peer_addr, pin.as_deref()),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(false);
            if rehello_ok {
                let (retry_reply, _) = self
                    .transport
                    .send_and_recv_pinned_phased(
                        peer_addr,
                        pin.as_deref(),
                        frame,
                        deliver_timeout,
                        response_timeout,
                    )
                    .await
                    .map_err(PhasedFrameError::from)?;
                return Ok(retry_reply);
            }
        }
        Ok(reply)
    }

    /// Deliver `frame` to `expected_node_id` only over a fresh mTLS stream whose own business
    /// `HelloAck` (epoch, NodeId, not control-only) advertises `required_capability`. The proof
    /// comes from the live process on that very connection — never from a replicated
    /// `ServerRecord`, a pooled stream, or an earlier dial — and an `Unsupported` reply is
    /// returned as-is instead of re-dialing, so a same-certificate rollback to N-1 between
    /// connections can never receive the request.
    pub async fn send_frame_phased_with_live_capability(
        &self,
        peer_addr: &str,
        expected_node_id: &str,
        required_capability: &str,
        frame: &MeshFrame,
        deliver_timeout: Duration,
        response_timeout: Duration,
    ) -> Result<MeshFrame, PhasedFrameError> {
        let expected = expected_node_id.trim();
        if expected.is_empty() {
            return Err(PhasedFrameError::Other(MeshSyncError::Transport(
                tmate_mesh_transport::MeshTransportError::PeerPinMismatch {
                    expected: String::new(),
                },
            )));
        }
        let hello = MeshFrame::Hello {
            epoch: EPOCH,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            node_id: self.local_node_id.clone(),
            server_slug: Some(self.local_server_slug()),
            server_slug_claimed: self.is_local_server_slug_claimed(),
            daemon_version: self.daemon_version.clone(),
            mesh_addr: self.advertised_mesh_addr().unwrap_or_default(),
            control_capabilities: default_control_capabilities(),
            join_token: None,
        };
        let accept = |ack: &MeshFrame| match ack {
            MeshFrame::HelloAck {
                epoch,
                node_id,
                control_only: false,
                control_capabilities,
                ..
            } if *epoch == EPOCH && node_id == expected => {
                if control_capabilities
                    .iter()
                    .any(|c| c == required_capability)
                {
                    Ok(())
                } else {
                    Err(format!(
                        "peer {peer_addr} live process does not advertise `{required_capability}`"
                    ))
                }
            }
            other => Err(format!(
                "peer {peer_addr} did not acknowledge a business Hello as node {expected}: {other:?}"
            )),
        };
        let (reply, verified) = self
            .transport
            .send_after_handshake_phased(
                peer_addr,
                expected,
                &hello,
                accept,
                frame,
                deliver_timeout,
                response_timeout,
            )
            .await?;
        Self::ensure_verified_pin(Some(expected), &verified).map_err(PhasedFrameError::Other)?;
        Ok(reply)
    }

    /// Backfill a missing `node_id` on local `ServerRecord`s matching `peer_addr` using strictly
    /// the mTLS-verified `verified_id`. Skips when `verified_id` is empty or disagrees with the
    /// peer-claimed `claimed_node_id`.
    pub(crate) fn backfill_verified_peer_node_id(
        &self,
        peer_addr: &str,
        claimed_node_id: &str,
        verified_id: &str,
    ) -> usize {
        if verified_id.is_empty() {
            return 0;
        }
        if !claimed_node_id.is_empty() && claimed_node_id != verified_id {
            return 0;
        }
        self.store
            .backfill_server_node_id_by_mesh_addr(peer_addr, verified_id)
            .unwrap_or(0)
    }

    async fn ensure_peer_hello(
        &self,
        peer_addr: &str,
        peer_pin: Option<&str>,
    ) -> Result<bool, MeshSyncError> {
        let hello = MeshFrame::Hello {
            epoch: EPOCH,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            node_id: self.local_node_id.clone(),
            server_slug: Some(self.local_server_slug()),
            server_slug_claimed: self.is_local_server_slug_claimed(),
            daemon_version: self.daemon_version.clone(),
            mesh_addr: self.advertised_mesh_addr().unwrap_or_default(),
            control_capabilities: default_control_capabilities(),
            join_token: None,
        };
        let is_hello_closed_after_mtls = |err: &tmate_mesh_transport::MeshTransportError| match err
        {
            tmate_mesh_transport::MeshTransportError::Protocol(
                tmate_protocol::ProtocolError::Eof,
            ) => true,
            tmate_mesh_transport::MeshTransportError::Protocol(
                tmate_protocol::ProtocolError::Io(io_err),
            ) => matches!(
                io_err.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
            ),
            _ => false,
        };
        let first_attempt = self
            .transport
            .send_and_recv_pinned(peer_addr, peer_pin, &hello)
            .await;
        let (reply, verified_id) = match first_attempt {
            Ok(pair) => pair,
            Err(tmate_mesh_transport::MeshTransportError::PeerPinMismatch { expected }) => {
                // The peer at `peer_addr` is reachable over TLS, but its certificate fingerprint
                // no longer matches our pinned `node_id` (e.g. target was reset `--no-db` to a
                // pre-Epoch-1 0.2.x daemon). Perform a strictly read-only, unpinned L0 Hello
                // probe (no join_token, never trusted, never returns Ok(true)) solely to classify
                // whether the host is now running a Foreign / pre-Epoch-1 daemon.
                let probe_res = self
                    .transport
                    .send_and_recv_pinned(peer_addr, None, &hello)
                    .await;
                let probe_foreign_reason: Option<String> = match probe_res {
                    Ok((MeshFrame::HelloAck { epoch, .. }, _)) if epoch != EPOCH => Some(format!(
                        "unsupported epoch {epoch} after peer identity reset; needs update over SSH"
                    )),
                    Err(ref err) if is_hello_closed_after_mtls(err) => {
                        match self
                            .transport
                            .send_and_recv_pinned(peer_addr, None, &hello)
                            .await
                        {
                            Err(ref second_err) if is_hello_closed_after_mtls(second_err) => {
                                Some("older version (closed connection after mTLS Hello with new identity); needs update over SSH".to_string())
                            }
                            _ => None,
                        }
                    }
                    Err(tmate_mesh_transport::MeshTransportError::Protocol(
                        ref proto_err @ (tmate_protocol::ProtocolError::Serde(_)
                        | tmate_protocol::ProtocolError::VersionMismatch { .. }),
                    )) => Some(format!(
                        "older version ({proto_err}) after peer identity reset; needs update over SSH"
                    )),
                    _ => None,
                };
                if let Some(reason) = probe_foreign_reason {
                    let (sid, dname) = self.resolve_peer_identity(&expected, peer_addr);
                    self.record_incompatible_peer(IncompatiblePeerInfo {
                        server_id: sid,
                        display_name: dname,
                        node_id: expected,
                        mesh_addr: peer_addr.to_string(),
                        protocol_version: 0,
                        min_supported_protocol: 0,
                        app_version: String::new(),
                        reason,
                        detected_at_ms: Utc::now().timestamp_millis(),
                        foreign: true,
                    });
                    return Ok(false);
                }
                return Err(
                    tmate_mesh_transport::MeshTransportError::PeerPinMismatch { expected }.into(),
                );
            }
            Err(ref err) if is_hello_closed_after_mtls(err) => {
                // Pre-Epoch-1 peers (e.g. tmated 0.2.x whose MeshFrame::Hello required
                // `capabilities`) accept mTLS and then close the connection immediately
                // upon failing to decode our Epoch 1 Hello frame. Confirm with one retry
                // so a single transient connection drop is not misclassified as Foreign.
                match self
                    .transport
                    .send_and_recv_pinned(peer_addr, peer_pin, &hello)
                    .await
                {
                    Ok(pair) => pair,
                    Err(ref second_err) if is_hello_closed_after_mtls(second_err) => {
                        let fallback_nid = peer_pin.unwrap_or(peer_addr).to_string();
                        let (sid, dname) = self.resolve_peer_identity(&fallback_nid, peer_addr);
                        self.record_incompatible_peer(IncompatiblePeerInfo {
                            server_id: sid,
                            display_name: dname,
                            node_id: fallback_nid,
                            mesh_addr: peer_addr.to_string(),
                            protocol_version: 0,
                            min_supported_protocol: 0,
                            app_version: String::new(),
                            reason: "older version (closed connection after mTLS Hello); needs update over SSH".to_string(),
                            detected_at_ms: Utc::now().timestamp_millis(),
                            foreign: true,
                        });
                        return Ok(false);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Err(tmate_mesh_transport::MeshTransportError::Protocol(err)) => match &err {
                tmate_protocol::ProtocolError::Serde(_)
                | tmate_protocol::ProtocolError::VersionMismatch { .. } => {
                    // Positive decode / protocol-version failure on Hello -> Foreign peer.
                    let fallback_nid = peer_pin.unwrap_or(peer_addr).to_string();
                    let (sid, dname) = self.resolve_peer_identity(&fallback_nid, peer_addr);
                    self.record_incompatible_peer(IncompatiblePeerInfo {
                        server_id: sid,
                        display_name: dname,
                        node_id: fallback_nid,
                        mesh_addr: peer_addr.to_string(),
                        protocol_version: 0,
                        min_supported_protocol: 0,
                        app_version: String::new(),
                        reason: format!("older version ({err}); needs update over SSH"),
                        detected_at_ms: Utc::now().timestamp_millis(),
                        foreign: true,
                    });
                    return Ok(false);
                }
                _ => {
                    return Err(tmate_mesh_transport::MeshTransportError::Protocol(err).into());
                }
            },
            Err(err) => return Err(err.into()),
        };
        match reply {
            MeshFrame::HelloAck {
                epoch,
                l0_version,
                control_only: false,
                node_id,
                protocol_version,
                min_supported_protocol,
                app_version,
                reason,
                ..
            } => {
                let is_foreign = epoch != EPOCH;
                let l0_ok = !is_foreign && L0_SUPPORTED.contains(&l0_version);
                let compat = classify_compatibility(
                    protocol_version,
                    (min_supported_protocol > 0).then_some(min_supported_protocol),
                    &self.daemon_version,
                    &app_version,
                );
                if is_foreign || !l0_ok || compat == CompatibilityState::Incompatible {
                    let effective_nid = if !node_id.is_empty() {
                        node_id
                    } else {
                        verified_id.clone()
                    };
                    let (sid, dname) = self.resolve_peer_identity(&effective_nid, peer_addr);
                    let detail = if is_foreign {
                        format!(
                            "older version (epoch {epoch}, expected {EPOCH}); needs update over SSH"
                        )
                    } else {
                        reason
                            .unwrap_or_else(|| "incompatible protocol version; needs update".into())
                    };
                    self.record_incompatible_peer(IncompatiblePeerInfo {
                        server_id: sid,
                        display_name: dname,
                        node_id: effective_nid,
                        mesh_addr: peer_addr.to_string(),
                        protocol_version,
                        min_supported_protocol,
                        app_version,
                        reason: detail,
                        detected_at_ms: Utc::now().timestamp_millis(),
                        foreign: is_foreign || !l0_ok,
                    });
                    return Ok(false);
                }
                self.mark_peer_compatible(&node_id);
                if !verified_id.is_empty() && verified_id != node_id {
                    self.mark_peer_compatible(&verified_id);
                }
                // Backfill missing `node_id` on any local ServerRecord matching `peer_addr` using
                // ONLY the mTLS-verified peer identity (never a peer-claimed or mismatched id) via
                // an atomic single-field SQL update so concurrent field updates are never clobbered.
                self.backfill_verified_peer_node_id(peer_addr, &node_id, &verified_id);
                Ok(true)
            }
            MeshFrame::HelloAck {
                epoch,
                l0_supported,
                control_only: true,
                node_id,
                protocol_version,
                min_supported_protocol,
                app_version,
                reason,
                ..
            } => {
                let is_foreign = epoch != EPOCH;
                let l0_ok =
                    !is_foreign && negotiate_l0_version(L0_SUPPORTED, l0_supported).is_some();
                let effective_nid = if !node_id.is_empty() {
                    node_id
                } else {
                    verified_id.clone()
                };
                let (sid, dname) = self.resolve_peer_identity(&effective_nid, peer_addr);
                self.record_incompatible_peer(IncompatiblePeerInfo {
                    server_id: sid,
                    display_name: dname,
                    node_id: effective_nid,
                    mesh_addr: peer_addr.to_string(),
                    protocol_version,
                    min_supported_protocol,
                    app_version,
                    reason: reason.unwrap_or_else(|| {
                        if is_foreign {
                            format!(
                                "older version (epoch {epoch}, expected {EPOCH}); needs update over SSH"
                            )
                        } else if !l0_ok {
                            format!(
                                "no overlapping L0 control version (peer={l0_supported:?}, local={L0_SUPPORTED:?}); needs update over SSH"
                            )
                        } else {
                            "protocol mismatch (control-only)".into()
                        }
                    }),
                    detected_at_ms: Utc::now().timestamp_millis(),
                    foreign: is_foreign || !l0_ok,
                });
                Ok(false)
            }
            MeshFrame::Reject { reason } => {
                let nid = if !verified_id.is_empty() {
                    verified_id
                } else {
                    peer_pin.unwrap_or(peer_addr).to_string()
                };
                let (sid, dname) = self.resolve_peer_identity(&nid, peer_addr);
                self.record_incompatible_peer(IncompatiblePeerInfo {
                    server_id: sid,
                    display_name: dname,
                    node_id: nid,
                    mesh_addr: peer_addr.to_string(),
                    protocol_version: 0,
                    min_supported_protocol: 0,
                    app_version: String::new(),
                    reason: format!("peer rejected Hello ({reason}); needs update over SSH"),
                    detected_at_ms: Utc::now().timestamp_millis(),
                    foreign: true,
                });
                Ok(false)
            }
            _ => {
                let nid = if !verified_id.is_empty() {
                    verified_id
                } else {
                    peer_pin.unwrap_or(peer_addr).to_string()
                };
                let (sid, dname) = self.resolve_peer_identity(&nid, peer_addr);
                self.record_incompatible_peer(IncompatiblePeerInfo {
                    server_id: sid,
                    display_name: dname,
                    node_id: nid,
                    mesh_addr: peer_addr.to_string(),
                    protocol_version: 0,
                    min_supported_protocol: 0,
                    app_version: String::new(),
                    reason: "unexpected Hello response; needs update over SSH".into(),
                    detected_at_ms: Utc::now().timestamp_millis(),
                    foreign: true,
                });
                Ok(false)
            }
        }
    }

    fn resolve_peer_identity(&self, node_id: &str, peer_addr: &str) -> (String, String) {
        if let Ok(servers) = self.store.list_servers()
            && let Some(s) = servers.into_iter().find(|s| {
                (!node_id.is_empty() && s.node_id.as_deref() == Some(node_id))
                    || s.mesh_addr.as_deref() == Some(peer_addr)
            })
        {
            let display = if s.display_name.trim().is_empty() {
                s.id.clone()
            } else {
                s.display_name
            };
            return (s.id, display);
        }
        let fallback = if !node_id.is_empty() {
            node_id.to_string()
        } else {
            peer_addr.to_string()
        };
        (fallback.clone(), fallback)
    }

    /// Handle an incoming peer `MeshFrame` (without TLS peer identity binding; test helper).
    /// Upsert a remote Mesh peer while preserving canonical lowercase `server_id` and any
    /// already-linked SSH alias (`id`, `display_name`, `ssh`, `path_aliases`, `local_venvs`).
    ///
    /// When `authoritative_capabilities` is `false` (i.e. a relayed third-party record),
    /// existing non-empty capabilities are preserved so an N-1 relay cannot strip newer fields
    /// such as `mesh_capabilities`. If no capabilities are stored yet, the relayed record seeds them.
    fn upsert_remote_peer(
        &self,
        peer: ServerRecord,
        authoritative_capabilities: bool,
    ) -> Result<ServerRecord, MeshSyncError> {
        self.upsert_remote_peer_with_reclaim(peer, false, authoritative_capabilities, false)
    }

    /// Re-read a peer row from storage and update ONLY its liveness fields (`status` and
    /// optionally `last_seen_at`), never writing back a stale `ServerRecord` snapshot.
    fn update_peer_liveness(
        &self,
        peer: &ServerRecord,
        status: ServerStatus,
        touch_last_seen: bool,
    ) -> Option<ServerRecord> {
        if self.is_peer_forgotten(peer) {
            return None;
        }
        // A probe of `peer.node_id` must not mark another node that took over `peer.id`.
        self.update_server_if_bound(&peer.id, peer.node_id.as_deref(), |latest| {
            latest.status = status;
            if touch_last_seen {
                latest.last_seen_at = Some(Utc::now());
            }
            true
        })
    }

    /// Re-read server record `id` under [`Store::lock_server_bindings`] and let `update` change
    /// fields of that fresh row, writing it back when `update` returns `true`. When
    /// `expected_node_id` is given, nothing is written unless `id` is still bound to it, so a
    /// read-modify-write prepared against an old binding can never revert or cross a rebind.
    fn update_server_if_bound(
        &self,
        id: &str,
        expected_node_id: Option<&str>,
        update: impl FnOnce(&mut ServerRecord) -> bool,
    ) -> Option<ServerRecord> {
        self.try_update_server_if_bound(id, expected_node_id, update)
            .ok()
            .flatten()
    }

    /// [`Self::update_server_if_bound`] that returns storage errors instead of `None`.
    fn try_update_server_if_bound(
        &self,
        id: &str,
        expected_node_id: Option<&str>,
        update: impl FnOnce(&mut ServerRecord) -> bool,
    ) -> Result<Option<ServerRecord>, MeshSyncError> {
        let _bindings = self.store.lock_server_bindings();
        let Some(mut latest) = self.store.get_server(id)? else {
            return Ok(None);
        };
        if expected_node_id.is_some_and(|nid| latest.node_id.as_deref() != Some(nid)) {
            return Ok(None);
        }
        if update(&mut latest) {
            self.store.upsert_server(&latest)?;
        }
        Ok(Some(latest))
    }

    /// Same as [`upsert_remote_peer`], and when `reclaim_by_id` is `true` (verified one-time
    /// join token bound to `peer.id`), reconciles in-place against an existing record with the
    /// same `id`/`server_slug` even if its `node_id` changed (e.g. after reinstalling a Foreign
    /// server with a fresh DB).
    fn upsert_remote_peer_with_reclaim(
        &self,
        mut peer: ServerRecord,
        reclaim_by_id: bool,
        authoritative_capabilities: bool,
        allow_ssh_bind: bool,
    ) -> Result<ServerRecord, MeshSyncError> {
        peer.id = tmate_domain::normalize_server_id(&peer.id);
        if self.is_self_server_record(&peer) || self.is_peer_forgotten(&peer) {
            return Ok(peer);
        }
        // The binding read below, a possible migration of the old binding, and the final write
        // form one step with respect to mirror writes resolved against these bindings.
        let _bindings = self.store.lock_server_bindings();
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
            // 1.5. Verified token-bound reinstall: reconcile in-place against the original record.
            .or_else(|| {
                if !reclaim_by_id {
                    return None;
                }
                existing_servers.iter().find(|s| {
                    s.id != "local"
                        && (tmate_domain::normalize_server_id(&s.id) == peer.id
                            || s.server_slug
                                .as_deref()
                                .map(tmate_domain::normalize_server_id)
                                .as_deref()
                                == Some(peer.id.as_str()))
                })
            })
            // 2. Otherwise match an unbound SshConfig/Custom entry ONLY during an authenticated
            //    direct mTLS bootstrap/join (`allow_ssh_bind == true`). Never bind an SSH record
            //    to a Mesh identity from gossip/relay/address matching alone.
            .or_else(|| {
                if !allow_ssh_bind {
                    return None;
                }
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
                    .filter(|s| {
                        matches!(s.source, ServerSource::SshConfig | ServerSource::Custom)
                            && s.node_id.is_none()
                    })
                    .filter(|s| {
                        let Some(ep) = s.ssh.as_ref() else {
                            return false;
                        };
                        // Never hijack a Custom server on a non-default SSH port (e.g. a container
                        // on host_ip:2224) via host-only matching.
                        if s.source == ServerSource::Custom && ep.port.unwrap_or(22) != 22 {
                            return false;
                        }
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
            // If a reinstalled server received a new node_id, forget the old Foreign/incompatible
            // node_id so stale isolation entries do not linger.
            if let Some(old_nid) = prev.node_id.as_deref()
                && peer.node_id.as_deref() != Some(old_nid)
            {
                self.forget_incompatible_peer(old_nid);
            }
            // Preserve local SSH / custom alias in `id` so SSH connections & input aliases work.
            peer.id = tmate_domain::normalize_server_id(&prev.id);
            if prev.source == ServerSource::Custom {
                peer.source = ServerSource::Custom;
            }
            if peer.ssh.is_none() {
                peer.ssh = prev.ssh.clone();
            }
            // Preserve an existing reachable Mesh address (e.g. host-mapped 10.238.4.56:19876
            // matching the server's SSH host) when the peer advertises a different internal IP
            // (e.g. Docker bridge 172.18.0.2:9876).
            if let (Some(prev_addr), Some(new_addr)) =
                (prev.mesh_addr.as_deref(), peer.mesh_addr.as_deref())
                && !prev_addr.trim().is_empty()
            {
                let extract_host = |raw: &str| {
                    raw.trim()
                        .parse::<std::net::SocketAddr>()
                        .map(|s| s.ip().to_string())
                        .ok()
                        .or_else(|| {
                            raw.trim()
                                .rsplit_once(':')
                                .map(|(h, _)| h.trim_matches(['[', ']']).to_string())
                        })
                };
                if let (Some(prev_h), Some(new_h)) =
                    (extract_host(prev_addr), extract_host(new_addr))
                    && !prev_h.eq_ignore_ascii_case(&new_h)
                    && prev
                        .ssh
                        .as_ref()
                        .is_some_and(|ep| ep.hostname.trim().eq_ignore_ascii_case(&prev_h))
                {
                    peer.mesh_addr = Some(prev_addr.to_string());
                }
            }
            // Resolve canonical name with LWW rename timestamp, then first-come-first-served.
            if prev.name_updated_at_ms > peer.name_updated_at_ms {
                peer.server_slug = prev.server_slug.clone();
                peer.server_slug_claimed = prev.server_slug_claimed;
                peer.name_updated_at_ms = prev.name_updated_at_ms;
            } else if peer.name_updated_at_ms > prev.name_updated_at_ms {
                // Explicit newer rename wins.
            } else if !peer.server_slug_claimed && prev.server_slug_claimed {
                peer.server_slug = prev.server_slug.clone();
                peer.server_slug_claimed = true;
            } else if peer.server_slug.is_none() {
                peer.server_slug = prev.server_slug.clone();
                peer.server_slug_claimed = prev.server_slug_claimed;
            }
            if let Some(canonical) = peer
                .server_slug
                .as_deref()
                .filter(|s| !s.trim().is_empty() && !s.starts_with("node-"))
            {
                peer.display_name = canonical.to_string();
            } else if !prev.display_name.trim().is_empty() {
                peer.display_name = prev.display_name.clone();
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
            if !authoritative_capabilities && !capabilities_are_empty(&prev.capabilities) {
                peer.capabilities = prev.capabilities.clone();
            }
            if !authoritative_capabilities && peer.extra.is_empty() && !prev.extra.is_empty() {
                peer.extra = prev.extra.clone();
            }
            // Keep `last_seen_at` monotonic: a remote peer's stale gossip payload or historical
            // causal event must never overwrite a newer locally observed liveness timestamp.
            peer.last_seen_at = match (prev.last_seen_at, peer.last_seen_at) {
                (Some(prev_ts), Some(new_ts)) => Some(prev_ts.max(new_ts)),
                (Some(prev_ts), None) => Some(prev_ts),
                (None, new_ts) => new_ts,
            };
        } else if let Some(canonical) = peer
            .server_slug
            .as_deref()
            .filter(|s| !s.trim().is_empty() && !s.starts_with("node-"))
        {
            peer.display_name = canonical.to_string();
        }

        // Freshly written/active peer record is not superseded.
        peer.superseded = false;

        // If `peer.id` is currently bound to a DIFFERENT `node_id` (e.g. container rebuild or a
        // token-bound reinstall reusing the same slug / Custom alias), preserve the old node's
        // record under an unused superseded key instead of silently overwriting it. Mirrors keyed
        // by `peer.id` belong to the old node and move with it, so they neither appear under the
        // new node nor get pruned by its authoritative snapshot, and the old owner's `*_deleted`
        // tombstones still resolve to them. If that move fails, the old binding is kept.
        // A Custom alias is reconciled in place (no extra superseded row) unless the old node
        // still owns mirrors under it. The move and the new active record commit together.
        let mut active_written = false;
        if let Some(new_nid) = peer.node_id.as_deref()
            && peer.id != "local"
            && let Some(mut old) = self.store.get_server(&peer.id)?
            && let Some(old_nid) = old.node_id.clone().filter(|old_nid| old_nid != new_nid)
            && match old.source {
                ServerSource::MeshPeer => true,
                ServerSource::Custom => self.store.server_has_mirrors(&old.id)?,
                _ => false,
            }
        {
            let old_key = old.id.clone();
            old.superseded = true;
            old.status = ServerStatus::Offline;
            if old.source == ServerSource::Custom {
                // The SSH alias stays with the active binding at `old_key`; the preserved record
                // only represents the old node's identity and mirrors.
                old.source = ServerSource::MeshPeer;
                old.ssh = None;
            }
            active_written = self
                .store
                .rekey_server_with_mirrors(&old_key, &old_nid, &old, &peer)?
                .is_some();
        }

        if !active_written {
            self.store.upsert_server(&peer)?;
        }

        // When a canonical `server_slug` is bound to a new `node_id`, mark any older MeshPeer
        // records sharing that slug (with a distinct `node_id`) as `superseded`.
        if let (Some(new_nid), Some(new_slug)) = (
            peer.node_id.as_deref(),
            peer.server_slug
                .as_deref()
                .map(tmate_domain::normalize_server_id)
                .filter(|s| !s.is_empty()),
        ) && peer.id != "local"
        {
            for mut other in self.store.list_servers()? {
                if other.id == "local"
                    || other.id == peer.id
                    || other.source != ServerSource::MeshPeer
                    || other.superseded
                {
                    continue;
                }
                let distinct_node = other
                    .node_id
                    .as_deref()
                    .is_some_and(|oid| !oid.eq_ignore_ascii_case(new_nid));
                let same_slug = other
                    .server_slug
                    .as_deref()
                    .map(tmate_domain::normalize_server_id)
                    .is_some_and(|s| s == new_slug);
                if distinct_node && same_slug {
                    other.superseded = true;
                    self.store.upsert_server(&other)?;
                }
            }
        }

        if let Some(nid) = peer.node_id.as_deref()
            && peer.id != "local"
        {
            self.store.remap_remote_local_entities(nid, &peer.id)?;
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
        self.handle_incoming_authenticated_with_applied(frame, authenticated_peer_node_id)
            .0
    }

    /// Handle an incoming peer `MeshFrame` and also return the count of newly applied inbound
    /// state mutations (`SyncBatch` causal events or `GossipPeers` updates) so `tmated` can
    /// immediately push L1 subscription events without polling. The count is returned even
    /// with an error: a `SyncBatch` refused for one origin still committed the others.
    pub fn handle_incoming_authenticated_with_applied(
        &self,
        frame: MeshFrame,
        authenticated_peer_node_id: Option<&str>,
    ) -> (Result<MeshFrame, MeshSyncError>, usize) {
        let mut applied = 0usize;
        let reply = self.handle_incoming_authenticated_inner(
            frame,
            authenticated_peer_node_id,
            &mut applied,
        );
        (reply, applied)
    }

    fn peer_identity(
        &self,
        authenticated_peer_node_id: Option<&str>,
    ) -> tmate_domain::authz::PeerIdentity {
        let (paired, business_allowed) = match authenticated_peer_node_id {
            Some(auth_id) => (
                self.is_paired_peer_node(auth_id),
                self.is_peer_business_allowed(auth_id),
            ),
            None => (false, false),
        };
        tmate_domain::authz::PeerIdentity::from_mtls(
            authenticated_peer_node_id,
            paired,
            business_allowed,
        )
    }

    fn deny_to_mesh_frame(reason: tmate_domain::authz::DenyReason) -> MeshFrame {
        match reason {
            tmate_domain::authz::DenyReason::ControlOnly { .. } => MeshFrame::Unsupported {
                message: reason.to_string(),
            },
            other => MeshFrame::Reject {
                reason: other.to_string(),
            },
        }
    }

    fn handle_incoming_authenticated_inner(
        &self,
        frame: MeshFrame,
        authenticated_peer_node_id: Option<&str>,
        applied: &mut usize,
    ) -> Result<MeshFrame, MeshSyncError> {
        use tmate_domain::authz::{Action, Decision, ResourceRef, authorize};
        let peer = self.peer_identity(authenticated_peer_node_id);
        match frame {
            MeshFrame::Hello {
                epoch,
                l0_supported,
                protocol_version,
                min_supported_protocol,
                node_id,
                server_slug,
                server_slug_claimed,
                daemon_version,
                mesh_addr,
                control_capabilities: _,
                join_token,
            } => {
                // 1. Verify mTLS identity binding BEFORE touching join tokens or mutating state.
                if let Some(auth_id) = authenticated_peer_node_id
                    && auth_id != node_id
                    && let Decision::Deny(reason) = authorize(
                        &peer,
                        Action::HandshakeHello {
                            claimed_node_id: node_id.clone(),
                            has_valid_join_token: false,
                        },
                        &ResourceRef::local_node(),
                    )
                {
                    return Ok(Self::deny_to_mesh_frame(reason));
                }

                // 2. Validate one-time join token (if provided) and authorize via single chokepoint
                //    BEFORE classifying compatibility or mutating any state.
                let (accepted_join_token, token_desired_slug) = if let Some(tok) = join_token {
                    let mut tokens = self.valid_tokens.lock().expect("tokens lock");
                    let Some(desired) = tokens.remove(&tok) else {
                        return Ok(MeshFrame::Reject {
                            reason: "invalid or expired join token".to_string(),
                        });
                    };
                    (true, desired)
                } else {
                    (false, None)
                };

                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::HandshakeHello {
                        claimed_node_id: node_id.clone(),
                        has_valid_join_token: accepted_join_token,
                    },
                    &ResourceRef::local_node(),
                ) {
                    return Ok(Self::deny_to_mesh_frame(reason));
                }
                let peer_label = server_slug.clone().unwrap_or_else(|| node_id.clone());

                // 3. Classify epoch (Foreign), L0 overlap, and L1/L2/L3 business compatibility.
                let is_foreign = epoch != EPOCH;
                let negotiated_l0 = if is_foreign {
                    None
                } else {
                    negotiate_l0_version(L0_SUPPORTED, l0_supported)
                };
                let compat = classify_compatibility(
                    protocol_version,
                    (min_supported_protocol > 0).then_some(min_supported_protocol),
                    &self.daemon_version,
                    &daemon_version,
                );
                if is_foreign
                    || negotiated_l0.is_none()
                    || compat == CompatibilityState::Incompatible
                {
                    let reason = if is_foreign {
                        format!(
                            "older version (epoch {epoch}, expected {EPOCH}); needs update over SSH"
                        )
                    } else if negotiated_l0.is_none() {
                        format!(
                            "no overlapping L0 control version (peer={l0_supported:?}, local={L0_SUPPORTED:?}); needs update over SSH to {MIN_COMPAT_VERSION}"
                        )
                    } else {
                        format!(
                            "incompatible protocol version {protocol_version} (supported: {MIN_COMPAT_PROTOCOL_VERSION}..={PROTOCOL_VERSION}; peer needs upgrade to {MIN_COMPAT_VERSION})"
                        )
                    };
                    let peer_is_foreign = is_foreign || negotiated_l0.is_none();
                    // Preserve user-configured local name / server_id from servers.toml / SQLite;
                    // a Foreign peer's Hello (which may lack `server_slug`) must never overwrite
                    // the local server name or turn it into `node-...` / `"remote"`.
                    let existing_local = self.store.list_servers().ok().and_then(|servers| {
                        servers.into_iter().find(|s| {
                            s.id != "local"
                                && (s.node_id.as_deref() == Some(node_id.as_str())
                                    || (!mesh_addr.is_empty()
                                        && s.mesh_addr.as_deref() == Some(mesh_addr.as_str()))
                                    || token_desired_slug.as_deref().is_some_and(|slug| {
                                        s.id.eq_ignore_ascii_case(slug)
                                            || s.display_name.eq_ignore_ascii_case(slug)
                                    }))
                        })
                    });
                    let (resolved_server_id, resolved_display_name) =
                        if let Some(ref existing) = existing_local {
                            let dname = if existing.display_name.trim().is_empty() {
                                existing.id.clone()
                            } else {
                                existing.display_name.clone()
                            };
                            (existing.id.clone(), dname)
                        } else if let Some(ref desired) = token_desired_slug {
                            (tmate_domain::normalize_server_id(desired), desired.clone())
                        } else {
                            (
                                tmate_domain::normalize_server_id(&peer_label),
                                peer_label.clone(),
                            )
                        };
                    self.record_incompatible_peer(IncompatiblePeerInfo {
                        node_id: node_id.clone(),
                        server_id: resolved_server_id,
                        display_name: resolved_display_name,
                        mesh_addr: mesh_addr.clone(),
                        protocol_version,
                        min_supported_protocol,
                        app_version: daemon_version.clone(),
                        reason: reason.clone(),
                        detected_at_ms: Utc::now().timestamp_millis(),
                        foreign: peer_is_foreign,
                    });
                    if peer_is_foreign && let Some(existing) = existing_local {
                        let mut changed = false;
                        // Bound to this node, or still unbound (then it binds to it here).
                        let still_matches = |cur: &ServerRecord| {
                            cur.node_id.is_none()
                                || cur.node_id.as_deref() == Some(node_id.as_str())
                        };
                        self.update_server_if_bound(&existing.id, None, |cur| {
                            if !still_matches(cur) {
                                return false;
                            }
                            if cur.status != ServerStatus::Foreign {
                                cur.status = ServerStatus::Foreign;
                                changed = true;
                            }
                            if cur.node_id.is_none() {
                                cur.node_id = Some(node_id.clone());
                                changed = true;
                            }
                            if !daemon_version.is_empty()
                                && cur.daemon_version.as_deref() != Some(daemon_version.as_str())
                            {
                                cur.daemon_version = Some(daemon_version.clone());
                                changed = true;
                            }
                            changed
                        });
                        if changed {
                            *applied += 1;
                        }
                    }
                    // Keep authenticated session open in L0 control-only mode (heartbeat + upgrade).
                    return Ok(MeshFrame::HelloAck {
                        epoch: EPOCH,
                        l0_version: negotiated_l0.unwrap_or(L0_VERSION),
                        l0_supported: L0_SUPPORTED,
                        protocol_version: PROTOCOL_VERSION,
                        min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                        app_version: self.daemon_version.clone(),
                        node_id: self.local_node_id.clone(),
                        control_capabilities: default_control_capabilities(),
                        assigned_server_slug: None,
                        control_only: true,
                        reason: Some(reason),
                    });
                }

                self.forget_incompatible_peer(&node_id);
                let peer_proposed_slug = server_slug
                    .as_deref()
                    .map(tmate_domain::sanitize_server_slug)
                    .filter(|s| !s.is_empty() && !tmate_domain::is_reserved_server_name(s));
                let peer_id = token_desired_slug
                    .clone()
                    .or_else(|| peer_proposed_slug.clone())
                    .unwrap_or_else(|| tmate_domain::normalize_server_id(&peer_label));
                if accepted_join_token {
                    self.unforget_peer(Some(&peer_id), Some(&node_id), Some(&mesh_addr));
                }

                // First-come-first-served canonical name resolution:
                let reclaim_bound_record = accepted_join_token && token_desired_slug.is_some();
                let occupied = self.occupied_server_names(
                    Some(&node_id),
                    Some(&peer_id),
                    reclaim_bound_record,
                );
                let occupied_refs: Vec<&str> = occupied.iter().map(String::as_str).collect();
                let (final_slug, final_claimed, assigned_server_slug) =
                    if server_slug_claimed && let Some(ref claimed_slug) = peer_proposed_slug {
                        let unique = tmate_domain::allocate_unique_server_name(
                            claimed_slug,
                            occupied_refs.iter().copied(),
                        );
                        let pushed = (unique != *claimed_slug).then(|| unique.clone());
                        (unique, true, pushed)
                    } else if let Some(ref desired) = token_desired_slug {
                        let unique = tmate_domain::allocate_unique_server_name(
                            desired,
                            occupied_refs.iter().copied(),
                        );
                        (unique.clone(), true, Some(unique))
                    } else {
                        let base = peer_proposed_slug.as_deref().unwrap_or(&peer_label);
                        let unique = tmate_domain::allocate_unique_server_name(
                            base,
                            occupied_refs.iter().copied(),
                        );
                        let pushed = (peer_proposed_slug.as_deref() != Some(unique.as_str())
                            || accepted_join_token)
                            .then(|| unique.clone());
                        (unique, accepted_join_token || server_slug_claimed, pushed)
                    };

                let final_peer_id = if token_desired_slug.is_some() {
                    peer_id
                } else {
                    final_slug.clone()
                };
                let prev_peer = self.store.list_servers().ok().and_then(|list| {
                    list.into_iter().find(|s| {
                        s.id != "local"
                            && (s.node_id.as_deref() == Some(node_id.as_str())
                                || s.id == final_peer_id)
                    })
                });
                let existing_caps = prev_peer
                    .as_ref()
                    .map(|s| s.capabilities.clone())
                    .unwrap_or_default();
                let existing_extra = prev_peer
                    .as_ref()
                    .map(|s| s.extra.clone())
                    .unwrap_or_default();
                let peer = ServerRecord {
                    id: final_peer_id,
                    node_id: Some(node_id.clone()),
                    server_slug: Some(final_slug.clone()),
                    server_slug_claimed: final_claimed,
                    name_updated_at_ms: 0,
                    display_name: final_slug,
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    ssh: None,
                    mesh_addr: Some(mesh_addr),
                    daemon_version: Some(daemon_version),
                    default_workspace_root: None,
                    capabilities: existing_caps,
                    path_aliases: Vec::new(),
                    local_venvs: Vec::new(),
                    last_seen_at: Some(Utc::now()),
                    is_local_alias: false,
                    superseded: false,
                    extra: existing_extra,
                };
                // Direct authenticated Hello proves the peer is genuinely back online;
                // clear any local removal tombstone for this peer.
                self.unforget_peer(Some(&peer.id), Some(&node_id), peer.mesh_addr.as_deref());
                let allow_ssh_bind = accepted_join_token || reclaim_bound_record;
                let peer = self.upsert_remote_peer_with_reclaim(
                    peer,
                    reclaim_bound_record,
                    false,
                    allow_ssh_bind,
                )?;
                self.forget_incompatible_peer_matching(
                    Some(&peer.id),
                    Some(&node_id),
                    peer.mesh_addr.as_deref(),
                );
                if compat == CompatibilityState::CompatibleUpgradeAvailable {
                    self.queue_upgrade_candidate(peer.id.clone());
                }
                if prev_peer
                    .as_ref()
                    .is_none_or(|old| server_replicated_fields_differ(old, &peer))
                {
                    let wire_peer = sanitize_server_for_wire(peer.clone(), false);
                    let _ = self.store.append_local_causal_event(
                        &self.local_node_id,
                        "server",
                        &wire_peer.id,
                        &serde_json::to_string(&wire_peer).unwrap_or_default(),
                    );
                }

                self.mark_peer_compatible(&node_id);

                Ok(MeshFrame::HelloAck {
                    epoch: EPOCH,
                    l0_version: negotiated_l0.unwrap_or(L0_VERSION),
                    l0_supported: L0_SUPPORTED,
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    app_version: self.daemon_version.clone(),
                    node_id: self.local_node_id.clone(),
                    control_capabilities: tmate_protocol::default_mesh_control_capabilities(),
                    assigned_server_slug,
                    control_only: false,
                    reason: None,
                })
            }
            MeshFrame::ExchangeState {
                node_id,
                capabilities,
                ..
            } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::SyncPull {
                        kind: "ExchangeState",
                        claimed_node_id: Some(node_id.clone()),
                    },
                    &ResourceRef::Server {
                        node_id: node_id.clone(),
                    },
                ) {
                    return Ok(Self::deny_to_mesh_frame(reason));
                }
                if let Ok(list) = self.store.list_servers()
                    && let Some(existing) = list
                        .into_iter()
                        .find(|s| s.node_id.as_deref() == Some(node_id.as_str()))
                {
                    let capabilities = *capabilities;
                    self.update_server_if_bound(&existing.id, Some(node_id.as_str()), |cur| {
                        cur.capabilities = capabilities;
                        cur.last_seen_at = Some(Utc::now());
                        true
                    });
                }
                let peers = self.exportable_mesh_peers()?;
                let vv = self.store.version_vector()?;
                Ok(MeshFrame::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    app_version: self.daemon_version.clone(),
                    node_id: self.local_node_id.clone(),
                    assigned_server_slug: None,
                    peers,
                    version_vector: vv,
                })
            }
            MeshFrame::GossipPeers { peers } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::SyncPush("GossipPeers"),
                    &ResourceRef::local_node(),
                ) {
                    return Ok(Self::deny_to_mesh_frame(reason));
                }
                for mut peer in peers {
                    if peer.node_id.as_deref() == Some(self.local_node_id.as_str()) {
                        if peer.server_slug_claimed
                            && let Some(slug) = peer.server_slug.as_deref()
                            && !slug.trim().is_empty()
                        {
                            let before_slug = self
                                .store
                                .get_server("local")
                                .ok()
                                .flatten()
                                .and_then(|s| s.server_slug);
                            let _ =
                                self.apply_local_server_name(slug, true, peer.name_updated_at_ms);
                            let after_slug = self
                                .store
                                .get_server("local")
                                .ok()
                                .flatten()
                                .and_then(|s| s.server_slug);
                            if after_slug != before_slug {
                                *applied += 1;
                            }
                        }
                        continue;
                    }
                    if self.is_self_server_record(&peer) || self.is_peer_forgotten(&peer) {
                        continue;
                    }
                    let is_sender_self = authenticated_peer_node_id.is_some()
                        && peer.node_id.as_deref() == authenticated_peer_node_id;
                    peer = sanitize_server_for_wire(peer, is_sender_self);
                    let prev = peer
                        .node_id
                        .as_deref()
                        .and_then(|nid| {
                            self.store
                                .list_servers()
                                .ok()?
                                .into_iter()
                                .find(|s| s.node_id.as_deref() == Some(nid))
                        })
                        .or_else(|| self.store.get_server(&peer.id).ok().flatten());
                    if is_sender_self {
                        // Direct mTLS proof of liveness: refresh both status and last_seen_at
                        // locally rather than trusting the sender's potentially stale local DB timestamp.
                        self.unforget_peer(
                            Some(&peer.id),
                            peer.node_id.as_deref(),
                            peer.mesh_addr.as_deref(),
                        );
                        peer.status = ServerStatus::Online;
                        peer.last_seen_at = Some(Utc::now());
                    } else {
                        // Self-authority & tombstone guard: third-party relays may only seed a
                        // peer we do not have yet, and must NEVER overwrite an existing record
                        // or resurrect a tombstoned one.
                        if prev.is_some()
                            || self
                                .store
                                .latest_server_tombstone_hlc(&peer.id, peer.node_id.as_deref())
                                .ok()
                                .flatten()
                                .is_some()
                        {
                            continue;
                        }
                    }
                    let resolved = self.upsert_remote_peer(peer, is_sender_self)?;
                    let changed = match prev {
                        None => true,
                        Some(ref old) => {
                            old.display_name != resolved.display_name
                                || old.server_slug != resolved.server_slug
                                || old.mesh_addr != resolved.mesh_addr
                                || old.status != resolved.status
                                || old.daemon_version != resolved.daemon_version
                                || old.capabilities != resolved.capabilities
                        }
                    };
                    if changed {
                        *applied += 1;
                    }
                }
                Ok(MeshFrame::GossipPeers {
                    peers: self.exportable_mesh_peers()?,
                })
            }
            MeshFrame::SyncRequest { version_vector } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::SyncPull {
                        kind: "SyncRequest",
                        claimed_node_id: None,
                    },
                    &ResourceRef::local_node(),
                ) {
                    return Ok(Self::deny_to_mesh_frame(reason));
                }
                // One bounded chunk per request: the requester's vector advances and its next
                // round asks for the rest, so a large log never exceeds one frame.
                // The reply is the delivery: the requester's next vector shows what it applied.
                let requester = authenticated_peer_node_id.unwrap_or_default();
                let chunk = self.sync_slots.missing_chunk(
                    &self.store,
                    Direction::Pull,
                    requester,
                    &version_vector,
                )?;
                self.sync_slots
                    .delivered(Direction::Pull, requester, &chunk);
                Ok(MeshFrame::SyncBatch {
                    events: chunk.events,
                })
            }
            MeshFrame::SyncBatch { events } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::SyncPush("SyncBatch"),
                    &ResourceRef::local_node(),
                ) {
                    return Ok(Self::deny_to_mesh_frame(reason));
                }
                let (committed, result) = self.apply_causal_batch_counted(&events);
                *applied += committed;
                result?;
                Ok(MeshFrame::Heartbeat {
                    node_id: self.local_node_id.clone(),
                    timestamp: Utc::now(),
                })
            }
            MeshFrame::Heartbeat { .. } => {
                if let Decision::Deny(reason) = authorize(
                    &peer,
                    Action::Heartbeat {
                        claimed_node_id: None,
                    },
                    &ResourceRef::local_node(),
                ) {
                    return Ok(Self::deny_to_mesh_frame(reason));
                }
                if let Some(auth_id) = authenticated_peer_node_id
                    && let Ok(list) = self.store.list_servers()
                    && let Some(existing) = list
                        .into_iter()
                        .find(|s| s.id != "local" && s.node_id.as_deref() == Some(auth_id))
                    && existing.status == ServerStatus::Online
                {
                    let _ = self.update_peer_liveness(&existing, ServerStatus::Online, true);
                }
                Ok(MeshFrame::Heartbeat {
                    node_id: self.local_node_id.clone(),
                    timestamp: Utc::now(),
                })
            }
            MeshFrame::HelloAck { .. }
            | MeshFrame::Welcome { .. }
            | MeshFrame::Reject { .. }
            | MeshFrame::Unsupported { .. }
            | MeshFrame::ForwardRequest { .. }
            | MeshFrame::ForwardResponse { .. }
            | MeshFrame::WorkspaceFilesChanged { .. }
            | MeshFrame::DispatchUpdated { .. }
            | MeshFrame::SyncUserSettings { .. }
            | MeshFrame::SyncDynamicVars { .. }
            | MeshFrame::SshAgentRelay { .. }
            | MeshFrame::SshAgentRelayResult { .. }
            | MeshFrame::SshAgentClose { .. }
            | MeshFrame::ControlUpgrade { .. }
            | MeshFrame::ControlUpgradeAck { .. }
            | MeshFrame::ControlRestart { .. }
            | MeshFrame::ControlRestartAck { .. }
            | MeshFrame::ControlUpgradeStatus { .. }
            | MeshFrame::ControlUpgradeStatusAck { .. }
            | MeshFrame::ControlRollback { .. }
            | MeshFrame::ControlRollbackAck { .. }
            | MeshFrame::ControlDiagnostics { .. }
            | MeshFrame::ControlDiagnosticsAck { .. }
            | MeshFrame::StageBinaryChunk { .. }
            | MeshFrame::StageBinaryChunkAck { .. }
            | MeshFrame::CommitBinaryUpgrade { .. }
            | MeshFrame::CommitBinaryUpgradeAck { .. }
            | MeshFrame::ListArtifacts { .. }
            | MeshFrame::ListArtifactsAck { .. }
            | MeshFrame::FetchArtifactChunk { .. }
            | MeshFrame::FetchArtifactChunkAck { .. }
            | MeshFrame::StageUpgrade { .. }
            | MeshFrame::StageUpgradeAck { .. }
            | MeshFrame::ActivateUpgrade { .. }
            | MeshFrame::ActivateUpgradeAck { .. } => Ok(MeshFrame::Heartbeat {
                node_id: self.local_node_id.clone(),
                timestamp: Utc::now(),
            }),
            MeshFrame::Unknown => Ok(MeshFrame::Unsupported {
                message: "unsupported mesh frame type".into(),
            }),
        }
    }

    fn exportable_mesh_peers(&self) -> Result<Vec<ServerRecord>, MeshSyncError> {
        let local_slug = self.local_server_slug();
        let local_claimed = self.is_local_server_slug_claimed();
        let mut out = Vec::new();
        for mut srv in self.store.list_servers()? {
            match srv.source {
                ServerSource::Local => {
                    srv.id = local_slug.clone();
                    srv.display_name = local_slug.clone();
                    srv.server_slug = Some(local_slug.clone());
                    srv.server_slug_claimed = local_claimed || srv.server_slug_claimed;
                    srv.mesh_addr = self.advertised_mesh_addr();
                    srv.status = ServerStatus::Online;
                    srv.last_seen_at = Some(Utc::now());
                    out.push(sanitize_server_for_wire(srv, true));
                }
                ServerSource::MeshPeer => out.push(sanitize_server_for_wire(srv, false)),
                ServerSource::Custom if srv.node_id.is_some() => {
                    out.push(sanitize_server_for_wire(srv, false));
                }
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
        let local_slug = self.local_server_slug();
        let local_claimed = self.is_local_server_slug_claimed();
        let hello = MeshFrame::Hello {
            epoch: EPOCH,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            node_id: self.local_node_id.clone(),
            server_slug: Some(local_slug),
            server_slug_claimed: local_claimed,
            daemon_version: self.daemon_version.clone(),
            mesh_addr: self.advertised_mesh_addr().unwrap_or_default(),
            control_capabilities: default_control_capabilities(),
            join_token: Some(token.to_string()),
        };

        let (reply, verified_peer_node_id) = self
            .transport
            .send_and_recv_pinned(peer_addr, None, &hello)
            .await?;
        let (compat, assigned_server_slug) = match reply {
            MeshFrame::HelloAck {
                epoch,
                l0_supported,
                protocol_version,
                min_supported_protocol,
                app_version,
                node_id,
                assigned_server_slug,
                control_only,
                reason,
                ..
            } => {
                if node_id != verified_peer_node_id {
                    return Err(MeshSyncError::Rejected(format!(
                        "mTLS server certificate identity '{verified_peer_node_id}' does not match HelloAck node_id '{node_id}'"
                    )));
                }
                let is_foreign = epoch != EPOCH;
                let l0_ok =
                    !is_foreign && negotiate_l0_version(L0_SUPPORTED, l0_supported).is_some();
                let compat = classify_compatibility(
                    protocol_version,
                    (min_supported_protocol > 0).then_some(min_supported_protocol),
                    &self.daemon_version,
                    &app_version,
                );
                if is_foreign
                    || control_only
                    || !l0_ok
                    || compat == CompatibilityState::Incompatible
                {
                    let msg = if is_foreign {
                        format!(
                            "older version (epoch {epoch}, expected {EPOCH}); needs update over SSH"
                        )
                    } else {
                        reason.unwrap_or_else(|| {
                            format!(
                                "incompatible peer protocol version {protocol_version} (supported: {MIN_COMPAT_PROTOCOL_VERSION}..={PROTOCOL_VERSION}; peer needs upgrade to {MIN_COMPAT_VERSION})"
                            )
                        })
                    };
                    self.record_incompatible_peer(IncompatiblePeerInfo {
                        node_id: verified_peer_node_id.clone(),
                        server_id: verified_peer_node_id.clone(),
                        display_name: peer_addr.to_string(),
                        mesh_addr: peer_addr.to_string(),
                        protocol_version,
                        min_supported_protocol,
                        app_version,
                        reason: msg.clone(),
                        detected_at_ms: Utc::now().timestamp_millis(),
                        foreign: is_foreign || !l0_ok,
                    });
                    return Err(MeshSyncError::Rejected(msg));
                }
                self.mark_peer_compatible(&node_id);
                (compat, assigned_server_slug)
            }
            MeshFrame::Reject { reason } => return Err(MeshSyncError::Rejected(reason)),
            other => {
                return Err(MeshSyncError::Rejected(format!(
                    "unexpected response to Hello: {other:?}"
                )));
            }
        };

        self.forget_incompatible_peer(&verified_peer_node_id);
        self.unforget_peer(None, Some(&verified_peer_node_id), Some(peer_addr));
        if let Some(assigned) = assigned_server_slug
            .as_deref()
            .map(tmate_domain::sanitize_server_slug)
            .filter(|s| !s.is_empty() && !tmate_domain::is_reserved_server_name(s))
        {
            let _ = self.apply_local_server_name(&assigned, true, 0);
        }

        // Post-handshake L1/L2 business state exchange (capabilities + peers + version vector).
        let local_vv: VersionVector = self.store.version_vector()?;
        let (welcome_reply, _) = self
            .transport
            .send_and_recv_pinned(
                peer_addr,
                Some(&verified_peer_node_id),
                &MeshFrame::ExchangeState {
                    node_id: self.local_node_id.clone(),
                    capabilities: Box::new(local_caps),
                    version_vector: local_vv.clone(),
                },
            )
            .await?;

        match welcome_reply {
            MeshFrame::Welcome { peers, .. } => {
                let mut merged = 0usize;
                let mut direct_peer_id: Option<String> = None;
                for mut p in peers {
                    if self.is_self_server_record(&p) {
                        continue;
                    }
                    let is_direct_peer =
                        p.node_id.as_deref() == Some(verified_peer_node_id.as_str());
                    p = sanitize_server_for_wire(p, is_direct_peer);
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
                        p.status = ServerStatus::Online;
                        p.last_seen_at = Some(Utc::now());
                    } else {
                        let exists_locally = p
                            .node_id
                            .as_deref()
                            .and_then(|nid| {
                                self.store
                                    .list_servers()
                                    .ok()?
                                    .into_iter()
                                    .find(|s| s.node_id.as_deref() == Some(nid))
                            })
                            .or_else(|| self.store.get_server(&p.id).ok().flatten())
                            .is_some();
                        if exists_locally
                            || self
                                .store
                                .latest_server_tombstone_hlc(&p.id, p.node_id.as_deref())
                                .ok()
                                .flatten()
                                .is_some()
                        {
                            continue;
                        }
                    }
                    let upserted = self.upsert_remote_peer_with_reclaim(
                        p,
                        false,
                        is_direct_peer,
                        is_direct_peer,
                    )?;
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
                        foreign: true,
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
                Self::is_paired_mesh_record(s)
                    && s.mesh_addr
                        .as_deref()
                        .map(|a| !a.trim().is_empty())
                        .unwrap_or(false)
                    && s.node_id.as_deref() != Some(self.local_node_id.as_str())
                    && !self.is_peer_forgotten(s)
            })
            .collect();

        if !force_all {
            peers.retain(|p| {
                // Never spam periodic reconnects against Foreign (pre-Epoch-1 / unsupported-epoch)
                // peers; they require explicit SSH reinstall (or explicit SyncMeshNow).
                if p.status == ServerStatus::Foreign
                    || self.is_peer_foreign(&p.id, p.node_id.as_deref(), p.mesh_addr.as_deref())
                {
                    return false;
                }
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
                summary.peers_foreign += part.peers_foreign;
                summary.status_changed |= part.status_changed;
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
                summary.peers_foreign += part.peers_foreign;
                summary.status_changed |= part.status_changed;
                summary.events_pulled += part.events_pulled;
                summary.events_pushed += part.events_pushed;
            }
        }

        Ok(summary)
    }

    async fn sync_one_peer(
        &self,
        peer: ServerRecord,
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

        // 0. L0 compatibility gate: every peer must complete a compatible Hello/HelloAck
        //    in THIS daemon process lifetime before receiving any L1/L2 frame or being
        //    marked Online (prevents legacy v0.2.x peers that answer GossipPeers from
        //    bypassing protocol classification).
        //    Already-flagged incompatible peers are re-probed with Hello ONLY (no L1/L2
        //    or GossipPeers) on the offline backoff schedule so peers upgraded via SSH
        //    recover automatically without restarting our daemon.
        let was_incompatible = self.is_peer_incompatible(&peer.id, peer_pin.as_deref());
        let already_compatible = !was_incompatible
            && peer_pin
                .as_deref()
                .is_some_and(|nid| self.is_peer_business_allowed(nid));
        if !already_compatible {
            match tokio::time::timeout(
                PEER_PROBE_TIMEOUT,
                self.ensure_peer_hello(&peer_addr, peer_pin.as_deref()),
            )
            .await
            {
                Ok(Ok(true)) => {
                    if was_incompatible {
                        self.forget_incompatible_peer(&peer.id);
                        if let Some(nid) = peer_pin.as_deref() {
                            self.forget_incompatible_peer(nid);
                        }
                        self.record_peer_success(&peer_addr);
                    }
                }
                Ok(Ok(false)) => {
                    let is_foreign = self.is_peer_foreign(
                        &peer.id,
                        peer_pin.as_deref(),
                        Some(peer_addr.as_str()),
                    );
                    if is_foreign {
                        if peer.status != ServerStatus::Foreign
                            && self
                                .update_peer_liveness(&peer, ServerStatus::Foreign, false)
                                .is_some()
                        {
                            summary.status_changed = true;
                        }
                        summary.peers_foreign = 1;
                    } else {
                        self.record_peer_failure(&peer_addr);
                        if peer.status != ServerStatus::Offline
                            && self
                                .update_peer_liveness(&peer, ServerStatus::Offline, false)
                                .is_some()
                        {
                            summary.status_changed = true;
                        }
                        summary.peers_offline = 1;
                    }
                    return summary;
                }
                Ok(Err(_)) | Err(_) => {
                    self.record_peer_failure(&peer_addr);
                    if peer.status != ServerStatus::Offline
                        && self
                            .update_peer_liveness(&peer, ServerStatus::Offline, false)
                            .is_some()
                    {
                        summary.status_changed = true;
                    }
                    summary.peers_offline = 1;
                    return summary;
                }
            }
        }

        // 1. Gossip membership & heartbeat liveness probe (pinned mTLS, pooled keep-alive!).
        //    If the remote restarted and hasn't seen our Hello in this process lifetime, re-send
        //    Hello once and retry GossipPeers.
        let mut gossip_res = tokio::time::timeout(
            PEER_PROBE_TIMEOUT,
            self.transport.send_and_recv_pinned(
                &peer_addr,
                peer_pin.as_deref(),
                &MeshFrame::GossipPeers {
                    peers: exportable.clone(),
                },
            ),
        )
        .await;
        if let Ok(Ok((MeshFrame::Unsupported { .. }, _))) = &gossip_res
            && let Ok(Ok(true)) = tokio::time::timeout(
                PEER_PROBE_TIMEOUT,
                self.ensure_peer_hello(&peer_addr, peer_pin.as_deref()),
            )
            .await
        {
            gossip_res = tokio::time::timeout(
                PEER_PROBE_TIMEOUT,
                self.transport.send_and_recv_pinned(
                    &peer_addr,
                    peer_pin.as_deref(),
                    &MeshFrame::GossipPeers { peers: exportable },
                ),
            )
            .await;
        }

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
                    if self.is_self_server_record(&rp) {
                        continue;
                    }
                    let is_direct_peer =
                        peer.node_id.is_some() && rp.node_id.as_deref() == peer.node_id.as_deref();
                    rp = sanitize_server_for_wire(rp, is_direct_peer);
                    if rp.id == peer.id && rp.mesh_addr.is_none() {
                        rp.mesh_addr = Some(peer_addr.clone());
                    }
                    if is_direct_peer {
                        rp.status = ServerStatus::Online;
                        rp.last_seen_at = Some(Utc::now());
                    } else {
                        let exists_locally = rp
                            .node_id
                            .as_deref()
                            .and_then(|nid| {
                                self.store
                                    .list_servers()
                                    .ok()?
                                    .into_iter()
                                    .find(|s| s.node_id.as_deref() == Some(nid))
                            })
                            .or_else(|| self.store.get_server(&rp.id).ok().flatten())
                            .is_some();
                        if exists_locally
                            || self
                                .store
                                .latest_server_tombstone_hlc(&rp.id, rp.node_id.as_deref())
                                .ok()
                                .flatten()
                                .is_some()
                        {
                            continue;
                        }
                    }
                    let _ = self.upsert_remote_peer(rp, is_direct_peer);
                }
                let latest = self.update_peer_liveness(&peer, ServerStatus::Online, true);
                if peer.status != ServerStatus::Online
                    || latest.as_ref().is_some_and(|cur| {
                        cur.capabilities != peer.capabilities
                            || cur.daemon_version != peer.daemon_version
                    })
                {
                    summary.status_changed = true;
                }
                summary.peers_online = 1;

                // 2. Pull missing causal events from peer (bounded chunks; a chunk cut at the
                //    budget is followed by another pull in this round).
                for _ in 0..MAX_SYNC_CHUNKS_PER_ROUND {
                    let Ok(local_vv) = self.store.version_vector() else {
                        break;
                    };
                    let Ok(Ok((MeshFrame::SyncBatch { events }, _))) = tokio::time::timeout(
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
                    else {
                        break;
                    };
                    let (applied, result) = self.apply_causal_batch_counted(&events);
                    summary.events_pulled += applied;
                    if result.is_err() {
                        break;
                    }
                    if applied == 0 || !chunk_may_be_truncated(&events) {
                        break;
                    }
                }

                // 3. Push our missing local causal events to peer (incremental via `peer_vvs`),
                //    in bounded chunks; a chunk that gets no reply stops the round for a retry.
                // Each chunk is read up to the budget from the vector the peer acknowledged so
                // far, so a large backlog is never held in memory whole.
                //
                // A refused chunk (the peer failed to store one of its origins and kept the
                // others, or not) acknowledges nothing, so `peer_vvs` stays put and no seq is
                // skipped. Resending the same mixed chunk would stall every origin behind the
                // failing one, so the round goes on origin by origin: each acknowledged lane
                // moves its own vector entry, and a refused lane only moves the round-robin
                // past it (it is retried next round).
                let mut by_lane = false;
                let mut refused_lanes: HashSet<String> = HashSet::new();
                for _ in 0..MAX_SYNC_CHUNKS_PER_ROUND {
                    let peer_vv = self
                        .peer_vvs
                        .lock()
                        .expect("peer_vvs lock")
                        .get(&peer_addr)
                        .cloned()
                        .unwrap_or_default();
                    let cursor_key = peer_pin.as_deref().unwrap_or(&peer_addr);
                    let read = if by_lane {
                        SyncSlots::missing_lane_chunk
                    } else {
                        SyncSlots::missing_chunk
                    };
                    let Ok(mut chunk) = read(
                        &self.sync_slots,
                        &self.store,
                        Direction::Push,
                        cursor_key,
                        &peer_vv,
                    ) else {
                        break;
                    };
                    if chunk.events.is_empty() {
                        if chunk.complete {
                            break;
                        }
                        // Only a refused slot was read: nothing to send, move past it.
                        self.sync_slots
                            .delivered(Direction::Push, cursor_key, &chunk);
                        continue;
                    }
                    let lane = chunk.events[0].origin_node_id.clone();
                    if by_lane && refused_lanes.contains(&lane) {
                        // Every lagging lane had its turn this round.
                        break;
                    }
                    let frame = MeshFrame::SyncBatch {
                        events: std::mem::take(&mut chunk.events),
                    };
                    let Ok(Ok((reply, _))) = tokio::time::timeout(
                        PEER_PROBE_TIMEOUT,
                        self.transport.send_and_recv_pinned(
                            &peer_addr,
                            peer_pin.as_deref(),
                            &frame,
                        ),
                    )
                    .await
                    else {
                        break;
                    };
                    let MeshFrame::SyncBatch { events } = frame else {
                        unreachable!("built as SyncBatch above");
                    };
                    if !self.record_push_ack(&peer_addr, &reply, &events) {
                        let one_lane = events.iter().all(|ev| ev.origin_node_id == lane);
                        if !by_lane && !one_lane {
                            // Retry the same start, one lane at a time.
                            by_lane = true;
                            continue;
                        }
                        by_lane = true;
                        refused_lanes.insert(lane);
                        self.sync_slots
                            .delivered(Direction::Push, cursor_key, &chunk);
                        continue;
                    }
                    self.sync_slots
                        .delivered(Direction::Push, cursor_key, &chunk);
                    summary.events_pushed += events.len();
                    if chunk.complete {
                        break;
                    }
                }
            }
            Ok(Ok(_)) => {
                self.record_peer_success(&peer_addr);
                if peer.status != ServerStatus::Online {
                    summary.status_changed = true;
                }
                let _ = self.update_peer_liveness(&peer, ServerStatus::Online, true);
                summary.peers_online = 1;
            }
            Ok(Err(_)) | Err(_) => {
                // If an already-compatible peer failed GossipPeers (e.g. target was reset to
                // pre-Epoch-1 0.2.4 with the same or a new node_id), re-run the L0 Hello gate
                // once so we classify it as Foreign instead of leaving it merely Offline.
                if already_compatible
                    && let Ok(Ok(false)) = tokio::time::timeout(
                        PEER_PROBE_TIMEOUT,
                        self.ensure_peer_hello(&peer_addr, peer_pin.as_deref()),
                    )
                    .await
                    && self.is_peer_foreign(&peer.id, peer_pin.as_deref(), Some(peer_addr.as_str()))
                {
                    if peer.status != ServerStatus::Foreign
                        && self
                            .update_peer_liveness(&peer, ServerStatus::Foreign, false)
                            .is_some()
                    {
                        summary.status_changed = true;
                    }
                    summary.peers_foreign = 1;
                    return summary;
                }
                self.record_peer_failure(&peer_addr);
                if peer.status != ServerStatus::Offline
                    && self
                        .update_peer_liveness(&peer, ServerStatus::Offline, false)
                        .is_some()
                {
                    summary.status_changed = true;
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

    /// Local mirror key for an owner-authored workspace/pane `server_id`. Owners key their own
    /// records as `"local"` or by their NodeId; both map to the local server record id so mirrors
    /// match what `apply_authoritative_peer_panes` / `_workspaces` write on reconnect.
    fn mirror_server_id(&self, record_server_id: &str, origin_node_id: &str) -> Option<String> {
        if record_server_id == "local" {
            return Some(
                self.resolve_origin_server_id(origin_node_id)
                    .unwrap_or_else(|| origin_node_id.to_string()),
            );
        }
        if record_server_id == origin_node_id {
            return self.resolve_origin_server_id(origin_node_id);
        }
        None
    }

    fn is_origin_owner(&self, origin_node_id: &str, owning_server_id: &str) -> bool {
        let origin_alias = (origin_node_id != self.local_node_id)
            .then(|| self.resolve_origin_server_id(origin_node_id))
            .flatten();
        self.is_origin_owner_given_alias(origin_node_id, origin_alias.as_deref(), owning_server_id)
    }

    /// Store-free ownership check; `origin_alias` is the origin's pre-resolved local server slug.
    fn is_origin_owner_given_alias(
        &self,
        origin_node_id: &str,
        origin_alias: Option<&str>,
        owning_server_id: &str,
    ) -> bool {
        if origin_node_id == self.local_node_id {
            owning_server_id == "local" || owning_server_id == self.local_node_id
        } else {
            if owning_server_id == "local" || owning_server_id == self.local_node_id {
                return false;
            }
            owning_server_id == origin_node_id || origin_alias == Some(owning_server_id)
        }
    }

    /// Merge one replicated approval event into the local card. Protection follows the local
    /// copy: an owner-routed card is decided and updated only by its owner (never by an N-1
    /// peer's local fallback), and its routing can never be reassigned. Returns whether the
    /// local card changed.
    fn materialize_approval_event(&self, ev: &CausalEvent) -> bool {
        let Ok(apr) = serde_json::from_str::<ApprovalItem>(&ev.payload_json) else {
            return false;
        };
        // Resolve the origin alias before the merge holds the store lock.
        let origin_alias = self.remote_origin_alias(&ev.origin_node_id);
        self.store
            .merge_replicated_approval(&apr, |sid| {
                self.is_origin_owner_given_alias(&ev.origin_node_id, origin_alias.as_deref(), sid)
            })
            .ok()
            .flatten()
            .is_some()
    }

    /// Idempotently re-merge every stored approval event from other nodes, oldest first. An
    /// older build may have journaled an owner's event without materializing it (or kept a
    /// wrong local copy); since a journaled event is never applied again, this run at startup
    /// lets the current merge rules correct such cards. Returns how many cards changed.
    pub fn replay_stored_approval_events(&self) -> usize {
        let Ok(events) = self.store.list_causal_events_of_type_after("approval", 0) else {
            return 0;
        };
        events
            .iter()
            .filter(|(_, ev)| ev.origin_node_id != self.local_node_id)
            .filter(|(_, ev)| self.materialize_approval_event(ev))
            .count()
    }

    /// Point each Team member at the local key its pane (or workspace) mirror currently lives
    /// under, so a late or stale snapshot naming a rebound alias cannot route the member to a
    /// different node. A member whose pane mirror is not here (not yet received, or removed)
    /// falls back to its workspace mirror, then to the key the local copy of the same member
    /// already carries (kept current by rekeys), so an old alias is never written back. A
    /// member that already names the owning node's `NodeId` is left as-is.
    /// Caller must hold `lock_server_bindings()`.
    fn rebind_team_members_to_local_mirrors(&self, team: &mut tmate_domain::Team) {
        let local_copy = self.store.get_team(&team.id).ok().flatten();
        for member in &mut team.members {
            let pane_key = member
                .pane_id
                .as_deref()
                .and_then(|pane_id| self.store.get_pane(pane_id).ok().flatten())
                .map(|p| p.server_id);
            let mirror_key = pane_key.or_else(|| {
                self.store
                    .get_workspace(&member.workspace_id)
                    .ok()
                    .flatten()
                    .map(|w| w.primary_server_id)
            });
            let key = match mirror_key {
                Some(key) => key,
                None => {
                    let Some(kept) = local_copy.as_ref().and_then(|t| {
                        t.members.iter().find(|m| {
                            m.id == member.id
                                && m.pane_id == member.pane_id
                                && m.workspace_id == member.workspace_id
                        })
                    }) else {
                        continue;
                    };
                    kept.server_id.clone()
                }
            };
            // Members of this node's own panes keep the peer's naming; only remote mirrors move.
            if key == member.server_id || key == "local" || key == self.local_node_id {
                continue;
            }
            let names_owner_node = self
                .store
                .get_server(&key)
                .ok()
                .flatten()
                .and_then(|s| s.node_id)
                .is_some_and(|nid| nid == member.server_id);
            if !names_owner_node {
                member.server_id = key;
            }
        }
    }

    /// After a workspace/pane mirror was (re)materialized, move Team members that reference it
    /// onto its key: a Team snapshot that arrived before the mirror kept the peer's naming.
    /// Every mirror materialization path (causal replay here, and the daemon's authoritative
    /// reconnect lists and forwarded responses) calls this. Caller must hold
    /// `lock_server_bindings()`.
    pub fn rebind_teams_referencing_mirror(&self, pane_id: Option<&str>, workspace_id: &str) {
        let Ok(teams) = self.store.list_teams() else {
            return;
        };
        for mut team in teams {
            let references = team.members.iter().any(|m| match pane_id {
                Some(p) => m.pane_id.as_deref() == Some(p),
                // A pane member whose pane mirror is absent falls back to the workspace key.
                None => m.workspace_id == workspace_id,
            });
            if !references {
                continue;
            }
            let before = team.members.clone();
            self.rebind_team_members_to_local_mirrors(&mut team);
            if team.members != before {
                let _ = self.store.upsert_team(&team);
            }
        }
    }

    /// Re-apply every recorded remote `workspace_deleted` / `pane_deleted` tombstone to the
    /// mirrors it targets. Recording an inbound tombstone and deleting its mirror are separate
    /// writes, so a crash in between would otherwise leave a mirror the owner already deleted;
    /// run at startup. Only the owning origin's tombstone removes a mirror. Returns how many
    /// mirrors were removed.
    pub fn reconcile_tombstoned_mirrors(&self) -> usize {
        let mut removed = 0usize;
        let mut failed = false;
        if let Ok(events) = self
            .store
            .list_causal_events_of_type_after("workspace_deleted", 0)
        {
            for (_, ev) in events {
                if ev.origin_node_id == self.local_node_id {
                    continue;
                }
                match self.store.get_workspace(&ev.entity_id) {
                    Ok(Some(ws))
                        if self.is_origin_owner(&ev.origin_node_id, &ws.primary_server_id) =>
                    {
                        match self.store.delete_workspace_and_panes(&ev.entity_id) {
                            Ok(_) => removed += 1,
                            Err(_) => failed = true,
                        }
                    }
                    Ok(_) => {}
                    Err(_) => failed = true,
                }
            }
        } else {
            failed = true;
        }
        if let Ok(events) = self
            .store
            .list_causal_events_of_type_after("pane_deleted", 0)
        {
            for (_, ev) in events {
                if ev.origin_node_id == self.local_node_id {
                    continue;
                }
                match self.store.get_pane(&ev.entity_id) {
                    Ok(Some(pane)) if self.is_origin_owner(&ev.origin_node_id, &pane.server_id) => {
                        match self.store.delete_pane(&ev.entity_id) {
                            Ok(true) => removed += 1,
                            Ok(false) => {}
                            Err(_) => failed = true,
                        }
                    }
                    Ok(_) => {}
                    Err(_) => failed = true,
                }
            }
        } else {
            failed = true;
        }
        if failed {
            self.mirror_reconcile_dirty.store(true, Ordering::SeqCst);
        }
        removed
    }

    /// Retry [`Self::reconcile_tombstoned_mirrors`] when an owner's tombstone was recorded but
    /// deleting its mirror failed since the last pass (a no-op otherwise). Run periodically so
    /// a transient storage error never leaves a mirror the owner deleted until the next
    /// restart. Returns how many mirrors were removed.
    pub fn retry_dirty_mirror_deletes(&self) -> usize {
        if !self.mirror_reconcile_dirty.swap(false, Ordering::SeqCst) {
            return 0;
        }
        self.reconcile_tombstoned_mirrors()
    }
    /// Advance the cached peer version vector for a pushed batch only when the peer
    /// acknowledged it (`Heartbeat`). A `Reject` (the peer failed to store some event) or any
    /// other reply leaves the cache alone so the next pass resends the batch.
    fn record_push_ack(&self, peer_addr: &str, reply: &MeshFrame, pushed: &[CausalEvent]) -> bool {
        if !matches!(reply, MeshFrame::Heartbeat { .. }) {
            return false;
        }
        let mut map = self.peer_vvs.lock().expect("peer_vvs lock");
        let entry = map.entry(peer_addr.to_string()).or_default();
        for ev in pushed {
            let cur = entry.entry(ev.origin_node_id.clone()).or_insert(0);
            if ev.origin_seq > *cur {
                *cur = ev.origin_seq;
            }
        }
        true
    }

    pub fn apply_causal_batch(&self, events: &[CausalEvent]) -> Result<usize, MeshSyncError> {
        let (applied, result) = self.apply_causal_batch_counted(events);
        result.map(|()| applied)
    }

    /// [`Self::apply_causal_batch`] that also counts what it committed when an origin failed:
    /// the other origins' events are stored and must still be projected by the caller.
    pub fn apply_causal_batch_counted(
        &self,
        events: &[CausalEvent],
    ) -> (usize, Result<(), MeshSyncError>) {
        let mut applied = 0usize;
        // Every event is stored AND materialized before the next one is looked at, in
        // [`causal_apply_order`]. The version vector is the per-origin MAX(seq) of stored
        // events, so once an event fails, no later event of that origin may be stored in this
        // batch: it would move the vector past the gap and the peer would never resend the
        // failed one. Other origins are unaffected.
        let mut failed_origins: HashSet<&str> = HashSet::new();
        let mut first_err: Option<MeshSyncError> = None;
        for i in causal_apply_order(events) {
            let ev = &events[i];
            if failed_origins.contains(ev.origin_node_id.as_str()) {
                continue;
            }
            // Strip any local-only SSH/Custom fields from remote "server" payloads BEFORE
            // persisting to causal_events so SyncBatch never relays them to other peers.
            let stored_ev = if ev.origin_node_id != self.local_node_id {
                sanitize_causal_event_for_wire(ev)
            } else {
                ev.clone()
            };
            let result = match stored_ev.entity_type.as_str() {
                // Event + projection commit together in one transaction.
                tmate_storage::TODO_ENTITY_TYPE => self
                    .store
                    .apply_remote_todo_event(&stored_ev)
                    .map_err(MeshSyncError::from)
                    .map(|outcome| match outcome {
                        Some(changed) => {
                            if changed {
                                let _ = self.todo_changes.send(stored_ev.entity_id.clone());
                            }
                            true
                        }
                        None => false,
                    }),
                "workspace" | "pane" => self.apply_remote_mirror(&stored_ev).map_err(Into::into),
                _ => self.apply_remote_projected(&stored_ev),
            };
            match result {
                Ok(true) => applied += 1,
                Ok(false) => {}
                Err(e) => {
                    failed_origins.insert(ev.origin_node_id.as_str());
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            Some(e) => (applied, Err(e)),
            None => (applied, Ok(())),
        }
    }

    /// Store a `workspace` / `pane` event together with its mirror (one transaction). Returns
    /// whether the event was new.
    fn apply_remote_mirror(&self, ev: &CausalEvent) -> Result<bool, tmate_storage::StorageError> {
        let is_remote = ev.origin_node_id != self.local_node_id;
        let owner = Some(ev.origin_node_id.as_str());
        let _bindings = self.store.lock_server_bindings();
        if ev.entity_type == "workspace" {
            let Ok(mut ws) =
                serde_json::from_str::<tmate_domain::WorkspaceRecord>(&ev.payload_json)
            else {
                return self.store.apply_remote_causal_event(ev);
            };
            if is_remote
                && let Some(sid) = self.mirror_server_id(&ws.primary_server_id, &ev.origin_node_id)
            {
                ws.primary_server_id = sid;
            }
            // Only the owner appends `"workspace"` events, so its own tombstone (checked
            // atomically with the write) is final: a late replay or snapshot never revives a
            // deleted workspace.
            let outcome = self.store.apply_remote_mirror_event(
                ev,
                tmate_storage::MirrorRecord::Workspace(&ws),
                owner,
            )?;
            if outcome == Some(true) && is_remote {
                self.rebind_teams_referencing_mirror(None, &ws.id);
            }
            return Ok(outcome.is_some());
        }
        let Ok(mut pane) = serde_json::from_str::<tmate_domain::PaneRecord>(&ev.payload_json)
        else {
            return self.store.apply_remote_causal_event(ev);
        };
        if is_remote && let Some(sid) = self.mirror_server_id(&pane.server_id, &ev.origin_node_id) {
            pane.server_id = sid;
        }
        // Never treat a remote runner's local socket path as local on another node.
        pane.runner_socket = None;
        // COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 peers replicate panes without workspace_id / wX / tY / pZ)
        // N-1 compatibility: an older remote daemon omits workspace_id / wX/tY/pZ
        // (deserialized as "" / 0). Preserve locally assigned hierarchy numbers instead of
        // wiping them back to 0.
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
        let outcome = self.store.apply_remote_mirror_event(
            ev,
            tmate_storage::MirrorRecord::Pane(&pane),
            owner,
        )?;
        if outcome == Some(true) && is_remote {
            self.rebind_teams_referencing_mirror(Some(&pane.id), &pane.workspace_id);
        }
        Ok(outcome.is_some())
    }

    /// Store a causal event other than `todo` / `workspace` / `pane` together with its local
    /// projection: every SQLite projection commits in the same transaction as its event, and
    /// `"server"` (see [`Self::apply_remote_server_event`]) is projected before it is stored.
    /// Any storage error is returned with nothing stored, so the version vector never passes
    /// an unprojected event. Returns whether the event was new.
    fn apply_remote_projected(&self, ev: &CausalEvent) -> Result<bool, MeshSyncError> {
        use tmate_storage::RemoteProjection as P;
        let store = &self.store;
        let outcome = match ev.entity_type.as_str() {
            "server" => return self.apply_remote_server_event(ev),
            "server_tombstone" => {
                let tomb = serde_json::from_str::<tmate_domain::ServerTombstone>(&ev.payload_json)
                    .ok()
                    .filter(|tomb| {
                        tomb.server_id != "local"
                            && tomb
                                .node_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .is_some_and(|nid| !nid.eq_ignore_ascii_case(&self.local_node_id))
                    });
                match tomb {
                    Some(tomb) => {
                        if store.has_causal_event_slot(&ev.origin_node_id, ev.origin_seq)? {
                            return Ok(false);
                        }
                        self.forget_peer(&tomb.server_id, tomb.node_id.as_deref(), None);
                        let _bindings = store.lock_server_bindings();
                        store.apply_remote_event(ev, P::ServerTombstone(&tomb))?
                    }
                    None => store.apply_remote_event(ev, P::None)?,
                }
            }
            "bot_rule" => match serde_json::from_str(&ev.payload_json) {
                Ok(rule) => store.apply_remote_event(ev, P::BotRule(&rule))?,
                Err(_) => store.apply_remote_event(ev, P::None)?,
            },
            "approval" => match serde_json::from_str::<ApprovalItem>(&ev.payload_json) {
                Ok(item) => {
                    let origin_alias = self.remote_origin_alias(&ev.origin_node_id);
                    let from_owner = |sid: &str| {
                        self.is_origin_owner_given_alias(
                            &ev.origin_node_id,
                            origin_alias.as_deref(),
                            sid,
                        )
                    };
                    store.apply_remote_event(
                        ev,
                        P::Approval {
                            item: &item,
                            from_owner: &from_owner,
                        },
                    )?
                }
                Err(_) => store.apply_remote_event(ev, P::None)?,
            },
            "team" => match serde_json::from_str::<tmate_domain::Team>(&ev.payload_json) {
                Ok(mut team) => {
                    let _bindings = store.lock_server_bindings();
                    self.rebind_team_members_to_local_mirrors(&mut team);
                    store.apply_remote_event(ev, P::Team(&team))?
                }
                Err(_) => store.apply_remote_event(ev, P::None)?,
            },
            "team_deleted" => {
                let _bindings = store.lock_server_bindings();
                let outcome = store.apply_remote_event(ev, P::TeamDeleted(&ev.entity_id))?;
                // Idempotent finish on redelivery: a Team revived by an older build must still
                // be cleared. A dedup only proves the `(origin, seq)` slot is taken - possibly
                // by another event after a restore reused it - so delete only if this Team's
                // tombstone is stored.
                if outcome.is_none() && store.has_causal_event("team_deleted", &ev.entity_id)? {
                    store.delete_team(&ev.entity_id)?;
                }
                outcome
            }
            "workspace_deleted" | "pane_deleted" => {
                let origin_alias = self.remote_origin_alias(&ev.origin_node_id);
                let owned_by_origin = |sid: &str| {
                    self.is_origin_owner_given_alias(
                        &ev.origin_node_id,
                        origin_alias.as_deref(),
                        sid,
                    )
                };
                let projection = if ev.entity_type == "workspace_deleted" {
                    P::WorkspaceDeleted {
                        workspace_id: &ev.entity_id,
                        owned_by_origin: &owned_by_origin,
                    }
                } else {
                    P::PaneDeleted {
                        pane_id: &ev.entity_id,
                        owned_by_origin: &owned_by_origin,
                    }
                };
                let _bindings = store.lock_server_bindings();
                store.apply_remote_event(ev, projection)?
            }
            "team_message" => {
                match serde_json::from_str::<tmate_domain::TeamMessage>(&ev.payload_json) {
                    Ok(msg) => store.apply_remote_event(ev, P::TeamMessage(&msg))?,
                    Err(_) => store.apply_remote_event(ev, P::None)?,
                }
            }
            _ => store.apply_remote_event(ev, P::None)?,
        };
        Ok(outcome.is_some())
    }

    /// The local server slug of a remote origin (`None` for this node). Resolve it before a
    /// projection holds the store lock.
    fn remote_origin_alias(&self, origin_node_id: &str) -> Option<String> {
        (origin_node_id != self.local_node_id)
            .then(|| self.resolve_origin_server_id(origin_node_id))
            .flatten()
    }

    /// Apply a `"server"` event. Its projection spans peer-binding migrations, in-memory
    /// forget state and local rename events, so it cannot share the event's transaction;
    /// instead it runs first (skipped when the slot is already stored) and the event is stored
    /// only once it succeeded. An error stores nothing; a crash in between re-projects the same
    /// snapshot on redelivery, which converges to the same record.
    fn apply_remote_server_event(&self, stored_ev: &CausalEvent) -> Result<bool, MeshSyncError> {
        if self
            .store
            .has_causal_event_slot(&stored_ev.origin_node_id, stored_ev.origin_seq)?
        {
            return Ok(false);
        }
        if let Ok(srv) = serde_json::from_str::<ServerRecord>(&stored_ev.payload_json) {
            self.project_server_event(stored_ev, srv)?;
        }
        Ok(self.store.apply_remote_causal_event(stored_ev)?)
    }

    fn project_server_event(
        &self,
        stored_ev: &CausalEvent,
        mut srv: ServerRecord,
    ) -> Result<(), MeshSyncError> {
        let is_remote = stored_ev.origin_node_id != self.local_node_id;
        if srv.node_id.as_deref() == Some(self.local_node_id.as_str()) {
            // Remote peer renamed THIS node: apply newer LWW rename locally.
            if let Some(slug) = srv.server_slug.as_deref().filter(|s| !s.trim().is_empty()) {
                self.apply_local_server_name(slug, true, srv.name_updated_at_ms)?;
            }
            return Ok(());
        }
        let is_origin_self =
            srv.id == "local" || srv.node_id.as_deref() == Some(stored_ev.origin_node_id.as_str());
        let is_self_announcement =
            is_origin_self && srv.node_id.as_deref() == Some(stored_ev.origin_node_id.as_str());
        if srv.id == "local" {
            srv.id = srv
                .server_slug
                .clone()
                .unwrap_or_else(|| stored_ev.origin_node_id.clone());
        }

        // A. Tombstone check: ignore server upserts unless this is a fresh
        //    self-announcement strictly newer than the latest tombstone.
        if let Some(tomb_hlc) = self
            .store
            .latest_server_tombstone_hlc(&srv.id, srv.node_id.as_deref())?
        {
            if !(is_self_announcement && stored_ev.hlc > tomb_hlc) {
                return Ok(());
            }
            self.unforget_peer(
                Some(&srv.id),
                srv.node_id.as_deref(),
                srv.mesh_addr.as_deref(),
            );
        }

        let existing = match srv.node_id.as_deref() {
            Some(nid) => self
                .store
                .list_servers()?
                .into_iter()
                .find(|cur| cur.node_id.as_deref() == Some(nid)),
            None => None,
        };
        let existing = match existing {
            Some(cur) => Some(cur),
            None => self.store.get_server(&srv.id)?,
        };

        // B. Self-authority: third-party relays may only seed a server record we do not have
        //    yet; when a record already exists, identity/liveness/version/capabilities stay
        //    strictly self-authoritative, while a newer LWW rename (`name_updated_at_ms`) is
        //    allowed to update ONLY `server_slug`/`display_name`/`name_updated_at_ms`.
        if is_remote
            && !is_self_announcement
            && let Some(cur) = existing
        {
            if srv.name_updated_at_ms > cur.name_updated_at_ms
                && let Some(new_slug) = srv
                    .server_slug
                    .as_deref()
                    .map(tmate_domain::sanitize_server_slug)
                    .filter(|s| !s.is_empty() && !tmate_domain::is_reserved_server_name(s))
            {
                let renamed_at = srv.name_updated_at_ms;
                self.try_update_server_if_bound(&cur.id, cur.node_id.as_deref(), |fresh| {
                    if renamed_at <= fresh.name_updated_at_ms {
                        return false;
                    }
                    fresh.server_slug = Some(new_slug.clone());
                    fresh.server_slug_claimed = true;
                    fresh.display_name = new_slug;
                    fresh.name_updated_at_ms = renamed_at;
                    true
                })?;
            }
            return Ok(());
        }

        if is_remote {
            srv = sanitize_server_for_wire(srv, is_origin_self);
            // Historical causal events do not prove current liveness; live status comes from
            // Hello/Welcome/GossipPeers. Keep Online only if we already know this exact
            // node_id is Online, and never downgrade an existing Foreign record to Offline.
            match existing.as_ref().map(|e| e.status) {
                Some(ServerStatus::Foreign) => {
                    srv.status = ServerStatus::Foreign;
                }
                Some(ServerStatus::Online) => {}
                _ if srv.status == ServerStatus::Online => {
                    srv.status = ServerStatus::Offline;
                }
                _ => {}
            }
        } else if srv.source == ServerSource::Local {
            srv.source = ServerSource::MeshPeer;
        }
        if !self.is_self_server_record(&srv) && !self.is_peer_forgotten(&srv) {
            self.upsert_remote_peer(srv, is_self_announcement)?;
        }
        Ok(())
    }
}

/// Order in which [`MeshSyncEngine::apply_causal_batch`] applies a batch: each origin's
/// events strictly by `origin_seq` (so a failure never lets a later event of that origin pass
/// the gap), interleaved across origins so that, whenever possible, `"server_tombstone"` and
/// then `"server"` events come first: removals and remote `origin_node_id -> server_id`
/// mappings are settled before other origins' workspaces/panes are materialized.
fn causal_apply_order(events: &[CausalEvent]) -> Vec<usize> {
    fn rank(entity_type: &str) -> u8 {
        match entity_type {
            "server_tombstone" => 0,
            "server" => 1,
            _ => 2,
        }
    }
    let mut by_origin: std::collections::BTreeMap<&str, Vec<usize>> = Default::default();
    for (i, ev) in events.iter().enumerate() {
        by_origin
            .entry(ev.origin_node_id.as_str())
            .or_default()
            .push(i);
    }
    let mut queues: Vec<std::collections::VecDeque<usize>> = by_origin
        .into_values()
        .map(|mut idx| {
            idx.sort_by_key(|&i| events[i].origin_seq);
            idx.into()
        })
        .collect();
    let mut order = Vec::with_capacity(events.len());
    while let Some(q) = queues
        .iter_mut()
        .filter(|q| !q.is_empty())
        .min_by_key(|q| rank(&events[q[0]].entity_type))
    {
        order.push(q.pop_front().expect("non-empty"));
    }
    order
}

fn server_replicated_fields_differ(prev: &ServerRecord, next: &ServerRecord) -> bool {
    prev.id != next.id
        || prev.node_id != next.node_id
        || prev.server_slug != next.server_slug
        || prev.server_slug_claimed != next.server_slug_claimed
        || prev.name_updated_at_ms != next.name_updated_at_ms
        || prev.display_name != next.display_name
        || prev.mesh_addr != next.mesh_addr
        || prev.daemon_version != next.daemon_version
        || prev.capabilities != next.capabilities
        || prev.extra != next.extra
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
            for _ in 0..3 {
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
                    extra: Default::default(),
                }),
                ..Default::default()
            })
            .unwrap();

        // Remote peer connects via Mesh Hello declaring claimed canonical `server_slug = "jf-bmg-01"`
        // using a valid bootstrap/join token over authenticated mTLS.
        let tok_bmg = engine.create_join_token();
        let reply = engine
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    node_id: "node-bmg-01".into(),
                    server_slug: Some("jf-bmg-01".into()),
                    server_slug_claimed: true,
                    daemon_version: "0.4.0".into(),
                    mesh_addr: "10.0.0.5:9876".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok_bmg),
                },
                Some("node-bmg-01"),
            )
            .unwrap();
        assert!(matches!(
            reply,
            MeshFrame::HelloAck {
                control_only: false,
                ..
            }
        ));

        // Storage keeps the linked SSH alias `id = "bmg-dev"` for connection/input while
        // displaying canonical `jf-bmg-01` everywhere (single representation).
        let saved = store.get_server("bmg-dev").unwrap().unwrap();
        assert_eq!(saved.server_slug.as_deref(), Some("jf-bmg-01"));
        assert_eq!(saved.display_name, "jf-bmg-01");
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
    fn first_come_first_served_name_push_and_collision_suffix() {
        let store_a = Store::open_in_memory().unwrap();
        let id_a = NodeIdentity::generate_ephemeral().unwrap();
        let engine_a =
            MeshSyncEngine::new(id_a, "workstation".into(), "0.4.0".into(), store_a.clone())
                .unwrap();

        // Adder A issues a bootstrap token with desired canonical name `gpu-lab` for unclaimed peer B.
        let tok_b = engine_a.create_join_token_for(Some("gpu-lab".into()));
        let reply_b = engine_a
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    node_id: "node-peer-b".into(),
                    server_slug: Some("ubuntu-raw-host".into()),
                    server_slug_claimed: false,
                    daemon_version: "0.4.0".into(),
                    mesh_addr: "10.0.0.10:9876".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok_b),
                },
                Some("node-peer-b"),
            )
            .unwrap();
        let MeshFrame::HelloAck {
            assigned_server_slug,
            control_only: false,
            ..
        } = reply_b
        else {
            panic!("expected HelloAck");
        };
        assert_eq!(assigned_server_slug.as_deref(), Some("gpu-lab"));
        let saved_b = store_a.get_server("gpu-lab").unwrap().unwrap();
        assert_eq!(saved_b.server_slug.as_deref(), Some("gpu-lab"));
        assert!(saved_b.server_slug_claimed);

        // Later, Adder C tries to add the already-claimed peer B with a different local alias `my-gpu`.
        // First-come-first-served: peer B's claimed name `gpu-lab` wins!
        let store_c = Store::open_in_memory().unwrap();
        let id_c = NodeIdentity::generate_ephemeral().unwrap();
        let engine_c =
            MeshSyncEngine::new(id_c, "laptop".into(), "0.4.0".into(), store_c.clone()).unwrap();
        let tok_c = engine_c.create_join_token_for(Some("my-gpu".into()));
        let reply_c = engine_c
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    node_id: "node-peer-b".into(),
                    server_slug: Some("gpu-lab".into()),
                    server_slug_claimed: true,
                    daemon_version: "0.4.0".into(),
                    mesh_addr: "10.0.0.10:9876".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok_c),
                },
                Some("node-peer-b"),
            )
            .unwrap();
        let MeshFrame::HelloAck {
            assigned_server_slug: assigned_c,
            control_only: false,
            ..
        } = reply_c
        else {
            panic!("expected HelloAck");
        };
        assert_eq!(assigned_c, None);
        let saved_on_c = store_c.get_server("my-gpu").unwrap().unwrap();
        assert_eq!(saved_on_c.server_slug.as_deref(), Some("gpu-lab"));
        assert_eq!(saved_on_c.display_name, "gpu-lab");

        // Collision: a different node D joins A also claiming `gpu-lab` -> auto-suffixed `gpu-lab-2`.
        let tok_d = engine_a.create_join_token();
        let reply_d = engine_a
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    node_id: "node-peer-d".into(),
                    server_slug: Some("gpu-lab".into()),
                    server_slug_claimed: false,
                    daemon_version: "0.4.0".into(),
                    mesh_addr: "10.0.0.11:9876".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok_d),
                },
                Some("node-peer-d"),
            )
            .unwrap();
        let MeshFrame::HelloAck {
            assigned_server_slug: assigned_d,
            control_only: false,
            ..
        } = reply_d
        else {
            panic!("expected HelloAck");
        };
        assert_eq!(assigned_d.as_deref(), Some("gpu-lab-2"));
    }

    #[test]
    fn unauthenticated_mesh_peer_with_bad_version_is_not_recorded_as_incompatible() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "workstation".into(), "0.4.0".into(), store.clone()).unwrap();

        // 1. Forged mTLS identity (auth_id != node_id) with bad protocol version -> Reject, NOT recorded.
        let reply = engine
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: 99,
                    min_supported_protocol: 99,
                    node_id: "node-spoofed".into(),
                    server_slug: Some("spoofed".into()),
                    server_slug_claimed: false,
                    daemon_version: "9.9.9".into(),
                    mesh_addr: "10.0.0.99:9876".into(),
                    control_capabilities: vec![],
                    join_token: None,
                },
                Some("node-attacker-cert"),
            )
            .unwrap();
        assert!(matches!(reply, MeshFrame::Reject { .. }));
        assert!(engine.list_incompatible_peers().is_empty());

        // 2. Unpaired peer with bad join token and bad version -> Reject, NOT recorded.
        let reply = engine
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: 99,
                    min_supported_protocol: 99,
                    node_id: "node-unpaired".into(),
                    server_slug: Some("unpaired".into()),
                    server_slug_claimed: false,
                    daemon_version: "9.9.9".into(),
                    mesh_addr: "10.0.0.98:9876".into(),
                    control_capabilities: vec![],
                    join_token: Some("bogus-token".into()),
                },
                Some("node-unpaired"),
            )
            .unwrap();
        assert!(matches!(reply, MeshFrame::Reject { .. }));
        assert!(engine.list_incompatible_peers().is_empty());

        // 3. Authenticated + paired peer with bad version -> recorded AND kept in control-only session.
        let tok = engine.create_join_token_for(Some("paired-old".into()));
        let reply = engine
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: 99,
                    min_supported_protocol: 99,
                    node_id: "node-paired-old".into(),
                    server_slug: Some("paired-old".into()),
                    server_slug_claimed: true,
                    daemon_version: "0.9.0".into(),
                    mesh_addr: "10.0.0.97:9876".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok),
                },
                Some("node-paired-old"),
            )
            .unwrap();
        assert!(matches!(
            reply,
            MeshFrame::HelloAck {
                control_only: true,
                ..
            }
        ));
        assert_eq!(engine.list_incompatible_peers().len(), 1);
        assert_eq!(
            engine.list_incompatible_peers()[0].node_id,
            "node-paired-old"
        );
        assert!(!engine.list_incompatible_peers()[0].foreign);

        // 4. Authenticated + paired peer omitting epoch (epoch == 0) -> classified as Foreign.
        let tok_foreign = engine.create_join_token_for(Some("paired-foreign".into()));
        let reply_foreign = engine
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: 0,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    node_id: "node-paired-foreign".into(),
                    server_slug: Some("paired-foreign".into()),
                    server_slug_claimed: true,
                    daemon_version: "0.3.9".into(),
                    mesh_addr: "10.0.0.96:9876".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok_foreign),
                },
                Some("node-paired-foreign"),
            )
            .unwrap();
        assert!(matches!(
            reply_foreign,
            MeshFrame::HelloAck {
                control_only: true,
                ..
            }
        ));
        let foreign_row = engine
            .list_incompatible_peers()
            .into_iter()
            .find(|p| p.node_id == "node-paired-foreign")
            .expect("foreign peer must be recorded");
        assert!(
            foreign_row.foreign,
            "missing epoch must be classified Foreign"
        );
    }

    #[test]
    fn causal_rename_propagates_to_target_node_local_slug() {
        let store_b = Store::open_in_memory().unwrap();
        let id_b = NodeIdentity::generate_ephemeral().unwrap();
        let node_b_id = id_b.node_id.clone();
        store_b
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(node_b_id.clone()),
                server_slug: Some("gpu-lab".into()),
                server_slug_claimed: true,
                name_updated_at_ms: 100,
                display_name: "gpu-lab".into(),
                source: ServerSource::Local,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let engine_b =
            MeshSyncEngine::new(id_b, "gpu-lab".into(), "0.4.0".into(), store_b.clone()).unwrap();

        // Remote peer A renames B to `a100-prod` with a newer timestamp and sends a SyncBatch.
        let renamed_b = ServerRecord {
            id: "gpu-lab".into(),
            node_id: Some(node_b_id.clone()),
            server_slug: Some("a100-prod".into()),
            server_slug_claimed: true,
            name_updated_at_ms: 200,
            display_name: "a100-prod".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            ..Default::default()
        };
        let ev = CausalEvent {
            origin_node_id: "node-peer-a".into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp::now("node-peer-a"),
            entity_type: "server".into(),
            entity_id: "gpu-lab".into(),
            payload_json: serde_json::to_string(&renamed_b).unwrap(),
            extra: Default::default(),
        };
        engine_b
            .handle_incoming(MeshFrame::SyncBatch { events: vec![ev] })
            .unwrap();

        assert_eq!(engine_b.local_server_slug(), "a100-prod");
        let local = store_b.get_server("local").unwrap().unwrap();
        assert_eq!(local.server_slug.as_deref(), Some("a100-prod"));
        assert_eq!(local.display_name, "a100-prod");
        assert_eq!(local.name_updated_at_ms, 200);
    }

    #[tokio::test]
    async fn live_capability_send_reaches_only_the_pinned_capable_process() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let id_a = NodeIdentity::generate_ephemeral().unwrap();
        let id_b = NodeIdentity::generate_ephemeral().unwrap();
        let node_a_id = id_a.node_id.clone();
        for (store, nid, slug) in [
            (&store_a, &node_a_id, "alpha"),
            (&store_b, &id_b.node_id, "beta"),
        ] {
            store
                .upsert_server(&ServerRecord {
                    id: "local".into(),
                    node_id: Some(nid.clone()),
                    server_slug: Some(slug.into()),
                    display_name: slug.into(),
                    source: ServerSource::Local,
                    status: ServerStatus::Online,
                    ..Default::default()
                })
                .unwrap();
        }
        let engine_a =
            MeshSyncEngine::new(id_a.clone(), "alpha".into(), "0.4.0".into(), store_a).unwrap();
        let engine_b =
            MeshSyncEngine::new(id_b.clone(), "beta".into(), "0.4.0".into(), store_b).unwrap();
        let (listener_a, addr_a) = bind_tls_mesh_listener("127.0.0.1:0", &id_a).await.unwrap();
        engine_a.set_mesh_addr(addr_a.to_string());
        let eng_a_srv = engine_a.clone();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, peer_node_id)) = listener_a.accept().await else {
                    continue;
                };
                let eng = eng_a_srv.clone();
                tokio::spawn(async move {
                    while let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await {
                        let Ok(reply) =
                            eng.handle_incoming_authenticated(frame, Some(&peer_node_id))
                        else {
                            break;
                        };
                        if write_frame(&mut sock, &reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let tok = engine_a.create_join_token_for(Some("beta".into()));
        engine_b
            .join_peer(&addr_a.to_string(), &tok, Default::default())
            .await
            .unwrap();

        let ping = MeshFrame::Heartbeat {
            node_id: node_a_id.clone(),
            timestamp: Utc::now(),
        };
        let send = |nid: &'static str, cap: &'static str| {
            let engine_b = engine_b.clone();
            let addr = addr_a.to_string();
            let ping = ping.clone();
            let nid = if nid.is_empty() {
                node_a_id.clone()
            } else {
                nid.to_string()
            };
            async move {
                engine_b
                    .send_frame_phased_with_live_capability(
                        &addr,
                        &nid,
                        cap,
                        &ping,
                        Duration::from_secs(5),
                        Duration::from_secs(5),
                    )
                    .await
            }
        };
        assert!(matches!(
            send("", tmate_domain::MESH_CAP_PINNED_BOOTSTRAP).await,
            Ok(MeshFrame::Heartbeat { .. })
        ));
        assert!(
            send("node-someone-else", tmate_domain::MESH_CAP_PINNED_BOOTSTRAP)
                .await
                .is_err(),
            "delivery must be pinned to the expected NodeId"
        );
        assert!(
            matches!(
                send("", "cap-nobody-has").await,
                Err(PhasedFrameError::Other(MeshSyncError::Rejected(_)))
            ),
            "a capability missing from the live HelloAck must stop delivery"
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn two_mesh_nodes_converge_on_single_canonical_name_and_rename_sync() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let id_a = NodeIdentity::generate_ephemeral().unwrap();
        let id_b = NodeIdentity::generate_ephemeral().unwrap();
        let node_a_id = id_a.node_id.clone();
        let node_b_id = id_b.node_id.clone();

        store_a
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(node_a_id.clone()),
                server_slug: Some("workstation".into()),
                server_slug_claimed: true,
                name_updated_at_ms: 10,
                display_name: "workstation".into(),
                source: ServerSource::Local,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        store_b
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(node_b_id.clone()),
                server_slug: Some("ubuntu-raw".into()),
                server_slug_claimed: false,
                name_updated_at_ms: 0,
                display_name: "ubuntu-raw".into(),
                source: ServerSource::Local,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();

        let engine_a = MeshSyncEngine::new(
            id_a.clone(),
            "workstation".into(),
            "0.4.0".into(),
            store_a.clone(),
        )
        .unwrap();
        engine_a.set_local_server_slug("workstation".into(), true);
        let engine_b = MeshSyncEngine::new(
            id_b.clone(),
            "ubuntu-raw".into(),
            "0.4.0".into(),
            store_b.clone(),
        )
        .unwrap();

        let (listener_a, addr_a) = bind_tls_mesh_listener("127.0.0.1:0", &id_a).await.unwrap();
        engine_a.set_mesh_addr(addr_a.to_string());
        let eng_a_srv = engine_a.clone();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, peer_node_id)) = listener_a.accept().await else {
                    break;
                };
                if let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await
                    && let Ok(reply) =
                        eng_a_srv.handle_incoming_authenticated(frame, Some(&peer_node_id))
                {
                    let _ = write_frame(&mut sock, &reply).await;
                }
            }
        });

        // Adder A creates a join token carrying desired canonical name `gpu-box`.
        let tok = engine_a.create_join_token_for(Some("gpu-box".into()));
        engine_b
            .join_peer(&addr_a.to_string(), &tok, Default::default())
            .await
            .unwrap();

        // Both nodes MUST now agree: node B is `gpu-box`, node A is `workstation`.
        assert_eq!(engine_b.local_server_slug(), "gpu-box");
        let b_local = store_b.get_server("local").unwrap().unwrap();
        assert_eq!(b_local.server_slug.as_deref(), Some("gpu-box"));
        assert!(b_local.server_slug_claimed);

        let a_servers = store_a.list_servers().unwrap();
        let b_servers = store_b.list_servers().unwrap();
        assert_eq!(
            tmate_domain::format_display_server_id(
                &node_b_id,
                "workstation",
                &node_a_id,
                &a_servers
            ),
            "gpu-box"
        );
        assert_eq!(
            tmate_domain::format_display_server_id(&node_a_id, "gpu-box", &node_b_id, &b_servers),
            "workstation"
        );

        // Node B renames itself to `a100-prod` and syncs over TLS to Node A.
        let mut renamed = store_b.get_server("local").unwrap().unwrap();
        renamed.server_slug = Some("a100-prod".into());
        renamed.display_name = "a100-prod".into();
        renamed.server_slug_claimed = true;
        renamed.name_updated_at_ms = Utc::now().timestamp_millis() + 10_000;
        store_b.upsert_server(&renamed).unwrap();
        engine_b.set_local_server_slug("a100-prod".into(), true);
        store_b
            .append_local_causal_event(
                &node_b_id,
                "server",
                "local",
                &serde_json::to_string(&renamed).unwrap(),
            )
            .unwrap();
        let _ = engine_b.sync_all_peers_force().await;
        server_task.abort();

        let a_servers_after = store_a.list_servers().unwrap();
        assert_eq!(
            tmate_domain::format_display_server_id(
                &node_b_id,
                "workstation",
                &node_a_id,
                &a_servers_after
            ),
            "a100-prod"
        );
    }

    #[test]
    fn self_deduplication_ignores_and_prunes_stale_mesh_peer_matching_local_slug() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let local_node_id = id.node_id.clone();
        store
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(local_node_id.clone()),
                display_name: "foreign-024".into(),
                server_slug: Some("foreign-024".into()),
                server_slug_claimed: true,
                source: ServerSource::Local,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let engine =
            MeshSyncEngine::new(id, "foreign-024".into(), "0.4.0".into(), store.clone()).unwrap();

        // 1. GossipPeers carrying a pre-reinstall Offline MeshPeer with the same slug
        //    but an old node_id MUST be ignored.
        let stale_self = ServerRecord {
            id: "foreign-024".into(),
            node_id: Some("node-old-pre-reinstall".into()),
            display_name: "foreign-024".into(),
            server_slug: Some("foreign-024".into()),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Offline,
            mesh_addr: Some("172.18.0.2:9876".into()),
            ..Default::default()
        };
        engine
            .handle_incoming(MeshFrame::GossipPeers {
                peers: vec![stale_self.clone()],
            })
            .unwrap();
        assert!(
            store.get_server("foreign-024").unwrap().is_none(),
            "GossipPeers must not store a MeshPeer row matching local_server_slug"
        );

        // 2. SyncBatch replaying a server event for the same stale self record MUST also be ignored.
        let ev = tmate_domain::CausalEvent {
            origin_node_id: "node-initiator".into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 1_700_000_000_000,
                logical: 0,
                node_id: "node-initiator".into(),
            },
            entity_type: "server".into(),
            entity_id: "foreign-024".into(),
            payload_json: serde_json::to_string(&stale_self).unwrap(),
            extra: Default::default(),
        };
        engine
            .handle_incoming(MeshFrame::SyncBatch { events: vec![ev] })
            .unwrap();
        assert!(
            store.get_server("foreign-024").unwrap().is_none(),
            "SyncBatch must not materialize a MeshPeer row matching local_server_slug"
        );

        // 3. A nameless stale MeshPeer ghost is pruned by apply_local_server_name, whereas
        //    an Online peer with the same slug and a different node_id MUST be preserved
        //    (and NEVER removed by apply_local_server_name).
        let mut nameless_ghost = stale_self.clone();
        nameless_ghost.node_id = None;
        store.upsert_server(&nameless_ghost).unwrap();
        assert!(store.get_server("foreign-024").unwrap().is_some());
        engine
            .apply_local_server_name("foreign-024", true, 1_700_000_000_500)
            .unwrap();
        assert!(
            store.get_server("foreign-024").unwrap().is_none(),
            "apply_local_server_name must prune nameless stale MeshPeer colliding with local slug"
        );

        let distinct_online_peer = ServerRecord {
            id: "foreign-024".into(),
            node_id: Some("node-distinct-live-peer".into()),
            display_name: "foreign-024".into(),
            server_slug: Some("foreign-024".into()),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some("10.0.0.99:9876".into()),
            ..Default::default()
        };
        engine
            .handle_incoming(MeshFrame::GossipPeers {
                peers: vec![distinct_online_peer],
            })
            .unwrap();
        assert!(
            store.get_server("foreign-024").unwrap().is_some(),
            "an Online peer with a different node_id sharing the same slug must be preserved"
        );
        engine
            .apply_local_server_name("foreign-024", true, 1_700_000_001_000)
            .unwrap();
        assert!(
            store.get_server("foreign-024").unwrap().is_some(),
            "apply_local_server_name must never remove an Online/paired peer with a different node_id"
        );
    }

    #[tokio::test]
    async fn send_frame_to_node_rejects_a_different_node_at_the_pinned_address() {
        let id_b = NodeIdentity::generate_ephemeral().unwrap();
        let node_b = id_b.node_id.clone();
        let (listener_b, addr_b) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &id_b)
                .await
                .unwrap();
        let server_task = tokio::spawn(async move {
            // A rejected handshake surfaces as an accept error; keep serving.
            loop {
                let Ok((mut sock, _)) = listener_b.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    while read_frame::<_, MeshFrame>(&mut sock).await.is_ok() {
                        let reply = MeshFrame::Heartbeat {
                            node_id: "node-b".into(),
                            timestamp: Utc::now(),
                        };
                        let _ = write_frame(&mut sock, &reply).await;
                    }
                });
            }
        });

        let store_a = Store::open_in_memory().unwrap();
        // The slug now resolves to node B at this address (rebound after the caller captured A).
        store_a
            .upsert_server(&ServerRecord {
                id: "worker".into(),
                node_id: Some(node_b.clone()),
                server_slug: Some("worker".into()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(addr_b.to_string()),
                ..Default::default()
            })
            .unwrap();
        let engine_a = MeshSyncEngine::new(
            NodeIdentity::generate_ephemeral().unwrap(),
            "a".into(),
            "0.4.0".into(),
            store_a,
        )
        .unwrap();
        let ping = MeshFrame::Heartbeat {
            node_id: "node-a".into(),
            timestamp: Utc::now(),
        };
        let addr = addr_b.to_string();

        // A request pinned to the node captured before the rebind never accepts B's reply...
        assert!(
            engine_a
                .send_frame_to_node(&addr, Some("node-0ldd0ldd"), &ping)
                .await
                .is_err()
        );
        // ...while pinning the node really bound there (or the store default) still works.
        assert!(
            engine_a
                .send_frame_to_node(&addr, Some(&node_b), &ping)
                .await
                .is_ok()
        );
        assert!(engine_a.send_frame(&addr, &ping).await.is_ok());
        server_task.abort();
    }

    #[tokio::test]
    async fn custom_server_pairs_and_re_pairs_after_reset_over_mtls() {
        let store_init = Store::open_in_memory().unwrap();
        let id_init = NodeIdentity::generate_ephemeral().unwrap();
        let init_node_id = id_init.node_id.clone();
        store_init
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(init_node_id.clone()),
                display_name: "majian-mobl".into(),
                server_slug: Some("majian-mobl".into()),
                server_slug_claimed: true,
                source: ServerSource::Local,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        // Pre-add target as a manual Custom server on non-default SSH port 2224.
        store_init
            .upsert_server(&ServerRecord {
                id: "foreign-024".into(),
                display_name: "foreign-024".into(),
                source: ServerSource::Custom,
                status: ServerStatus::NotInitialized,
                ssh: Some(tmate_domain::SshEndpoint {
                    host_alias: "foreign-024".into(),
                    hostname: "10.238.4.56".into(),
                    user: Some("tmtest".into()),
                    port: Some(2224),
                    identity_file: None,
                    proxy_jump: None,
                    extra: Default::default(),
                }),
                ..Default::default()
            })
            .unwrap();

        let (listener_init, addr_init) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &id_init)
                .await
                .unwrap();
        let engine_init = MeshSyncEngine::new(
            id_init,
            "majian-mobl".into(),
            "0.4.0".into(),
            store_init.clone(),
        )
        .unwrap();
        engine_init.set_mesh_addr(addr_init.to_string());

        let eng_srv = engine_init.clone();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, peer_node_id)) = listener_init.accept().await else {
                    break;
                };
                let eng_srv = eng_srv.clone();
                tokio::spawn(async move {
                    while let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await {
                        if let Ok(reply) =
                            eng_srv.handle_incoming_authenticated(frame, Some(&peer_node_id))
                        {
                            let _ = write_frame(&mut sock, &reply).await;
                        }
                    }
                });
            }
        });

        // 1. Fresh target pairs with Custom server record using a bound one-time join token.
        let store_t1 = Store::open_in_memory().unwrap();
        let id_t1 = NodeIdentity::generate_ephemeral().unwrap();
        let t1_node_id = id_t1.node_id.clone();
        let engine_t1 = MeshSyncEngine::new(
            id_t1,
            "foreign-024".into(),
            "0.4.0".into(),
            store_t1.clone(),
        )
        .unwrap();
        let tok1 = engine_init.create_join_token_for(Some("foreign-024".into()));
        engine_t1
            .join_peer(&addr_init.to_string(), &tok1, Default::default())
            .await
            .expect("initial join against Custom server record must succeed");

        let saved_1 = store_init.get_server("foreign-024").unwrap().unwrap();
        assert_eq!(saved_1.source, ServerSource::Custom);
        assert_eq!(saved_1.status, ServerStatus::Online);
        assert_eq!(saved_1.node_id.as_deref(), Some(t1_node_id.as_str()));
        assert_eq!(saved_1.ssh.as_ref().and_then(|s| s.port), Some(2224));
        assert!(engine_init.is_paired_peer_node(&t1_node_id));
        assert!(
            store_t1
                .list_servers()
                .unwrap()
                .iter()
                .any(|s| s.node_id.as_deref() == Some(init_node_id.as_str())),
            "target must receive Welcome and record initiator as paired peer"
        );

        // 2. Target resets with a fresh DB + brand-new NodeIdentity and re-joins in-place.
        let store_t2 = Store::open_in_memory().unwrap();
        let id_t2 = NodeIdentity::generate_ephemeral().unwrap();
        let t2_node_id = id_t2.node_id.clone();
        assert_ne!(t1_node_id, t2_node_id);
        let engine_t2 = MeshSyncEngine::new(
            id_t2,
            "foreign-024".into(),
            "0.4.0".into(),
            store_t2.clone(),
        )
        .unwrap();
        let tok2 = engine_init.create_join_token_for(Some("foreign-024".into()));
        engine_t2
            .join_peer(&addr_init.to_string(), &tok2, Default::default())
            .await
            .expect("re-join after reset against paired Custom server must succeed in-place");

        server_task.abort();

        let saved_2 = store_init.get_server("foreign-024").unwrap().unwrap();
        assert_eq!(saved_2.source, ServerSource::Custom);
        assert_eq!(saved_2.status, ServerStatus::Online);
        assert_eq!(saved_2.node_id.as_deref(), Some(t2_node_id.as_str()));
        assert_eq!(saved_2.ssh.as_ref().and_then(|s| s.port), Some(2224));
        assert!(
            store_init.get_server("foreign-024-2").unwrap().is_none(),
            "in-place reconcile must not create foreign-024-2 duplicate"
        );
        assert!(
            store_t2
                .list_servers()
                .unwrap()
                .iter()
                .any(|s| s.node_id.as_deref() == Some(init_node_id.as_str())),
            "reset target must receive Welcome and record initiator as paired peer"
        );
    }

    #[tokio::test]
    async fn custom_peer_reset_to_legacy_with_new_identity_becomes_foreign_and_unreachable_offline()
    {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_old_peer = NodeIdentity::generate_ephemeral().unwrap();
        let id_new_legacy = NodeIdentity::generate_ephemeral().unwrap();
        assert_ne!(id_old_peer.node_id, id_new_legacy.node_id);

        // 1. Legacy 0.2.x listener with a brand-new NodeIdentity that accepts mTLS and immediately
        //    closes the connection upon receiving an Epoch 1 Hello frame.
        let (legacy_listener, legacy_addr) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &id_new_legacy)
                .await
                .unwrap();
        let legacy_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = legacy_listener.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    let _ = read_frame::<_, MeshFrame>(&mut sock).await;
                    drop(sock);
                });
            }
        });

        store
            .upsert_server(&ServerRecord {
                id: "foreign-024".into(),
                node_id: Some(id_old_peer.node_id.clone()),
                display_name: "foreign-024".into(),
                server_slug: Some("foreign-024".into()),
                server_slug_claimed: true,
                source: ServerSource::Custom,
                status: ServerStatus::Online,
                mesh_addr: Some(legacy_addr.to_string()),
                ..Default::default()
            })
            .unwrap();

        let engine =
            MeshSyncEngine::new(id_local, "hub".into(), "0.4.0".into(), store.clone()).unwrap();
        // Simulate an already-paired, previously compatible peer before the target reset.
        engine.mark_peer_compatible(&id_old_peer.node_id);

        let summary = engine.sync_all_peers_force().await.unwrap();
        legacy_task.abort();
        assert_eq!(summary.peers_foreign, 1);
        let after_legacy = store.get_server("foreign-024").unwrap().unwrap();
        assert_eq!(
            after_legacy.status,
            ServerStatus::Foreign,
            "paired Custom peer reset to legacy 0.2.x with new node_id must become Foreign in one sync cycle"
        );
        assert_eq!(
            after_legacy.node_id.as_deref(),
            Some(id_old_peer.node_id.as_str()),
            "unpinned Foreign probe must never overwrite stored node_id"
        );

        // 2. Different-identity Epoch-1 listener (unpaired/MITM) must become Offline, never Online.
        let id_impostor = NodeIdentity::generate_ephemeral().unwrap();
        let (imp_listener, imp_addr) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &id_impostor)
                .await
                .unwrap();
        let imp_nid = id_impostor.node_id.clone();
        let imp_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = imp_listener.accept().await else {
                    continue;
                };
                let imp_nid = imp_nid.clone();
                tokio::spawn(async move {
                    if read_frame::<_, MeshFrame>(&mut sock).await.is_ok() {
                        let _ = write_frame(
                            &mut sock,
                            &MeshFrame::HelloAck {
                                epoch: tmate_protocol::EPOCH,
                                l0_version: tmate_protocol::L0_VERSION,
                                l0_supported: tmate_protocol::L0_SUPPORTED,
                                protocol_version: tmate_protocol::PROTOCOL_VERSION,
                                min_supported_protocol: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
                                app_version: "0.4.0".into(),
                                node_id: imp_nid,
                                control_capabilities: Vec::new(),
                                assigned_server_slug: None,
                                control_only: false,
                                reason: None,
                            },
                        )
                        .await;
                    }
                });
            }
        });
        let mut rec = store.get_server("foreign-024").unwrap().unwrap();
        rec.status = ServerStatus::Online;
        rec.mesh_addr = Some(imp_addr.to_string());
        store.upsert_server(&rec).unwrap();
        engine.forget_incompatible_peer("foreign-024");
        engine.forget_incompatible_peer(&id_old_peer.node_id);
        engine.mark_peer_compatible(&id_old_peer.node_id);

        let summary_imp = engine.sync_all_peers_force().await.unwrap();
        imp_task.abort();
        assert_eq!(summary_imp.peers_offline, 1);
        let after_imp = store.get_server("foreign-024").unwrap().unwrap();
        assert_eq!(after_imp.status, ServerStatus::Offline);
        assert_eq!(
            after_imp.node_id.as_deref(),
            Some(id_old_peer.node_id.as_str())
        );
    }

    #[test]
    fn alias_bootstrap_auto_claims_unclaimed_node_and_preserves_claimed_node() {
        let store_hub = Store::open_in_memory().unwrap();
        let id_hub = NodeIdentity::generate_ephemeral().unwrap();
        let hub =
            MeshSyncEngine::new(id_hub, "hub".into(), "0.4.0".into(), store_hub.clone()).unwrap();

        // 1. Unclaimed node (`server_slug_claimed = false`, default hostname "ubuntu-2404")
        //    bootstrapped via SSH alias "gpu-lab" automatically claims "gpu-lab" as its Mesh name.
        let store_unclaimed = Store::open_in_memory().unwrap();
        let id_unclaimed = NodeIdentity::generate_ephemeral().unwrap();
        let unclaimed = MeshSyncEngine::new(
            id_unclaimed.clone(),
            "ubuntu-2404".into(),
            "0.4.0".into(),
            store_unclaimed.clone(),
        )
        .unwrap();
        assert!(!unclaimed.is_local_server_slug_claimed());

        let tok_gpu = hub.create_join_token_for(Some("gpu-lab".into()));
        let ack_unclaimed = hub
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    node_id: id_unclaimed.node_id.clone(),
                    server_slug: Some(unclaimed.local_server_slug()),
                    server_slug_claimed: false,
                    daemon_version: "0.4.0".into(),
                    mesh_addr: "10.0.0.21:9876".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok_gpu),
                },
                Some(&id_unclaimed.node_id),
            )
            .unwrap();
        match ack_unclaimed {
            MeshFrame::HelloAck {
                assigned_server_slug,
                control_only,
                ..
            } => {
                assert!(!control_only);
                assert_eq!(assigned_server_slug.as_deref(), Some("gpu-lab"));
                unclaimed
                    .apply_local_server_name(assigned_server_slug.as_deref().unwrap(), true, 0)
                    .unwrap();
            }
            other => panic!("expected HelloAck, got {other:?}"),
        }
        assert!(unclaimed.is_local_server_slug_claimed());
        assert_eq!(unclaimed.local_server_slug(), "gpu-lab");
        let saved_unclaimed = store_hub
            .list_servers()
            .unwrap()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(id_unclaimed.node_id.as_str()))
            .unwrap();
        assert_eq!(saved_unclaimed.server_slug.as_deref(), Some("gpu-lab"));
        assert_eq!(saved_unclaimed.display_name, "gpu-lab");
        assert!(saved_unclaimed.server_slug_claimed);

        // 2. Already-claimed node (`server_slug_claimed = true`, canonical name "bmg-dev")
        //    joined via a different local SSH alias "my-desk" keeps its canonical name "bmg-dev"
        //    while the initiator preserves "my-desk" as its local record id (secondary alias).
        let id_claimed = NodeIdentity::generate_ephemeral().unwrap();
        let tok_alias = hub.create_join_token_for(Some("my-desk".into()));
        let ack_claimed = hub
            .handle_incoming_authenticated(
                MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: PROTOCOL_VERSION,
                    min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                    node_id: id_claimed.node_id.clone(),
                    server_slug: Some("bmg-dev".into()),
                    server_slug_claimed: true,
                    daemon_version: "0.4.0".into(),
                    mesh_addr: "10.0.0.22:9876".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok_alias),
                },
                Some(&id_claimed.node_id),
            )
            .unwrap();
        match ack_claimed {
            MeshFrame::HelloAck {
                assigned_server_slug,
                control_only,
                ..
            } => {
                assert!(!control_only);
                assert_eq!(
                    assigned_server_slug, None,
                    "already-claimed node must keep its canonical name"
                );
            }
            other => panic!("expected HelloAck, got {other:?}"),
        }
        let saved_claimed = store_hub
            .list_servers()
            .unwrap()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(id_claimed.node_id.as_str()))
            .unwrap();
        assert_eq!(saved_claimed.id, "my-desk");
        assert_eq!(saved_claimed.server_slug.as_deref(), Some("bmg-dev"));
        assert_eq!(saved_claimed.display_name, "bmg-dev");
        assert!(saved_claimed.server_slug_claimed);
    }

    #[test]
    fn remote_causal_server_event_strips_custom_ssh_and_drops_stale_self_ghost() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        store
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(id.node_id.clone()),
                display_name: "foreign-024".into(),
                server_slug: Some("foreign-024".into()),
                server_slug_claimed: true,
                source: ServerSource::Local,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let engine =
            MeshSyncEngine::new(id, "foreign-024".into(), "0.4.0".into(), store.clone()).unwrap();

        // 1. Stale historical Custom/Online event for this same slug (old pre-reset node_id)
        //    with a Windows identity_file must be normalized and dropped as a self-ghost.
        let stale_self = ServerRecord {
            id: "foreign-024".into(),
            node_id: Some("node-old-pre-reset".into()),
            display_name: "foreign-024".into(),
            server_slug: Some("foreign-024".into()),
            server_slug_claimed: true,
            source: ServerSource::Custom,
            status: ServerStatus::Online,
            ssh: Some(tmate_domain::SshEndpoint {
                host_alias: "foreign-024".into(),
                hostname: "10.238.4.56".into(),
                user: Some("tmtest".into()),
                port: Some(2224),
                identity_file: Some(r"C:\Users\majian\AppData\Local\Temp\tm-scen-c-key".into()),
                proxy_jump: None,
                extra: Default::default(),
            }),
            mesh_addr: Some("172.18.0.2:9876".into()),
            ..Default::default()
        };
        let ev_self = CausalEvent {
            origin_node_id: "node-win-peer".into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp::now("node-win-peer"),
            entity_type: "server".into(),
            entity_id: "foreign-024".into(),
            payload_json: serde_json::to_string(&stale_self).unwrap(),
            extra: Default::default(),
        };

        // 2. Remote Custom event for a distinct peer must become MeshPeer with ssh stripped.
        let other_peer = ServerRecord {
            id: "other-box".into(),
            node_id: Some("node-other-box".into()),
            display_name: "other-box".into(),
            server_slug: Some("other-box".into()),
            server_slug_claimed: true,
            source: ServerSource::Custom,
            status: ServerStatus::Online,
            ssh: Some(tmate_domain::SshEndpoint {
                host_alias: "other-box".into(),
                hostname: "10.0.0.9".into(),
                user: Some("dev".into()),
                port: Some(2222),
                identity_file: Some(r"C:\Users\majian\.ssh\id_ed25519".into()),
                proxy_jump: None,
                extra: Default::default(),
            }),
            mesh_addr: Some("10.0.0.9:9876".into()),
            ..Default::default()
        };
        let ev_other = CausalEvent {
            origin_node_id: "node-win-peer".into(),
            origin_seq: 2,
            hlc: tmate_domain::HlcTimestamp::now("node-win-peer"),
            entity_type: "server".into(),
            entity_id: "other-box".into(),
            payload_json: serde_json::to_string(&other_peer).unwrap(),
            extra: Default::default(),
        };

        engine.apply_causal_batch(&[ev_self, ev_other]).unwrap();

        assert!(
            store.get_server("foreign-024").unwrap().is_none(),
            "stale historical Custom/Online self-slug event must not create a ghost row"
        );
        let saved_other = store.get_server("other-box").unwrap().unwrap();
        assert_eq!(saved_other.source, ServerSource::MeshPeer);
        assert!(saved_other.ssh.is_none());
        assert_eq!(saved_other.status, ServerStatus::Offline);
    }

    #[test]
    fn l3_wire_exports_and_causal_relay_never_leak_ssh_or_local_fields() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let local_nid = id.node_id.clone();

        store
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(local_nid.clone()),
                display_name: "hub".into(),
                server_slug: Some("hub".into()),
                server_slug_claimed: true,
                source: ServerSource::Local,
                status: ServerStatus::Online,
                default_workspace_root: Some("/srv/hub/workspaces".into()),
                path_aliases: vec![tmate_domain::PathAlias {
                    name: "models".into(),
                    local_path: "/data/models".into(),
                    read_only: true,
                    description: String::new(),
                    extra: Default::default(),
                }],
                local_venvs: vec![tmate_domain::LocalVenv {
                    name: "pt24".into(),
                    local_path: "/opt/venvs/pt24".into(),
                    python_version: None,
                    extra: Default::default(),
                }],
                ..Default::default()
            })
            .unwrap();

        // Linked MeshPeer carrying ~/.ssh/config endpoint + local alias id + overlay paths.
        store
            .upsert_server(&ServerRecord {
                id: "corp-secret-alias".into(),
                node_id: Some("node-linked-peer".into()),
                display_name: "gpu-01".into(),
                server_slug: Some("gpu-01".into()),
                server_slug_claimed: true,
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some("10.0.0.10:9876".into()),
                default_workspace_root: Some("/overlay/gpu01/ws".into()),
                path_aliases: vec![tmate_domain::PathAlias {
                    name: "overlay-alias".into(),
                    local_path: "/overlay/models".into(),
                    read_only: true,
                    description: String::new(),
                    extra: Default::default(),
                }],
                local_venvs: vec![tmate_domain::LocalVenv {
                    name: "overlay-venv".into(),
                    local_path: "/overlay/venv".into(),
                    python_version: None,
                    extra: Default::default(),
                }],
                ssh: Some(tmate_domain::SshEndpoint {
                    host_alias: "corp-secret-alias".into(),
                    hostname: "10.0.0.10".into(),
                    user: Some("secretuser".into()),
                    port: Some(2222),
                    identity_file: Some("/home/alice/.ssh/corp_ed25519".into()),
                    proxy_jump: Some("bastion.corp.internal".into()),
                    extra: Default::default(),
                }),
                ..Default::default()
            })
            .unwrap();

        // Paired Custom peer carrying local identity_file + Foreign peer for status test.
        store
            .upsert_server(&ServerRecord {
                id: "custom-alias".into(),
                node_id: Some("node-custom-peer".into()),
                display_name: "box-02".into(),
                server_slug: Some("box-02".into()),
                server_slug_claimed: true,
                source: ServerSource::Custom,
                status: ServerStatus::Online,
                mesh_addr: Some("10.0.0.20:9876".into()),
                ssh: Some(tmate_domain::SshEndpoint {
                    host_alias: "custom-alias".into(),
                    hostname: "10.0.0.20".into(),
                    user: Some("customuser".into()),
                    port: Some(2224),
                    identity_file: Some(r"C:\Users\bob\secret-key".into()),
                    proxy_jump: Some("jump.local".into()),
                    extra: Default::default(),
                }),
                ..Default::default()
            })
            .unwrap();

        store
            .upsert_server(&ServerRecord {
                id: "legacy-box".into(),
                node_id: Some("node-foreign-peer".into()),
                display_name: "legacy-box".into(),
                server_slug: Some("legacy-box".into()),
                server_slug_claimed: true,
                source: ServerSource::MeshPeer,
                status: ServerStatus::Foreign,
                mesh_addr: Some("10.0.0.30:9876".into()),
                ..Default::default()
            })
            .unwrap();

        let engine = MeshSyncEngine::new(id, "hub".into(), "0.4.0".into(), store.clone()).unwrap();

        let assert_no_ssh_leak = |label: &str, json: &str| {
            for forbidden in [
                "corp_ed25519",
                "secret-key",
                "secretuser",
                "customuser",
                "bastion.corp.internal",
                "jump.local",
                "corp-secret-alias",
                "custom-alias",
                "/overlay/gpu01/ws",
                "overlay-alias",
                "overlay-venv",
                "identity_file",
                "proxy_jump",
                "host_alias",
                "\"source\":\"custom\"",
            ] {
                assert!(
                    !json.contains(forbidden),
                    "{label} leaked forbidden local-only token '{forbidden}' in wire JSON: {json}"
                );
            }
        };

        // 1. GossipPeers / Welcome exportable list:
        //    - Sender's own Local record MUST preserve its path_aliases/local_venvs/default_workspace_root.
        //    - Other servers' overlay paths and ALL SSH endpoints MUST be stripped.
        let exported = engine.exportable_mesh_peers().unwrap();
        let gossip_json = serde_json::to_string(&exported).unwrap();
        assert_no_ssh_leak("exportable_mesh_peers", &gossip_json);
        let self_exported = exported
            .iter()
            .find(|s| s.node_id.as_deref() == Some(local_nid.as_str()))
            .expect("sender's own record must be exported");
        assert_eq!(
            self_exported.default_workspace_root.as_deref(),
            Some("/srv/hub/workspaces")
        );
        assert_eq!(self_exported.path_aliases.len(), 1);
        assert_eq!(self_exported.path_aliases[0].name, "models");
        assert_eq!(self_exported.local_venvs.len(), 1);
        assert_eq!(self_exported.local_venvs[0].name, "pt24");

        // 1b. Remote receiver Y receives X's GossipPeers: Y keeps X's own paths, strips overlays/ssh.
        let store_y = Store::open_in_memory().unwrap();
        let id_y = NodeIdentity::generate_ephemeral().unwrap();
        store_y
            .upsert_server(&ServerRecord {
                id: "hub".into(),
                node_id: Some(local_nid.clone()),
                display_name: "hub".into(),
                server_slug: Some("hub".into()),
                server_slug_claimed: true,
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let engine_y =
            MeshSyncEngine::new(id_y, "peer-y".into(), "0.4.0".into(), store_y.clone()).unwrap();
        engine_y.mark_peer_compatible(&local_nid);
        let gossip_reply = engine_y
            .handle_incoming_authenticated(
                MeshFrame::GossipPeers { peers: exported },
                Some(&local_nid),
            )
            .unwrap();
        assert!(matches!(gossip_reply, MeshFrame::GossipPeers { .. }));
        let x_on_y = store_y.get_server("hub").unwrap().unwrap();
        assert_eq!(
            x_on_y.default_workspace_root.as_deref(),
            Some("/srv/hub/workspaces")
        );
        assert_eq!(x_on_y.path_aliases.len(), 1);
        assert_eq!(x_on_y.local_venvs.len(), 1);
        assert!(x_on_y.ssh.is_none());
        let gpu_on_y = store_y.get_server("gpu-01").unwrap().unwrap();
        assert!(gpu_on_y.default_workspace_root.is_none());
        assert!(gpu_on_y.path_aliases.is_empty());
        assert!(gpu_on_y.local_venvs.is_empty());
        assert!(gpu_on_y.ssh.is_none());

        // 2. Hello accept against Custom server must emit a sanitized causal event.
        let tok = engine.create_join_token_for(Some("custom-alias".into()));
        let hello = MeshFrame::Hello {
            epoch: tmate_protocol::EPOCH,
            l0_supported: tmate_protocol::L0_SUPPORTED,
            protocol_version: tmate_protocol::PROTOCOL_VERSION,
            min_supported_protocol: tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION,
            daemon_version: "0.4.0".into(),
            node_id: "node-custom-peer".into(),
            server_slug: Some("box-02".into()),
            server_slug_claimed: true,
            mesh_addr: "10.0.0.20:9876".into(),
            join_token: Some(tok),
            control_capabilities: Vec::new(),
        };
        engine
            .handle_incoming_authenticated(hello, Some("node-custom-peer"))
            .unwrap();

        // 3. Inbound unsanitized remote SyncBatch must be sanitized BEFORE persisting/relaying,
        //    and must preserve Foreign status on existing Foreign peers.
        let dirty_foreign = ServerRecord {
            id: "legacy-box".into(),
            node_id: Some("node-foreign-peer".into()),
            display_name: "legacy-box".into(),
            server_slug: Some("legacy-box".into()),
            server_slug_claimed: true,
            source: ServerSource::Custom,
            status: ServerStatus::Online,
            ssh: Some(tmate_domain::SshEndpoint {
                host_alias: "corp-secret-alias".into(),
                hostname: "10.0.0.30".into(),
                user: Some("secretuser".into()),
                port: Some(2229),
                identity_file: Some("/home/alice/.ssh/corp_ed25519".into()),
                proxy_jump: Some("bastion.corp.internal".into()),
                extra: Default::default(),
            }),
            ..Default::default()
        };
        let dirty_ev = CausalEvent {
            origin_node_id: "node-unpatched-peer".into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp::now("node-unpatched-peer"),
            entity_type: "server".into(),
            entity_id: "legacy-box".into(),
            payload_json: serde_json::to_string(&dirty_foreign).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[dirty_ev]).unwrap();

        // Existing Foreign status must be preserved (never downgraded to Offline).
        assert_eq!(
            store.get_server("legacy-box").unwrap().unwrap().status,
            ServerStatus::Foreign
        );

        // Both persisted causal_events and SyncRequest -> SyncBatch relay must be 100% clean.
        let stored_events = store
            .events_missing_for(&tmate_domain::VersionVector::default())
            .unwrap();
        let stored_json = serde_json::to_string(&stored_events).unwrap();
        assert_no_ssh_leak("persisted causal_events", &stored_json);

        let sync_reply = engine
            .handle_incoming_authenticated(
                MeshFrame::SyncRequest {
                    version_vector: tmate_domain::VersionVector::default(),
                },
                Some("node-linked-peer"),
            )
            .unwrap();
        let relay_json = serde_json::to_string(&sync_reply).unwrap();
        assert_no_ssh_leak("SyncBatch relay", &relay_json);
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

    #[test]
    fn late_owner_replay_never_revives_owner_deleted_workspace_or_pane() {
        let owner_node = "node-owner";
        let owner = Store::open_in_memory().unwrap();
        let ws = tmate_domain::WorkspaceRecord {
            id: "ws-gone".into(),
            name: "repo".into(),
            primary_server_id: "owner".into(),
            workspace_num: 1,
            ..Default::default()
        };
        let pane = tmate_domain::PaneRecord {
            id: "pane-gone".into(),
            server_id: "owner".into(),
            workspace_id: ws.id.clone(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            status: tmate_domain::PaneStatus::Completed,
            ..Default::default()
        };
        let ws_ev = owner
            .append_local_causal_event(
                owner_node,
                "workspace",
                &ws.id,
                &serde_json::to_string(&ws).unwrap(),
            )
            .unwrap();
        let pane_ev = owner
            .append_local_causal_event(
                owner_node,
                "pane",
                &pane.id,
                &serde_json::to_string(&pane).unwrap(),
            )
            .unwrap();
        let pane_del = owner
            .append_local_causal_event(owner_node, "pane_deleted", &pane.id, "{}")
            .unwrap();
        let ws_del = owner
            .append_local_causal_event(owner_node, "workspace_deleted", &ws.id, "{}")
            .unwrap();

        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        store
            .upsert_server(&ServerRecord {
                id: "owner".into(),
                node_id: Some(owner_node.into()),
                display_name: "owner".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        // A non-owner tombstone for the same ids must not block the owner's records.
        let forged = CausalEvent {
            origin_node_id: "node-impostor".into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp::now("node-impostor"),
            entity_type: "workspace_deleted".into(),
            entity_id: ws.id.clone(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[forged]).unwrap();
        // Tombstones arrive first (e.g. relayed), the materializations replay late.
        engine.apply_causal_batch(&[pane_del, ws_del]).unwrap();
        engine.apply_causal_batch(&[ws_ev, pane_ev]).unwrap();
        assert!(store.get_workspace(&ws.id).unwrap().is_none());
        assert!(store.get_pane(&pane.id).unwrap().is_none());

        // Control: without an owner tombstone, the same late events materialize.
        let other = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), other.clone()).unwrap();
        let replay = owner
            .events_missing_for(&Default::default())
            .unwrap()
            .into_iter()
            .filter(|e| e.entity_type == "workspace" || e.entity_type == "pane")
            .collect::<Vec<_>>();
        engine.apply_causal_batch(&replay).unwrap();
        assert!(other.get_workspace(&ws.id).unwrap().is_some());
        assert!(other.get_pane(&pane.id).unwrap().is_some());
    }

    #[test]
    fn recorded_owner_tombstones_are_rematerialized_by_startup_reconcile() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let owner_node = "node-peer-a";
        store
            .upsert_server(&ServerRecord {
                id: "peer-a".into(),
                node_id: Some(owner_node.into()),
                display_name: "peer-a".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let now = Utc::now();
        for ws in ["ws-gone", "ws-kept"] {
            store
                .upsert_workspace(&tmate_domain::WorkspaceRecord {
                    id: ws.into(),
                    name: "repo".into(),
                    primary_server_id: "peer-a".into(),
                    workspace_num: 1,
                    updated_at: now,
                    ..Default::default()
                })
                .unwrap();
        }
        for (pane, ws) in [("pane-in-gone", "ws-gone"), ("pane-gone", "ws-kept")] {
            store
                .upsert_pane(&tmate_domain::PaneRecord {
                    id: pane.into(),
                    server_id: "peer-a".into(),
                    workspace_id: ws.into(),
                    status: tmate_domain::PaneStatus::Running,
                    created_at: now,
                    updated_at: now,
                    ..Default::default()
                })
                .unwrap();
        }
        let event = |origin: &str, seq: u64, kind: &str, entity: &str| CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp::now(origin),
            entity_type: kind.into(),
            entity_id: entity.into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        // The daemon stopped after recording the inbound events, before deleting the mirrors.
        let owner_ws = event(owner_node, 1, "workspace_deleted", "ws-gone");
        let owner_pane = event(owner_node, 2, "pane_deleted", "pane-gone");
        let forged = event("node-impostor", 1, "workspace_deleted", "ws-kept");
        for ev in [&owner_ws, &owner_pane, &forged] {
            assert!(store.apply_remote_causal_event(ev).unwrap());
        }
        // A replay is deduplicated and would never materialize the deletion again.
        assert_eq!(
            engine
                .apply_causal_batch(std::slice::from_ref(&owner_ws))
                .unwrap(),
            0
        );
        assert!(store.get_workspace("ws-gone").unwrap().is_some());

        // The periodic retry only runs after a recorded delete failure.
        assert_eq!(engine.retry_dirty_mirror_deletes(), 0);
        assert!(store.get_workspace("ws-gone").unwrap().is_some());
        engine.mirror_reconcile_dirty.store(true, Ordering::SeqCst);
        assert_eq!(engine.retry_dirty_mirror_deletes(), 2);
        assert!(!engine.mirror_reconcile_dirty.load(Ordering::SeqCst));
        assert!(store.get_workspace("ws-gone").unwrap().is_none());
        assert!(store.get_pane("pane-in-gone").unwrap().is_none());
        assert!(store.get_pane("pane-gone").unwrap().is_none());
        assert!(store.get_workspace("ws-kept").unwrap().is_some());
        assert_eq!(engine.reconcile_tombstoned_mirrors(), 0);
    }

    #[test]
    fn mirror_read_errors_keep_tombstones_unstored_and_mark_old_ones_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("mesh.db");
        let store = Store::open(&db).unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let owner_node = "node-peer-a";
        store
            .upsert_server(&ServerRecord {
                id: "peer-a".into(),
                node_id: Some(owner_node.into()),
                display_name: "peer-a".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let now = Utc::now();
        store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-gone".into(),
                name: "repo".into(),
                primary_server_id: "peer-a".into(),
                workspace_num: 1,
                updated_at: now,
                ..Default::default()
            })
            .unwrap();
        let event = |seq: u64, kind: &str, entity: &str| CausalEvent {
            origin_node_id: owner_node.into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp::now(owner_node),
            entity_type: kind.into(),
            entity_id: entity.into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };

        // The mirror cannot even be read while the tombstone is materialized.
        let side = rusqlite::Connection::open(&db).unwrap();
        side.execute_batch("ALTER TABLE workspaces RENAME TO workspaces_hidden;")
            .unwrap();
        assert!(
            engine
                .apply_causal_batch(&[event(1, "workspace_deleted", "ws-gone")])
                .is_err(),
            "a failed read is reported, not swallowed"
        );
        assert!(
            !store
                .has_causal_event("workspace_deleted", "ws-gone")
                .unwrap(),
            "the tombstone stays unstored so the owner resends it"
        );
        assert!(!store.version_vector().unwrap().contains_key(owner_node));
        // A tombstone journaled without its delete (older build) is retried by the rescan.
        store
            .apply_remote_causal_event(&event(1, "workspace_deleted", "ws-gone"))
            .unwrap();
        assert_eq!(engine.reconcile_tombstoned_mirrors(), 0);
        assert!(engine.mirror_reconcile_dirty.load(Ordering::SeqCst));

        side.execute_batch("ALTER TABLE workspaces_hidden RENAME TO workspaces;")
            .unwrap();
        assert_eq!(engine.retry_dirty_mirror_deletes(), 1);
        assert!(store.get_workspace("ws-gone").unwrap().is_none());
        assert!(!engine.mirror_reconcile_dirty.load(Ordering::SeqCst));
    }

    #[test]
    fn workspace_and_pane_tombstones_require_owner_and_unknown_types_are_ignored() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let owner_node = "node-peer-a";
        let impostor_node = "node-peer-b";
        store
            .upsert_server(&ServerRecord {
                id: "peer-a".into(),
                node_id: Some(owner_node.into()),
                display_name: "peer-a".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let now = Utc::now();
        store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-peer-a".into(),
                name: "repo".into(),
                primary_server_id: "peer-a".into(),
                root_path: "/home/u/repo".into(),
                workspace_num: 1,
                updated_at: now,
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_pane(&tmate_domain::PaneRecord {
                id: "pane-peer-a".into(),
                server_id: "peer-a".into(),
                workspace_id: "ws-peer-a".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                status: tmate_domain::PaneStatus::Running,
                created_at: now,
                updated_at: now,
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_pane(&tmate_domain::PaneRecord {
                id: "pane-standalone".into(),
                server_id: "peer-a".into(),
                workspace_id: "ws-other".into(),
                workspace_num: 2,
                tab_num: 1,
                pane_num: 1,
                status: tmate_domain::PaneStatus::Running,
                created_at: now,
                updated_at: now,
                ..Default::default()
            })
            .unwrap();

        // Impostor tombstones MUST be ignored.
        let forged_ws = CausalEvent {
            origin_node_id: impostor_node.into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp::now(impostor_node),
            entity_type: "workspace_deleted".into(),
            entity_id: "ws-peer-a".into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        let forged_pane = CausalEvent {
            origin_node_id: impostor_node.into(),
            origin_seq: 2,
            hlc: tmate_domain::HlcTimestamp::now(impostor_node),
            entity_type: "pane_deleted".into(),
            entity_id: "pane-standalone".into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        // Unknown future entity_type (N-1 forward-compat) MUST succeed cleanly as a no-op.
        let unknown_future = CausalEvent {
            origin_node_id: owner_node.into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp::now(owner_node),
            entity_type: "future_tombstone_v99".into(),
            entity_id: "id-1".into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        engine
            .apply_causal_batch(&[forged_ws, forged_pane, unknown_future])
            .unwrap();
        assert!(store.get_workspace("ws-peer-a").unwrap().is_some());
        assert!(store.get_pane("pane-peer-a").unwrap().is_some());
        assert!(store.get_pane("pane-standalone").unwrap().is_some());

        // Authentic owner tombstones MUST delete workspace (+ its panes) and standalone pane.
        let owner_ws_del = CausalEvent {
            origin_node_id: owner_node.into(),
            origin_seq: 2,
            hlc: tmate_domain::HlcTimestamp::now(owner_node),
            entity_type: "workspace_deleted".into(),
            entity_id: "ws-peer-a".into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        let owner_pane_del = CausalEvent {
            origin_node_id: owner_node.into(),
            origin_seq: 3,
            hlc: tmate_domain::HlcTimestamp::now(owner_node),
            entity_type: "pane_deleted".into(),
            entity_id: "pane-standalone".into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        engine
            .apply_causal_batch(&[owner_ws_del, owner_pane_del])
            .unwrap();
        assert!(store.get_workspace("ws-peer-a").unwrap().is_none());
        assert!(store.get_pane("pane-peer-a").unwrap().is_none());
        assert!(store.get_pane("pane-standalone").unwrap().is_none());
    }

    #[test]
    fn owner_routed_approval_merges_only_owner_updates_without_rollback() {
        use tmate_domain::ApprovalStatus;
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let owner = "node-peer-a";
        let other = "node-peer-b";
        let card = |server_id: &str, status, version| ApprovalItem {
            id: "apr-tmsg-q1".into(),
            server_id: server_id.into(),
            kind: tmate_domain::APPROVAL_KIND_TEAM_DECISION.into(),
            pane_id: Some("pane-asker".into()),
            status,
            version,
            ..Default::default()
        };
        let ev = |origin: &str, seq: u64, item: &ApprovalItem| CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp::now(origin),
            entity_type: "approval".into(),
            entity_id: item.id.clone(),
            payload_json: serde_json::to_string(item).unwrap(),
            extra: Default::default(),
        };
        let status = || store.get_approval("apr-tmsg-q1").unwrap().map(|a| a.status);

        engine
            .apply_causal_batch(&[ev(owner, 1, &card(owner, ApprovalStatus::Pending, 1))])
            .unwrap();
        assert_eq!(status(), Some(ApprovalStatus::Pending));
        // An N-1 non-owner's local fallback decision (even claiming itself as owner) is ignored.
        engine
            .apply_causal_batch(&[
                ev(other, 1, &card(owner, ApprovalStatus::Approved, 2)),
                ev(other, 2, &card(other, ApprovalStatus::Approved, 3)),
            ])
            .unwrap();
        assert_eq!(status(), Some(ApprovalStatus::Pending));
        // Mixed-version upgrade: this node (as N-1) decided its copy while the owner was
        // offline. The owner's real same-version decision still replaces it.
        store
            .upsert_approval(&card(owner, ApprovalStatus::Approved, 2))
            .unwrap();
        engine
            .apply_causal_batch(&[ev(owner, 2, &card(owner, ApprovalStatus::Rejected, 2))])
            .unwrap();
        assert_eq!(status(), Some(ApprovalStatus::Rejected));
        // The owner's copy never rolls back to a lower version.
        engine
            .apply_causal_batch(&[ev(owner, 3, &card(owner, ApprovalStatus::Pending, 1))])
            .unwrap();
        assert_eq!(status(), Some(ApprovalStatus::Rejected));
        // Protection follows the local card: a non-owner cannot downgrade it to unprotected.
        let downgraded = ApprovalItem {
            kind: "ssh_sign".into(),
            status: ApprovalStatus::Approved,
            version: 9,
            ..card(other, ApprovalStatus::Approved, 9)
        };
        engine
            .apply_causal_batch(&[ev(other, 3, &downgraded)])
            .unwrap();
        assert_eq!(status(), Some(ApprovalStatus::Rejected));
        // A card the local node owns is never decided by a remote origin.
        let mine = ApprovalItem {
            id: "apr-tmsg-q2".into(),
            ..card(&engine.local_node_id, ApprovalStatus::Pending, 1)
        };
        store.upsert_approval(&mine).unwrap();
        let forged = ApprovalItem {
            status: ApprovalStatus::Approved,
            version: 2,
            ..mine.clone()
        };
        engine.apply_causal_batch(&[ev(owner, 4, &forged)]).unwrap();
        assert_eq!(
            store.get_approval("apr-tmsg-q2").unwrap().unwrap().status,
            ApprovalStatus::Pending
        );
    }

    #[test]
    fn startup_replay_corrects_journaled_but_unmaterialized_owner_approvals() {
        use tmate_domain::ApprovalStatus;
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let owner = "node-peer-a";
        let ev = |seq: u64, item: &ApprovalItem| CausalEvent {
            origin_node_id: owner.into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp::now(owner),
            entity_type: "approval".into(),
            entity_id: item.id.clone(),
            payload_json: serde_json::to_string(item).unwrap(),
            extra: Default::default(),
        };
        // An older build decided its copy locally (wrong v2) and journaled the owner's real v2
        // without materializing it; a journaled event is never applied again by sync.
        let gate = ApprovalItem {
            id: "apr-tmsg-q1".into(),
            server_id: owner.into(),
            kind: tmate_domain::APPROVAL_KIND_TEAM_DECISION.into(),
            pane_id: Some("pane-asker".into()),
            status: ApprovalStatus::Approved,
            version: 2,
            ..Default::default()
        };
        store.upsert_approval(&gate).unwrap();
        let owner_gate = ApprovalItem {
            status: ApprovalStatus::Rejected,
            ..gate.clone()
        };
        // A legacy unrouted Bot copy that names its owner, which later stamped itself as
        // executor. (A copy stored as `"local"` names no owner and is never claimed.)
        let bot = ApprovalItem {
            id: "apr-bot".into(),
            server_id: owner.into(),
            kind: "bot_push_gate".into(),
            bot_run_id: Some("run-1".into()),
            ..Default::default()
        };
        store.upsert_approval(&bot).unwrap();
        let owner_bot = ApprovalItem {
            executor_node_id: Some(owner.into()),
            status: ApprovalStatus::Approved,
            version: 2,
            ..bot.clone()
        };
        for e in [ev(1, &owner_gate), ev(2, &owner_bot)] {
            assert!(store.apply_remote_causal_event(&e).unwrap());
        }
        engine.apply_causal_batch(&[ev(1, &owner_gate)]).unwrap();
        assert_eq!(
            store.get_approval("apr-tmsg-q1").unwrap().unwrap().status,
            ApprovalStatus::Approved,
            "an already-journaled event is not re-applied by sync"
        );

        assert_eq!(engine.replay_stored_approval_events(), 2);
        assert_eq!(
            store.get_approval("apr-tmsg-q1").unwrap().unwrap().status,
            ApprovalStatus::Rejected
        );
        let bot_now = store.get_approval("apr-bot").unwrap().unwrap();
        assert!(bot_now.is_owner_routed() && bot_now.status == ApprovalStatus::Approved);
        assert_eq!(engine.replay_stored_approval_events(), 0, "idempotent");
    }

    #[test]
    fn late_team_snapshot_cannot_point_members_back_at_a_rebound_alias() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        // "worker" was rebound to node-new; node-old's mirrors were rekeyed to "worker-old".
        for (key, node) in [("worker", "node-new"), ("worker-old", "node-old")] {
            store
                .upsert_server(&ServerRecord {
                    id: key.into(),
                    node_id: Some(node.into()),
                    display_name: key.into(),
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    ..Default::default()
                })
                .unwrap();
        }
        let now = Utc::now();
        store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-old".into(),
                primary_server_id: "worker-old".into(),
                workspace_num: 1,
                updated_at: now,
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_pane(&tmate_domain::PaneRecord {
                id: "pane-old".into(),
                server_id: "worker-old".into(),
                workspace_id: "ws-old".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                created_at: now,
                updated_at: now,
                ..Default::default()
            })
            .unwrap();
        let member =
            |id: &str, server: &str, ws: &str, pane: Option<&str>| tmate_domain::TeamMember {
                id: id.into(),
                server_id: server.into(),
                workspace_id: ws.into(),
                pane_id: pane.map(Into::into),
                ..Default::default()
            };
        let team = tmate_domain::Team {
            id: "team-x".into(),
            updated_at_ms: 5,
            members: vec![
                // Stale alias from before the rekey: must follow the pane's mirror.
                member("m1", "worker", "ws-old", Some("pane-old")),
                // Workspace-only member, same stale alias.
                member("m2", "worker", "ws-old", None),
                // Already names the owner NodeId: keep that representation.
                member("m3", "node-old", "ws-old", Some("pane-old")),
                // Unknown pane/workspace: nothing local to anchor on, leave as sent.
                member("m4", "worker", "ws-new", Some("pane-new")),
            ],
            ..Default::default()
        };
        let ev = CausalEvent {
            origin_node_id: "node-new".into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp::now("node-new"),
            entity_type: "team".into(),
            entity_id: "team-x".into(),
            payload_json: serde_json::to_string(&team).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[ev]).unwrap();

        let stored = store.get_team("team-x").unwrap().unwrap();
        let servers: Vec<&str> = stored
            .members
            .iter()
            .map(|m| m.server_id.as_str())
            .collect();
        assert_eq!(servers, ["worker-old", "worker-old", "node-old", "worker"]);
    }

    /// Review P1: a deleted Team is never rebuilt on a receiver, whether the stale snapshot
    /// precedes the delete, follows it in the same batch (origin wall clock stepped back), or
    /// arrives in a later batch.
    #[test]
    fn team_tombstone_blocks_stale_snapshots_in_any_delivery_order() {
        let team = |id: &str| tmate_domain::Team {
            id: id.into(),
            name: "gone".into(),
            updated_at_ms: 10,
            ..Default::default()
        };
        let ev = |seq: u64, wall_ms: i64, entity_type: &str, id: &str| CausalEvent {
            origin_node_id: "node-peer".into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms,
                logical: 0,
                node_id: "node-peer".into(),
            },
            entity_type: entity_type.into(),
            entity_id: id.into(),
            payload_json: if entity_type == "team" {
                serde_json::to_string(&team(id)).unwrap()
            } else {
                "{}".into()
            },
            extra: Default::default(),
        };
        let receiver = || {
            let store = Store::open_in_memory().unwrap();
            let id = NodeIdentity::generate_ephemeral().unwrap();
            let engine =
                MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
            (store, engine)
        };

        // In order: [upsert, delete].
        let (store, engine) = receiver();
        engine
            .apply_causal_batch(&[
                ev(1, 1_000, "team", "team-a"),
                ev(2, 2_000, "team_deleted", "team-a"),
            ])
            .unwrap();
        assert!(store.get_team("team-a").unwrap().is_none());

        // Same batch, wall clock stepped back: [delete, upsert].
        let (store, engine) = receiver();
        engine
            .apply_causal_batch(&[
                ev(2, 500, "team_deleted", "team-b"),
                ev(1, 1_000, "team", "team-b"),
            ])
            .unwrap();
        assert!(
            store.get_team("team-b").unwrap().is_none(),
            "a snapshot after the delete in one batch must not revive the Team"
        );

        // Split batches: the stale snapshot arrives late.
        let (store, engine) = receiver();
        engine
            .apply_causal_batch(&[ev(2, 2_000, "team_deleted", "team-c")])
            .unwrap();
        engine
            .apply_causal_batch(&[ev(1, 1_000, "team", "team-c")])
            .unwrap();
        assert!(
            store.get_team("team-c").unwrap().is_none(),
            "a late snapshot must not revive the Team"
        );

        // Tombstone already recorded but the row survived (crash before removal, or revived by
        // an older build): a redelivered (deduplicated) delete still clears it.
        store.upsert_team(&team("team-c")).unwrap();
        engine
            .apply_causal_batch(&[ev(2, 2_000, "team_deleted", "team-c")])
            .unwrap();
        assert!(
            store.get_team("team-c").unwrap().is_none(),
            "a redelivered delete must clear a Team row left behind its tombstone"
        );

        // `(origin, seq)` slot already taken by another event (peer restored from an old backup
        // reuses its seq): the deduplicated delete carries no tombstone for this Team here.
        let (store, engine) = receiver();
        engine
            .apply_causal_batch(&[ev(2, 1_000, "team", "team-other")])
            .unwrap();
        store.upsert_team(&team("team-d")).unwrap();
        engine
            .apply_causal_batch(&[ev(2, 2_000, "team_deleted", "team-d")])
            .unwrap();
        assert!(
            store.get_team("team-d").unwrap().is_some(),
            "a seq collision must not delete a Team without its own tombstone"
        );
    }
    #[test]
    fn todo_events_replicate_with_hlc_lww_tombstone_and_extra_in_any_order() {
        let receiver = || {
            let store = Store::open_in_memory().unwrap();
            let id = NodeIdentity::generate_ephemeral().unwrap();
            let engine =
                MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
            (store, engine)
        };
        let events_of = |store: &Store| -> Vec<CausalEvent> {
            store
                .list_causal_events_of_type_after("todo", 0)
                .unwrap()
                .into_iter()
                .map(|(_, ev)| ev)
                .collect()
        };
        let mut item = tmate_domain::TodoItem {
            id: "todo-1".into(),
            title: "first".into(),
            ..Default::default()
        };
        item.extra
            .insert("future_field".into(), serde_json::json!(7));

        // Node A creates, node C (having synced) edits, node A deletes later.
        let node_a = Store::open_in_memory().unwrap();
        node_a.insert_local_todo("node-a", &item).unwrap();
        let (node_c, engine_c) = receiver();
        engine_c.apply_causal_batch(&events_of(&node_a)).unwrap();
        node_c
            .mutate_local_todo("node-c", "todo-1", |t| t.title = "edited on c".into())
            .unwrap()
            .unwrap();
        let mut history = events_of(&node_a);
        history.extend(
            events_of(&node_c)
                .into_iter()
                .filter(|e| e.origin_node_id == "node-c"),
        );

        for batch in [history.clone(), history.iter().rev().cloned().collect()] {
            let (store, engine) = receiver();
            engine.apply_causal_batch(&batch).unwrap();
            let got = store.get_todo("todo-1").unwrap().unwrap();
            assert_eq!(got.title, "edited on c", "newer HLC wins in any order");
            assert_eq!(got.extra["future_field"], 7, "unknown fields survive relay");
        }

        node_a
            .mutate_local_todo("node-a", "todo-1", |t| t.deleted = true)
            .unwrap()
            .unwrap();
        let delete: Vec<_> = events_of(&node_a)
            .into_iter()
            .filter(|e| e.payload_json.contains("\"deleted\":true"))
            .collect();
        assert_eq!(delete.len(), 1);
        for batch in [
            [history.clone(), delete.clone()].concat(),
            [delete.clone(), history.clone()].concat(),
        ] {
            let (store, engine) = receiver();
            engine.apply_causal_batch(&batch).unwrap();
            assert!(store.get_todo("todo-1").unwrap().unwrap().deleted);
            assert!(store.list_todos().unwrap().is_empty());
        }
    }
    #[test]
    fn inbound_todo_events_announce_only_projection_changes() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let mut changes = engine.subscribe_todo_changes();
        let ev = |seq: u64, wall_ms: i64, title: &str| CausalEvent {
            origin_node_id: "node-b".into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms,
                logical: 0,
                node_id: "node-b".into(),
            },
            entity_type: "todo".into(),
            entity_id: "todo-1".into(),
            payload_json: serde_json::to_string(&tmate_domain::TodoItem {
                id: "todo-1".into(),
                title: title.into(),
                ..Default::default()
            })
            .unwrap(),
            extra: Default::default(),
        };
        let newer = ev(2, 2_000, "new");
        assert_eq!(
            engine
                .apply_causal_batch(std::slice::from_ref(&newer))
                .unwrap(),
            1
        );
        assert_eq!(changes.try_recv().unwrap(), "todo-1");
        // A duplicate, or an older write that loses LWW, changes nothing visible.
        assert_eq!(engine.apply_causal_batch(&[newer]).unwrap(), 0);
        assert_eq!(
            engine.apply_causal_batch(&[ev(1, 1_000, "old")]).unwrap(),
            1
        );
        assert!(changes.try_recv().is_err());
        assert_eq!(store.get_todo("todo-1").unwrap().unwrap().title, "new");
        assert_eq!(store.version_vector().unwrap()["node-b"], 2);
    }
    #[test]
    fn failed_todo_projection_fails_the_batch_without_advancing_the_vector() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let store = Store::open(&db).unwrap();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_todo BEFORE INSERT ON todos
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let ev = CausalEvent {
            origin_node_id: "node-b".into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 1_000,
                logical: 0,
                node_id: "node-b".into(),
            },
            entity_type: "todo".into(),
            entity_id: "todo-1".into(),
            payload_json: serde_json::to_string(&tmate_domain::TodoItem {
                id: "todo-1".into(),
                title: "t".into(),
                ..Default::default()
            })
            .unwrap(),
            extra: Default::default(),
        };
        assert!(engine.apply_causal_batch(&[ev]).is_err());
        assert!(!store.version_vector().unwrap().contains_key("node-b"));
        assert!(store.get_todo("todo-1").unwrap().is_none());
    }
    #[test]
    fn a_failed_todo_never_lets_a_later_event_of_its_origin_pass_the_gap() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let store = Store::open(&db).unwrap();
        let fault = rusqlite::Connection::open(&db).unwrap();
        fault
            .execute_batch(
                "CREATE TRIGGER fail_todo BEFORE INSERT ON todos
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        // The origin node's own log: todo (seq 1) then a server update (seq 2).
        let source = Store::open_in_memory().unwrap();
        source
            .insert_local_todo(
                "node-b",
                &tmate_domain::TodoItem {
                    id: "todo-1".into(),
                    title: "t".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let server = ServerRecord {
            id: "peer-b".into(),
            node_id: Some("node-b".into()),
            display_name: "peer-b".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            ..Default::default()
        };
        source
            .apply_remote_causal_event(&CausalEvent {
                origin_node_id: "node-b".into(),
                origin_seq: 2,
                hlc: tmate_domain::HlcTimestamp {
                    wall_ms: 2_000,
                    logical: 0,
                    node_id: "node-b".into(),
                },
                entity_type: "server".into(),
                entity_id: "peer-b".into(),
                payload_json: serde_json::to_string(&server).unwrap(),
                extra: Default::default(),
            })
            .unwrap();
        // An unrelated origin in the same batch is unaffected by node-b's failure.
        let other = CausalEvent {
            origin_node_id: "node-c".into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 3_000,
                logical: 0,
                node_id: "node-c".into(),
            },
            entity_type: "team_message".into(),
            entity_id: "tmsg-x".into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        let pull = |vv: &VersionVector| source.events_missing_for(vv).unwrap();

        let mut batch = pull(&VersionVector::new());
        assert_eq!(batch.len(), 2);
        batch.push(other);
        assert!(engine.apply_causal_batch(&batch).is_err());
        let vv = store.version_vector().unwrap();
        assert!(
            !vv.contains_key("node-b"),
            "seq 2 must not be stored ahead of the failed seq 1: {vv:?}"
        );
        assert_eq!(vv.get("node-c"), Some(&1));

        // Fault cleared: the next incremental pull resends everything missing and recovers.
        fault.execute_batch("DROP TRIGGER fail_todo;").unwrap();
        let retry = pull(&store.version_vector().unwrap());
        assert_eq!(retry.len(), 2);
        engine.apply_causal_batch(&retry).unwrap();
        assert_eq!(store.get_todo("todo-1").unwrap().unwrap().title, "t");
        assert_eq!(store.version_vector().unwrap()["node-b"], 2);
    }
    #[test]
    fn a_failed_workspace_projection_never_lets_a_later_event_of_its_origin_pass_the_gap() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let store = Store::open(&db).unwrap();
        let fault = rusqlite::Connection::open(&db).unwrap();
        // Materializing the first workspace fails (storage error / cut short).
        fault
            .execute_batch(
                "CREATE TRIGGER fail_ws BEFORE INSERT ON workspaces WHEN NEW.id = 'ws-1'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        // The origin node's own log: two workspaces (seq 1, seq 2).
        let source = Store::open_in_memory().unwrap();
        for seq in 1..=2u64 {
            let ws = tmate_domain::WorkspaceRecord {
                id: format!("ws-{seq}"),
                name: "repo".into(),
                primary_server_id: "peer-b".into(),
                workspace_num: seq as u32,
                ..Default::default()
            };
            source
                .apply_remote_causal_event(&CausalEvent {
                    origin_node_id: "node-b".into(),
                    origin_seq: seq,
                    hlc: tmate_domain::HlcTimestamp {
                        wall_ms: 1_000 * seq as i64,
                        logical: 0,
                        node_id: "node-b".into(),
                    },
                    entity_type: "workspace".into(),
                    entity_id: ws.id.clone(),
                    payload_json: serde_json::to_string(&ws).unwrap(),
                    extra: Default::default(),
                })
                .unwrap();
        }
        let pull = |vv: &VersionVector| source.events_missing_for(vv).unwrap();

        let batch = pull(&VersionVector::new());
        assert_eq!(batch.len(), 2);
        assert!(engine.apply_causal_batch(&batch).is_err());
        let vv = store.version_vector().unwrap();
        assert!(
            !vv.contains_key("node-b"),
            "neither the failed seq 1 nor seq 2 may be logged: {vv:?}"
        );
        assert!(store.get_workspace("ws-2").unwrap().is_none());

        // Fault cleared: the next incremental pull resends both and materializes them.
        fault.execute_batch("DROP TRIGGER fail_ws;").unwrap();
        let retry = pull(&store.version_vector().unwrap());
        assert_eq!(retry.len(), 2);
        assert_eq!(engine.apply_causal_batch(&retry).unwrap(), 2);
        assert!(store.get_workspace("ws-1").unwrap().is_some());
        assert!(store.get_workspace("ws-2").unwrap().is_some());
        assert_eq!(store.version_vector().unwrap()["node-b"], 2);
    }
    /// One projection-writing event type under an injected SQLite fault.
    struct ProjectionFaultCase {
        kind: &'static str,
        entity_id: &'static str,
        payload: String,
        /// Local state present before the event arrives.
        seed: fn(&Store),
        /// Trigger making the projection's write fail.
        fault: &'static str,
        /// Whether the event's projection is in place.
        projected: fn(&Store) -> bool,
    }

    fn projection_fault_cases() -> Vec<ProjectionFaultCase> {
        fn no_seed(_: &Store) {}
        fn seed_team(store: &Store) {
            store
                .upsert_team(&tmate_domain::Team {
                    id: "team-1".into(),
                    name: "core".into(),
                    ..Default::default()
                })
                .unwrap();
        }
        fn seed_peer(store: &Store) {
            for (id, node) in [("peer-x", "node-x"), ("peer-y", "node-y")] {
                store
                    .upsert_server(&ServerRecord {
                        id: id.into(),
                        node_id: Some(node.into()),
                        display_name: id.into(),
                        source: ServerSource::MeshPeer,
                        status: ServerStatus::Offline,
                        ..Default::default()
                    })
                    .unwrap();
            }
        }
        fn seed_mirrors(store: &Store) {
            store
                .upsert_workspace(&tmate_domain::WorkspaceRecord {
                    id: "ws-1".into(),
                    name: "repo".into(),
                    primary_server_id: "node-b".into(),
                    workspace_num: 1,
                    ..Default::default()
                })
                .unwrap();
            store
                .upsert_pane(&tmate_domain::PaneRecord {
                    id: "pane-1".into(),
                    server_id: "node-b".into(),
                    workspace_id: "ws-1".into(),
                    workspace_num: 1,
                    tab_num: 1,
                    pane_num: 1,
                    ..Default::default()
                })
                .unwrap();
        }
        let json = |v: serde_json::Value| v.to_string();
        vec![
            ProjectionFaultCase {
                kind: "team_message",
                entity_id: "msg-1",
                payload: json(
                    serde_json::json!({"id": "msg-1", "team_id": "team-1", "body": "hi"}),
                ),
                seed: no_seed,
                fault: "BEFORE INSERT ON team_messages WHEN NEW.id = 'msg-1'",
                projected: |s| s.get_team_message("msg-1").unwrap().is_some(),
            },
            ProjectionFaultCase {
                kind: "team",
                entity_id: "team-1",
                payload: json(
                    serde_json::json!({"id": "team-1", "name": "core", "updated_at_ms": 5}),
                ),
                seed: no_seed,
                fault: "BEFORE INSERT ON teams",
                projected: |s| s.get_team("team-1").unwrap().is_some(),
            },
            ProjectionFaultCase {
                kind: "team_deleted",
                entity_id: "team-1",
                payload: "{}".into(),
                seed: seed_team,
                fault: "BEFORE DELETE ON teams",
                projected: |s| s.get_team("team-1").unwrap().is_none(),
            },
            ProjectionFaultCase {
                kind: "bot_rule",
                entity_id: "rule-1",
                payload: json(serde_json::json!({"id": "rule-1", "name": "nightly"})),
                seed: no_seed,
                fault: "BEFORE INSERT ON bot_rules",
                projected: |s| s.list_bot_rules().unwrap().iter().any(|r| r.id == "rule-1"),
            },
            ProjectionFaultCase {
                kind: "approval",
                entity_id: "apr-1",
                payload: json(serde_json::json!({
                    "id": "apr-1", "bot_run_id": "run-1", "server_id": "node-b",
                    "kind": "push", "summary": "push", "status": "pending", "version": 1
                })),
                seed: no_seed,
                fault: "BEFORE INSERT ON approvals",
                projected: |s| s.get_approval("apr-1").unwrap().is_some(),
            },
            ProjectionFaultCase {
                kind: "workspace_deleted",
                entity_id: "ws-1",
                payload: "{}".into(),
                seed: seed_mirrors,
                fault: "BEFORE DELETE ON workspaces",
                projected: |s| s.get_workspace("ws-1").unwrap().is_none(),
            },
            ProjectionFaultCase {
                kind: "pane_deleted",
                entity_id: "pane-1",
                payload: "{}".into(),
                seed: seed_mirrors,
                fault: "BEFORE DELETE ON panes",
                projected: |s| s.get_pane("pane-1").unwrap().is_none(),
            },
            ProjectionFaultCase {
                kind: "server_tombstone",
                entity_id: "peer-x",
                payload: json(serde_json::json!({"server_id": "peer-x", "node_id": "node-x"})),
                seed: seed_peer,
                fault: "BEFORE DELETE ON servers",
                // Only the tombstoned peer goes.
                projected: |s| {
                    s.get_server("peer-x").unwrap().is_none()
                        && s.get_server("peer-y").unwrap().is_some()
                },
            },
            ProjectionFaultCase {
                kind: "server",
                entity_id: "local",
                payload: json(serde_json::json!({
                    "id": "local", "node_id": "node-b", "server_slug": "peer-b",
                    "display_name": "peer-b", "source": "local", "status": "online"
                })),
                seed: no_seed,
                fault: "BEFORE INSERT ON servers",
                projected: |s| {
                    s.list_servers()
                        .unwrap()
                        .iter()
                        .any(|srv| srv.node_id.as_deref() == Some("node-b"))
                },
            },
        ]
    }

    /// Every causal type that writes a local projection: when the projection fails, the event
    /// and every later event of its origin stay unstored (the version vector never passes the
    /// gap), and once the fault is gone both an incremental re-pull on the same engine and a
    /// full resend after reopening the database restore the complete projection.
    #[test]
    fn a_failed_projection_of_any_type_never_lets_its_origin_pass_the_gap() {
        for case in projection_fault_cases() {
            for reopen_and_resend_all in [false, true] {
                let kind = case.kind;
                let dir = tempfile::tempdir().unwrap();
                let db = dir.path().join("t.db");
                let store = Store::open(&db).unwrap();
                (case.seed)(&store);
                let fault = rusqlite::Connection::open(&db).unwrap();
                fault
                    .execute_batch(&format!(
                        "CREATE TRIGGER fail_projection {} BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                        case.fault
                    ))
                    .unwrap();
                let engine = MeshSyncEngine::new(
                    NodeIdentity::generate_ephemeral().unwrap(),
                    "local".into(),
                    "0.4.0".into(),
                    store.clone(),
                )
                .unwrap();

                // The origin's log: the faulty event (seq 1), then a Team message (seq 2).
                let source = Store::open_in_memory().unwrap();
                let later = serde_json::json!({"id": "msg-2", "team_id": "team-9"}).to_string();
                for (seq, ty, id, payload) in [
                    (1u64, kind, case.entity_id, case.payload.as_str()),
                    (2, "team_message", "msg-2", later.as_str()),
                ] {
                    source
                        .apply_remote_causal_event(&CausalEvent {
                            origin_node_id: "node-b".into(),
                            origin_seq: seq,
                            hlc: tmate_domain::HlcTimestamp {
                                wall_ms: 1_000 * seq as i64,
                                logical: 0,
                                node_id: "node-b".into(),
                            },
                            entity_type: ty.into(),
                            entity_id: id.into(),
                            payload_json: payload.into(),
                            extra: Default::default(),
                        })
                        .unwrap();
                }
                let pull = |vv: &VersionVector| source.events_missing_for(vv).unwrap();

                assert!(
                    engine
                        .apply_causal_batch(&pull(&VersionVector::new()))
                        .is_err(),
                    "{kind}: a failed projection is reported"
                );
                let vv = store.version_vector().unwrap();
                assert!(
                    !vv.contains_key("node-b"),
                    "{kind}: origin passed the gap: {vv:?}"
                );
                assert!(
                    !(case.projected)(&store),
                    "{kind}: projected despite the fault"
                );
                assert!(store.get_team_message("msg-2").unwrap().is_none(), "{kind}");

                fault
                    .execute_batch("DROP TRIGGER fail_projection;")
                    .unwrap();
                let (store, engine) = if reopen_and_resend_all {
                    drop(engine);
                    drop(store);
                    let store = Store::open(&db).unwrap();
                    let engine = MeshSyncEngine::new(
                        NodeIdentity::generate_ephemeral().unwrap(),
                        "local".into(),
                        "0.4.0".into(),
                        store.clone(),
                    )
                    .unwrap();
                    (store, engine)
                } else {
                    (store, engine)
                };
                let retry = if reopen_and_resend_all {
                    pull(&VersionVector::new())
                } else {
                    pull(&store.version_vector().unwrap())
                };
                assert_eq!(retry.len(), 2, "{kind}");
                assert_eq!(engine.apply_causal_batch(&retry).unwrap(), 2, "{kind}");
                assert!(
                    (case.projected)(&store),
                    "{kind}: not projected after recovery"
                );
                assert!(store.get_team_message("msg-2").unwrap().is_some(), "{kind}");
                assert_eq!(store.version_vector().unwrap()["node-b"], 2, "{kind}");
            }
        }
    }
    /// A `"server"` event whose main record lands but whose follow-up step fails. The follow-up
    /// is part of its projection: the event and every later event of its origin stay unstored,
    /// and once the fault is gone an incremental re-pull and a full resend after reopening both
    /// converge (the event is never skipped as already stored).
    struct ServerFollowUpFault {
        name: &'static str,
        seed: fn(&Store),
        /// Events of `node-b` before the `"server"` event.
        before: Vec<(&'static str, &'static str, String)>,
        /// The `"server"` event's payload, given this engine's NodeId.
        server: fn(&str) -> String,
        fault: &'static str,
        /// Whether the server record itself was already written when the fault hit.
        main_row_written: fn(&Store, &str) -> bool,
        converged: fn(&Store, &str) -> bool,
    }

    fn server_follow_up_faults() -> Vec<ServerFollowUpFault> {
        fn no_seed(_: &Store) {}
        fn remote_peer(_: &str) -> String {
            serde_json::json!({
                "id": "local", "node_id": "node-b", "server_slug": "peer-b",
                "display_name": "peer-b", "source": "local", "status": "online"
            })
            .to_string()
        }
        fn renames_us(local: &str) -> String {
            serde_json::json!({
                "id": "local", "node_id": local, "server_slug": "renamed-x",
                "display_name": "renamed-x", "source": "mesh_peer", "status": "online",
                "name_updated_at_ms": 5_000
            })
            .to_string()
        }
        fn peer_b_written(s: &Store, _: &str) -> bool {
            s.get_server("peer-b").unwrap().is_some()
        }
        fn local_renamed(s: &Store, _: &str) -> bool {
            s.get_server("local").unwrap().and_then(|l| l.server_slug) == Some("renamed-x".into())
        }
        fn rename_announced_once(s: &Store, local: &str) -> bool {
            let announced = s
                .events_missing_for(&VersionVector::new())
                .unwrap()
                .into_iter()
                .filter(|ev| {
                    ev.origin_node_id == local
                        && ev.entity_type == "server"
                        && ev.payload_json.contains("renamed-x")
                })
                .count();
            local_renamed(s, local) && announced == 1
        }
        vec![
            ServerFollowUpFault {
                name: "superseding the old binding of the slug",
                seed: |s| {
                    s.upsert_server(&ServerRecord {
                        id: "peer-b-old".into(),
                        node_id: Some("node-old".into()),
                        server_slug: Some("peer-b".into()),
                        display_name: "peer-b".into(),
                        source: ServerSource::MeshPeer,
                        status: ServerStatus::Offline,
                        ..Default::default()
                    })
                    .unwrap();
                },
                before: vec![],
                server: remote_peer,
                fault: "BEFORE INSERT ON servers WHEN NEW.id = 'peer-b-old'",
                main_row_written: peer_b_written,
                converged: |s, _| {
                    peer_b_written(s, "") && s.get_server("peer-b-old").unwrap().unwrap().superseded
                },
            },
            ServerFollowUpFault {
                name: "remapping NodeId-keyed mirrors to the peer's server id",
                seed: no_seed,
                before: vec![(
                    "workspace",
                    "ws-1",
                    serde_json::json!({
                        "id": "ws-1", "name": "repo", "primary_server_id": "local",
                        "workspace_num": 1
                    })
                    .to_string(),
                )],
                server: remote_peer,
                fault: "BEFORE INSERT ON workspaces \
                        WHEN json_extract(NEW.payload_json, '$.primary_server_id') = 'peer-b'",
                main_row_written: peer_b_written,
                converged: |s, _| {
                    peer_b_written(s, "")
                        && s.get_workspace("ws-1").unwrap().unwrap().primary_server_id == "peer-b"
                },
            },
            ServerFollowUpFault {
                name: "announcing a remote rename of this node",
                seed: no_seed,
                before: vec![],
                server: renames_us,
                fault: "BEFORE INSERT ON causal_events \
                        WHEN NEW.origin_node_id != 'node-b' AND NEW.entity_type = 'server'",
                // The rename and its announcement commit together.
                main_row_written: |s, l| !local_renamed(s, l),
                converged: rename_announced_once,
            },
            ServerFollowUpFault {
                name: "pruning a stale ghost after a remote rename of this node",
                seed: |s| {
                    s.upsert_server(&ServerRecord {
                        id: "renamed-x".into(),
                        display_name: "renamed-x".into(),
                        source: ServerSource::MeshPeer,
                        status: ServerStatus::Offline,
                        ..Default::default()
                    })
                    .unwrap();
                },
                before: vec![],
                server: renames_us,
                fault: "BEFORE DELETE ON servers",
                main_row_written: local_renamed,
                converged: |s, l| {
                    rename_announced_once(s, l) && s.get_server("renamed-x").unwrap().is_none()
                },
            },
        ]
    }

    /// The same remote rename of this node arriving concurrently (a Push and an anti-entropy
    /// Pull racing) renames it once and announces it exactly once: whether the rename changes
    /// anything is decided inside the transaction that writes it.
    #[test]
    fn a_concurrently_delivered_remote_rename_is_announced_exactly_once() {
        const THREADS: usize = 20;
        for round in 0..5 {
            let store = Store::open_in_memory().unwrap();
            let identity = NodeIdentity::generate_ephemeral().unwrap();
            let local = identity.node_id.clone();
            let engine =
                MeshSyncEngine::new(identity, "local".into(), "0.4.0".into(), store.clone())
                    .unwrap();
            let rename = CausalEvent {
                origin_node_id: "node-b".into(),
                origin_seq: 1,
                hlc: tmate_domain::HlcTimestamp {
                    wall_ms: 1_000,
                    logical: 0,
                    node_id: "node-b".into(),
                },
                entity_type: "server".into(),
                entity_id: "local".into(),
                payload_json: serde_json::json!({
                    "id": "local", "node_id": local, "server_slug": "renamed-x",
                    "display_name": "renamed-x", "source": "mesh_peer", "status": "online",
                    "name_updated_at_ms": 5_000
                })
                .to_string(),
                extra: Default::default(),
            };
            let barrier = std::sync::Barrier::new(THREADS);
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    scope.spawn(|| {
                        barrier.wait();
                        engine
                            .apply_causal_batch(std::slice::from_ref(&rename))
                            .unwrap();
                    });
                }
            });
            let announced = store
                .events_missing_for(&VersionVector::new())
                .unwrap()
                .into_iter()
                .filter(|ev| ev.origin_node_id == local && ev.entity_type == "server")
                .count();
            assert_eq!(announced, 1, "round {round}: rename echoes");
            let me = store.get_server("local").unwrap().unwrap();
            assert_eq!(me.server_slug.as_deref(), Some("renamed-x"));
            assert_eq!(me.name_updated_at_ms, 5_000);
            assert_eq!(store.version_vector().unwrap()["node-b"], 1);
        }
    }

    /// The transactional rename keeps the LWW rules: a stale rename changes and announces
    /// nothing, a newer stamp for the same name is announced again, a repeat is silent.
    #[test]
    fn remote_renames_of_this_node_keep_lww_and_announce_only_changes() {
        let store = Store::open_in_memory().unwrap();
        let identity = NodeIdentity::generate_ephemeral().unwrap();
        let local = identity.node_id.clone();
        let engine =
            MeshSyncEngine::new(identity, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let echoes = || {
            store
                .events_missing_for(&VersionVector::new())
                .unwrap()
                .into_iter()
                .filter(|ev| ev.origin_node_id == local && ev.entity_type == "server")
                .count()
        };
        engine
            .apply_local_server_name("renamed-x", true, 5_000)
            .unwrap();
        assert_eq!(echoes(), 1);
        engine
            .apply_local_server_name("older-y", true, 4_000)
            .unwrap();
        let me = store.get_server("local").unwrap().unwrap();
        assert_eq!(me.server_slug.as_deref(), Some("renamed-x"), "stale rename");
        assert_eq!(echoes(), 1, "a stale rename is not announced");
        engine
            .apply_local_server_name("renamed-x", true, 5_000)
            .unwrap();
        assert_eq!(echoes(), 1, "a repeat is not announced");
        engine
            .apply_local_server_name("renamed-x", true, 6_000)
            .unwrap();
        assert_eq!(
            store
                .get_server("local")
                .unwrap()
                .unwrap()
                .name_updated_at_ms,
            6_000
        );
        assert_eq!(echoes(), 2, "a newer stamp is announced");
    }

    #[test]
    fn a_failed_server_follow_up_step_never_lets_its_origin_pass_the_gap() {
        for case in server_follow_up_faults() {
            for reopen_and_resend_all in [false, true] {
                let name = case.name;
                let dir = tempfile::tempdir().unwrap();
                let db = dir.path().join("t.db");
                let store = Store::open(&db).unwrap();
                (case.seed)(&store);
                let identity = NodeIdentity::generate_ephemeral().unwrap();
                let local = identity.node_id.clone();
                let new_engine = |store: &Store| {
                    MeshSyncEngine::new(
                        identity.clone(),
                        "local".into(),
                        "0.4.0".into(),
                        store.clone(),
                    )
                    .unwrap()
                };
                let engine = new_engine(&store);

                // node-b's log: `before`, the server event, then a Team message.
                let source = Store::open_in_memory().unwrap();
                let server = (case.server)(&local);
                let later = serde_json::json!({"id": "msg-9", "team_id": "team-9"}).to_string();
                let mut log: Vec<(&str, &str, String)> = case.before.clone();
                log.push(("server", "local", server));
                log.push(("team_message", "msg-9", later));
                let server_seq = case.before.len() as u64 + 1;
                for (i, (ty, id, payload)) in log.iter().enumerate() {
                    let seq = i as u64 + 1;
                    source
                        .apply_remote_causal_event(&CausalEvent {
                            origin_node_id: "node-b".into(),
                            origin_seq: seq,
                            hlc: tmate_domain::HlcTimestamp {
                                wall_ms: 1_000 * seq as i64,
                                logical: 0,
                                node_id: "node-b".into(),
                            },
                            entity_type: (*ty).into(),
                            entity_id: (*id).into(),
                            payload_json: payload.clone(),
                            extra: Default::default(),
                        })
                        .unwrap();
                }
                let pull = |vv: &VersionVector| source.events_missing_for(vv).unwrap();

                let fault = rusqlite::Connection::open(&db).unwrap();
                fault
                    .execute_batch(&format!(
                        "CREATE TRIGGER fail_follow_up {} BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                        case.fault
                    ))
                    .unwrap();
                assert!(
                    engine
                        .apply_causal_batch(&pull(&VersionVector::new()))
                        .is_err(),
                    "{name}: a failed follow-up step is reported"
                );
                assert!(
                    (case.main_row_written)(&store, &local),
                    "{name}: the fault did not hit the intended step"
                );
                let vv = store.version_vector().unwrap();
                assert_eq!(
                    vv.get("node-b").copied().unwrap_or(0),
                    server_seq - 1,
                    "{name}: origin passed the gap"
                );
                assert!(
                    !(case.converged)(&store, &local),
                    "{name}: converged despite the fault"
                );
                assert!(store.get_team_message("msg-9").unwrap().is_none(), "{name}");

                fault.execute_batch("DROP TRIGGER fail_follow_up;").unwrap();
                let (store, engine) = if reopen_and_resend_all {
                    drop(engine);
                    drop(store);
                    let store = Store::open(&db).unwrap();
                    let engine = new_engine(&store);
                    (store, engine)
                } else {
                    (store, engine)
                };
                let retry = if reopen_and_resend_all {
                    pull(&VersionVector::new())
                } else {
                    pull(&store.version_vector().unwrap())
                };
                engine.apply_causal_batch(&retry).unwrap();
                assert!(
                    (case.converged)(&store, &local),
                    "{name}: not converged after recovery"
                );
                assert!(store.get_team_message("msg-9").unwrap().is_some(), "{name}");
                assert_eq!(
                    store.version_vector().unwrap()["node-b"],
                    log.len() as u64,
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn apply_order_keeps_each_origin_in_sequence_and_servers_first() {
        let ev = |origin: &str, seq: u64, ty: &str| CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: seq,
            hlc: Default::default(),
            entity_type: ty.into(),
            entity_id: format!("{origin}-{seq}"),
            payload_json: "{}".into(),
            extra: Default::default(),
        };
        let events = vec![
            ev("a", 2, "server"),
            ev("a", 1, "workspace"),
            ev("b", 1, "workspace"),
            ev("c", 1, "server"),
            ev("c", 2, "server_tombstone"),
        ];
        let order: Vec<_> = causal_apply_order(&events)
            .into_iter()
            .map(|i| events[i].entity_id.clone())
            .collect();
        assert_eq!(order, ["c-1", "c-2", "a-1", "a-2", "b-1"]);
    }
    #[test]
    fn push_advances_the_peer_cache_only_on_an_ack() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine = MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store).unwrap();
        let pushed = vec![CausalEvent {
            origin_node_id: "node-a".into(),
            origin_seq: 5,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 1,
                logical: 0,
                node_id: "node-a".into(),
            },
            entity_type: "todo".into(),
            entity_id: "todo-1".into(),
            payload_json: "{}".into(),
            extra: Default::default(),
        }];
        let cached = |engine: &MeshSyncEngine| {
            engine
                .peer_vvs
                .lock()
                .unwrap()
                .get("peer:1")
                .and_then(|vv| vv.get("node-a").copied())
        };
        let reject = MeshFrame::Reject {
            reason: "storage error".into(),
        };
        assert!(!engine.record_push_ack("peer:1", &reject, &pushed));
        assert_eq!(cached(&engine), None, "a Reject keeps the batch for retry");
        let ack = MeshFrame::Heartbeat {
            node_id: "node-peer".into(),
            timestamp: Utc::now(),
        };
        assert!(engine.record_push_ack("peer:1", &ack, &pushed));
        assert_eq!(cached(&engine), Some(5));
    }
    #[test]
    fn team_members_fall_back_to_workspace_or_kept_key_and_follow_late_pane_mirrors() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        for (key, node) in [("worker", "node-new"), ("worker-old", "node-old")] {
            store
                .upsert_server(&ServerRecord {
                    id: key.into(),
                    node_id: Some(node.into()),
                    display_name: key.into(),
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    ..Default::default()
                })
                .unwrap();
        }
        let now = Utc::now();
        store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-old".into(),
                primary_server_id: "worker-old".into(),
                workspace_num: 1,
                updated_at: now,
                ..Default::default()
            })
            .unwrap();
        let member =
            |id: &str, server: &str, ws: &str, pane: Option<&str>| tmate_domain::TeamMember {
                id: id.into(),
                server_id: server.into(),
                workspace_id: ws.into(),
                pane_id: pane.map(Into::into),
                ..Default::default()
            };
        // Local copy already rekeyed: the member without any local mirror keeps its key.
        store
            .upsert_team(&tmate_domain::Team {
                id: "team-x".into(),
                updated_at_ms: 1,
                members: vec![member("m3", "worker-old", "ws-gone", Some("pane-gone"))],
                ..Default::default()
            })
            .unwrap();
        let team = tmate_domain::Team {
            id: "team-x".into(),
            updated_at_ms: 5,
            members: vec![
                // Pane mirror not here yet, workspace mirror is: use the workspace key.
                member("m1", "worker", "ws-old", Some("pane-unsynced")),
                // Neither mirror here yet: left as sent until the mirror materializes.
                member("m2", "worker", "ws-late", Some("pane-late")),
                // No mirror at all: keep the local key, never write the old alias back.
                member("m3", "worker", "ws-gone", Some("pane-gone")),
            ],
            ..Default::default()
        };
        let mut seq = 0;
        let mut event = |entity_type: &str, entity_id: &str, payload: String| {
            seq += 1;
            CausalEvent {
                origin_node_id: "node-old".into(),
                origin_seq: seq,
                hlc: tmate_domain::HlcTimestamp::now("node-old"),
                entity_type: entity_type.into(),
                entity_id: entity_id.into(),
                payload_json: payload,
                extra: Default::default(),
            }
        };
        let team_ev = event("team", "team-x", serde_json::to_string(&team).unwrap());
        engine.apply_causal_batch(&[team_ev]).unwrap();
        let servers = |store: &Store| -> Vec<String> {
            store
                .get_team("team-x")
                .unwrap()
                .unwrap()
                .members
                .iter()
                .map(|m| m.server_id.clone())
                .collect()
        };
        assert_eq!(servers(&store), ["worker-old", "worker", "worker-old"]);

        // The owner's pane arrives after the Team: the member follows its mirror key.
        let pane = tmate_domain::PaneRecord {
            id: "pane-late".into(),
            server_id: "local".into(),
            workspace_id: "ws-late".into(),
            workspace_num: 2,
            tab_num: 1,
            pane_num: 1,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        let pane_ev = event("pane", "pane-late", serde_json::to_string(&pane).unwrap());
        engine.apply_causal_batch(&[pane_ev]).unwrap();
        assert_eq!(
            store.get_pane("pane-late").unwrap().unwrap().server_id,
            "worker-old"
        );
        assert_eq!(servers(&store), ["worker-old", "worker-old", "worker-old"]);
    }

    #[test]
    fn remote_pane_and_workspace_events_keyed_by_origin_node_id_mirror_under_server_record_id() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let owner_node = "node-bmg";
        store
            .upsert_server(&ServerRecord {
                id: "bmg-dev".into(),
                node_id: Some(owner_node.into()),
                server_slug: Some("bmg-dev".into()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let now = Utc::now();
        let ws = tmate_domain::WorkspaceRecord {
            id: "ws-bmg".into(),
            name: "repo".into(),
            primary_server_id: owner_node.into(),
            root_path: "/home/u/repo".into(),
            workspace_num: 2,
            updated_at: now,
            ..Default::default()
        };
        let mk_pane = |id: &str, server_id: &str| tmate_domain::PaneRecord {
            id: id.into(),
            server_id: server_id.into(),
            workspace_id: "ws-bmg".into(),
            workspace_num: 2,
            tab_num: 1,
            pane_num: 1,
            status: tmate_domain::PaneStatus::Running,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        let mk_ev = |seq: u64, entity_type: &str, entity_id: &str, payload: String| CausalEvent {
            origin_node_id: owner_node.into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp::now(owner_node),
            entity_type: entity_type.into(),
            entity_id: entity_id.into(),
            payload_json: payload,
            extra: Default::default(),
        };
        engine
            .apply_causal_batch(&[
                mk_ev(
                    1,
                    "workspace",
                    "ws-bmg",
                    serde_json::to_string(&ws).unwrap(),
                ),
                mk_ev(
                    2,
                    "pane",
                    "pane-node",
                    serde_json::to_string(&mk_pane("pane-node", owner_node)).unwrap(),
                ),
                mk_ev(
                    3,
                    "pane",
                    "pane-local",
                    serde_json::to_string(&mk_pane("pane-local", "local")).unwrap(),
                ),
                mk_ev(
                    4,
                    "pane",
                    "pane-other",
                    serde_json::to_string(&mk_pane("pane-other", "node-other")).unwrap(),
                ),
            ])
            .unwrap();

        assert_eq!(
            store
                .get_workspace("ws-bmg")
                .unwrap()
                .unwrap()
                .primary_server_id,
            "bmg-dev"
        );
        assert_eq!(
            store.get_pane("pane-node").unwrap().unwrap().server_id,
            "bmg-dev"
        );
        assert_eq!(
            store.get_pane("pane-local").unwrap().unwrap().server_id,
            "bmg-dev"
        );
        // A record owned by a different node is never re-attributed to the event origin.
        assert_eq!(
            store.get_pane("pane-other").unwrap().unwrap().server_id,
            "node-other"
        );
    }

    #[test]
    fn repeated_identical_hello_does_not_bloat_server_causal_events() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let join_token = engine.create_join_token();

        let mk_hello = |ver: &str, addr: &str, tok: Option<String>| MeshFrame::Hello {
            epoch: EPOCH,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            node_id: "node-dvt02".into(),
            mesh_addr: addr.into(),
            daemon_version: ver.into(),
            server_slug: Some("dvt02".into()),
            server_slug_claimed: true,
            control_capabilities: default_control_capabilities(),
            join_token: tok,
        };

        // First Hello registers peer and emits 1 "server" causal event; repeats emit 0 more.
        for i in 0..5 {
            let tok = if i == 0 {
                Some(join_token.clone())
            } else {
                None
            };
            let reply = engine
                .handle_incoming_authenticated(
                    mk_hello("0.4.0+abc", "10.0.0.2:9876", tok),
                    Some("node-dvt02"),
                )
                .unwrap();
            assert!(
                matches!(
                    reply,
                    MeshFrame::HelloAck {
                        control_only: false,
                        ..
                    }
                ),
                "expected full HelloAck, got {reply:?}"
            );
        }
        let empty_vv = tmate_domain::VersionVector::default();
        let events1 = store.events_missing_for(&empty_vv).unwrap();
        let srv_events1 = events1.iter().filter(|e| e.entity_type == "server").count();
        assert_eq!(
            srv_events1, 1,
            "repeated identical Hello frames must not append duplicate server causal events"
        );

        // Changing a replicated field (daemon_version) MUST emit a new event.
        engine
            .handle_incoming_authenticated(
                mk_hello("0.4.0+def", "10.0.0.2:9876", None),
                Some("node-dvt02"),
            )
            .unwrap();
        let events2 = store.events_missing_for(&empty_vv).unwrap();
        let srv_events2 = events2.iter().filter(|e| e.entity_type == "server").count();
        assert_eq!(
            srv_events2, 2,
            "changing daemon_version in Hello must append a new server causal event"
        );
    }

    #[test]
    fn hello_node_id_backfill_requires_matching_mtls_verified_id_and_preserves_other_fields() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "majian-mobl".into(), "0.4.0".into(), store.clone()).unwrap();

        let peer = ServerRecord {
            id: "bmg-dvt02".into(),
            display_name: "Custom Display Name".into(),
            source: ServerSource::Custom,
            status: ServerStatus::Online,
            node_id: None,
            mesh_addr: Some("10.0.0.2:9876".into()),
            daemon_version: Some("0.4.0+keepme".into()),
            ..ServerRecord::default()
        };
        store.upsert_server(&peer).unwrap();

        // 1. Empty mTLS verified_id must never backfill using a peer-claimed node_id.
        assert_eq!(
            engine.backfill_verified_peer_node_id("10.0.0.2:9876", "claimed-evil", ""),
            0
        );
        assert_eq!(
            store.get_server("bmg-dvt02").unwrap().unwrap().node_id,
            None
        );

        // 2. Claimed node_id mismatching mTLS verified_id must be skipped.
        assert_eq!(
            engine.backfill_verified_peer_node_id(
                "10.0.0.2:9876",
                "claimed-other",
                "verified-real"
            ),
            0
        );
        assert_eq!(
            store.get_server("bmg-dvt02").unwrap().unwrap().node_id,
            None
        );

        // 3. Matching mTLS verified_id backfills ONLY node_id without clobbering other fields.
        assert_eq!(
            engine.backfill_verified_peer_node_id(
                "10.0.0.2:9876",
                "verified-real",
                "verified-real"
            ),
            1
        );
        let updated = store.get_server("bmg-dvt02").unwrap().unwrap();
        assert_eq!(updated.node_id.as_deref(), Some("verified-real"));
        assert_eq!(updated.display_name, "Custom Display Name");
        assert_eq!(updated.status, ServerStatus::Online);
        assert_eq!(updated.daemon_version.as_deref(), Some("0.4.0+keepme"));

        // 4. Already-populated node_id is never overwritten.
        assert_eq!(
            engine.backfill_verified_peer_node_id("10.0.0.2:9876", "verified-new", "verified-new"),
            0
        );
        assert_eq!(
            store
                .get_server("bmg-dvt02")
                .unwrap()
                .unwrap()
                .node_id
                .as_deref(),
            Some("verified-real")
        );
    }

    #[test]
    fn reinstalled_foreign_server_reconciles_in_place_without_duplicate_suffix() {
        let store = Store::open_in_memory().unwrap();
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id, "majian-mobl".into(), "0.4.0".into(), store.clone()).unwrap();

        // Pre-existing Custom Foreign server with old node_id, port 2224 SSH, and host-mapped mesh_addr.
        store
            .upsert_server(&ServerRecord {
                id: "foreign-024".into(),
                node_id: Some("node-old-024".into()),
                server_slug: Some("foreign-024".into()),
                server_slug_claimed: true,
                display_name: "foreign-024".into(),
                source: ServerSource::Custom,
                status: ServerStatus::Foreign,
                ssh: Some(tmate_domain::SshEndpoint {
                    host_alias: "foreign-024".into(),
                    hostname: "10.238.4.56".into(),
                    user: Some("tmtest".into()),
                    port: Some(2224),
                    identity_file: None,
                    proxy_jump: None,
                    extra: Default::default(),
                }),
                mesh_addr: Some("10.238.4.56:19876".into()),
                daemon_version: Some("0.2.4".into()),
                ..Default::default()
            })
            .unwrap();
        engine.record_incompatible_peer(IncompatiblePeerInfo {
            node_id: "node-old-024".into(),
            server_id: "foreign-024".into(),
            display_name: "foreign-024".into(),
            mesh_addr: "10.238.4.56:19876".into(),
            protocol_version: 0,
            min_supported_protocol: 0,
            app_version: "0.2.4".into(),
            reason: "pre-Epoch-1".into(),
            detected_at_ms: 0,
            foreign: true,
        });

        // Initiator issues its own one-time join token bound to `foreign-024`.
        let tok = engine.create_join_token_for(Some("foreign-024".into()));

        // Reinstalled target connects with a brand new node_id and container-internal mesh_addr.
        let hello = MeshFrame::Hello {
            epoch: EPOCH,
            l0_supported: L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            node_id: "node-new-040".into(),
            server_slug: Some("foreign-024".into()),
            server_slug_claimed: false,
            daemon_version: "0.4.0+test".into(),
            mesh_addr: "172.18.0.2:9876".into(),
            control_capabilities: default_control_capabilities(),
            join_token: Some(tok),
        };
        let ack = engine
            .handle_incoming_authenticated(hello, Some("node-new-040"))
            .unwrap();
        match ack {
            MeshFrame::HelloAck {
                control_only,
                assigned_server_slug,
                ..
            } => {
                assert!(!control_only);
                assert_eq!(assigned_server_slug.as_deref(), Some("foreign-024"));
            }
            other => panic!("expected HelloAck, got {other:?}"),
        }

        // Exactly ONE server record (`foreign-024`), no `foreign-024-2`, updated in place!
        let servers = store.list_servers().unwrap();
        assert_eq!(
            servers.len(),
            1,
            "must not create duplicate -2 record: {servers:?}"
        );
        let srv = &servers[0];
        assert_eq!(srv.id, "foreign-024");
        assert_eq!(srv.node_id.as_deref(), Some("node-new-040"));
        assert_eq!(srv.status, ServerStatus::Online);
        assert_eq!(srv.source, ServerSource::Custom);
        assert_eq!(srv.ssh.as_ref().and_then(|e| e.port), Some(2224));
        assert_eq!(srv.mesh_addr.as_deref(), Some("10.238.4.56:19876"));
        assert!(!engine.is_peer_foreign("foreign-024", Some("node-old-024"), None));
        assert!(!engine.is_peer_foreign("foreign-024", Some("node-new-040"), None));
    }

    #[tokio::test]
    async fn p0_3_outbound_missing_epoch_is_foreign_and_bare_eof_never_sends_k1_gossip_probe() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_foreign = NodeIdentity::generate_ephemeral().unwrap();
        let foreign_node_id = id_foreign.node_id.clone();

        // 1. Pre-Epoch-1 0.2.x peer that accepts mTLS and closes immediately on Hello
        //    (e.g. missing `capabilities` field) is classified as Foreign (NOT Offline),
        //    never receives K1 GossipPeers, and is NOT periodically re-probed.
        let id_eof = NodeIdentity::generate_ephemeral().unwrap();
        let eof_node_id = id_eof.node_id.clone();
        let (eof_listener, eof_addr) = bind_tls_mesh_listener("127.0.0.1:0", &id_eof)
            .await
            .unwrap();
        let gossip_probe_seen = Arc::new(AtomicBool::new(false));
        let gossip_probe_srv = Arc::clone(&gossip_probe_seen);
        let hello_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hello_count_srv = Arc::clone(&hello_count);
        let eof_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = eof_listener.accept().await else {
                    break;
                };
                if let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await {
                    match frame {
                        MeshFrame::GossipPeers { .. } => {
                            gossip_probe_srv.store(true, Ordering::SeqCst);
                        }
                        MeshFrame::Hello { .. } => {
                            hello_count_srv.fetch_add(1, Ordering::SeqCst);
                            drop(sock);
                        }
                        _ => {}
                    }
                }
            }
        });

        store
            .upsert_server(&ServerRecord {
                id: "eof-peer".into(),
                display_name: "eof-peer".into(),
                node_id: Some(eof_node_id.clone()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(eof_addr.to_string()),
                ..Default::default()
            })
            .unwrap();

        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let s_eof = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(s_eof.peers_foreign, 1);
        assert_eq!(s_eof.peers_offline, 0);
        assert!(s_eof.status_changed);
        assert!(
            !gossip_probe_seen.load(Ordering::SeqCst),
            "K1 legacy GossipPeers probe must be removed"
        );
        assert_eq!(
            store.get_server("eof-peer").unwrap().unwrap().status,
            ServerStatus::Foreign,
            "pre-Epoch-1 0.2.x peer must persist as ServerStatus::Foreign, not Offline"
        );
        let incompat_02 = engine.list_incompatible_peers();
        assert_eq!(incompat_02.len(), 1);
        assert!(incompat_02[0].foreign);
        let probes_after_detect = hello_count.load(Ordering::SeqCst);
        assert_eq!(
            probes_after_detect, 2,
            "initial Hello + 1 confirmation retry"
        );

        // Subsequent non-forced periodic sync must skip Foreign peers (no reconnect spam).
        let s_periodic = engine.sync_all_peers().await.unwrap();
        assert_eq!(s_periodic.peers_checked, 0);
        assert_eq!(
            hello_count.load(Ordering::SeqCst),
            probes_after_detect,
            "periodic sync_all_peers must not keep re-probing Foreign peers"
        );
        eof_task.abort();
        engine.forget_incompatible_peer("eof-peer");
        engine.forget_incompatible_peer(&eof_node_id);

        // 2. Peer whose HelloAck omits epoch (epoch == 0) is classified as Foreign.
        let (foreign_listener, foreign_addr) = bind_tls_mesh_listener("127.0.0.1:0", &id_foreign)
            .await
            .unwrap();
        let foreign_nid_srv = foreign_node_id.clone();
        let foreign_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = foreign_listener.accept().await else {
                    break;
                };
                if let Ok(MeshFrame::Hello { .. }) = read_frame::<_, MeshFrame>(&mut sock).await {
                    let _ = write_frame(
                        &mut sock,
                        &MeshFrame::HelloAck {
                            epoch: 0,
                            l0_version: L0_VERSION,
                            l0_supported: L0_SUPPORTED,
                            protocol_version: PROTOCOL_VERSION,
                            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                            app_version: "0.3.9".into(),
                            node_id: foreign_nid_srv.clone(),
                            control_capabilities: default_control_capabilities(),
                            assigned_server_slug: None,
                            control_only: false,
                            reason: None,
                        },
                    )
                    .await;
                }
            }
        });

        let _ = store.remove_server("eof-peer");
        store
            .upsert_server(&ServerRecord {
                id: "foreign-box".into(),
                display_name: "foreign-box".into(),
                node_id: Some(foreign_node_id.clone()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(foreign_addr.to_string()),
                ..Default::default()
            })
            .unwrap();

        let summary = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(summary.peers_online, 0);
        assert_eq!(summary.peers_foreign, 1);
        assert_eq!(summary.peers_offline, 0);
        assert_eq!(
            store.get_server("foreign-box").unwrap().unwrap().status,
            ServerStatus::Foreign
        );

        let incompat = engine.list_incompatible_peers();
        assert_eq!(incompat.len(), 1);
        assert_eq!(incompat[0].server_id, "foreign-box");
        assert_eq!(incompat[0].node_id, foreign_node_id);
        assert!(
            incompat[0].foreign,
            "HelloAck with missing epoch must be classified Foreign"
        );
        assert!(
            incompat[0].reason.contains("needs update over SSH")
                && !incompat[0].reason.to_ascii_lowercase().contains("foreign")
                && !incompat[0]
                    .reason
                    .to_ascii_lowercase()
                    .contains("reinstall"),
            "unexpected reason: {}",
            incompat[0].reason
        );

        let send_err = engine
            .send_frame(
                &foreign_addr.to_string(),
                &MeshFrame::SyncRequest {
                    version_vector: BTreeMap::new(),
                },
            )
            .await;
        assert!(send_err.is_err());

        foreign_task.abort();
    }

    #[tokio::test]
    async fn sync_marks_peer_that_rejects_hello_incompatible() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_legacy = NodeIdentity::generate_ephemeral().unwrap();
        let legacy_node_id = id_legacy.node_id.clone();

        let (listener, legacy_addr) = bind_tls_mesh_listener("127.0.0.1:0", &id_legacy)
            .await
            .unwrap();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _peer_id)) = listener.accept().await else {
                    break;
                };
                if let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await {
                    let reply = match frame {
                        MeshFrame::Hello { .. } => MeshFrame::Reject {
                            reason: "protocol v1 only".into(),
                        },
                        _ => MeshFrame::GossipPeers { peers: Vec::new() },
                    };
                    let _ = write_frame(&mut sock, &reply).await;
                }
            }
        });

        store
            .upsert_server(&ServerRecord {
                id: "legacy-reject".into(),
                display_name: "Legacy Reject".into(),
                node_id: Some(legacy_node_id.clone()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(legacy_addr.to_string()),
                ..Default::default()
            })
            .unwrap();

        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let summary = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(summary.peers_online, 0);
        assert_eq!(summary.peers_foreign, 1);
        assert_eq!(summary.peers_offline, 0);
        assert_eq!(
            store.get_server("legacy-reject").unwrap().unwrap().status,
            ServerStatus::Foreign
        );

        let incompat = engine.list_incompatible_peers();
        assert_eq!(incompat.len(), 1);
        assert_eq!(incompat[0].server_id, "legacy-reject");
        assert_eq!(incompat[0].display_name, "Legacy Reject");
        assert!(
            incompat[0].reason.contains("rejected Hello"),
            "unexpected reason: {}",
            incompat[0].reason
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn transient_hello_drop_does_not_flag_compatible_peer_incompatible() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let peer_node_id = id_peer.node_id.clone();

        let (listener, peer_addr) = bind_tls_mesh_listener("127.0.0.1:0", &id_peer)
            .await
            .unwrap();
        let peer_nid_srv = peer_node_id.clone();
        let hello_attempts = Arc::new(AtomicUsize::new(0));
        let hello_attempts_srv = Arc::clone(&hello_attempts);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _peer_id)) = listener.accept().await else {
                    break;
                };
                if let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await {
                    match frame {
                        MeshFrame::Hello { .. } => {
                            let n = hello_attempts_srv.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                // Simulate transient restart/network drop on first Hello.
                                drop(sock);
                            } else {
                                let _ = write_frame(
                                    &mut sock,
                                    &MeshFrame::HelloAck {
                                        epoch: EPOCH,
                                        l0_version: L0_VERSION,
                                        l0_supported: L0_SUPPORTED,
                                        protocol_version: PROTOCOL_VERSION,
                                        min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                                        app_version: "0.4.0".into(),
                                        control_only: false,
                                        node_id: peer_nid_srv.clone(),
                                        assigned_server_slug: None,
                                        control_capabilities: default_control_capabilities(),
                                        reason: None,
                                    },
                                )
                                .await;
                            }
                        }
                        MeshFrame::GossipPeers { .. } => {
                            if hello_attempts_srv.load(Ordering::SeqCst) <= 1 {
                                // A v0.4 peer that hasn't completed Hello returns Unsupported,
                                // never a legacy GossipPeers response.
                                let _ = write_frame(
                                    &mut sock,
                                    &MeshFrame::Unsupported {
                                        message: "L0 Hello required".into(),
                                    },
                                )
                                .await;
                            } else {
                                let _ = write_frame(
                                    &mut sock,
                                    &MeshFrame::GossipPeers { peers: Vec::new() },
                                )
                                .await;
                            }
                        }
                        MeshFrame::SyncRequest { .. } => {
                            let _ = write_frame(
                                &mut sock,
                                &MeshFrame::SyncBatch { events: Vec::new() },
                            )
                            .await;
                        }
                        _ => {}
                    }
                }
            }
        });

        store
            .upsert_server(&ServerRecord {
                id: "peer-v04".into(),
                display_name: "peer-v04".into(),
                node_id: Some(peer_node_id.clone()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(peer_addr.to_string()),
                ..Default::default()
            })
            .unwrap();

        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        // First pass: transient single EOF on Hello triggers one confirmation retry,
        // recovers directly to Online, and must NOT flag the peer as incompatible/Foreign.
        let s1 = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(s1.peers_online, 1);
        assert_eq!(s1.peers_offline, 0);
        assert_eq!(s1.peers_foreign, 0);
        assert!(
            engine.list_incompatible_peers().is_empty(),
            "transient Hello drop must not mark a compatible peer incompatible"
        );
        assert_eq!(
            store.get_server("peer-v04").unwrap().unwrap().status,
            ServerStatus::Online
        );

        // Second pass: remains cleanly Online.
        let s2 = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(s2.peers_online, 1);
        assert_eq!(s2.peers_offline, 0);
        assert!(engine.list_incompatible_peers().is_empty());
        assert_eq!(
            store.get_server("peer-v04").unwrap().unwrap().status,
            ServerStatus::Online
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn upgraded_incompatible_peer_clears_flag_on_hello_reprobe() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let peer_node_id = id_peer.node_id.clone();

        let (listener, peer_addr) = bind_tls_mesh_listener("127.0.0.1:0", &id_peer)
            .await
            .unwrap();
        let upgraded = Arc::new(AtomicBool::new(false));
        let upgraded_srv = Arc::clone(&upgraded);
        let l1_while_incompat = Arc::new(AtomicBool::new(false));
        let l1_while_incompat_srv = Arc::clone(&l1_while_incompat);
        let peer_nid_srv = peer_node_id.clone();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _peer_id)) = listener.accept().await else {
                    break;
                };
                if let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await {
                    let is_up = upgraded_srv.load(Ordering::SeqCst);
                    match frame {
                        MeshFrame::Hello { .. } => {
                            if !is_up {
                                let _ = write_frame(
                                    &mut sock,
                                    &MeshFrame::Reject {
                                        reason: "legacy v1".into(),
                                    },
                                )
                                .await;
                            } else {
                                let _ = write_frame(
                                    &mut sock,
                                    &MeshFrame::HelloAck {
                                        epoch: EPOCH,
                                        l0_version: L0_VERSION,
                                        l0_supported: L0_SUPPORTED,
                                        protocol_version: PROTOCOL_VERSION,
                                        min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                                        app_version: "0.4.0".into(),
                                        control_only: false,
                                        node_id: peer_nid_srv.clone(),
                                        assigned_server_slug: None,
                                        control_capabilities: default_control_capabilities(),
                                        reason: None,
                                    },
                                )
                                .await;
                            }
                        }
                        MeshFrame::GossipPeers { .. } => {
                            if !is_up {
                                l1_while_incompat_srv.store(true, Ordering::SeqCst);
                            }
                            let _ = write_frame(
                                &mut sock,
                                &MeshFrame::GossipPeers { peers: Vec::new() },
                            )
                            .await;
                        }
                        MeshFrame::SyncRequest { .. } => {
                            if !is_up {
                                l1_while_incompat_srv.store(true, Ordering::SeqCst);
                            }
                            let _ = write_frame(
                                &mut sock,
                                &MeshFrame::SyncBatch { events: Vec::new() },
                            )
                            .await;
                        }
                        _ => {}
                    }
                }
            }
        });

        store
            .upsert_server(&ServerRecord {
                id: "upgraded-box".into(),
                display_name: "upgraded-box".into(),
                node_id: Some(peer_node_id.clone()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(peer_addr.to_string()),
                ..Default::default()
            })
            .unwrap();

        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        // 1. Flagged as incompatible on first probe.
        let s1 = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(s1.peers_online, 0);
        assert_eq!(engine.list_incompatible_peers().len(), 1);

        // 2. While still incompatible, re-probe sends ONLY Hello (no GossipPeers / L1/L2).
        let s2 = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(s2.peers_online, 0);
        assert!(!l1_while_incompat.load(Ordering::SeqCst));
        assert_eq!(engine.list_incompatible_peers().len(), 1);

        // 3. Peer is upgraded via SSH -> next re-probe clears incompatible flag & marks Online.
        upgraded.store(true, Ordering::SeqCst);
        let s3 = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(s3.peers_online, 1);
        assert!(engine.list_incompatible_peers().is_empty());
        assert_eq!(
            store.get_server("upgraded-box").unwrap().unwrap().status,
            ServerStatus::Online
        );

        server_task.abort();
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

    #[tokio::test]
    async fn send_frame_to_node_refuses_a_different_peer_answering_at_the_same_address() {
        let store = Store::open_in_memory().unwrap();
        let id_self = NodeIdentity::generate_ephemeral().unwrap();
        let id_a = NodeIdentity::generate_ephemeral().unwrap();
        let id_b = NodeIdentity::generate_ephemeral().unwrap();

        let (listener_b, addr_b) = bind_tls_mesh_listener("127.0.0.1:0", &id_b).await.unwrap();
        let addr = addr_b.to_string();
        let server_task = tokio::spawn(async move {
            loop {
                // A refused handshake (the client pinned A) surfaces as an accept error.
                let Ok((mut sock, _)) = listener_b.accept().await else {
                    continue;
                };
                while read_frame::<_, MeshFrame>(&mut sock).await.is_ok() {
                    let _ = write_frame(
                        &mut sock,
                        &MeshFrame::ControlUpgradeAck {
                            accepted: true,
                            strategy: "dry_run".into(),
                            message: "answered by B".into(),
                        },
                    )
                    .await;
                }
            }
        });

        // A's stale record and the live paired B share one Mesh address; an address lookup
        // pins whichever record it finds first.
        for (id, node) in [("a-peer-b", &id_b), ("z-peer-a", &id_a)] {
            store
                .upsert_server(&ServerRecord {
                    id: id.into(),
                    node_id: Some(node.node_id.clone()),
                    server_slug: Some(id.into()),
                    display_name: id.into(),
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    mesh_addr: Some(addr.clone()),
                    ..Default::default()
                })
                .unwrap();
        }
        let engine =
            MeshSyncEngine::new(id_self, "server-self".into(), "0.4.0".into(), store).unwrap();
        let frame = MeshFrame::ControlUpgrade {
            target_version: None,
            artifact_url: None,
            sha256: None,
            dry_run: true,
        };

        let err = engine
            .send_frame_to_node(&addr, Some(&id_a.node_id), &frame)
            .await
            .expect_err("B must not be accepted as A");
        assert!(err.is_peer_identity_mismatch(), "{err:?}");
        let err = engine
            .send_frame_to_node(&addr, Some(""), &frame)
            .await
            .expect_err("an empty NodeId must never fall back to the address pin");
        assert!(err.is_peer_identity_mismatch(), "{err:?}");
        let ok = engine
            .send_frame_to_node(&addr, Some(&id_b.node_id), &frame)
            .await;
        assert!(
            matches!(ok, Ok(MeshFrame::ControlUpgradeAck { accepted: true, .. })),
            "{ok:?}"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn incompatible_paired_peer_cannot_bypass_control_only_on_fresh_connection() {
        let store_a = Store::open_in_memory().unwrap();
        let id_a = NodeIdentity::generate_ephemeral().unwrap();
        let id_b = NodeIdentity::generate_ephemeral().unwrap();
        let node_b_id = id_b.node_id.clone();

        // Pre-pair peer-b in store_a (already paired before protocol version diverged).
        store_a
            .upsert_server(&ServerRecord {
                id: "peer-b".into(),
                node_id: Some(node_b_id.clone()),
                server_slug: Some("peer-b".into()),
                display_name: "peer-b".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();

        let engine_a = MeshSyncEngine::new(
            id_a.clone(),
            "server-a".into(),
            "0.4.0".into(),
            store_a.clone(),
        )
        .unwrap();

        let (listener_a, addr_a) = bind_tls_mesh_listener("127.0.0.1:0", &id_a).await.unwrap();
        let addr_str = addr_a.to_string();
        let eng_a_srv = engine_a.clone();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, peer_node_id)) = listener_a.accept().await else {
                    break;
                };
                if let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await
                    && let Ok(reply) =
                        eng_a_srv.handle_incoming_authenticated(frame, Some(&peer_node_id))
                {
                    let _ = write_frame(&mut sock, &reply).await;
                }
            }
        });

        // Use a fresh non-pooled TlsMeshTransport per call to guarantee brand-new TCP+mTLS connections.
        let tok = engine_a.create_join_token_for(Some("peer-b".into()));
        let t1 = TlsMeshTransport::new(id_b.clone()).unwrap();
        let (hello_reply, _) = t1
            .send_and_recv_pinned(
                &addr_str,
                None,
                &MeshFrame::Hello {
                    epoch: EPOCH,
                    l0_supported: L0_SUPPORTED,
                    protocol_version: 99,
                    min_supported_protocol: 99,
                    node_id: node_b_id.clone(),
                    server_slug: Some("peer-b".into()),
                    server_slug_claimed: false,
                    daemon_version: "9.9.9".into(),
                    mesh_addr: "127.0.0.1:1".into(),
                    control_capabilities: default_control_capabilities(),
                    join_token: Some(tok),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            hello_reply,
            MeshFrame::HelloAck {
                control_only: true,
                ..
            }
        ));

        // Fresh connection #2: incompatible paired peer tries to bypass control_only with ExchangeState.
        let t2 = TlsMeshTransport::new(id_b.clone()).unwrap();
        let (ex_reply, _) = t2
            .send_and_recv_pinned(
                &addr_str,
                None,
                &MeshFrame::ExchangeState {
                    node_id: node_b_id.clone(),
                    capabilities: Box::default(),
                    version_vector: Default::default(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(ex_reply, MeshFrame::Unsupported { .. }),
            "ExchangeState on fresh connection from incompatible peer must be rejected, got: {ex_reply:?}"
        );

        // Fresh connection #3: incompatible paired peer tries to bypass control_only with SyncRequest.
        let t3 = TlsMeshTransport::new(id_b.clone()).unwrap();
        let (sync_reply, _) = t3
            .send_and_recv_pinned(
                &addr_str,
                None,
                &MeshFrame::SyncRequest {
                    version_vector: Default::default(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(sync_reply, MeshFrame::Unsupported { .. }),
            "SyncRequest on fresh connection from incompatible peer must be rejected, got: {sync_reply:?}"
        );

        // Fresh connection #4: L0 Heartbeat is still allowed in control-only mode.
        let t4 = TlsMeshTransport::new(id_b.clone()).unwrap();
        let (hb_reply, _) = t4
            .send_and_recv_pinned(
                &addr_str,
                None,
                &MeshFrame::Heartbeat {
                    node_id: node_b_id.clone(),
                    timestamp: Utc::now(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(hb_reply, MeshFrame::Heartbeat { .. }),
            "L0 Heartbeat must remain allowed in control-only mode, got: {hb_reply:?}"
        );

        // Unpaired peer sending ExchangeState on a fresh connection is also rejected.
        let id_unpaired = NodeIdentity::generate_ephemeral().unwrap();
        let t5 = TlsMeshTransport::new(id_unpaired.clone()).unwrap();
        let (unpaired_reply, _) = t5
            .send_and_recv_pinned(
                &addr_str,
                None,
                &MeshFrame::ExchangeState {
                    node_id: id_unpaired.node_id.clone(),
                    capabilities: Box::default(),
                    version_vector: Default::default(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(
                unpaired_reply,
                MeshFrame::Unsupported { .. } | MeshFrame::Reject { .. }
            ),
            "Unpaired peer ExchangeState must be rejected, got: {unpaired_reply:?}"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn r2_inbound_foreign_hello_preserves_local_server_name_and_marks_foreign() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_dvt = NodeIdentity::generate_ephemeral().unwrap();
        let dvt_node_id = id_dvt.node_id.clone();

        // User-configured server in servers.toml / SQLite (NotInitialized, no node_id yet).
        store
            .upsert_server(&ServerRecord {
                id: "dvt02".into(),
                display_name: "dvt02".into(),
                node_id: None,
                source: ServerSource::SshConfig,
                status: ServerStatus::NotInitialized,
                ..Default::default()
            })
            .unwrap();

        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let tok = engine.create_join_token_for(Some("dvt02".into()));

        // Simulate pre-Epoch-1 0.2.4 inbound Hello (epoch=0, server_slug=None).
        let (reply, applied) = engine.handle_incoming_authenticated_with_applied(
            MeshFrame::Hello {
                epoch: 0,
                l0_supported: [0, 0],
                protocol_version: 2,
                min_supported_protocol: 0,
                node_id: dvt_node_id.clone(),
                server_slug: None,
                server_slug_claimed: false,
                daemon_version: "0.2.4".into(),
                mesh_addr: "10.0.0.22:47200".into(),
                control_capabilities: Vec::new(),
                join_token: Some(tok),
            },
            Some(&dvt_node_id),
        );
        let reply = reply.unwrap();
        assert!(matches!(
            reply,
            MeshFrame::HelloAck {
                control_only: true,
                ..
            }
        ));
        assert!(applied >= 1, "marking dvt02 Foreign should emit change");

        // User-configured name `dvt02` must be preserved (never overwritten by node-... or "remote").
        let srv = store.get_server("dvt02").unwrap().unwrap();
        assert_eq!(srv.id, "dvt02");
        assert_eq!(srv.display_name, "dvt02");
        assert_eq!(srv.status, ServerStatus::Foreign);
        assert_eq!(srv.daemon_version.as_deref(), Some("0.2.4"));

        let incompat = engine.list_incompatible_peers();
        assert_eq!(incompat.len(), 1);
        assert_eq!(incompat[0].server_id, "dvt02");
        assert_eq!(incompat[0].display_name, "dvt02");
        assert!(incompat[0].foreign);

        // After SSH reinstall, dvt02 reconnects with a fresh node_id and Epoch 1 Hello.
        // The stale Foreign entry (keyed by server_id/mesh_addr/old node_id) must be cleared.
        let new_node_id = "node-newepoch1reinstalled".to_string();
        let tok2 = engine.create_join_token_for(Some("dvt02".into()));
        let (reply2, _) = engine.handle_incoming_authenticated_with_applied(
            MeshFrame::Hello {
                epoch: EPOCH,
                l0_supported: L0_SUPPORTED,
                protocol_version: PROTOCOL_VERSION,
                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                node_id: new_node_id.clone(),
                server_slug: Some("dvt02".into()),
                server_slug_claimed: true,
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                mesh_addr: "10.0.0.22:47200".into(),
                control_capabilities: default_control_capabilities(),
                join_token: Some(tok2),
            },
            Some(&new_node_id),
        );
        let reply2 = reply2.unwrap();
        assert!(matches!(
            reply2,
            MeshFrame::HelloAck {
                control_only: false,
                ..
            }
        ));
        assert!(
            engine.list_incompatible_peers().is_empty(),
            "compatible Hello after reinstall must clear stale Foreign entry"
        );
        assert!(
            !engine.is_peer_foreign("dvt02", Some(&new_node_id), Some("10.0.0.22:47200")),
            "recovered peer must no longer be skipped as Foreign"
        );
    }

    #[tokio::test]
    async fn pull_only_peer_learns_upgraded_owner_capabilities_and_ignores_stripped_relay() {
        let laptop_store = Store::open_in_memory().unwrap();
        let owner_store = Store::open_in_memory().unwrap();
        let id_laptop = NodeIdentity::generate_ephemeral().unwrap();
        let id_owner = NodeIdentity::generate_ephemeral().unwrap();
        let id_relay = NodeIdentity::generate_ephemeral().unwrap();
        let owner_nid = id_owner.node_id.clone();

        // Upgraded owner advertises `workspace_rename` and newer daemon_version in its local row.
        let (owner_listener, owner_addr) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &id_owner)
                .await
                .unwrap();
        owner_store
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(owner_nid.clone()),
                display_name: "owner-box".into(),
                server_slug: Some("owner-box".into()),
                server_slug_claimed: true,
                source: ServerSource::Local,
                status: ServerStatus::Online,
                mesh_addr: Some(owner_addr.to_string()),
                daemon_version: Some("0.4.1".into()),
                capabilities: ServerCapabilities {
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    hostname: "owner-box".into(),
                    mesh_capabilities: vec![tmate_domain::MESH_CAP_WORKSPACE_RENAME.into()],
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        let owner_engine = MeshSyncEngine::new(
            id_owner,
            "owner-box".into(),
            "0.4.1".into(),
            owner_store.clone(),
        )
        .unwrap();
        owner_store
            .upsert_server(&ServerRecord {
                id: "laptop".into(),
                node_id: Some(id_laptop.node_id.clone()),
                display_name: "laptop".into(),
                server_slug: Some("laptop".into()),
                server_slug_claimed: true,
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        owner_engine.mark_peer_compatible(&id_laptop.node_id);

        let owner_srv = owner_engine.clone();
        let owner_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, peer_nid)) = owner_listener.accept().await else {
                    continue;
                };
                let eng = owner_srv.clone();
                tokio::spawn(async move {
                    while let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await {
                        let Ok(reply) =
                            eng.handle_incoming_authenticated(frame, Some(peer_nid.as_str()))
                        else {
                            break;
                        };
                        if write_frame(&mut sock, &reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        // Pull-only laptop initially holds a stale N-1 record for owner (no mesh_capabilities).
        laptop_store
            .upsert_server(&ServerRecord {
                id: "owner-box".into(),
                node_id: Some(owner_nid.clone()),
                display_name: "owner-box".into(),
                server_slug: Some("owner-box".into()),
                server_slug_claimed: true,
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(owner_addr.to_string()),
                daemon_version: Some("0.4.0".into()),
                capabilities: ServerCapabilities {
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    hostname: "owner-box".into(),
                    mesh_capabilities: Vec::new(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        let laptop_engine = MeshSyncEngine::new(
            id_laptop,
            "laptop".into(),
            "0.4.1".into(),
            laptop_store.clone(),
        )
        .unwrap();
        laptop_engine.mark_peer_compatible(&owner_nid);

        // 1. Pull-only sync (`sync_one_peer`) must learn owner's upgraded capabilities and
        //    daemon_version and must NOT overwrite them with the stale pre-round snapshot.
        let summary = laptop_engine.sync_all_peers_force().await.unwrap();
        owner_task.abort();
        assert_eq!(summary.peers_online, 1);
        assert!(
            summary.status_changed,
            "upgraded peer capabilities/version must trigger status_changed"
        );
        let after_pull = laptop_store.get_server("owner-box").unwrap().unwrap();
        assert_eq!(after_pull.daemon_version.as_deref(), Some("0.4.1"));
        assert!(
            after_pull
                .capabilities
                .has_mesh_capability(tmate_domain::MESH_CAP_WORKSPACE_RENAME),
            "sync_one_peer must preserve owner's refreshed mesh_capabilities"
        );

        // 2. An authenticated paired N-1 relay gossips owner-box with `mesh_capabilities` stripped,
        //    plus a brand-new third-party peer whose capabilities are not stored yet.
        laptop_store
            .upsert_server(&ServerRecord {
                id: "relay-n1".into(),
                node_id: Some(id_relay.node_id.clone()),
                display_name: "relay-n1".into(),
                server_slug: Some("relay-n1".into()),
                server_slug_claimed: true,
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        laptop_engine.mark_peer_compatible(&id_relay.node_id);
        let stripped_owner = ServerRecord {
            id: "owner-box".into(),
            node_id: Some(owner_nid.clone()),
            display_name: "owner-box".into(),
            server_slug: Some("owner-box".into()),
            server_slug_claimed: true,
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some(owner_addr.to_string()),
            daemon_version: Some("0.4.1".into()),
            capabilities: ServerCapabilities {
                os: "linux".into(),
                arch: "x86_64".into(),
                hostname: "owner-box".into(),
                mesh_capabilities: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        };
        let fresh_third_party = ServerRecord {
            id: "fresh-node".into(),
            node_id: Some("node-fresh-third-party".into()),
            display_name: "fresh-node".into(),
            server_slug: Some("fresh-node".into()),
            server_slug_claimed: true,
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some("10.0.0.99:47200".into()),
            daemon_version: Some("0.4.1".into()),
            capabilities: ServerCapabilities {
                os: "windows".into(),
                arch: "x86_64".into(),
                hostname: "fresh-node".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        laptop_engine
            .handle_incoming_authenticated(
                MeshFrame::GossipPeers {
                    peers: vec![stripped_owner, fresh_third_party],
                },
                Some(id_relay.node_id.as_str()),
            )
            .unwrap();

        let after_relay = laptop_store.get_server("owner-box").unwrap().unwrap();
        assert!(
            after_relay
                .capabilities
                .has_mesh_capability(tmate_domain::MESH_CAP_WORKSPACE_RENAME),
            "relayed N-1 copy without mesh_capabilities must not erase stored owner capabilities"
        );
        let seeded = laptop_store.get_server("fresh-node").unwrap().unwrap();
        assert_eq!(
            seeded.capabilities.os, "windows",
            "relayed record should still seed capabilities when none are stored yet"
        );
    }

    #[tokio::test]
    async fn hello_gate_failure_does_not_revert_concurrent_capability_update() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let peer_nid = id_peer.node_id.clone();

        // Listener accepts Hello, simulates a concurrent inbound capability update landing in
        // `store` during the Hello window, then replies with an epoch-0 (pre-Epoch-1) HelloAck so
        // the pre-gossip L0 Hello gate classifies the peer as Foreign and writes back liveness.
        let (listener, peer_addr) =
            tmate_mesh_transport::bind_tls_mesh_listener("127.0.0.1:0", &id_peer)
                .await
                .unwrap();
        let store_during_hello = store.clone();
        let peer_nid_srv = peer_nid.clone();
        let server_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let _ = read_frame::<_, MeshFrame>(&mut sock).await;
                if let Ok(Some(mut cur)) = store_during_hello.get_server("hello-win-peer") {
                    cur.daemon_version = Some("0.4.2".into());
                    cur.capabilities.mesh_capabilities =
                        vec![tmate_domain::MESH_CAP_WORKSPACE_RENAME.into()];
                    let _ = store_during_hello.upsert_server(&cur);
                }
                let _ = write_frame(
                    &mut sock,
                    &MeshFrame::HelloAck {
                        epoch: 0,
                        l0_version: 0,
                        l0_supported: L0_SUPPORTED,
                        protocol_version: 1,
                        min_supported_protocol: 1,
                        app_version: "0.2.4".into(),
                        node_id: peer_nid_srv,
                        control_capabilities: Vec::new(),
                        assigned_server_slug: None,
                        control_only: false,
                        reason: None,
                    },
                )
                .await;
            }
        });

        store
            .upsert_server(&ServerRecord {
                id: "hello-win-peer".into(),
                node_id: Some(peer_nid),
                display_name: "hello-win-peer".into(),
                server_slug: Some("hello-win-peer".into()),
                server_slug_claimed: true,
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(peer_addr.to_string()),
                daemon_version: Some("0.4.0".into()),
                capabilities: ServerCapabilities {
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    hostname: "hello-win-peer".into(),
                    mesh_capabilities: Vec::new(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();

        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.2".into(), store.clone()).unwrap();
        // Do NOT mark peer compatible so `sync_one_peer` enters the pre-gossip L0 Hello gate.
        let summary = engine.sync_all_peers_force().await.unwrap();
        server_task.abort();

        assert_eq!(summary.peers_foreign, 1);
        assert!(summary.status_changed);
        let after = store.get_server("hello-win-peer").unwrap().unwrap();
        assert_eq!(after.status, ServerStatus::Foreign);
        assert_eq!(
            after.daemon_version.as_deref(),
            Some("0.4.2"),
            "pre-gossip Hello gate must not revert daemon_version merged during the Hello window"
        );
        assert!(
            after
                .capabilities
                .has_mesh_capability(tmate_domain::MESH_CAP_WORKSPACE_RENAME),
            "pre-gossip Hello gate must not revert mesh_capabilities merged during the Hello window"
        );
    }

    #[test]
    fn fu81_gossip_refreshes_direct_peer_last_seen_and_prevents_stale_regression() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_dvt = NodeIdentity::generate_ephemeral().unwrap();
        let id_relay = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let stale_ts = Utc::now() - chrono::Duration::hours(11);
        for (sid, nid, addr) in [
            ("dvt02", id_dvt.node_id.as_str(), "10.23.218.107:9876"),
            ("relay", id_relay.node_id.as_str(), "10.0.0.20:9876"),
        ] {
            store
                .upsert_server(&ServerRecord {
                    id: sid.into(),
                    node_id: Some(nid.into()),
                    server_slug: Some(sid.into()),
                    server_slug_claimed: true,
                    display_name: sid.into(),
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    mesh_addr: Some(addr.into()),
                    last_seen_at: Some(stale_ts),
                    ..Default::default()
                })
                .unwrap();
            engine.mark_peer_compatible(nid);
        }

        // 1. Direct GossipPeers from dvt02 carrying its own stale 11h-old local last_seen_at
        //    must refresh local last_seen_at to ~now and keep status Online.
        let before_direct = Utc::now();
        engine
            .handle_incoming_authenticated(
                MeshFrame::GossipPeers {
                    peers: vec![ServerRecord {
                        id: "dvt02".into(),
                        node_id: Some(id_dvt.node_id.clone()),
                        server_slug: Some("dvt02".into()),
                        server_slug_claimed: true,
                        display_name: "dvt02".into(),
                        source: ServerSource::MeshPeer,
                        status: ServerStatus::Online,
                        mesh_addr: Some("10.23.218.107:9876".into()),
                        last_seen_at: Some(stale_ts),
                        ..Default::default()
                    }],
                },
                Some(id_dvt.node_id.as_str()),
            )
            .unwrap();

        let after_direct = store.get_server("dvt02").unwrap().unwrap();
        assert_eq!(after_direct.status, ServerStatus::Online);
        let refreshed_ts = after_direct
            .last_seen_at
            .expect("direct peer last_seen_at must be set");
        assert!(
            refreshed_ts >= before_direct,
            "direct peer GossipPeers must refresh stale last_seen_at: got {refreshed_ts}, expected >= {before_direct}"
        );

        // 2. Third-party relay gossip carrying stale last_seen_at and Offline status for dvt02
        //    must not regress last_seen_at or overwrite our locally observed Online status.
        engine
            .handle_incoming_authenticated(
                MeshFrame::GossipPeers {
                    peers: vec![ServerRecord {
                        id: "dvt02".into(),
                        node_id: Some(id_dvt.node_id.clone()),
                        server_slug: Some("dvt02".into()),
                        server_slug_claimed: true,
                        display_name: "dvt02".into(),
                        source: ServerSource::MeshPeer,
                        status: ServerStatus::Offline,
                        mesh_addr: Some("10.23.218.107:9876".into()),
                        last_seen_at: Some(stale_ts),
                        ..Default::default()
                    }],
                },
                Some(id_relay.node_id.as_str()),
            )
            .unwrap();

        let after_relay = store.get_server("dvt02").unwrap().unwrap();
        assert_eq!(
            after_relay.status,
            ServerStatus::Online,
            "third-party gossip must not overwrite locally observed Online status"
        );
        assert_eq!(
            after_relay.last_seen_at,
            Some(refreshed_ts),
            "third-party gossip must not regress last_seen_at"
        );
    }

    #[test]
    fn fu81_authenticated_heartbeat_touches_online_peer_last_seen() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let stale_ts = Utc::now() - chrono::Duration::hours(5);
        store
            .upsert_server(&ServerRecord {
                id: "dvt02".into(),
                node_id: Some(id_peer.node_id.clone()),
                server_slug: Some("dvt02".into()),
                server_slug_claimed: true,
                display_name: "dvt02".into(),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some("10.23.218.107:9876".into()),
                last_seen_at: Some(stale_ts),
                ..Default::default()
            })
            .unwrap();
        engine.mark_peer_compatible(&id_peer.node_id);

        let before = Utc::now();
        let reply = engine
            .handle_incoming_authenticated(
                MeshFrame::Heartbeat {
                    node_id: id_peer.node_id.clone(),
                    timestamp: stale_ts,
                },
                Some(id_peer.node_id.as_str()),
            )
            .unwrap();
        assert!(matches!(reply, MeshFrame::Heartbeat { .. }));

        let updated = store.get_server("dvt02").unwrap().unwrap();
        assert_eq!(updated.status, ServerStatus::Online);
        assert!(
            updated.last_seen_at.is_some_and(|ts| ts >= before),
            "authenticated Heartbeat from online peer must advance last_seen_at"
        );
    }

    #[test]
    fn fu82_server_tombstone_blocks_resurrection_by_relay_and_gossip() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let id_relay = NodeIdentity::generate_ephemeral().unwrap();
        let engine = MeshSyncEngine::new(
            id_local.clone(),
            "local".into(),
            "0.4.0".into(),
            store.clone(),
        )
        .unwrap();

        let victim = ServerRecord {
            id: "foreign-024".into(),
            node_id: Some(id_peer.node_id.clone()),
            server_slug: Some("foreign-024".into()),
            server_slug_claimed: true,
            display_name: "foreign-024".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Offline,
            mesh_addr: Some("172.18.0.2:9876".into()),
            ..Default::default()
        };
        store.upsert_server(&victim).unwrap();

        // Apply a server_tombstone causal event for foreign-024.
        let tomb = tmate_domain::ServerTombstone {
            server_id: "foreign-024".into(),
            node_id: Some(id_peer.node_id.clone()),
            extra: Default::default(),
        };
        let tomb_ev = CausalEvent {
            origin_node_id: id_local.node_id.clone(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 2_000,
                logical: 0,
                node_id: id_local.node_id.clone(),
            },
            entity_type: "server_tombstone".into(),
            entity_id: "foreign-024".into(),
            payload_json: serde_json::to_string(&tomb).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[tomb_ev]).unwrap();
        assert!(store.get_server("foreign-024").unwrap().is_none());

        // Third-party relay causal event (even with higher HLC) must NOT resurrect it.
        let relay_ev = CausalEvent {
            origin_node_id: id_relay.node_id.clone(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 9_999,
                logical: 0,
                node_id: id_relay.node_id.clone(),
            },
            entity_type: "server".into(),
            entity_id: "foreign-024".into(),
            payload_json: serde_json::to_string(&victim).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[relay_ev]).unwrap();
        assert!(
            store.get_server("foreign-024").unwrap().is_none(),
            "third-party causal relay must not resurrect tombstoned server"
        );

        // Third-party GossipPeers must also NOT resurrect it.
        engine.mark_peer_compatible(&id_relay.node_id);
        engine
            .handle_incoming_authenticated(
                MeshFrame::GossipPeers {
                    peers: vec![victim],
                },
                Some(id_relay.node_id.as_str()),
            )
            .unwrap();
        assert!(
            store.get_server("foreign-024").unwrap().is_none(),
            "third-party GossipPeers must not resurrect tombstoned server"
        );
    }

    #[test]
    fn fu82_self_announcement_newer_than_tombstone_restores_server() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let engine = MeshSyncEngine::new(
            id_local.clone(),
            "local".into(),
            "0.4.0".into(),
            store.clone(),
        )
        .unwrap();

        let peer_rec = ServerRecord {
            id: "worker-1".into(),
            node_id: Some(id_peer.node_id.clone()),
            server_slug: Some("worker-1".into()),
            server_slug_claimed: true,
            display_name: "worker-1".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Offline,
            mesh_addr: Some("10.0.0.21:9876".into()),
            ..Default::default()
        };
        store.upsert_server(&peer_rec).unwrap();

        let tomb = tmate_domain::ServerTombstone {
            server_id: "worker-1".into(),
            node_id: Some(id_peer.node_id.clone()),
            extra: Default::default(),
        };
        let tomb_ev = CausalEvent {
            origin_node_id: id_local.node_id.clone(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 5_000,
                logical: 0,
                node_id: id_local.node_id.clone(),
            },
            entity_type: "server_tombstone".into(),
            entity_id: "worker-1".into(),
            payload_json: serde_json::to_string(&tomb).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[tomb_ev]).unwrap();
        assert!(store.get_server("worker-1").unwrap().is_none());

        // Older self-announcement (hlc <= tombstone) is ignored.
        let old_self_ev = CausalEvent {
            origin_node_id: id_peer.node_id.clone(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 4_000,
                logical: 0,
                node_id: id_peer.node_id.clone(),
            },
            entity_type: "server".into(),
            entity_id: "local".into(),
            payload_json: serde_json::to_string(&peer_rec).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[old_self_ev]).unwrap();
        assert!(store.get_server("worker-1").unwrap().is_none());

        // Newer self-announcement (origin == peer.node_id && hlc > tombstone) restores it.
        let fresh_self_ev = CausalEvent {
            origin_node_id: id_peer.node_id.clone(),
            origin_seq: 2,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 6_000,
                logical: 0,
                node_id: id_peer.node_id.clone(),
            },
            entity_type: "server".into(),
            entity_id: "local".into(),
            payload_json: serde_json::to_string(&peer_rec).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[fresh_self_ev]).unwrap();
        let restored = store.get_server("worker-1").unwrap();
        assert!(
            restored.is_some(),
            "fresh self-announcement newer than tombstone must restore server record"
        );
    }

    #[test]
    fn fu82_third_party_relay_cannot_overwrite_existing_server_record() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_target = NodeIdentity::generate_ephemeral().unwrap();
        let id_relay = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let authoritative = ServerRecord {
            id: "bmg-dev".into(),
            node_id: Some(id_target.node_id.clone()),
            server_slug: Some("bmg-dev".into()),
            server_slug_claimed: true,
            display_name: "bmg-dev".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            daemon_version: Some("0.4.0+new".into()),
            mesh_addr: Some("10.23.164.170:9876".into()),
            ..Default::default()
        };
        store.upsert_server(&authoritative).unwrap();

        // Stale N-1 third-party relay attempts to overwrite version/display_name.
        let mut stale_relay_rec = authoritative.clone();
        stale_relay_rec.daemon_version = Some("0.4.0+old".into());
        stale_relay_rec.display_name = "stale-alias".into();
        let relay_ev = CausalEvent {
            origin_node_id: id_relay.node_id.clone(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 9_999,
                logical: 0,
                node_id: id_relay.node_id.clone(),
            },
            entity_type: "server".into(),
            entity_id: "bmg-dev".into(),
            payload_json: serde_json::to_string(&stale_relay_rec).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[relay_ev]).unwrap();

        let after = store.get_server("bmg-dev").unwrap().unwrap();
        assert_eq!(after.daemon_version.as_deref(), Some("0.4.0+new"));
        assert_eq!(after.display_name, "bmg-dev");
    }

    #[test]
    fn fu82_slug_rebind_marks_previous_distinct_node_as_superseded() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_old = NodeIdentity::generate_ephemeral().unwrap();
        let id_new = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let old_node = ServerRecord {
            id: "devbox".into(),
            node_id: Some(id_old.node_id.clone()),
            server_slug: Some("devbox".into()),
            server_slug_claimed: true,
            display_name: "devbox".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Offline,
            mesh_addr: Some("10.0.0.10:9876".into()),
            ..Default::default()
        };
        engine.upsert_remote_peer(old_node, true).unwrap();

        // New container rebuild binds the same slug `devbox` with a fresh node_id.
        let new_node = ServerRecord {
            id: "devbox".into(),
            node_id: Some(id_new.node_id.clone()),
            server_slug: Some("devbox".into()),
            server_slug_claimed: true,
            display_name: "devbox".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some("10.0.0.11:9876".into()),
            ..Default::default()
        };
        engine.upsert_remote_peer(new_node, true).unwrap();

        let all = store.list_servers().unwrap();
        let active = all
            .iter()
            .find(|s| s.node_id.as_deref() == Some(id_new.node_id.as_str()))
            .expect("new node record must exist");
        assert_eq!(active.id, "devbox");
        assert!(!active.superseded);

        let superseded = all
            .iter()
            .find(|s| s.node_id.as_deref() == Some(id_old.node_id.as_str()))
            .expect("old node record must be preserved and marked superseded");
        assert!(superseded.superseded);
        assert_eq!(superseded.status, ServerStatus::Offline);
    }

    #[test]
    fn stale_liveness_update_never_writes_over_a_rebound_slug() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_old = NodeIdentity::generate_ephemeral().unwrap();
        let id_new = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let peer = |nid: &str, addr: &str| ServerRecord {
            id: "devbox".into(),
            node_id: Some(nid.into()),
            server_slug: Some("devbox".into()),
            server_slug_claimed: true,
            display_name: "devbox".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some(addr.into()),
            ..Default::default()
        };
        let old_peer = peer(&id_old.node_id, "10.0.0.10:9876");
        engine.upsert_remote_peer(old_peer.clone(), true).unwrap();
        engine
            .upsert_remote_peer(peer(&id_new.node_id, "10.0.0.11:9876"), true)
            .unwrap();

        // A probe of the old node that was prepared before the rebind finishes afterwards.
        assert!(
            engine
                .update_peer_liveness(&old_peer, ServerStatus::Offline, true)
                .is_none()
        );
        let active = store.get_server("devbox").unwrap().unwrap();
        assert_eq!(active.node_id.as_deref(), Some(id_new.node_id.as_str()));
        assert_eq!(active.status, ServerStatus::Online);
        assert_eq!(active.mesh_addr.as_deref(), Some("10.0.0.11:9876"));
    }

    #[test]
    fn slug_rebind_preserves_old_node_without_overwriting_a_colliding_key() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_old = NodeIdentity::generate_ephemeral().unwrap();
        let id_new = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let peer = |nid: &str| ServerRecord {
            id: "devbox".into(),
            node_id: Some(nid.into()),
            server_slug: Some("devbox".into()),
            server_slug_claimed: true,
            display_name: "devbox".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            ..Default::default()
        };
        engine
            .upsert_remote_peer(peer(&id_old.node_id), true)
            .unwrap();
        store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-old".into(),
                primary_server_id: "devbox".into(),
                ..Default::default()
            })
            .unwrap();

        // A third node already owns the first preferred key `devbox-<6 chars of old NodeId>`.
        let part: String = id_old
            .node_id
            .trim_start_matches("node-")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let taken = format!("devbox-{}", &part[..6]);
        let third = ServerRecord {
            id: taken.clone(),
            node_id: Some("node-third".into()),
            display_name: "third".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            ..Default::default()
        };
        store.upsert_server(&third).unwrap();
        store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-third".into(),
                primary_server_id: taken.clone(),
                ..Default::default()
            })
            .unwrap();

        engine
            .upsert_remote_peer(peer(&id_new.node_id), true)
            .unwrap();

        let third_after = store.get_server(&taken).unwrap().unwrap();
        assert_eq!(third_after.node_id.as_deref(), Some("node-third"));
        assert!(!third_after.superseded);
        assert_eq!(third_after.status, ServerStatus::Online);
        let old = store
            .list_servers()
            .unwrap()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(id_old.node_id.as_str()))
            .expect("old node preserved");
        assert!(old.superseded);
        assert_ne!(old.id, taken);
        assert_ne!(old.id, "devbox");
        assert_eq!(
            store
                .get_workspace("ws-old")
                .unwrap()
                .unwrap()
                .primary_server_id,
            old.id
        );
        assert_eq!(
            store
                .get_workspace("ws-third")
                .unwrap()
                .unwrap()
                .primary_server_id,
            taken
        );
        assert_eq!(
            store
                .get_server("devbox")
                .unwrap()
                .unwrap()
                .node_id
                .as_deref(),
            Some(id_new.node_id.as_str())
        );
    }

    #[test]
    fn custom_alias_rebind_moves_old_node_mirrors_and_keeps_alias_on_active_binding() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_old = NodeIdentity::generate_ephemeral().unwrap();
        let id_new = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();
        let ssh = tmate_domain::SshEndpoint {
            host_alias: "lab".into(),
            hostname: "10.0.0.20".into(),
            port: Some(22),
            user: Some("u".into()),
            identity_file: None,
            proxy_jump: None,
            extra: Default::default(),
        };
        store
            .upsert_server(&ServerRecord {
                id: "lab".into(),
                node_id: Some(id_old.node_id.clone()),
                display_name: "lab".into(),
                source: ServerSource::Custom,
                status: ServerStatus::Online,
                ssh: Some(ssh.clone()),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_workspace(&tmate_domain::WorkspaceRecord {
                id: "ws-old".into(),
                primary_server_id: "lab".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_pane(&tmate_domain::PaneRecord {
                id: "pane-old".into(),
                server_id: "lab".into(),
                workspace_id: "ws-old".into(),
                ..Default::default()
            })
            .unwrap();

        // Verified token-bound reinstall of the Custom alias with a fresh NodeId.
        engine
            .upsert_remote_peer_with_reclaim(
                ServerRecord {
                    id: "lab".into(),
                    node_id: Some(id_new.node_id.clone()),
                    server_slug: Some("lab".into()),
                    server_slug_claimed: true,
                    display_name: "lab".into(),
                    source: ServerSource::MeshPeer,
                    status: ServerStatus::Online,
                    ..Default::default()
                },
                true,
                true,
                false,
            )
            .unwrap();

        let active = store.get_server("lab").unwrap().unwrap();
        assert_eq!(active.node_id.as_deref(), Some(id_new.node_id.as_str()));
        assert_eq!(active.source, ServerSource::Custom);
        assert_eq!(
            active.ssh.as_ref().map(|e| e.host_alias.as_str()),
            Some("lab")
        );
        assert!(!active.superseded);

        let old = store
            .list_servers()
            .unwrap()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(id_old.node_id.as_str()))
            .expect("old Custom-bound node preserved");
        assert_ne!(old.id, "lab");
        assert!(old.superseded);
        assert_eq!(old.status, ServerStatus::Offline);
        assert_eq!(old.source, ServerSource::MeshPeer);
        assert!(old.ssh.is_none());
        assert_eq!(
            store
                .get_workspace("ws-old")
                .unwrap()
                .unwrap()
                .primary_server_id,
            old.id
        );
        assert_eq!(
            store.get_pane("pane-old").unwrap().unwrap().server_id,
            old.id
        );
    }

    #[test]
    fn fu82_ssh_config_record_never_bound_by_gossip_or_causal_address_match() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_container = NodeIdentity::generate_ephemeral().unwrap();
        let id_relay = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        // Local ~/.ssh/config candidate `aifw01` (never bootstrapped).
        store
            .upsert_server(&ServerRecord {
                id: "aifw01".into(),
                display_name: "aifw01".into(),
                source: ServerSource::SshConfig,
                status: ServerStatus::NotInitialized,
                ssh: Some(tmate_domain::SshEndpoint {
                    host_alias: "aifw01".into(),
                    hostname: "10.165.55.10".into(),
                    port: Some(22),
                    user: Some("majian".into()),
                    identity_file: None,
                    proxy_jump: None,
                    extra: Default::default(),
                }),
                ..Default::default()
            })
            .unwrap();

        // Unrelated container advertised via GossipPeers with a matching IP/hostname.
        let container = ServerRecord {
            id: "foreign-024".into(),
            node_id: Some(id_container.node_id.clone()),
            server_slug: Some("foreign-024".into()),
            server_slug_claimed: true,
            display_name: "foreign-024".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Offline,
            mesh_addr: Some("10.165.55.10:9876".into()),
            ..Default::default()
        };
        engine.mark_peer_compatible(&id_relay.node_id);
        engine
            .handle_incoming_authenticated(
                MeshFrame::GossipPeers {
                    peers: vec![container],
                },
                Some(id_relay.node_id.as_str()),
            )
            .unwrap();

        let aifw = store.get_server("aifw01").unwrap().unwrap();
        assert_eq!(aifw.source, ServerSource::SshConfig);
        assert_eq!(aifw.status, ServerStatus::NotInitialized);
        assert!(
            aifw.node_id.is_none(),
            "gossip address match must NEVER bind an SSH config record to a Mesh identity"
        );
    }

    #[test]
    fn fu87_tombstone_without_node_id_does_not_affect_paired_peer_with_same_name() {
        let store = Store::open_in_memory().unwrap();
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let id_other = NodeIdentity::generate_ephemeral().unwrap();
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        // A real paired peer named `devbox`.
        let paired = ServerRecord {
            id: "devbox".into(),
            node_id: Some(id_peer.node_id.clone()),
            server_slug: Some("devbox".into()),
            server_slug_claimed: true,
            display_name: "devbox".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            mesh_addr: Some("10.0.0.50:9876".into()),
            ..Default::default()
        };
        store.upsert_server(&paired).unwrap();

        // A legacy/malformed tombstone with `node_id: None` for the same slug `devbox`.
        let nameless_tomb = tmate_domain::ServerTombstone {
            server_id: "devbox".into(),
            node_id: None,
            extra: Default::default(),
        };
        assert!(
            !nameless_tomb.matches("devbox", Some(&id_peer.node_id)),
            "(None, Some) must never match a paired peer"
        );
        let tomb_ev = CausalEvent {
            origin_node_id: id_other.node_id.clone(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 9_999,
                logical: 0,
                node_id: id_other.node_id.clone(),
            },
            entity_type: "server_tombstone".into(),
            entity_id: "devbox".into(),
            payload_json: serde_json::to_string(&nameless_tomb).unwrap(),
            extra: Default::default(),
        };
        engine.apply_causal_batch(&[tomb_ev]).unwrap();

        // The real paired peer must still exist, must not be forgotten, and must not be
        // blocked by `latest_server_tombstone_hlc`.
        let still_here = store.get_server("devbox").unwrap();
        assert!(
            still_here.is_some(),
            "tombstone without node_id must not remove paired peer sharing the same slug"
        );
        assert!(!engine.is_peer_forgotten(&paired));
        assert!(
            store
                .latest_server_tombstone_hlc("devbox", Some(&id_peer.node_id))
                .unwrap()
                .is_none(),
            "tombstone without node_id must never block a paired peer"
        );
    }

    #[test]
    fn fu87_third_party_rename_reaches_other_peers_and_triggers_self_announcement() {
        let id_a = NodeIdentity::generate_ephemeral().unwrap();
        let id_b = NodeIdentity::generate_ephemeral().unwrap();
        let id_x = NodeIdentity::generate_ephemeral().unwrap();

        // Node B already has an authoritative record for X.
        let store_b = Store::open_in_memory().unwrap();
        let engine_b =
            MeshSyncEngine::new(id_b, "node-b".into(), "0.4.0".into(), store_b.clone()).unwrap();
        let x_auth = ServerRecord {
            id: "x-old".into(),
            node_id: Some(id_x.node_id.clone()),
            server_slug: Some("x-old".into()),
            server_slug_claimed: true,
            name_updated_at_ms: 100,
            display_name: "x-old".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            daemon_version: Some("0.4.0+auth".into()),
            mesh_addr: Some("10.0.0.88:9876".into()),
            ..Default::default()
        };
        store_b.upsert_server(&x_auth).unwrap();

        // Node A renames X to `x-renamed` (newer LWW timestamp) while carrying stale
        // version/status fields in its relayed snapshot.
        let mut a_rename_payload = x_auth.clone();
        a_rename_payload.server_slug = Some("x-renamed".into());
        a_rename_payload.display_name = "x-renamed".into();
        a_rename_payload.name_updated_at_ms = 200;
        a_rename_payload.daemon_version = Some("0.4.0+stale-relay".into());
        a_rename_payload.status = ServerStatus::Offline;
        let rename_ev = CausalEvent {
            origin_node_id: id_a.node_id.clone(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 5_000,
                logical: 0,
                node_id: id_a.node_id.clone(),
            },
            entity_type: "server".into(),
            entity_id: "x-old".into(),
            payload_json: serde_json::to_string(&a_rename_payload).unwrap(),
            extra: Default::default(),
        };

        // 1. Node B applies A's rename event: slug/display_name/name_updated_at_ms update,
        //    while daemon_version and status remain strictly self-authoritative.
        engine_b
            .apply_causal_batch(std::slice::from_ref(&rename_ev))
            .unwrap();
        let x_on_b = store_b.get_server("x-old").unwrap().unwrap();
        assert_eq!(x_on_b.server_slug.as_deref(), Some("x-renamed"));
        assert_eq!(x_on_b.display_name, "x-renamed");
        assert_eq!(x_on_b.name_updated_at_ms, 200);
        assert_eq!(
            x_on_b.daemon_version.as_deref(),
            Some("0.4.0+auth"),
            "third-party rename must not overwrite daemon_version"
        );
        assert_eq!(
            x_on_b.status,
            ServerStatus::Online,
            "third-party rename must not overwrite status"
        );

        // 2. Node X itself receives A's rename event: X updates its local slug AND appends
        //    a self-authored `"server"` causal event so peers receive X's own announcement.
        let store_x = Store::open_in_memory().unwrap();
        store_x
            .upsert_server(&ServerRecord {
                id: "local".into(),
                node_id: Some(id_x.node_id.clone()),
                server_slug: Some("x-old".into()),
                server_slug_claimed: true,
                name_updated_at_ms: 100,
                display_name: "x-old".into(),
                source: ServerSource::Local,
                status: ServerStatus::Online,
                ..Default::default()
            })
            .unwrap();
        let engine_x = MeshSyncEngine::new(
            id_x.clone(),
            "x-old".into(),
            "0.4.0".into(),
            store_x.clone(),
        )
        .unwrap();
        engine_x.apply_causal_batch(&[rename_ev]).unwrap();

        let local_x = store_x.get_server("local").unwrap().unwrap();
        assert_eq!(local_x.server_slug.as_deref(), Some("x-renamed"));
        assert_eq!(local_x.name_updated_at_ms, 200);

        let self_events: Vec<_> = store_x
            .events_missing_for(&tmate_domain::VersionVector::default())
            .unwrap()
            .into_iter()
            .filter(|ev| ev.origin_node_id == id_x.node_id && ev.entity_type == "server")
            .collect();
        assert!(
            !self_events.is_empty(),
            "X must append a self-announcement causal event after apply_local_server_name changes its slug"
        );
        let announced: ServerRecord =
            serde_json::from_str(&self_events.last().unwrap().payload_json).unwrap();
        assert_eq!(announced.server_slug.as_deref(), Some("x-renamed"));
        assert_eq!(announced.name_updated_at_ms, 200);
    }

    #[test]
    fn l3_unknown_fields_survive_causal_apply_sanitize_mutate_and_rebroadcast() {
        let id_a = NodeIdentity::generate_ephemeral().unwrap();
        let id_b = NodeIdentity::generate_ephemeral().unwrap();

        let store_b = Store::open_in_memory().unwrap();
        let engine_b = MeshSyncEngine::new(
            id_b.clone(),
            "relay-b".into(),
            "0.4.0".into(),
            store_b.clone(),
        )
        .unwrap();

        // Node A (future version N) emits "server", "workspace", "pane", and "team" causal events
        // carrying unknown fields that Node B (version N-1) does not know about.
        let srv_payload = serde_json::json!({
            "id": "local",
            "node_id": id_a.node_id,
            "server_slug": "future-a",
            "server_slug_claimed": true,
            "name_updated_at_ms": 100,
            "display_name": "future-a",
            "source": "local",
            "status": "online",
            "ssh": { "host_alias": "secret-local", "hostname": "10.0.0.1" },
            "mesh_addr": "10.0.0.10:9876",
            "daemon_version": "0.5.0",
            "capabilities": { "os": "linux", "arch": "x86_64", "future_cap_v2": true },
            "future_server_ext": { "zone": "lab-1", "tier": 3 }
        });
        let ws_payload = serde_json::json!({
            "id": "ws-future-1",
            "name": "app",
            "primary_server_id": "local",
            "root_path": "/work/app",
            "workspace_num": 1,
            "future_ws_ext": "preserved-ws"
        });
        let pane_payload = serde_json::json!({
            "id": "pane-future-1",
            "workspace_id": "ws-future-1",
            "server_id": "local",
            "workspace_num": 1,
            "tab_num": 1,
            "pane_num": 1,
            "future_pane_ext": 9001
        });
        let team_payload = serde_json::json!({
            "id": "team-future-1",
            "name": "alpha",
            "members": [{
                "id": "m-1",
                "server_id": id_a.node_id,
                "workspace_id": "ws-future-1",
                "alias": "a",
                "future_member_ext": "m-ok"
            }],
            "updated_at_ms": 500,
            "future_team_ext": "t-ok"
        });

        let mk_ev = |seq: u64, etype: &str, eid: &str, val: serde_json::Value| CausalEvent {
            origin_node_id: id_a.node_id.clone(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 10_000 + seq as i64,
                logical: 0,
                node_id: id_a.node_id.clone(),
            },
            entity_type: etype.into(),
            entity_id: eid.into(),
            payload_json: serde_json::to_string(&val).unwrap(),
            extra: Default::default(),
        };
        let batch = vec![
            mk_ev(1, "server", "local", srv_payload),
            mk_ev(2, "workspace", "ws-future-1", ws_payload),
            mk_ev(3, "pane", "pane-future-1", pane_payload),
            mk_ev(4, "team", "team-future-1", team_payload),
        ];

        assert_eq!(engine_b.apply_causal_batch(&batch).unwrap(), 4);

        // 1. Storage on relay B preserved unknown fields on every entity (and stripped SSH on server).
        let srv_b = store_b.get_server("future-a").unwrap().unwrap();
        assert!(srv_b.ssh.is_none(), "server sanitizer must still strip ssh");
        assert_eq!(
            srv_b.extra.get("future_server_ext"),
            Some(&serde_json::json!({ "zone": "lab-1", "tier": 3 }))
        );
        assert_eq!(
            srv_b.capabilities.extra.get("future_cap_v2"),
            Some(&serde_json::json!(true))
        );

        // 2. Non-authoritative gossip merge on B must not wipe `srv_b.extra`.
        let stale_gossip = ServerRecord {
            id: "future-a".into(),
            node_id: Some(id_a.node_id.clone()),
            server_slug: Some("future-a".into()),
            display_name: "future-a".into(),
            source: ServerSource::MeshPeer,
            status: ServerStatus::Online,
            ..Default::default()
        };
        engine_b.upsert_remote_peer(stale_gossip, false).unwrap();
        let srv_b_after = store_b.get_server("future-a").unwrap().unwrap();
        assert_eq!(
            srv_b_after.extra.get("future_server_ext"),
            Some(&serde_json::json!({ "zone": "lab-1", "tier": 3 })),
            "non-authoritative peer merge must preserve existing extra"
        );

        // 3. Relayed causal events exported to a third node C retain all unknown fields
        //    even after sanitize_causal_event_for_wire re-serialized the "server" event.
        let relayed = store_b
            .events_missing_for(&tmate_domain::VersionVector::default())
            .unwrap();
        let relayed_srv_ev = relayed
            .iter()
            .find(|e| e.entity_type == "server")
            .expect("relayed server event");
        let relayed_srv_json: serde_json::Value =
            serde_json::from_str(&relayed_srv_ev.payload_json).unwrap();
        assert!(relayed_srv_json.get("ssh").is_none() || relayed_srv_json["ssh"].is_null());
        assert_eq!(
            relayed_srv_json["future_server_ext"],
            serde_json::json!({ "zone": "lab-1", "tier": 3 })
        );
        assert_eq!(relayed_srv_json["capabilities"]["future_cap_v2"], true);

        let ws_b = store_b.get_workspace("ws-future-1").unwrap().unwrap();
        assert_eq!(
            ws_b.extra.get("future_ws_ext"),
            Some(&serde_json::json!("preserved-ws"))
        );
        let pane_b = store_b.get_pane("pane-future-1").unwrap().unwrap();
        assert_eq!(
            pane_b.extra.get("future_pane_ext"),
            Some(&serde_json::json!(9001))
        );
        let team_b = store_b.get_team("team-future-1").unwrap().unwrap();
        assert_eq!(
            team_b.extra.get("future_team_ext"),
            Some(&serde_json::json!("t-ok"))
        );
        assert_eq!(
            team_b.members[0].extra.get("future_member_ext"),
            Some(&serde_json::json!("m-ok"))
        );
    }

    /// A log larger than one frame (`MAX_FRAME_BYTES`). Before bounded chunks its `SyncBatch`
    /// failed in `write_frame` every round: never acknowledged, rebuilt every 15 s.
    fn store_with_oversized_log(origin: &str) -> (Store, usize) {
        let store = Store::open_in_memory().unwrap();
        let blob = serde_json::to_string(&"x".repeat(60_000)).unwrap();
        let n = 320;
        for i in 0..n {
            store
                .append_local_causal_event(origin, "test_blob", &format!("blob-{i}"), &blob)
                .unwrap();
        }
        (store, n)
    }

    #[test]
    fn a_sync_request_advances_only_the_requesters_pull_cursor() {
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let (store, _) = store_with_oversized_log("node-a");
        let blob = serde_json::to_string(&"x".repeat(60_000)).unwrap();
        for i in 0..100 {
            store
                .append_local_causal_event("node-b", "test_blob", &format!("b-{i}"), &blob)
                .unwrap();
        }
        let engine = MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store).unwrap();
        // Our push round to the same peer stands at `node-b`; the pull must not start there.
        let pushed = tmate_storage::MissingChunk {
            next_start: Some("node-b".into()),
            ..Default::default()
        };
        engine.sync_slots.delivered(Direction::Push, "", &pushed);
        let reply = engine
            .handle_incoming(MeshFrame::SyncRequest {
                version_vector: VersionVector::new(),
            })
            .unwrap();
        assert!(
            matches!(reply, MeshFrame::SyncBatch { ref events } if !events.is_empty()),
            "{reply:?}"
        );
        let MeshFrame::SyncBatch { events } = reply else {
            unreachable!();
        };
        assert_eq!(events[0].origin_node_id, "node-a");
        assert!(engine.sync_slots.cursor(Direction::Pull, "").is_some());
        assert_eq!(
            engine.sync_slots.cursor(Direction::Push, ""),
            Some("node-b".into())
        );
    }

    #[test]
    fn sync_request_replies_stay_under_one_frame_and_drain_the_log() {
        let id = NodeIdentity::generate_ephemeral().unwrap();
        let origin = id.node_id.clone();
        let (store, n) = store_with_oversized_log(&origin);
        let engine = MeshSyncEngine::new(id, "local".into(), "0.4.0".into(), store).unwrap();
        let mut vv = VersionVector::new();
        let mut rounds = 0;
        loop {
            let reply = engine
                .handle_incoming(MeshFrame::SyncRequest {
                    version_vector: vv.clone(),
                })
                .unwrap();
            let wire = serde_json::to_vec(&reply).unwrap().len();
            assert!(wire < tmate_protocol::MAX_FRAME_BYTES, "{wire} bytes");
            let MeshFrame::SyncBatch { events } = reply else {
                panic!("expected SyncBatch");
            };
            if events.is_empty() {
                break;
            }
            for ev in &events {
                let cur = vv.entry(ev.origin_node_id.clone()).or_insert(0);
                assert_eq!(ev.origin_seq, *cur + 1, "gap-free per origin");
                *cur = ev.origin_seq;
            }
            rounds += 1;
            assert!(rounds < 20);
        }
        assert_eq!(vv.get(&origin), Some(&(n as u64)));
        assert!(rounds > 1);
    }

    /// Mesh peer that acknowledges every `SyncBatch` (counting its events) and answers
    /// `SyncRequest` through `source`'s real handler (or with an empty batch).
    async fn spawn_sync_peer(
        id_peer: &NodeIdentity,
        source: Option<Arc<MeshSyncEngine>>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let (addr, received, _, task) = spawn_sync_peer_refusing(id_peer, source, None).await;
        (addr, received, task)
    }

    /// [`spawn_sync_peer`] that stores the events of each `SyncBatch` like a real receiver
    /// (asserting every origin's seqs arrive gap-free) except those of `refuse_origin`, and
    /// refuses a batch holding any of them, as a failing store does.
    async fn spawn_sync_peer_refusing(
        id_peer: &NodeIdentity,
        source: Option<Arc<MeshSyncEngine>>,
        refuse_origin: Option<&'static str>,
    ) -> (
        String,
        Arc<AtomicUsize>,
        Arc<std::sync::Mutex<VersionVector>>,
        tokio::task::JoinHandle<()>,
    ) {
        let held = Arc::new(std::sync::Mutex::new(VersionVector::new()));
        let held_srv = Arc::clone(&held);
        let (listener, peer_addr) = bind_tls_mesh_listener("127.0.0.1:0", id_peer)
            .await
            .unwrap();
        let received = Arc::new(AtomicUsize::new(0));
        let received_srv = Arc::clone(&received);
        let peer_nid = id_peer.node_id.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let received_srv = Arc::clone(&received_srv);
                let held_srv = Arc::clone(&held_srv);
                let peer_nid = peer_nid.clone();
                let source = source.clone();
                tokio::spawn(async move {
                    while let Ok(frame) = read_frame::<_, MeshFrame>(&mut sock).await {
                        let reply = match frame {
                            MeshFrame::Hello { .. } => MeshFrame::HelloAck {
                                epoch: EPOCH,
                                l0_version: L0_VERSION,
                                l0_supported: L0_SUPPORTED,
                                protocol_version: PROTOCOL_VERSION,
                                min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                                app_version: "0.4.0".into(),
                                control_only: false,
                                node_id: peer_nid.clone(),
                                assigned_server_slug: None,
                                control_capabilities: default_control_capabilities(),
                                reason: None,
                            },
                            MeshFrame::GossipPeers { .. } => {
                                MeshFrame::GossipPeers { peers: Vec::new() }
                            }
                            req @ MeshFrame::SyncRequest { .. } => match &source {
                                Some(src) => src.handle_incoming(req).unwrap(),
                                None => MeshFrame::SyncBatch { events: Vec::new() },
                            },
                            MeshFrame::SyncBatch { events } => {
                                received_srv.fetch_add(events.len(), Ordering::SeqCst);
                                let mut refused = false;
                                let mut held = held_srv.lock().unwrap();
                                for ev in &events {
                                    if Some(ev.origin_node_id.as_str()) == refuse_origin {
                                        refused = true;
                                        continue;
                                    }
                                    let seen = held.entry(ev.origin_node_id.clone()).or_insert(0);
                                    assert!(ev.origin_seq <= *seen + 1, "gap before {ev:?}");
                                    *seen = (*seen).max(ev.origin_seq);
                                }
                                drop(held);
                                if refused {
                                    MeshFrame::Reject {
                                        reason: "fake peer: cannot store this origin".into(),
                                    }
                                } else {
                                    MeshFrame::Heartbeat {
                                        node_id: peer_nid.clone(),
                                        timestamp: Utc::now(),
                                    }
                                }
                            }
                            _ => continue,
                        };
                        if write_frame(&mut sock, &reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (peer_addr.to_string(), received, held, task)
    }

    fn register_peer(store: &Store, id_peer: &NodeIdentity, addr: &str) {
        store
            .upsert_server(&ServerRecord {
                id: "peer-big".into(),
                display_name: "peer-big".into(),
                node_id: Some(id_peer.node_id.clone()),
                source: ServerSource::MeshPeer,
                status: ServerStatus::Online,
                mesh_addr: Some(addr.to_string()),
                ..Default::default()
            })
            .unwrap();
    }

    #[tokio::test]
    async fn oversized_push_is_acknowledged_in_bounded_chunks() {
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let (store, n) = store_with_oversized_log(&id_local.node_id);
        let (addr, received, task) = spawn_sync_peer(&id_peer, None).await;
        register_peer(&store, &id_peer, &addr);
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let first = engine.sync_all_peers_force().await.unwrap().events_pushed;
        assert!(first > n / 2, "several chunks per round, got {first}");
        let mut pushed = first;
        for _ in 0..3 {
            if pushed == n {
                break;
            }
            pushed += engine.sync_all_peers_force().await.unwrap().events_pushed;
        }
        assert_eq!(pushed, n, "whole log acknowledged within a few rounds");
        assert_eq!(received.load(Ordering::SeqCst), n);
        // Acknowledged: the next round has nothing left to rebuild or resend.
        let s2 = engine.sync_all_peers_force().await.unwrap();
        assert_eq!(s2.events_pushed, 0);
        assert_eq!(received.load(Ordering::SeqCst), n);
        task.abort();
    }

    /// The peer keeps refusing every batch holding `node-a` (it stores the rest): origins past
    /// the first chunk's budget still reach it by push alone, and no seq is ever skipped.
    #[tokio::test]
    async fn a_lane_the_peer_keeps_refusing_does_not_starve_the_lanes_past_the_budget() {
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let store = Store::open_in_memory().unwrap();
        // 1.5 MiB each: a 4 MiB chunk starting at `node-a` holds a1 and b1, never `node-c`.
        let blob = serde_json::to_string(&"x".repeat(1536 * 1024)).unwrap();
        for origin in ["node-a", "node-b", "node-c"] {
            for i in 0..4 {
                store
                    .append_local_causal_event(origin, "test_blob", &format!("{origin}-{i}"), &blob)
                    .unwrap();
            }
        }
        let (addr, received, held, task) =
            spawn_sync_peer_refusing(&id_peer, None, Some("node-a")).await;
        register_peer(&store, &id_peer, &addr);
        let engine = MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store).unwrap();

        let mut pushed = 0;
        for _ in 0..3 {
            pushed += engine.sync_all_peers_force().await.unwrap().events_pushed;
        }
        assert_eq!(pushed, 8, "every healthy event acknowledged");
        // Per round at most the mixed first chunk and one lone chunk of `node-a` are refused.
        let refused = received.load(Ordering::SeqCst) - pushed;
        assert!(
            refused <= 3 * 4,
            "the refused lane is retried once per round, got {refused}"
        );
        let held = held.lock().unwrap().clone();
        assert_eq!(held.get("node-b"), Some(&4));
        assert_eq!(held.get("node-c"), Some(&4));
        assert_eq!(held.get("node-a"), None);
        let acked = engine.peer_vvs.lock().unwrap().get(&addr).cloned().unwrap();
        assert_eq!(
            acked.get("node-a"),
            None,
            "nothing of the refused lane counts as held"
        );
        assert_eq!(acked.get("node-c"), Some(&4));
        task.abort();
    }

    #[tokio::test]
    async fn a_push_round_moves_past_a_refused_head_instead_of_stalling() {
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let store = Store::open_in_memory().unwrap();
        let event = |origin: &str, entity_id: String| CausalEvent {
            origin_node_id: origin.into(),
            origin_seq: 1,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 1,
                logical: 0,
                node_id: origin.into(),
            },
            entity_type: "test_blob".into(),
            entity_id,
            payload_json: "null".into(),
            extra: Default::default(),
        };
        // First in origin order, and too large for one frame once escaped.
        store
            .apply_remote_causal_event(&event("node-a", "\u{1}".repeat(3 * 1024 * 1024)))
            .unwrap();
        store
            .apply_remote_causal_event(&event("node-b", "ok".into()))
            .unwrap();
        let (addr, received, task) = spawn_sync_peer(&id_peer, None).await;
        register_peer(&store, &id_peer, &addr);
        let engine = MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store).unwrap();
        let pushed = engine.sync_all_peers_force().await.unwrap().events_pushed;
        assert_eq!(pushed, 1, "the healthy origin is pushed in the same round");
        assert_eq!(received.load(Ordering::SeqCst), 1);
        task.abort();
    }

    #[tokio::test]
    async fn pushed_chunks_advance_the_peer_round_robin_once_acknowledged() {
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let store = Store::open_in_memory().unwrap();
        let blob = serde_json::to_string(&"x".repeat(60_000)).unwrap();
        for seq in 1..=100u64 {
            for origin in ["node-a", "node-b"] {
                store
                    .apply_remote_causal_event(&CausalEvent {
                        origin_node_id: origin.into(),
                        origin_seq: seq,
                        hlc: tmate_domain::HlcTimestamp {
                            wall_ms: seq as i64,
                            logical: 0,
                            node_id: origin.into(),
                        },
                        entity_type: "test_blob".into(),
                        entity_id: format!("blob-{origin}-{seq}"),
                        payload_json: blob.clone(),
                        extra: Default::default(),
                    })
                    .unwrap();
            }
        }
        let (addr, _, task) = spawn_sync_peer(&id_peer, None).await;
        register_peer(&store, &id_peer, &addr);
        let engine = MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store).unwrap();
        assert_eq!(
            engine.sync_slots.cursor(Direction::Push, &id_peer.node_id),
            None
        );
        let pushed = engine.sync_all_peers_force().await.unwrap().events_pushed;
        assert_eq!(pushed, 200);
        assert!(
            engine
                .sync_slots
                .cursor(Direction::Push, &id_peer.node_id)
                .is_some(),
            "keyed by the peer's NodeId once acknowledged"
        );
        task.abort();
    }

    #[tokio::test]
    async fn oversized_pull_catches_up_in_bounded_chunks() {
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let id_source = NodeIdentity::generate_ephemeral().unwrap();
        let origin = id_source.node_id.clone();
        let (source_store, n) = store_with_oversized_log(&origin);
        let source = Arc::new(
            MeshSyncEngine::new(id_source, "src".into(), "0.4.0".into(), source_store).unwrap(),
        );
        let (addr, _, task) = spawn_sync_peer(&id_peer, Some(source)).await;
        let store = Store::open_in_memory().unwrap();
        register_peer(&store, &id_peer, &addr);
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let first = engine.sync_all_peers_force().await.unwrap().events_pulled;
        assert!(first > n / 2, "several chunks per round, got {first}");
        let mut pulled = first;
        for _ in 0..3 {
            if pulled == n {
                break;
            }
            pulled += engine.sync_all_peers_force().await.unwrap().events_pulled;
        }
        assert_eq!(pulled, n);
        assert_eq!(
            store.version_vector().unwrap().get(&origin),
            Some(&(n as u64))
        );
        task.abort();
    }

    /// A pulled chunk refused for one origin still counts the other origins' committed
    /// events, so the daemon projects them (it only reconciles after a pull that applied some).
    #[tokio::test]
    async fn a_partly_failed_pull_still_counts_what_it_committed() {
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let id_source = NodeIdentity::generate_ephemeral().unwrap();
        let source_store = Store::open_in_memory().unwrap();
        source_store
            .insert_local_todo(
                "node-bad",
                &tmate_domain::TodoItem {
                    id: "todo-bad".into(),
                    title: "t".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        source_store
            .append_local_causal_event("node-good", "test_blob", "blob-good", "{}")
            .unwrap();
        let source = Arc::new(
            MeshSyncEngine::new(id_source, "src".into(), "0.4.0".into(), source_store).unwrap(),
        );
        let (addr, _, task) = spawn_sync_peer(&id_peer, Some(source)).await;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let store = Store::open(&db).unwrap();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_todo BEFORE INSERT ON todos
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        register_peer(&store, &id_peer, &addr);
        let engine =
            MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store.clone()).unwrap();

        let pulled = engine.sync_all_peers_force().await.unwrap().events_pulled;
        assert_eq!(pulled, 1);
        let vv = store.version_vector().unwrap();
        assert_eq!(vv.get("node-good"), Some(&1));
        assert!(!vv.contains_key("node-bad"), "{vv:?}");
        task.abort();
    }

    /// A stored event one frame cannot carry (e.g. a huge bot rule from before local writes
    /// were capped), followed by a normal event of the same origin, plus one event of another
    /// origin.
    fn store_with_unframeable_event(origin: &str) -> Store {
        let store = Store::open_in_memory().unwrap();
        let huge = serde_json::to_string(&"\"".repeat(9 * 1024 * 1024)).unwrap();
        for (origin, seq, ty, id, payload) in [
            (origin, 1, "bot_rule", "rule-huge", huge),
            (origin, 2, "test_blob", "blob-after", "\"ok\"".to_string()),
            (
                "node-other",
                1,
                "test_blob",
                "blob-other",
                "\"ok\"".to_string(),
            ),
        ] {
            store
                .apply_remote_causal_event(&CausalEvent {
                    origin_node_id: origin.into(),
                    origin_seq: seq,
                    hlc: tmate_domain::HlcTimestamp {
                        wall_ms: seq as i64,
                        logical: 0,
                        node_id: origin.into(),
                    },
                    entity_type: ty.into(),
                    entity_id: id.into(),
                    payload_json: payload,
                    extra: Default::default(),
                })
                .unwrap();
        }
        store
    }

    /// The unframeable slot is never stood in for (the receiver would count it and lose its
    /// content for good): its origin stops there in both directions, the other origin still
    /// syncs, and later rounds neither fail nor resend anything.
    #[tokio::test]
    async fn an_unframeable_event_blocks_only_its_origin_in_either_direction() {
        let id_local = NodeIdentity::generate_ephemeral().unwrap();
        let id_peer = NodeIdentity::generate_ephemeral().unwrap();
        let id_source = NodeIdentity::generate_ephemeral().unwrap();
        let origin = "node-legacy";

        // Pull: the source answers over real TLS frames.
        let source = Arc::new(
            MeshSyncEngine::new(
                id_source,
                "src".into(),
                "0.4.0".into(),
                store_with_unframeable_event(origin),
            )
            .unwrap(),
        );
        let (addr, _, task) = spawn_sync_peer(&id_peer, Some(source)).await;
        let store = Store::open_in_memory().unwrap();
        register_peer(&store, &id_peer, &addr);
        let engine = MeshSyncEngine::new(
            id_local.clone(),
            "local".into(),
            "0.4.0".into(),
            store.clone(),
        )
        .unwrap();
        let mut pulled = 0;
        for _ in 0..3 {
            pulled += engine.sync_all_peers_force().await.unwrap().events_pulled;
        }
        assert_eq!(pulled, 1);
        let vv = store.version_vector().unwrap();
        assert_eq!(vv.get(origin), None);
        assert_eq!(vv.get("node-other"), Some(&1));
        task.abort();

        // Push: only the other origin is sent, once.
        let store = store_with_unframeable_event(origin);
        let (addr, received, task) = spawn_sync_peer(&id_peer, None).await;
        register_peer(&store, &id_peer, &addr);
        let engine = MeshSyncEngine::new(id_local, "local".into(), "0.4.0".into(), store).unwrap();
        let mut pushed = 0;
        for _ in 0..3 {
            pushed += engine.sync_all_peers_force().await.unwrap().events_pushed;
        }
        assert_eq!(pushed, 1);
        assert_eq!(received.load(Ordering::SeqCst), 1);
        task.abort();
    }
}
