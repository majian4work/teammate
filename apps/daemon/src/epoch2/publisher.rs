//! Publishes committed daemon state to the Epoch 2 [`DeltaHub`] (§9.3, §9.5).
//!
//! Two sources feed one ordered queue, neither doing I/O or taking the hub lock:
//!
//! - the store's commit observer delivers every committed row write of the entity tables,
//!   in commit order and with the committed value (see `tmate_storage::commit_observer`), so
//!   a write path that never calls `emit_event` is still published;
//! - [`Epoch2Publisher::touch`], called from `emit_event` after the commit, adds signals
//!   and the changes that live outside the tables (Mesh and runner state).
//!
//! A worker thread applies the queue in order to a mirror of the committed records,
//! projects each changed entity and publishes one delta per change that differs from the
//! last published value. So:
//!
//! - every delta carries the value its own commit stored, and deltas leave in commit
//!   order: two commits to one entity publish two deltas, a create followed by a delete
//!   publishes an upsert and a removal;
//! - a failed or rolled-back write is never delivered and publishes nothing;
//! - a write that leaves the projected entity unchanged publishes nothing;
//! - the daemon status is derived, and several changes in one commit or signal update it
//!   once.
//!
//! The publisher is idle until the first Epoch 2 client asks for a snapshot: until then the
//! store captures nothing and `touch` is one atomic load, so the default Epoch 1 entry pays
//! nothing.
//!
//! The snapshot is the published state, read with its hub cursor in one critical section
//! (see [`DeltaHub::snapshot_at`]), so it holds exactly the deltas at or below its revision.
//!
//! If the queue overflows, queued work is dropped and the core state is reloaded from
//! storage and diffed: core subscribers still converge, while the non-core deltas and
//! signals of the dropped work are lost (both are best effort, §10).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

use buffa::Message;
use serde::de::DeserializeOwned;
use tmate_domain as dom;
use tmate_protocol::epoch2::l1::{
    self, CoreSnapshot, SubscriptionEvent, subscription_event::Event,
};
use tmate_storage::{ObservedCommit, ObservedRow, Store, TEAM_REPORT_META_PREFIX};

use super::delta_hub::{DeltaHub, DeltaHubConfig};
use super::l1_server::{CoreSnapshotSource, CursorSnapshot};
use super::projection::{
    ServerView, approval_to_proto, dispatch_to_proto, team_message_to_proto, team_report_to_proto,
    team_to_proto, todo_to_proto,
};
use crate::TmatedEngine;

/// Non-core entities remembered for de-duplication.
const SEEN_CAPACITY: usize = 4096;
/// Queued work beyond this is dropped and replaced by one reload from storage.
const MAX_QUEUED: usize = 65_536;
/// Bootstrap runs tracked at once; the oldest is forgotten beyond this.
const MAX_BOOTSTRAP_RUNS: usize = 256;

/// Owns the daemon's [`DeltaHub`] and keeps it in step with committed state.
pub struct Epoch2Publisher {
    inner: Arc<Inner>,
}

struct Inner {
    hub: Arc<DeltaHub>,
    /// Shared with the store as the commit observer's gate.
    active: Arc<AtomicBool>,
    queue: Mutex<Queue>,
    wake: Condvar,
    state: Mutex<PublishedState>,
    /// Tests hold the worker to snapshot with work still queued.
    #[cfg(test)]
    held: AtomicBool,
}

#[derive(Default)]
struct Queue {
    shutdown: bool,
    /// Work was dropped: the worker reloads from storage before anything queued later.
    overflowed: bool,
    items: VecDeque<Work>,
}

enum Work {
    Commit(ObservedCommit),
    Signal(PendingSignal),
    /// Server state outside the tables changed: re-project everything.
    Refresh,
    /// Mesh replication ran. Its rows arrive as commits; only in-memory peer state is
    /// re-read (§9.2 item 6).
    Mesh,
    /// Runner state of one pane changed.
    Pane(String),
    Status,
}

enum PendingSignal {
    Ready(Event),
    /// Keyed by a server reference until the worker resolves it to a node ID.
    Upgrade {
        server_ref: String,
        stage: l1::UpgradeStage,
        new_version: Option<String>,
        error_code: Option<String>,
    },
    Bootstrap {
        server_ref: String,
        stage: l1::BootstrapStage,
        peer_ref: Option<String>,
        fetched_bytes: Option<u64>,
        total_bytes: Option<u64>,
    },
}

/// The committed records the core projections are derived from.
#[derive(Default)]
struct Records {
    servers: BTreeMap<String, dom::ServerRecord>,
    workspaces: BTreeMap<String, dom::WorkspaceRecord>,
    panes: BTreeMap<String, dom::PaneRecord>,
    teams: BTreeMap<String, dom::Team>,
    /// Pending approvals only.
    approvals: BTreeMap<String, dom::ApprovalItem>,
}

#[derive(Default)]
struct PublishedState {
    loaded: bool,
    /// A first load failed; the next attempt publishes instead of loading silently.
    load_failed: bool,
    /// Last commit applied; older or repeated deliveries are skipped.
    last_seq: u64,
    records: Records,
    view: ServerView,
    servers: BTreeMap<String, l1::Server>,
    workspaces: BTreeMap<String, l1::Workspace>,
    /// Pane and whether it is live.
    panes: BTreeMap<String, (l1::Pane, bool)>,
    teams: BTreeMap<String, l1::Team>,
    /// Pending approvals only.
    approvals: BTreeMap<String, l1::Approval>,
    incompatible: l1::IncompatiblePeerSummary,
    incompatible_count: u32,
    ignore_incompatible: bool,
    status: Option<l1::DaemonStatus>,
    seen: Seen,
    /// Server reference → correlation ID of its running bootstrap.
    bootstrap_runs: HashMap<String, String>,
    bootstrap_order: VecDeque<String>,
    /// Full re-projections run so far (tests guard the Mesh path against them).
    reprojections: u64,
}

/// Bounded `key -> content hash` memory of published non-core entities.
#[derive(Default)]
struct Seen {
    hashes: HashMap<String, u64>,
    order: VecDeque<String>,
}

impl Seen {
    fn get(&self, key: &str) -> Option<u64> {
        self.hashes.get(key).copied()
    }

    fn insert(&mut self, key: String, hash: u64) {
        if self.hashes.insert(key.clone(), hash).is_none() {
            self.order.push_back(key);
            while self.order.len() > SEEN_CAPACITY {
                if let Some(old) = self.order.pop_front() {
                    self.hashes.remove(&old);
                }
            }
        }
    }
}

/// Content hash used for non-core de-duplication. Reserved 0 means "removed".
fn content_hash(msg: &impl Message) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    msg.encode_to_vec().hash(&mut h);
    h.finish() | 1
}
const REMOVED: u64 = 0;

fn str_field(payload: &serde_json::Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// The record a row write stored; `None` when it deleted the row. A stored value that no
/// longer decodes is unreadable on every read path too, so it counts as gone.
fn decode<T: DeserializeOwned>(row: &ObservedRow) -> Option<T> {
    let value = row.value.as_deref()?;
    match serde_json::from_str(value) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!("epoch2: undecodable {} row {}: {e}", row.table, row.key);
            None
        }
    }
}

fn is_pending(a: &dom::ApprovalItem) -> bool {
    a.status == dom::ApprovalStatus::Pending
}

impl Epoch2Publisher {
    pub fn new(instance_id: &str) -> Self {
        Self {
            inner: Arc::new(Inner {
                hub: Arc::new(DeltaHub::new(instance_id, DeltaHubConfig::default())),
                active: Arc::new(AtomicBool::new(false)),
                queue: Mutex::new(Queue::default()),
                wake: Condvar::new(),
                state: Mutex::new(PublishedState::default()),
                #[cfg(test)]
                held: AtomicBool::new(false),
            }),
        }
    }

    pub fn hub(&self) -> Arc<DeltaHub> {
        self.inner.hub.clone()
    }

    pub fn is_active(&self) -> bool {
        self.inner.active.load(Ordering::SeqCst)
    }

    /// Subscribes to the store's committed writes. Nothing is captured until the first
    /// snapshot.
    pub fn attach(&self, store: &Store) -> Result<(), tmate_storage::StorageError> {
        let inner = Arc::downgrade(&self.inner);
        store.set_commit_observer(
            self.inner.active.clone(),
            Arc::new(move |commit| {
                if let Some(inner) = inner.upgrade() {
                    inner.enqueue(Work::Commit(commit));
                }
            }),
        )
    }

    /// Records what a committed daemon event may have changed outside the observed rows.
    /// Cheap and non-blocking on I/O: safe on every `emit_event` path.
    pub fn touch(&self, event_type: &str, entity_id: &str, payload: &serde_json::Value) {
        if !self.is_active() {
            return;
        }
        for work in classify(event_type, entity_id, payload) {
            self.inner.enqueue(work);
        }
    }

    /// The core snapshot (§9.3) with its cursor. The first call loads the published state
    /// from storage without publishing anything and starts the worker; later calls first
    /// publish what is queued, so the snapshot is as fresh as the queue.
    pub fn snapshot(&self, engine: &TmatedEngine) -> CursorSnapshot {
        let mut st = self.inner.lock_state();
        if !st.loaded {
            // After a failed first load an earlier (empty) snapshot may have been served,
            // so a retry publishes what it finds instead of loading silently.
            let publish = st.load_failed;
            if self.inner.load(engine, &mut st, publish) {
                self.start_worker(engine);
            } else {
                st.load_failed = true;
            }
        }
        if st.loaded {
            self.inner.drain(engine, &mut st);
        }
        let (snapshot, instance_id, revision) = self.inner.hub.snapshot_at(|| st.snapshot());
        CursorSnapshot {
            snapshot,
            instance_id,
            revision,
        }
    }

    /// Publishes everything queued so far on the calling thread (tests).
    pub fn flush(&self, engine: &TmatedEngine) {
        let mut st = self.inner.lock_state();
        if st.loaded {
            self.inner.drain(engine, &mut st);
        }
    }

    /// Full re-projections run so far (tests).
    #[cfg(test)]
    pub(super) fn reprojections(&self) -> u64 {
        self.inner.lock_state().reprojections
    }

    /// Keeps the worker from publishing until released (tests).
    #[cfg(test)]
    pub(super) fn hold_worker(&self, held: bool) {
        self.inner.held.store(held, Ordering::SeqCst);
        let _q = self.inner.lock_queue();
        self.inner.wake.notify_all();
    }

    fn start_worker(&self, engine: &TmatedEngine) {
        let Some(weak) = engine.self_weak.get().cloned() else {
            return;
        };
        let inner = self.inner.clone();
        let spawned = std::thread::Builder::new()
            .name("tmated-epoch2-publisher".into())
            .spawn(move || run_worker(&inner, &weak));
        if let Err(e) = spawned {
            tracing::warn!("epoch2 publisher worker failed to start: {e}");
        }
    }
}

impl Drop for Epoch2Publisher {
    fn drop(&mut self) {
        let mut q = self.inner.lock_queue();
        q.shutdown = true;
        q.items.clear();
        drop(q);
        self.inner.wake.notify_all();
    }
}

fn run_worker(inner: &Inner, engine: &Weak<TmatedEngine>) {
    loop {
        {
            let mut q = inner.lock_queue();
            while (inner.held() || q.items.is_empty() && !q.overflowed) && !q.shutdown {
                q = inner.wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            if q.shutdown {
                return;
            }
        }
        let Some(engine) = engine.upgrade() else {
            return;
        };
        let mut st = inner.lock_state();
        inner.drain(&engine, &mut st);
    }
}

fn bootstrap_stage(stage: &str) -> l1::BootstrapStage {
    use l1::BootstrapStage as B;
    match stage {
        "delegating" => B::BOOTSTRAP_STAGE_DELEGATING,
        "fetching" => B::BOOTSTRAP_STAGE_FETCHING,
        "installing" => B::BOOTSTRAP_STAGE_INSTALLING,
        "starting" => B::BOOTSTRAP_STAGE_STARTING,
        _ => B::BOOTSTRAP_STAGE_UNSPECIFIED,
    }
}

/// Maps one daemon event to the work it adds. Entity rows are not listed: the commit
/// observer delivers them.
fn classify(event_type: &str, id: &str, payload: &serde_json::Value) -> Vec<Work> {
    let id = id.to_string();
    let signal = |s: PendingSignal| vec![Work::Signal(s)];
    let ready = |ev: Event| signal(PendingSignal::Ready(ev));
    let invalidate = |category: l1::InvalidateCategory, id: String| {
        ready(Event::Invalidated(Box::new(l1::Invalidated {
            category: category.into(),
            id,
            ..Default::default()
        })))
    };
    use l1::InvalidateCategory as Inv;
    match event_type {
        "pane.idle_wakeup" => ready(Event::PaneIdleWakeup(Box::new(l1::PaneIdleWakeup {
            pane_id: id,
            ..Default::default()
        }))),
        "workspace.files_changed" => ready(Event::WorkspaceFilesChanged(Box::new(
            l1::WorkspaceFilesChanged {
                workspace_id: str_field(payload, "workspace_id").unwrap_or(id),
                rel_dir: str_field(payload, "rel_dir").unwrap_or_default(),
                ..Default::default()
            },
        ))),
        "team.hop_guard_blocked" => {
            let num = |k| {
                payload
                    .get(k)
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or_default()
            };
            ready(Event::TeamHopGuardBlocked(Box::new(
                l1::TeamHopGuardBlocked {
                    team_id: str_field(payload, "team_id").unwrap_or_default(),
                    message_id: str_field(payload, "message_id").unwrap_or(id),
                    hop_depth: num("hop_depth"),
                    max_hops: num("max_hops"),
                    ..Default::default()
                },
            )))
        }
        "update.checked" => ready(Event::UpdateChecked(Box::new(l1::UpdateChecked {
            latest_release_version: str_field(payload, "latest_release_version"),
            error: str_field(payload, "error"),
            ..Default::default()
        }))),
        "update.progress" => {
            let stage = match payload.get("stage").and_then(|v| v.as_str()) {
                Some("starting") => l1::UpgradeStage::UPGRADE_STAGE_STARTING,
                Some("completed") => l1::UpgradeStage::UPGRADE_STAGE_COMPLETED,
                Some("failed") => l1::UpgradeStage::UPGRADE_STAGE_FAILED,
                _ => l1::UpgradeStage::UPGRADE_STAGE_UNSPECIFIED,
            };
            signal(PendingSignal::Upgrade {
                server_ref: id,
                stage,
                new_version: str_field(payload, "new_version"),
                error_code: str_field(payload, "code"),
            })
        }
        "server.bootstrap.progress" => signal(PendingSignal::Bootstrap {
            server_ref: id,
            stage: bootstrap_stage(payload.get("stage").and_then(|v| v.as_str()).unwrap_or("")),
            peer_ref: str_field(payload, "peer"),
            fetched_bytes: payload.get("fetched_bytes").and_then(|v| v.as_u64()),
            total_bytes: payload.get("total_bytes").and_then(|v| v.as_u64()),
        }),
        // The run's outcome; it may also have changed the server.
        "server.bootstrap" => {
            let succeeded = payload
                .get("succeeded")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            vec![
                Work::Signal(PendingSignal::Bootstrap {
                    server_ref: id,
                    stage: if succeeded {
                        l1::BootstrapStage::BOOTSTRAP_STAGE_SUCCEEDED
                    } else {
                        l1::BootstrapStage::BOOTSTRAP_STAGE_FAILED
                    },
                    peer_ref: str_field(payload, "executed_by"),
                    fetched_bytes: None,
                    total_bytes: None,
                }),
                Work::Refresh,
            ]
        }
        "bot.updated" | "bot.deleted" => invalidate(Inv::INVALIDATE_CATEGORY_BOT_RULES, id),
        "bot.run" => invalidate(Inv::INVALIDATE_CATEGORY_BOT_RUNS, id),
        "credential.toggled" | "credentials.updated" => {
            invalidate(Inv::INVALIDATE_CATEGORY_CREDENTIALS, id)
        }
        "env.dotenv_updated" => {
            let category = if id == "user_settings" {
                Inv::INVALIDATE_CATEGORY_SHARED_SETTINGS
            } else {
                Inv::INVALIDATE_CATEGORY_ENVIRONMENT
            };
            invalidate(category, id)
        }
        "daemon.status" => vec![Work::Status],
        // Runner compatibility isolates a pane without writing its row.
        t if t.starts_with("pane.") || t.starts_with("runner.") => vec![Work::Pane(id)],
        t if t.starts_with("mesh.") => vec![Work::Mesh],
        t if t.starts_with("server.") || t.starts_with("self_evolve.") => vec![Work::Refresh],
        _ => Vec::new(),
    }
}

impl Inner {
    fn held(&self) -> bool {
        #[cfg(test)]
        return self.held.load(Ordering::SeqCst);
        #[cfg(not(test))]
        false
    }

    fn lock_queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_state(&self) -> MutexGuard<'_, PublishedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn enqueue(&self, work: Work) {
        let mut q = self.lock_queue();
        if q.shutdown || q.overflowed {
            return;
        }
        if q.items.len() >= MAX_QUEUED {
            q.items.clear();
            q.overflowed = true;
        } else {
            q.items.push_back(work);
        }
        drop(q);
        self.wake.notify_one();
    }

    /// Applies everything queued, in order.
    fn drain(&self, engine: &TmatedEngine, st: &mut PublishedState) {
        loop {
            let (overflowed, items) = {
                let mut q = self.lock_queue();
                (
                    std::mem::take(&mut q.overflowed),
                    std::mem::take(&mut q.items),
                )
            };
            if !overflowed && items.is_empty() {
                return;
            }
            if overflowed {
                tracing::warn!("epoch2 publisher queue overflowed; reloading from storage");
                let _ = self.load(engine, st, true);
            }
            for work in items {
                self.apply(engine, st, work);
            }
        }
    }

    /// Publishes one delta. The change is already committed, so a delta that cannot be
    /// encoded still updates the published state; the hub then restarts the stream and
    /// every subscriber resyncs to it.
    fn emit(&self, event: Event) {
        let event = SubscriptionEvent {
            event: Some(event),
            ..Default::default()
        };
        if let Err(e) = self.hub.begin().publish(&event) {
            tracing::warn!("epoch2 delta not encodable, stream restarted: {e}");
        }
    }

    /// Reads every committed record. With `publish` false the state is loaded silently
    /// (first snapshot: no subscriber can hold an older state); otherwise the difference
    /// from the published state is published. A failed read changes nothing and leaves the
    /// shared gate as the store set it, so capture is never reported without its triggers.
    fn load(&self, engine: &TmatedEngine, st: &mut PublishedState, publish: bool) -> bool {
        let load = match engine.store.load_observed() {
            Ok(load) => load,
            Err(e) => {
                tracing::warn!("epoch2 publisher could not load committed state: {e}");
                return false;
            }
        };
        // Also covers a store with no observer attached: signals still flow.
        self.active.store(true, Ordering::SeqCst);
        st.loaded = true;
        st.last_seq = load.last_seq;
        let mut records = Records::default();
        for row in &load.rows {
            records.apply(row);
        }
        st.records = records;
        self.reproject_all(engine, st, publish);
        true
    }

    fn apply(&self, engine: &TmatedEngine, st: &mut PublishedState, work: Work) {
        match work {
            Work::Commit(commit) => {
                if commit.seq <= st.last_seq {
                    return;
                }
                st.last_seq = commit.seq;
                if !commit.complete {
                    let _ = self.load(engine, st, true);
                    return;
                }
                let mut status = false;
                for row in &commit.rows {
                    status |= self.apply_row(engine, st, row);
                }
                if status {
                    self.refresh_status(engine, st, true);
                }
            }
            Work::Signal(signal) => self.publish_signal(st, signal),
            Work::Refresh => self.reproject_all(engine, st, true),
            Work::Mesh => {
                if !self.refresh_view(engine, st) {
                    self.refresh_incompatible(engine, st);
                    self.refresh_status(engine, st, true);
                }
            }
            Work::Pane(id) => {
                let fresh = st
                    .records
                    .panes
                    .get(&id)
                    .and_then(|p| engine.epoch2_visible_pane(p, &st.view));
                if self.diff_pane(st, &id, fresh) {
                    self.refresh_status(engine, st, true);
                }
            }
            Work::Status => self.refresh_status(engine, st, true),
        }
    }

    /// Publishes what one committed row write changed. Returns whether the daemon status
    /// may have changed.
    fn apply_row(&self, engine: &TmatedEngine, st: &mut PublishedState, row: &ObservedRow) -> bool {
        let id = row.key.as_str();
        match row.table {
            "servers" => {
                st.records.apply(row);
                self.refresh_view(engine, st);
                true
            }
            "workspaces" => {
                st.records.apply(row);
                let fresh = st
                    .records
                    .workspaces
                    .get(id)
                    .and_then(|w| engine.epoch2_visible_workspace(w, &st.view));
                self.diff_workspace(st, id, fresh);
                false
            }
            "panes" => {
                st.records.apply(row);
                let fresh = st
                    .records
                    .panes
                    .get(id)
                    .and_then(|p| engine.epoch2_visible_pane(p, &st.view));
                self.diff_pane(st, id, fresh)
            }
            "teams" => {
                st.records.apply(row);
                let fresh = st
                    .records
                    .teams
                    .get(id)
                    .map(|t| team_to_proto(t, &st.view.node_ids));
                self.diff_team(st, id, fresh);
                false
            }
            "approvals" => {
                st.records.apply(row);
                let fresh = decode::<dom::ApprovalItem>(row)
                    .map(|a| approval_to_proto(&a, &st.view.node_ids));
                self.diff_approval(st, id, fresh)
            }
            "team_messages" => {
                // Appended once: a rewrite only carries dispatch progress.
                let key = format!("m:{id}");
                if row.inserted
                    && st.seen.get(&key).is_none()
                    && let Some(m) = decode::<dom::TeamMessage>(row)
                {
                    let m = team_message_to_proto(&m, &st.view.node_ids);
                    st.seen.insert(key, content_hash(&m));
                    self.emit(Event::TeamMessageAppended(Box::new(m)));
                }
                false
            }
            "dispatches" => {
                if let Some(d) = decode::<dom::Dispatch>(row) {
                    let d = dispatch_to_proto(&d, &st.view.node_ids);
                    if Self::remember(st, format!("d:{id}"), content_hash(&d)) {
                        self.emit(Event::DispatchUpserted(Box::new(d)));
                    }
                }
                false
            }
            "todos" => {
                let key = format!("t:{id}");
                match decode::<dom::TodoItem>(row).filter(|t| !t.deleted) {
                    Some(t) => {
                        let t = todo_to_proto(&t);
                        if Self::remember(st, key, content_hash(&t)) {
                            self.emit(Event::TodoUpserted(Box::new(t)));
                        }
                    }
                    None => {
                        if Self::remember(st, key, REMOVED) {
                            self.emit(Event::TodoRemoved(Box::new(l1::TodoRemoved {
                                todo_id: id.to_string(),
                                ..Default::default()
                            })));
                        }
                    }
                }
                false
            }
            "meta" => {
                if !id.starts_with(TEAM_REPORT_META_PREFIX) {
                    // Status settings (e.g. terminal scrollback) live in `meta`.
                    return true;
                }
                if let Some(r) = decode::<dom::TeamReportDelivery>(row) {
                    let key = format!("r:{}\n{}", r.message_id, r.recipient_pane_id);
                    let r = team_report_to_proto(&r, &st.view.node_ids);
                    if Self::remember(st, key, content_hash(&r)) {
                        self.emit(Event::TeamReportUpserted(Box::new(r)));
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// Recomputes the server view after a server row or Mesh peer state changed. Node IDs
    /// or isolation changing re-projects every entity and returns true; otherwise only the
    /// server list is diffed.
    fn refresh_view(&self, engine: &TmatedEngine, st: &mut PublishedState) -> bool {
        let view = engine.epoch2_server_view_from(st.records.servers.values().cloned().collect());
        if !view.projects_like(&st.view) {
            self.reproject_all(engine, st, true);
            return true;
        }
        let fresh = view.servers.clone();
        st.view = view;
        self.diff_servers(st, fresh);
        false
    }

    fn refresh_incompatible(&self, engine: &TmatedEngine, st: &mut PublishedState) {
        let (incompatible, count, ignore) = engine.epoch2_incompatible_peers();
        st.incompatible_count = count;
        st.ignore_incompatible = ignore;
        if st.incompatible != incompatible {
            st.incompatible = incompatible.clone();
            self.emit(Event::IncompatiblePeersUpserted(Box::new(incompatible)));
        }
    }

    /// Re-projects every record against the current server, Mesh and runner state.
    fn reproject_all(&self, engine: &TmatedEngine, st: &mut PublishedState, publish: bool) {
        st.reprojections += 1;
        let view = engine.epoch2_server_view_from(st.records.servers.values().cloned().collect());
        let workspaces: BTreeMap<_, _> = st
            .records
            .workspaces
            .values()
            .filter_map(|w| engine.epoch2_visible_workspace(w, &view))
            .map(|w| (w.workspace_id.clone(), w))
            .collect();
        let panes: BTreeMap<_, _> = st
            .records
            .panes
            .values()
            .filter_map(|p| engine.epoch2_visible_pane(p, &view))
            .map(|p| (p.0.pane_id.clone(), p))
            .collect();
        let teams: BTreeMap<_, _> = st
            .records
            .teams
            .values()
            .map(|t| (t.id.clone(), team_to_proto(t, &view.node_ids)))
            .collect();
        let approvals: BTreeMap<_, _> = st
            .records
            .approvals
            .values()
            .map(|a| (a.id.clone(), approval_to_proto(a, &view.node_ids)))
            .collect();
        let servers = view.servers.clone();
        st.view = view;
        if !publish {
            let (incompatible, count, ignore) = engine.epoch2_incompatible_peers();
            st.incompatible_count = count;
            st.ignore_incompatible = ignore;
            st.servers = servers
                .into_iter()
                .map(|s| (s.node_id.clone(), s))
                .collect();
            st.workspaces = workspaces;
            st.panes = panes;
            st.teams = teams;
            st.approvals = approvals;
            st.incompatible = incompatible;
            self.refresh_status(engine, st, false);
            return;
        }
        self.diff_servers(st, servers);
        for id in union_keys(&st.workspaces, &workspaces) {
            self.diff_workspace(st, &id, workspaces.get(&id).cloned());
        }
        for id in union_keys(&st.panes, &panes) {
            self.diff_pane(st, &id, panes.get(&id).cloned());
        }
        for id in union_keys(&st.teams, &teams) {
            self.diff_team(st, &id, teams.get(&id).cloned());
        }
        for id in union_keys(&st.approvals, &approvals) {
            // A pending approval can only leave by a row write (handled there); here it
            // can only change projection.
            if let Some(a) = approvals.get(&id) {
                self.diff_approval(st, &id, Some(a.clone()));
            }
        }
        self.refresh_incompatible(engine, st);
        self.refresh_status(engine, st, true);
    }

    fn diff_servers(&self, st: &mut PublishedState, fresh: Vec<l1::Server>) {
        let fresh: BTreeMap<_, _> = fresh.into_iter().map(|s| (s.node_id.clone(), s)).collect();
        for id in union_keys(&st.servers, &fresh) {
            self.diff_server(st, &id, fresh.get(&id).cloned());
        }
    }

    fn diff_server(&self, st: &mut PublishedState, id: &str, fresh: Option<l1::Server>) -> bool {
        diff(&mut st.servers, id, fresh)
            .map(|change| {
                self.emit(match change {
                    Some(s) => Event::ServerUpserted(Box::new(s)),
                    None => Event::ServerRemoved(Box::new(l1::ServerRemoved {
                        node_id: id.to_string(),
                        ..Default::default()
                    })),
                });
            })
            .is_some()
    }

    fn diff_workspace(
        &self,
        st: &mut PublishedState,
        id: &str,
        fresh: Option<l1::Workspace>,
    ) -> bool {
        diff(&mut st.workspaces, id, fresh)
            .map(|change| {
                self.emit(match change {
                    Some(w) => Event::WorkspaceUpserted(Box::new(w)),
                    None => Event::WorkspaceRemoved(Box::new(l1::WorkspaceRemoved {
                        workspace_id: id.to_string(),
                        ..Default::default()
                    })),
                });
            })
            .is_some()
    }

    fn diff_pane(
        &self,
        st: &mut PublishedState,
        id: &str,
        fresh: Option<(l1::Pane, bool)>,
    ) -> bool {
        diff(&mut st.panes, id, fresh)
            .map(|change| {
                self.emit(match change {
                    Some((p, _)) => Event::PaneUpserted(Box::new(p)),
                    None => Event::PaneRemoved(Box::new(l1::PaneRemoved {
                        pane_id: id.to_string(),
                        ..Default::default()
                    })),
                });
            })
            .is_some()
    }

    fn diff_team(&self, st: &mut PublishedState, id: &str, fresh: Option<l1::Team>) -> bool {
        diff(&mut st.teams, id, fresh)
            .map(|change| {
                self.emit(match change {
                    Some(t) => Event::TeamUpserted(Box::new(t)),
                    None => Event::TeamRemoved(Box::new(l1::TeamRemoved {
                        team_id: id.to_string(),
                        ..Default::default()
                    })),
                });
            })
            .is_some()
    }

    /// Core keeps pending approvals only: a decided or deleted one is resolved.
    fn diff_approval(
        &self,
        st: &mut PublishedState,
        id: &str,
        fresh: Option<l1::Approval>,
    ) -> bool {
        let status = fresh.as_ref().map(|a| a.status);
        let pending = fresh
            .filter(|a| a.status.as_known() == Some(l1::ApprovalStatus::APPROVAL_STATUS_PENDING));
        diff(&mut st.approvals, id, pending)
            .map(|change| {
                self.emit(match change {
                    Some(a) => Event::ApprovalUpserted(Box::new(a)),
                    None => Event::ApprovalResolved(Box::new(l1::ApprovalResolved {
                        approval_id: id.to_string(),
                        status: status.unwrap_or_default(),
                        ..Default::default()
                    })),
                });
            })
            .is_some()
    }

    fn refresh_status(&self, engine: &TmatedEngine, st: &mut PublishedState, publish: bool) {
        let active = st.panes.values().filter(|(_, live)| *live).count();
        let status = engine.epoch2_daemon_status(
            &st.view,
            active,
            st.approvals.len(),
            st.incompatible_count,
            st.ignore_incompatible,
        );
        if st.status.as_ref() == Some(&status) {
            return;
        }
        st.status = Some(status.clone());
        if publish {
            self.emit(Event::DaemonStatusUpserted(Box::new(status)));
        }
    }

    fn publish_signal(&self, st: &mut PublishedState, signal: PendingSignal) {
        let event = match signal {
            PendingSignal::Ready(ev) => ev,
            PendingSignal::Upgrade {
                server_ref,
                stage,
                new_version,
                error_code,
            } => {
                let Some(node_id) = st.view.node_ids.lookup(&server_ref) else {
                    return;
                };
                Event::UpgradeProgress(Box::new(l1::UpgradeProgress {
                    node_id,
                    stage: stage.into(),
                    new_version,
                    error_code,
                    ..Default::default()
                }))
            }
            PendingSignal::Bootstrap {
                server_ref,
                stage,
                peer_ref,
                fetched_bytes,
                total_bytes,
            } => {
                let finished = matches!(
                    stage,
                    l1::BootstrapStage::BOOTSTRAP_STAGE_SUCCEEDED
                        | l1::BootstrapStage::BOOTSTRAP_STAGE_FAILED
                );
                let correlation_id = st.bootstrap_run(&server_ref, finished);
                Event::ServerBootstrapProgress(Box::new(l1::ServerBootstrapProgress {
                    correlation_id,
                    node_id: st.view.node_ids.lookup(&server_ref),
                    display_name: server_ref,
                    stage: stage.into(),
                    delegate_node_id: peer_ref.and_then(|p| st.view.node_ids.lookup(&p)),
                    fetched_bytes,
                    total_bytes,
                    ..Default::default()
                }))
            }
        };
        self.emit(event);
    }

    /// Records `hash` under `key`; true when it differs from the last published one.
    fn remember(st: &mut PublishedState, key: String, hash: u64) -> bool {
        if st.seen.get(&key) == Some(hash) {
            return false;
        }
        st.seen.insert(key, hash);
        true
    }
}

impl Records {
    /// Applies one committed row write of a core table.
    fn apply(&mut self, row: &ObservedRow) {
        let key = row.key.clone();
        match row.table {
            "servers" => put(&mut self.servers, key, decode(row)),
            "workspaces" => put(&mut self.workspaces, key, decode(row)),
            "panes" => put(&mut self.panes, key, decode(row)),
            "teams" => put(&mut self.teams, key, decode(row)),
            "approvals" => put(&mut self.approvals, key, decode(row).filter(is_pending)),
            _ => {}
        }
    }
}

fn put<T>(map: &mut BTreeMap<String, T>, key: String, value: Option<T>) {
    match value {
        Some(v) => {
            map.insert(key, v);
        }
        None => {
            map.remove(&key);
        }
    }
}

impl PublishedState {
    /// The correlation ID of the bootstrap run of `server_ref`, starting one if none is
    /// running. A finished run is forgotten, so the next step starts a new one.
    fn bootstrap_run(&mut self, server_ref: &str, finished: bool) -> String {
        let id = match self.bootstrap_runs.get(server_ref) {
            Some(id) => id.clone(),
            None => {
                let id = dom::new_id("boot");
                self.bootstrap_runs
                    .insert(server_ref.to_string(), id.clone());
                self.bootstrap_order.push_back(server_ref.to_string());
                while self.bootstrap_order.len() > MAX_BOOTSTRAP_RUNS {
                    if let Some(old) = self.bootstrap_order.pop_front() {
                        self.bootstrap_runs.remove(&old);
                    }
                }
                id
            }
        };
        if finished {
            self.bootstrap_runs.remove(server_ref);
            self.bootstrap_order.retain(|s| s != server_ref);
        }
        id
    }

    fn snapshot(&self) -> CoreSnapshot {
        CoreSnapshot {
            servers: self.servers.values().cloned().collect(),
            workspaces: self.workspaces.values().cloned().collect(),
            panes: self.panes.values().map(|(p, _)| p.clone()).collect(),
            teams: self.teams.values().cloned().collect(),
            pending_approvals: self.approvals.values().cloned().collect(),
            daemon_status: self.status.clone().unwrap_or_default().into(),
            incompatible_peers: self.incompatible.clone().into(),
            ..Default::default()
        }
    }
}

/// Stores `fresh` under `id`. `None` when unchanged, otherwise the change to publish:
/// `Some(Some(v))` upsert, `Some(None)` removal.
fn diff<T: Clone + PartialEq>(
    cache: &mut BTreeMap<String, T>,
    id: &str,
    fresh: Option<T>,
) -> Option<Option<T>> {
    match fresh {
        Some(v) => {
            if cache.get(id) == Some(&v) {
                return None;
            }
            cache.insert(id.to_string(), v.clone());
            Some(Some(v))
        }
        None => cache.remove(id).map(|_| None),
    }
}

fn union_keys<A, B>(a: &BTreeMap<String, A>, b: &BTreeMap<String, B>) -> BTreeSet<String> {
    a.keys().chain(b.keys()).cloned().collect()
}

impl CoreSnapshotSource for TmatedEngine {
    fn core_snapshot(&self) -> CursorSnapshot {
        self.epoch2.snapshot(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_stays_bounded_and_forgets_the_oldest() {
        let mut seen = Seen::default();
        for i in 0..SEEN_CAPACITY + 10 {
            seen.insert(format!("k{i}"), 1);
        }
        seen.insert("k20".into(), 3);
        assert_eq!(seen.hashes.len(), SEEN_CAPACITY);
        assert_eq!(seen.order.len(), SEEN_CAPACITY);
        assert_eq!(seen.get("k0"), None);
        assert_eq!(seen.get("k20"), Some(3));
    }

    #[test]
    fn a_bootstrap_run_keeps_one_correlation_id_until_it_finishes() {
        let mut st = PublishedState::default();
        let first = st.bootstrap_run("bmg", false);
        assert!(first.starts_with("boot"));
        assert_eq!(st.bootstrap_run("bmg", false), first);
        assert_ne!(st.bootstrap_run("other", false), first);
        assert_eq!(st.bootstrap_run("bmg", true), first);
        assert_ne!(st.bootstrap_run("bmg", false), first);
        for i in 0..MAX_BOOTSTRAP_RUNS + 5 {
            st.bootstrap_run(&format!("s{i}"), false);
        }
        assert_eq!(st.bootstrap_runs.len(), MAX_BOOTSTRAP_RUNS);
        assert_eq!(st.bootstrap_order.len(), MAX_BOOTSTRAP_RUNS);
    }

    #[test]
    fn overflow_drops_queued_work_for_one_reload() {
        let publisher = Epoch2Publisher::new("inst");
        for _ in 0..MAX_QUEUED + 3 {
            publisher.inner.enqueue(Work::Status);
        }
        let q = publisher.inner.lock_queue();
        assert!(q.overflowed);
        assert!(q.items.is_empty());
    }

    #[test]
    fn entity_events_add_no_work_beyond_their_rows() {
        let none = serde_json::Value::Null;
        for event in [
            "team.message_created",
            "todo.updated",
            "dispatch.updated",
            "approval.created",
        ] {
            assert!(classify(event, "x", &none).is_empty(), "{event}");
        }
        assert!(matches!(
            classify("runner.incompatible", "pane-1", &none).as_slice(),
            [Work::Pane(id)] if id == "pane-1"
        ));
        assert!(matches!(
            classify(
                "server.bootstrap",
                "bmg",
                &serde_json::json!({ "succeeded": true })
            )
            .as_slice(),
            [Work::Signal(PendingSignal::Bootstrap { .. }), Work::Refresh]
        ));
    }

    /// Replicated rows are published from their commits; a Mesh event never re-projects
    /// every entity (E2-21).
    #[test]
    fn mesh_events_never_request_a_full_reprojection() {
        let none = serde_json::Value::Null;
        for event in ["mesh.synced", "mesh.mirror_reconciled", "mesh.peer_joined"] {
            assert!(
                matches!(classify(event, "peer", &none).as_slice(), [Work::Mesh]),
                "{event}"
            );
        }
    }
}
