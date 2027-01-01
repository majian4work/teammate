//! Delegation tree (`docs/design/DELEGATION.md`): parent → child panes, launch tasks,
//! child waits, and lifecycle cascade. The pane owner stays authoritative for `PaneRecord.spawn`
//! and the launch Dispatch; parents find their children by reverse lookup over `PaneRecord`s.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tmate_domain::{
    Dispatch, DispatchMode, DispatchOrigin, DispatchStatus, MAX_DELEGATION_DEPTH,
    MAX_LIVE_CHILDREN_PER_PARENT, PaneRecord, PaneSpawn, PaneStatus, RuntimeKind,
    delegation_task_title, new_id,
};
use tmate_protocol::{ClientResponse, PaneSpawnRequest};
use tokio::sync::{broadcast, watch};

use crate::TmatedEngine;
use crate::dispatch::CreateDispatchParams;

/// Upper bound for waiting until a freshly opened child can take its launch task.
const LAUNCH_READY_TIMEOUT: Duration = Duration::from_secs(90);
/// An agent detected this long without a `SessionStarted` hook is treated as ready.
const LAUNCH_AGENT_SETTLE: Duration = Duration::from_secs(5);
/// Re-check interval while waiting for launch readiness (bounded by `LAUNCH_READY_TIMEOUT`).
const LAUNCH_READY_RECHECK: Duration = Duration::from_millis(500);
/// Maximum `await_children` wait (same ceiling as `AwaitDispatch`).
pub(crate) const MAX_AWAIT_CHILDREN_TIMEOUT_SECS: u32 =
    crate::dispatch::MAX_AWAIT_DISPATCH_TIMEOUT_SECS;
/// Dispatch records scanned when cancelling a closed child's unfinished work.
const CHILD_DISPATCH_SCAN_LIMIT: usize = 1000;

/// Plain `ClientRequest::CreatePane` arguments (without `spawn`).
pub(crate) struct CreatePaneArgs {
    pub server_id: String,
    pub working_dir: String,
    pub workspace_name: Option<String>,
    pub title: Option<String>,
    pub runtime: RuntimeKind,
    pub use_devcontainer: bool,
    pub aliases: Vec<String>,
    pub venv: Option<String>,
    pub extra_args: Vec<String>,
    pub workspace_id: Option<String>,
    pub tab_num: Option<u32>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub new_workspace: bool,
}

/// Validated delegation for a pane being created: the request forwarded to a remote owner and
/// the record the owner stores on the new pane.
pub(crate) struct SpawnPlan {
    pub request: PaneSpawnRequest,
    pub record: PaneSpawn,
}

pub(crate) enum LaunchReadiness {
    Ready,
    Cancelled,
    Failed(String, String),
}

/// What a parent last saw of a child in `await_children(any)`.
#[derive(Clone, PartialEq, Eq)]
struct ChildSignature {
    done: bool,
    blocked: Option<String>,
}

/// A signature the parent was shown, tagged with the observation order of its snapshot.
#[derive(Clone)]
struct SeenSignature {
    sig: ChildSignature,
    /// Monotonic per-runtime sequence of the `await_children` snapshot that observed `sig`.
    observed_seq: u64,
}

#[derive(Default)]
struct DelegationState {
    /// Parent pane id -> children whose creation is in flight (not yet persisted).
    pending_children: HashMap<String, usize>,
    /// Parent pane id -> child pane id -> last signature returned by `await_children(any)`.
    seen: HashMap<String, HashMap<String, SeenSignature>>,
    /// Last `observed_seq` handed out to an `await_children` snapshot.
    observed_seq: u64,
    /// Children currently being auto-closed (`close_when_done`) to avoid duplicate stops.
    closing: HashSet<String>,
    /// Test hook run after the parent checks, right before the child is created.
    #[cfg(test)]
    before_child_create: Option<Box<dyn FnOnce() + Send>>,
    /// Test hook run after an `await_children` snapshot is read, before it is numbered.
    #[cfg(test)]
    after_children_sampled: Option<Box<dyn FnOnce() + Send>>,
}

pub(crate) struct DelegationRuntime {
    state: Mutex<DelegationState>,
    /// Serializes reading an `await_children` snapshot with numbering it, so a later
    /// `observed_seq` always belongs to a later (never staler) snapshot.
    sampling: Mutex<()>,
    /// Fires whenever a delegated pane may have changed (exit, status, mirror apply).
    changed_tx: broadcast::Sender<()>,
}

impl Default for DelegationRuntime {
    fn default() -> Self {
        let (changed_tx, _) = broadcast::channel(64);
        Self {
            state: Mutex::new(DelegationState::default()),
            sampling: Mutex::new(()),
            changed_tx,
        }
    }
}

impl DelegationRuntime {
    fn lock(&self) -> std::sync::MutexGuard<'_, DelegationState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn notify_changed(&self) {
        let _ = self.changed_tx.send(());
    }
}

/// Releases an in-flight child reservation when creation finishes (success or failure).
struct ChildSlotGuard<'a> {
    runtime: &'a DelegationRuntime,
    parent_pane_id: String,
}

impl Drop for ChildSlotGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.runtime.lock();
        if let Some(n) = st.pending_children.get_mut(&self.parent_pane_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                st.pending_children.remove(&self.parent_pane_id);
            }
        }
    }
}

/// One child as reported by `tmate_await_children` / `tmate_list_children`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ChildView {
    pub pane_id: String,
    pub parent_pane_id: String,
    pub addr: String,
    pub server_id: String,
    pub task_title: String,
    pub dispatch_id: Option<String>,
    pub status: String,
    pub output_excerpt: String,
    pub blocked: Option<String>,
    pub done: bool,
    pub depth: u8,
}

pub(crate) struct AwaitChildrenResult {
    pub timed_out: bool,
    pub children: Vec<ChildView>,
    /// Applied only once the response carrying `children` reached the parent.
    pub delivery: ChildrenDelivery,
}

/// Effects of one `await_children` response that must wait until it actually reached the
/// parent: recording what the parent has now seen (`any` dedup) and `close_when_done`. A lost
/// response applies neither, so the next call returns the same children again.
#[derive(Default)]
pub(crate) struct ChildrenDelivery {
    parent_pane_id: String,
    seen: Vec<(String, SeenSignature)>,
    close: Vec<(String, String)>,
}

impl ChildrenDelivery {
    pub(crate) fn is_empty(&self) -> bool {
        self.seen.is_empty() && self.close.is_empty()
    }
}

/// Blocked reason for a live pane waiting on the user (`None` when not blocked).
pub(crate) fn pane_blocked_reason(pane: &PaneRecord) -> Option<String> {
    match pane.status {
        PaneStatus::NeedsApproval => Some(
            match pane
                .active_tool
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                Some(tool) => format!("needs_approval: {tool}"),
                None => "needs_approval".to_string(),
            },
        ),
        PaneStatus::WaitingCredential => Some("waiting_credential".to_string()),
        _ => None,
    }
}

/// `true` when `origin` is the parent's first MCP dispatch to a child opened with a task, i.e.
/// the launch Dispatch the owner binds to `spawn.launch_dispatch_id`.
pub(crate) fn is_launch_dispatch_candidate(pane: &PaneRecord, origin: &DispatchOrigin) -> bool {
    let DispatchOrigin::Mcp { caller_pane_id } = origin else {
        return false;
    };
    pane.spawn.as_ref().is_some_and(|s| {
        s.parent_pane_id == *caller_pane_id
            && s.launch_dispatch_id.is_none()
            && !s.task_title.is_empty()
    })
}

// COMPAT(sunset: v0.6.0, scope: l3, reason: N-1 owners drop `spawn`; the orphaned child is closed as delegation_unsupported)
/// On the originating node: the owner created the child but dropped `spawn` (an N-1 owner that
/// ignores the field). The pane has no parent link and would outlive the parent untracked, so it
/// must be closed and reported as `delegation_unsupported` — with or without a task.
fn owner_dropped_spawn(forwarded: bool, child: &PaneRecord) -> bool {
    !forwarded && child.spawn.is_none()
}

fn is_agent_runtime(runtime: RuntimeKind) -> bool {
    !matches!(runtime, RuntimeKind::LoginShell | RuntimeKind::DevContainer)
}

/// Whether a freshly opened child can take its launch task now.
fn launch_target_ready(pane: &PaneRecord, waited: Duration) -> bool {
    if !is_agent_runtime(pane.runtime) {
        return pane.runner_socket.is_some();
    }
    // `SessionStarted` moves a new agent session to `Idle` (waiting for input).
    pane.status == PaneStatus::Idle
        || (pane.detected_agent.is_some() && waited >= LAUNCH_AGENT_SETTLE)
}

fn status_label(status: DispatchStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{status:?}").to_ascii_lowercase())
}

/// Build the parent-facing view of one child from its pane record and launch Dispatch.
pub(crate) fn child_view(pane: &PaneRecord, launch: Option<&Dispatch>, addr: String) -> ChildView {
    let spawn = pane.spawn.as_deref().cloned().unwrap_or_default();
    let offline = pane.status == PaneStatus::UnknownOffline;
    let exited = !pane.status.is_live() && !offline;
    let (mut status, done, output_excerpt, dispatch_blocked) = match launch {
        Some(d) => (
            status_label(d.status),
            d.status.is_terminal(),
            d.output_excerpt.clone(),
            d.blocked_reason.clone(),
        ),
        None => (
            if pane.status.is_live() {
                "running".to_string()
            } else {
                String::new()
            },
            false,
            String::new(),
            None,
        ),
    };
    let done = done || exited;
    if exited && launch.is_none_or(|d| !d.status.is_terminal()) {
        status = "exited".to_string();
    } else if offline && !done {
        status = "offline".to_string();
    }
    let blocked = if done {
        None
    } else {
        dispatch_blocked.or_else(|| pane_blocked_reason(pane))
    };
    ChildView {
        pane_id: pane.id.clone(),
        parent_pane_id: spawn.parent_pane_id,
        addr,
        server_id: pane.server_id.clone(),
        task_title: spawn.task_title,
        dispatch_id: spawn.launch_dispatch_id,
        status,
        output_excerpt,
        blocked,
        done,
        depth: spawn.depth,
    }
}

/// `await_children(any)` selection: children with a notable (done / blocked) state the parent
/// has not seen yet, with the signatures to record once the answer is delivered.
fn select_unseen_changes(
    views: &[ChildView],
    seen: &HashMap<String, SeenSignature>,
    observed_seq: u64,
) -> (Vec<ChildView>, Vec<(String, SeenSignature)>) {
    let mut out = Vec::new();
    let mut sigs = Vec::new();
    for v in views {
        let sig = ChildSignature {
            done: v.done,
            blocked: v.blocked.clone(),
        };
        let notable = sig.done || sig.blocked.is_some();
        if notable && seen.get(&v.pane_id).map(|s| &s.sig) != Some(&sig) {
            sigs.push((v.pane_id.clone(), SeenSignature { sig, observed_seq }));
            out.push(v.clone());
        }
    }
    (out, sigs)
}

/// Record that the parent saw `new` for `pane_id`. Delivery confirmations of concurrent
/// answers may arrive in any order, so only a newer observation replaces the recorded one;
/// within the same observation a completion is never downgraded.
fn record_seen(seen: &mut HashMap<String, SeenSignature>, pane_id: String, new: SeenSignature) {
    if let Some(cur) = seen.get(&pane_id) {
        let stale = new.observed_seq < cur.observed_seq
            || (new.observed_seq == cur.observed_seq && cur.sig.done && !new.sig.done);
        if stale {
            return;
        }
    }
    seen.insert(pane_id, new);
}

/// `(child pane, launch dispatch)` pairs whose result a non-timed-out response carrying
/// `children` delivers: `close_when_done` applies to them once it reached the parent.
fn close_targets(children: &[ChildView]) -> Vec<(String, String)> {
    children
        .iter()
        .filter(|v| v.done)
        .filter_map(|v| Some((v.pane_id.clone(), v.dispatch_id.clone()?)))
        .collect()
}

impl TmatedEngine {
    pub(crate) async fn handle_create_pane_args(
        &self,
        a: CreatePaneArgs,
        is_forwarded: bool,
    ) -> ClientResponse {
        self.handle_create_pane(
            a.server_id,
            a.working_dir,
            a.workspace_name,
            a.title,
            a.runtime,
            a.use_devcontainer,
            a.aliases,
            a.venv,
            a.extra_args,
            a.workspace_id,
            a.tab_num,
            a.cols,
            a.rows,
            a.new_workspace,
            is_forwarded,
        )
        .await
    }

    /// `CreatePane` with `spawn`: validate the parent (anti-spoof + limits), create the child
    /// (forwarding `spawn` to a remote owner), and — on the originating node — create the
    /// launch Dispatch for a non-empty task.
    pub(crate) async fn handle_delegated_create_pane(
        &self,
        a: CreatePaneArgs,
        spawn: PaneSpawnRequest,
        forwarded_peer_node_id: Option<&str>,
    ) -> ClientResponse {
        let parent_id = spawn.parent_pane_id.trim().to_string();
        let caller_node_id = forwarded_peer_node_id.unwrap_or(self.node_id.as_str());
        let parent = match self.store.get_pane(&parent_id).ok().flatten() {
            Some(p) if !parent_id.is_empty() => p,
            _ => {
                return ClientResponse::Error {
                    code: "unauthorized_parent_pane".into(),
                    message: format!("Parent pane '{parent_id}' not found"),
                };
            }
        };
        let parent_owner = self.resolve_owner_node_id(&parent.server_id);
        if parent_owner != caller_node_id {
            return ClientResponse::Error {
                code: "unauthorized_parent_pane".into(),
                message: format!(
                    "Parent pane '{parent_id}' belongs to '{parent_owner}', not '{caller_node_id}'"
                ),
            };
        }
        if !parent.status.is_live() {
            return ClientResponse::Error {
                code: "unauthorized_parent_pane".into(),
                message: format!("Parent pane '{parent_id}' is not running"),
            };
        }
        let depth = parent
            .spawn
            .as_ref()
            .map_or(0, |s| s.depth)
            .saturating_add(1);
        if depth > MAX_DELEGATION_DEPTH {
            return ClientResponse::Error {
                code: "delegation_limit".into(),
                message: format!("Delegation depth limit ({MAX_DELEGATION_DEPTH}) reached"),
            };
        }
        let _slot = match self.reserve_child_slot(&parent_id) {
            Some(g) => g,
            None => {
                return ClientResponse::Error {
                    code: "delegation_limit".into(),
                    message: format!(
                        "Parent pane already has {MAX_LIVE_CHILDREN_PER_PARENT} live children"
                    ),
                };
            }
        };

        let task = spawn.task.trim().to_string();
        let task_title = delegation_task_title(&task);
        let title = a
            .title
            .clone()
            .or_else(|| (!task_title.is_empty()).then(|| task_title.clone()));
        let plan = SpawnPlan {
            request: PaneSpawnRequest {
                parent_pane_id: parent_id.clone(),
                task: task.clone(),
                close_when_done: spawn.close_when_done,
            },
            record: PaneSpawn {
                parent_pane_id: parent_id.clone(),
                parent_node_id: parent_owner,
                launch_dispatch_id: None,
                task_title,
                close_when_done: spawn.close_when_done,
                depth,
                extra: Default::default(),
            },
        };
        #[cfg(test)]
        {
            let hook = self.delegation.lock().before_child_create.take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let resp = self
            .handle_create_pane_with_placement(
                a.server_id,
                a.working_dir,
                a.workspace_name,
                title,
                a.runtime,
                a.use_devcontainer,
                a.aliases,
                a.venv,
                a.extra_args,
                a.workspace_id,
                a.tab_num,
                a.cols,
                a.rows,
                a.new_workspace,
                forwarded_peer_node_id.is_some(),
                None,
                Some(plan),
            )
            .await;
        // The child (or its remote mirror) is persisted by now, so the live count taken under
        // the reservation lock includes it once the slot is released.
        drop(_slot);
        self.delegation.notify_changed();
        let ClientResponse::Pane(mut child) = resp else {
            return resp;
        };
        if owner_dropped_spawn(forwarded_peer_node_id.is_some(), &child) {
            let _ = self.handle_stop_pane(child.id.clone(), false).await;
            return ClientResponse::Error {
                code: "delegation_unsupported".into(),
                message: "Target server does not support delegated panes yet".into(),
            };
        }
        // The parent may have exited while the child was being created: its exit cascade ran
        // before the child was persisted and could not see it. The child is persisted now, so
        // any later exit cascades to it; an earlier one is caught here.
        if !self
            .store
            .get_pane(&parent_id)
            .ok()
            .flatten()
            .is_some_and(|p| p.status.is_live())
        {
            self.close_delegated_child(&child, true).await;
            return ClientResponse::Error {
                code: "unauthorized_parent_pane".into(),
                message: format!("Parent pane '{parent_id}' exited while its child was created"),
            };
        }
        // The originating node creates the launch task; a forwarded owner only stores `spawn`.
        if forwarded_peer_node_id.is_some() || task.is_empty() {
            return ClientResponse::Pane(child);
        }
        match self
            .handle_create_dispatch(
                CreateDispatchParams {
                    target_pane_id: child.id.clone(),
                    payload: task,
                    mode: DispatchMode::Pty,
                    origin: DispatchOrigin::Mcp {
                        caller_pane_id: parent_id,
                    },
                    deadline_s: None,
                    parent_dispatch_id: None,
                    dispatch_id: Some(new_id("dsp")),
                },
                None,
            )
            .await
        {
            ClientResponse::Dispatch(d) => {
                if let Some(s) = child.spawn.as_mut() {
                    s.launch_dispatch_id = Some(d.id.clone());
                }
                if !self.is_local_server_id(&child.server_id) {
                    // Mirror the binding now so the parent can wait before the owner's pane
                    // event arrives; the owner's record (same value) wins on the next sync.
                    let _ = self.persist_remote_pane_mirror(&child);
                }
                ClientResponse::Pane(child)
            }
            ClientResponse::Error { code, message } => {
                let _ = self.handle_stop_pane(child.id.clone(), false).await;
                ClientResponse::Error {
                    code,
                    message: format!("launch task not created: {message}"),
                }
            }
            other => other,
        }
    }

    fn live_children_count(&self, parent_pane_id: &str) -> usize {
        self.store
            .list_panes()
            .unwrap_or_default()
            .iter()
            .filter(|p| {
                p.status.is_live()
                    && p.spawn
                        .as_ref()
                        .is_some_and(|s| s.parent_pane_id == parent_pane_id)
            })
            .count()
    }

    fn reserve_child_slot(&self, parent_pane_id: &str) -> Option<ChildSlotGuard<'_>> {
        // Count live children under the same lock as the in-flight reservations: a creation
        // persists its child before releasing its slot, so no child is counted in neither.
        let mut st = self.delegation.lock();
        let live = self.live_children_count(parent_pane_id);
        #[cfg(test)]
        tests::after_live_count(parent_pane_id);
        let pending = st
            .pending_children
            .entry(parent_pane_id.to_string())
            .or_default();
        if live + *pending >= MAX_LIVE_CHILDREN_PER_PARENT {
            if *pending == 0 {
                st.pending_children.remove(parent_pane_id);
            }
            return None;
        }
        *pending += 1;
        Some(ChildSlotGuard {
            runtime: &self.delegation,
            parent_pane_id: parent_pane_id.to_string(),
        })
    }

    /// Owner: record `dispatch` as the child's launch task (first matching dispatch wins).
    pub(crate) fn bind_launch_dispatch(&self, pane_id: &str, dispatch: &Dispatch) {
        let DispatchOrigin::Mcp { caller_pane_id } = &dispatch.origin else {
            return;
        };
        let _ = self.update_local_pane(pane_id, |cur| match cur.spawn.as_mut() {
            Some(s) if s.launch_dispatch_id.is_none() && s.parent_pane_id == *caller_pane_id => {
                s.launch_dispatch_id = Some(dispatch.id.clone());
                true
            }
            _ => false,
        });
    }

    /// Owner: bounded wait until a launch task's child can take input. Non-launch dispatches
    /// return `Ready` immediately.
    pub(crate) async fn wait_launch_target_ready(
        &self,
        pane_id: &str,
        dispatch_id: &str,
        cancel_rx: &mut watch::Receiver<bool>,
        deadline: Option<tokio::time::Instant>,
    ) -> LaunchReadiness {
        let is_launch = |p: &PaneRecord| {
            p.spawn
                .as_ref()
                .and_then(|s| s.launch_dispatch_id.as_deref())
                == Some(dispatch_id)
        };
        match self.store.get_pane(pane_id).ok().flatten() {
            Some(p) if is_launch(&p) => {}
            _ => return LaunchReadiness::Ready,
        }
        let started = tokio::time::Instant::now();
        loop {
            let Some(pane) = self.store.get_pane(pane_id).ok().flatten() else {
                return LaunchReadiness::Failed(
                    "pane_not_found".into(),
                    format!("Target pane '{pane_id}' no longer exists"),
                );
            };
            if !pane.status.is_live() {
                return LaunchReadiness::Failed(
                    "pane_not_running".into(),
                    format!("Target pane '{pane_id}' exited before its task was sent"),
                );
            }
            let waited = started.elapsed();
            if launch_target_ready(&pane, waited) || waited >= LAUNCH_READY_TIMEOUT {
                // On timeout the regular live check right before sending decides.
                return LaunchReadiness::Ready;
            }
            if *cancel_rx.borrow() {
                return LaunchReadiness::Cancelled;
            }
            let deadline_fut = async {
                match deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        return LaunchReadiness::Cancelled;
                    }
                }
                _ = deadline_fut => {
                    return LaunchReadiness::Failed(
                        "timeout".into(),
                        "Dispatch exceeded deadline while waiting for the child to start".into(),
                    );
                }
                _ = tokio::time::sleep(LAUNCH_READY_RECHECK) => {}
            }
        }
    }

    /// Owner hook run after every local pane write (`persist_local_pane_locked`, under the pane
    /// write lock): keeps `Dispatch.blocked_reason` in sync and cascades a parent's exit.
    pub(crate) fn on_local_pane_persisted(&self, prev: Option<&PaneRecord>, cur: &PaneRecord) {
        let prev_blocked = prev.and_then(pane_blocked_reason);
        let cur_blocked = if cur.status.is_live() {
            pane_blocked_reason(cur)
        } else {
            None
        };
        let exited = prev.is_some_and(|p| p.status.is_live()) && !cur.status.is_live();
        let status_changed = prev.is_none_or(|p| p.status != cur.status);
        if cur.spawn.is_some() && status_changed {
            self.delegation.notify_changed();
        }
        if exited {
            self.forget_delegation_parent(&cur.id);
        }
        if prev_blocked == cur_blocked && !exited {
            return;
        }
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pane_id = cur.id.clone();
        let launch_id = cur
            .spawn
            .as_ref()
            .and_then(|s| s.launch_dispatch_id.clone());
        handle.spawn(async move {
            if prev_blocked != cur_blocked {
                engine.sync_dispatch_blocked_reason(&pane_id, launch_id);
            }
            if exited {
                engine.cascade_parent_exit(&pane_id).await;
            }
        });
    }

    /// Owner: mirror the target pane's approval/credential wait into its active and launch
    /// dispatches so waiters (`AwaitDispatch`, `await_children`) wake up. The reason is re-read
    /// from the pane's current record (a hook queued behind later writes must not apply a stale
    /// state) and written as a single conditional field update, so a dispatch that already
    /// reached a terminal state keeps its status and result.
    fn sync_dispatch_blocked_reason(&self, pane_id: &str, launch_id: Option<String>) {
        let reason = self
            .store
            .get_pane(pane_id)
            .ok()
            .flatten()
            .filter(|p| p.status.is_live())
            .as_ref()
            .and_then(pane_blocked_reason);
        let mut ids: Vec<String> = Vec::new();
        if let Some(active) = self
            .dispatch_runtime
            .lock()
            .expect("dispatch runtime mutex poisoned")
            .active_dispatch_for(pane_id)
        {
            ids.push(active);
        }
        if let Some(l) = launch_id
            && !ids.contains(&l)
        {
            ids.push(l);
        }
        for id in ids {
            match self
                .store
                .set_dispatch_blocked_reason(&id, pane_id, reason.as_deref())
            {
                Ok(Some(d)) => self.broadcast_owner_dispatch_update(&d),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(dispatch_id = %id, error = %e, "failed to sync blocked reason");
                }
            }
        }
    }

    /// Store panes whose `spawn.parent_pane_id` is `parent_pane_id`.
    pub(crate) fn delegated_children_of(&self, parent_pane_id: &str) -> Vec<PaneRecord> {
        self.store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| {
                p.spawn
                    .as_ref()
                    .is_some_and(|s| s.parent_pane_id == parent_pane_id)
            })
            .collect()
    }

    /// Parent exited: cancel each live child's unfinished dispatches and close it. Grandchildren
    /// follow through each child's own exit on its owner.
    async fn cascade_parent_exit(&self, parent_pane_id: &str) {
        for child in self.delegated_children_of(parent_pane_id) {
            if child.status.is_live() {
                self.close_delegated_child(&child, true).await;
            }
        }
    }

    async fn close_delegated_child(&self, child: &PaneRecord, cancel_dispatches: bool) {
        if cancel_dispatches {
            let pending: Vec<String> = self
                .store
                .list_dispatches(None, None, CHILD_DISPATCH_SCAN_LIMIT)
                .unwrap_or_default()
                .into_iter()
                .filter(|d| d.resolved_pane_id == child.id && !d.status.is_terminal())
                .map(|d| d.id)
                .collect();
            for id in pending {
                let _ = self.handle_cancel_dispatch(id, false, None).await;
            }
        }
        let resp = self.handle_stop_pane(child.id.clone(), false).await;
        if let ClientResponse::Error { code, message } = resp {
            tracing::warn!(pane_id = %child.id, %code, %message, "failed to close delegated child");
        }
    }

    /// Spawn [`Self::reconcile_delegation_children`] in the background. `authoritative_nodes`
    /// lists peers whose pane set was just replaced authoritatively (a missing parent there is
    /// really gone).
    pub(crate) fn spawn_delegation_reconcile(&self, authoritative_nodes: Vec<String>) {
        self.delegation.notify_changed();
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            engine
                .reconcile_delegation_children(&authoritative_nodes)
                .await;
        });
    }

    /// Owner: close local live children whose parent is gone. A parent whose owner is offline
    /// (mirror `UnknownOffline`, or missing without an authoritative snapshot) keeps its children.
    pub(crate) async fn reconcile_delegation_children(&self, authoritative_nodes: &[String]) {
        let panes = self.store.list_panes().unwrap_or_default();
        let by_id: HashMap<&str, &PaneRecord> = panes.iter().map(|p| (p.id.as_str(), p)).collect();
        let mut orphans = Vec::new();
        for p in &panes {
            let Some(s) = p.spawn.as_ref() else {
                continue;
            };
            if !p.status.is_live() || !self.is_local_server_id(&p.server_id) {
                continue;
            }
            let parent_gone = match by_id.get(s.parent_pane_id.as_str()) {
                Some(parent) => matches!(parent.status, PaneStatus::Completed | PaneStatus::Failed),
                None => {
                    s.parent_node_id == self.node_id
                        || authoritative_nodes.contains(&s.parent_node_id)
                }
            };
            if parent_gone {
                orphans.push(p.clone());
            }
        }
        for child in orphans {
            tracing::info!(pane_id = %child.id, "closing delegated child whose parent is gone");
            self.close_delegated_child(&child, true).await;
        }
    }

    /// `close_when_done`: the parent just received the result of `delivered_dispatch_id`
    /// (an `await_children` response or an injected summary). Close the child only when that is
    /// exactly its own launch task and the task is terminal.
    pub(crate) fn maybe_close_child_when_done(
        &self,
        child_pane_id: &str,
        delivered_dispatch_id: &str,
    ) {
        let Some(child) = self.store.get_pane(child_pane_id).ok().flatten() else {
            return;
        };
        let Some(s) = child.spawn.as_ref() else {
            return;
        };
        if !s.close_when_done
            || !child.status.is_live()
            || s.launch_dispatch_id.as_deref() != Some(delivered_dispatch_id)
        {
            return;
        }
        let terminal = self
            .store
            .get_dispatch(delivered_dispatch_id)
            .ok()
            .flatten()
            .is_some_and(|d| d.status.is_terminal() && d.resolved_pane_id == child.id);
        if !terminal {
            return;
        }
        if !self.delegation.lock().closing.insert(child.id.clone()) {
            return;
        }
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            engine.close_delegated_child(&child, false).await;
            engine.delegation.lock().closing.remove(&child.id);
        });
    }

    /// The parent's hook response just delivered queued context: a `dispatch:<id>` summary of a
    /// child's terminal launch task counts as "parent received the result".
    pub(crate) fn on_context_delivered(&self, sources: &[String]) {
        for src in sources {
            let Some(dispatch_id) = src.strip_prefix("dispatch:") else {
                continue;
            };
            if let Some(d) = self.store.get_dispatch(dispatch_id).ok().flatten()
                && d.status.is_terminal()
            {
                self.maybe_close_child_when_done(&d.resolved_pane_id, &d.id);
            }
        }
    }

    pub(crate) fn delegated_child_views(&self, parent_pane_id: &str) -> Vec<ChildView> {
        self.delegated_children_of(parent_pane_id)
            .iter()
            .map(|p| self.child_view_for(p))
            .collect()
    }

    fn child_view_for(&self, pane: &PaneRecord) -> ChildView {
        let launch = pane
            .spawn
            .as_ref()
            .and_then(|s| s.launch_dispatch_id.as_deref())
            .and_then(|id| self.store.get_dispatch(id).ok().flatten());
        child_view(pane, launch.as_ref(), self.resolve_pane_display_addr(pane))
    }

    /// `tmate_list_children`: direct children, or the whole subtree when `recursive`.
    pub(crate) fn list_delegated_children(
        &self,
        parent_pane_id: &str,
        recursive: bool,
    ) -> Vec<ChildView> {
        let mut out = Vec::new();
        let mut queue = vec![parent_pane_id.to_string()];
        let mut visited = HashSet::new();
        while let Some(pid) = queue.pop() {
            if !visited.insert(pid.clone()) {
                continue;
            }
            for v in self.delegated_child_views(&pid) {
                if recursive {
                    queue.push(v.pane_id.clone());
                }
                out.push(v);
            }
        }
        out
    }

    /// Read the children snapshot and number it inside one sampling critical section: a
    /// snapshot read earlier can never receive a larger `observed_seq` than one read later.
    fn sample_children(
        &self,
        parent_pane_id: &str,
    ) -> (Vec<ChildView>, Vec<ChildView>, Vec<(String, SeenSignature)>) {
        let _sampling = self
            .delegation
            .sampling
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let views = self.delegated_child_views(parent_pane_id);
        #[cfg(test)]
        {
            let hook = self.delegation.lock().after_children_sampled.take();
            if let Some(hook) = hook {
                hook();
            }
        }
        if views.is_empty() {
            return (views, Vec::new(), Vec::new());
        }
        let mut st = self.delegation.lock();
        st.observed_seq += 1;
        let observed_seq = st.observed_seq;
        let empty = HashMap::new();
        let (changed, seen) = select_unseen_changes(
            &views,
            st.seen.get(parent_pane_id).unwrap_or(&empty),
            observed_seq,
        );
        (views, changed, seen)
    }

    /// `tmate_await_children`: `all` waits until every child is done; `any` returns only
    /// children with a done/blocked change the parent has not seen yet.
    pub(crate) async fn await_children(
        &self,
        parent_pane_id: &str,
        all: bool,
        timeout_s: Option<u32>,
    ) -> AwaitChildrenResult {
        let secs = timeout_s
            .unwrap_or(60)
            .clamp(1, MAX_AWAIT_CHILDREN_TIMEOUT_SECS);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(secs));
        // Subscribe BEFORE reading state so no update between read and wait is missed.
        let mut dispatch_rx = self
            .dispatch_runtime
            .lock()
            .expect("dispatch runtime mutex poisoned")
            .subscribe_updates();
        let mut changed_rx = self.delegation.changed_tx.subscribe();
        loop {
            let (views, changed, seen) = self.sample_children(parent_pane_id);
            if views.is_empty() {
                return AwaitChildrenResult {
                    timed_out: false,
                    children: views,
                    delivery: ChildrenDelivery::default(),
                };
            }
            let ready = if all {
                views.iter().all(|v| v.done).then(|| views.clone())
            } else {
                (!changed.is_empty()).then_some(changed)
            };
            if let Some(children) = ready {
                let delivery = ChildrenDelivery {
                    parent_pane_id: parent_pane_id.to_string(),
                    seen,
                    close: close_targets(&children),
                };
                return AwaitChildrenResult {
                    timed_out: false,
                    children,
                    delivery,
                };
            }
            let timed_out = || AwaitChildrenResult {
                timed_out: true,
                children: self.delegated_child_views(parent_pane_id),
                delivery: ChildrenDelivery::default(),
            };
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return timed_out(),
                r = dispatch_rx.recv() => {
                    if matches!(r, Err(broadcast::error::RecvError::Closed)) {
                        return timed_out();
                    }
                }
                _ = changed_rx.recv() => {}
            }
        }
    }

    /// The `await_children` response carrying `delivery` reached the parent: record what it
    /// has now seen, then apply `close_when_done`. Confirmations of concurrent answers may
    /// arrive in any order; only a newer observation replaces what the parent has seen.
    pub(crate) fn on_children_delivered(&self, delivery: ChildrenDelivery) {
        if !delivery.seen.is_empty() {
            let mut st = self.delegation.lock();
            let seen = st.seen.entry(delivery.parent_pane_id).or_default();
            for (pane_id, sig) in delivery.seen {
                record_seen(seen, pane_id, sig);
            }
        }
        for (pane_id, dispatch_id) in &delivery.close {
            self.maybe_close_child_when_done(pane_id, dispatch_id);
        }
    }

    /// Forget `await_children` bookkeeping for a parent that exited.
    pub(crate) fn forget_delegation_parent(&self, parent_pane_id: &str) {
        self.delegation.lock().seen.remove(parent_pane_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(id: &str, done: bool, blocked: Option<&str>) -> ChildView {
        ChildView {
            pane_id: id.into(),
            parent_pane_id: "pane-parent".into(),
            addr: String::new(),
            server_id: "local".into(),
            task_title: String::new(),
            dispatch_id: None,
            status: String::new(),
            output_excerpt: String::new(),
            blocked: blocked.map(str::to_string),
            done,
            depth: 1,
        }
    }

    #[test]
    fn await_children_any_returns_each_change_once() {
        let mut seen = HashMap::new();
        let mut select = |views: &[ChildView], delivered: bool| {
            let (got, sigs) = select_unseen_changes(views, &seen, 1);
            if delivered {
                seen.extend(sigs);
            }
            got
        };
        let running = vec![view("a", false, None), view("b", false, None)];
        assert!(select(&running, true).is_empty());

        let blocked = vec![
            view("a", false, Some("needs_approval: bash")),
            view("b", false, None),
        ];
        assert_eq!(select(&blocked, false).len(), 1, "undelivered: not seen");
        let got = select(&blocked, true);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].pane_id, "a");
        assert!(
            select(&blocked, true).is_empty(),
            "same blocked state is deduped"
        );

        let done = vec![view("a", true, None), view("b", false, None)];
        let got = select(&done, true);
        assert_eq!(got.len(), 1);
        assert!(got[0].done);
        assert!(select(&done, true).is_empty(), "same completion is deduped");
    }

    #[test]
    fn child_view_reports_exit_without_terminal_dispatch_as_done() {
        let pane = PaneRecord {
            id: "pane-c".into(),
            status: PaneStatus::Completed,
            spawn: Some(Box::new(PaneSpawn {
                parent_pane_id: "pane-p".into(),
                launch_dispatch_id: Some("dsp-1".into()),
                task_title: "Fix tests".into(),
                depth: 1,
                ..Default::default()
            })),
            ..Default::default()
        };
        let d = Dispatch {
            id: "dsp-1".into(),
            status: DispatchStatus::Running,
            blocked_reason: Some("needs_approval".into()),
            ..Default::default()
        };
        let v = child_view(&pane, Some(&d), "local/w1/t2/p1".into());
        assert!(v.done);
        assert_eq!(v.status, "exited");
        assert_eq!(v.blocked, None);
        assert_eq!(v.task_title, "Fix tests");

        let live = PaneRecord {
            status: PaneStatus::NeedsApproval,
            active_tool: Some("bash".into()),
            ..pane.clone()
        };
        let d_run = Dispatch {
            blocked_reason: None,
            ..d.clone()
        };
        let v = child_view(&live, Some(&d_run), String::new());
        assert!(!v.done);
        assert_eq!(v.status, "running");
        assert_eq!(v.blocked.as_deref(), Some("needs_approval: bash"));

        let offline = PaneRecord {
            status: PaneStatus::UnknownOffline,
            ..pane
        };
        let v = child_view(&offline, Some(&d_run), String::new());
        assert!(!v.done, "an unreachable child is not finished");
        assert_eq!(v.status, "offline");
    }

    #[test]
    fn terminal_launch_task_ignores_a_later_turn_wait() {
        // Kept in lockstep with the Desktop's `child_task_state` (views/delegation.rs).
        for status in [
            DispatchStatus::Done,
            DispatchStatus::Failed,
            DispatchStatus::Cancelled,
        ] {
            for pane_status in [PaneStatus::NeedsApproval, PaneStatus::WaitingCredential] {
                let pane = PaneRecord {
                    id: "pane-c".into(),
                    status: pane_status,
                    active_tool: Some("bash".into()),
                    spawn: Some(Box::new(PaneSpawn {
                        parent_pane_id: "pane-p".into(),
                        launch_dispatch_id: Some("dsp-1".into()),
                        depth: 1,
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                let d = Dispatch {
                    id: "dsp-1".into(),
                    status,
                    ..Default::default()
                };
                let v = child_view(&pane, Some(&d), String::new());
                assert!(v.done, "{status:?} + {pane_status:?}");
                assert_eq!(v.blocked, None, "{status:?} + {pane_status:?}");
                assert_eq!(v.status, status_label(status));
            }
        }
    }

    #[test]
    fn launch_candidate_requires_matching_parent_and_unbound_task() {
        let mut pane = PaneRecord {
            spawn: Some(Box::new(PaneSpawn {
                parent_pane_id: "pane-p".into(),
                task_title: "Fix tests".into(),
                ..Default::default()
            })),
            ..Default::default()
        };
        let from = |id: &str| DispatchOrigin::Mcp {
            caller_pane_id: id.into(),
        };
        assert!(is_launch_dispatch_candidate(&pane, &from("pane-p")));
        assert!(!is_launch_dispatch_candidate(&pane, &from("pane-other")));
        assert!(!is_launch_dispatch_candidate(&pane, &DispatchOrigin::Cli));
        pane.spawn.as_mut().unwrap().launch_dispatch_id = Some("dsp-1".into());
        assert!(!is_launch_dispatch_candidate(&pane, &from("pane-p")));
        pane.spawn.as_mut().unwrap().launch_dispatch_id = None;
        pane.spawn.as_mut().unwrap().task_title.clear();
        assert!(
            !is_launch_dispatch_candidate(&pane, &from("pane-p")),
            "no task, no launch"
        );
    }

    // ---- Engine-level tests -------------------------------------------------------------

    use crate::{DaemonConfig, default_ipc_endpoint};
    use std::sync::Arc;

    async fn engine() -> (tempfile::TempDir, Arc<TmatedEngine>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let engine = TmatedEngine::initialize(DaemonConfig {
            data_dir: data_dir.clone(),
            config_dir: dir.path().join("config"),
            ipc_endpoint: default_ipc_endpoint(&data_dir, true),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("delegation-test".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .expect("init engine");
        (dir, engine)
    }

    fn pane(id: &str, server_id: &str, status: PaneStatus, spawn: Option<PaneSpawn>) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            server_id: server_id.into(),
            workspace_id: "ws-1".into(),
            workspace_num: 1,
            tab_num: 1,
            pane_num: 1,
            status,
            spawn: spawn.map(Box::new),
            ..Default::default()
        }
    }

    fn child_of(parent: &str, parent_node: &str) -> PaneSpawn {
        PaneSpawn {
            parent_pane_id: parent.into(),
            parent_node_id: parent_node.into(),
            task_title: "Fix tests".into(),
            depth: 1,
            ..Default::default()
        }
    }

    fn running_dispatch(id: &str, pane_id: &str, caller: &str) -> Dispatch {
        Dispatch {
            id: id.into(),
            origin: DispatchOrigin::Mcp {
                caller_pane_id: caller.into(),
            },
            resolved_pane_id: pane_id.into(),
            resolved_server_id: "local".into(),
            status: DispatchStatus::Running,
            ..Default::default()
        }
    }

    fn create_args() -> CreatePaneArgs {
        CreatePaneArgs {
            server_id: "local".into(),
            working_dir: "~".into(),
            workspace_name: None,
            title: None,
            runtime: RuntimeKind::LoginShell,
            use_devcontainer: false,
            aliases: Vec::new(),
            venv: None,
            extra_args: Vec::new(),
            workspace_id: None,
            tab_num: None,
            cols: None,
            rows: None,
            new_workspace: false,
        }
    }

    fn spawn_req(parent: &str) -> PaneSpawnRequest {
        PaneSpawnRequest {
            parent_pane_id: parent.into(),
            task: "do it".into(),
            close_when_done: false,
        }
    }

    fn error_code(resp: ClientResponse) -> String {
        match resp {
            ClientResponse::Error { code, .. } => code,
            other => panic!("expected error, got {other:?}"),
        }
    }

    async fn eventually(mut check: impl FnMut() -> bool) -> bool {
        for _ in 0..100 {
            if check() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        check()
    }

    #[tokio::test]
    async fn forged_or_foreign_parent_is_rejected() {
        let (_d, e) = engine().await;
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        e.store
            .upsert_pane(&pane("pane-remote", "peer-x", PaneStatus::Running, None))
            .unwrap();
        // Parent owned by another server.
        let code = error_code(
            e.handle_delegated_create_pane(create_args(), spawn_req("pane-remote"), None)
                .await,
        );
        assert_eq!(code, "unauthorized_parent_pane");
        // A forwarding peer claiming our local pane as its parent.
        let code = error_code(
            e.handle_delegated_create_pane(create_args(), spawn_req("pane-p"), Some("node-evil"))
                .await,
        );
        assert_eq!(code, "unauthorized_parent_pane");
        // Unknown parent.
        let code = error_code(
            e.handle_delegated_create_pane(create_args(), spawn_req("pane-nope"), None)
                .await,
        );
        assert_eq!(code, "unauthorized_parent_pane");
        assert_eq!(
            e.store.list_panes().unwrap().len(),
            2,
            "no pane was created"
        );
    }

    #[tokio::test]
    async fn depth_and_live_children_limits_are_enforced() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        let deep = PaneSpawn {
            depth: MAX_DELEGATION_DEPTH,
            ..child_of("pane-root", &node)
        };
        e.store
            .upsert_pane(&pane("pane-deep", "local", PaneStatus::Running, Some(deep)))
            .unwrap();
        let code = error_code(
            e.handle_delegated_create_pane(create_args(), spawn_req("pane-deep"), None)
                .await,
        );
        assert_eq!(code, "delegation_limit");

        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        for i in 0..MAX_LIVE_CHILDREN_PER_PARENT {
            e.store
                .upsert_pane(&pane(
                    &format!("pane-c{i}"),
                    "local",
                    PaneStatus::Running,
                    Some(child_of("pane-p", &node)),
                ))
                .unwrap();
        }
        let code = error_code(
            e.handle_delegated_create_pane(create_args(), spawn_req("pane-p"), None)
                .await,
        );
        assert_eq!(code, "delegation_limit");
        // An exited child frees its slot (reservation check only; creation itself is not run).
        e.store
            .upsert_pane(&pane(
                "pane-c0",
                "local",
                PaneStatus::Completed,
                Some(child_of("pane-p", &node)),
            ))
            .unwrap();
        assert!(e.reserve_child_slot("pane-p").is_some());
    }

    #[tokio::test]
    async fn parent_exit_cancels_child_work_and_closes_children() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        e.store
            .upsert_pane(&pane(
                "pane-c",
                "local",
                PaneStatus::Running,
                Some(child_of("pane-p", &node)),
            ))
            .unwrap();
        e.store
            .upsert_pane(&pane("pane-other", "local", PaneStatus::Running, None))
            .unwrap();
        e.store
            .upsert_dispatch(&running_dispatch("dsp-c", "pane-c", "pane-p"), Some("x"))
            .unwrap();

        let _ = e.update_local_pane("pane-p", |p| {
            p.status = PaneStatus::Completed;
            true
        });
        assert!(
            eventually(|| {
                e.store
                    .get_pane("pane-c")
                    .unwrap()
                    .is_none_or(|p| p.status == PaneStatus::Completed)
            })
            .await,
            "child closes when its parent exits"
        );
        assert_eq!(
            e.store.get_dispatch("dsp-c").unwrap().unwrap().status,
            DispatchStatus::Cancelled
        );
        assert!(
            e.store
                .get_pane("pane-other")
                .unwrap()
                .unwrap()
                .status
                .is_live()
        );
    }

    #[tokio::test]
    async fn offline_parent_keeps_children_until_authoritative_reconnect() {
        let (_d, e) = engine().await;
        e.store
            .upsert_pane(&pane("pane-rp", "peer-x", PaneStatus::UnknownOffline, None))
            .unwrap();
        e.store
            .upsert_pane(&pane(
                "pane-c",
                "local",
                PaneStatus::Running,
                Some(child_of("pane-rp", "node-peer")),
            ))
            .unwrap();
        e.reconcile_delegation_children(&[]).await;
        assert!(
            e.store
                .get_pane("pane-c")
                .unwrap()
                .unwrap()
                .status
                .is_live()
        );

        // Mirror vanished but no authoritative snapshot from that peer yet: keep running.
        e.store.delete_pane("pane-rp").unwrap();
        e.reconcile_delegation_children(&["node-other".into()])
            .await;
        assert!(
            e.store
                .get_pane("pane-c")
                .unwrap()
                .unwrap()
                .status
                .is_live()
        );

        // Reconnected peer's authoritative pane list no longer has the parent: clean up.
        e.reconcile_delegation_children(&["node-peer".into()]).await;
        assert!(
            e.store
                .get_pane("pane-c")
                .unwrap()
                .is_none_or(|p| p.status == PaneStatus::Completed)
        );
    }

    #[tokio::test]
    async fn close_when_done_waits_for_parent_to_receive_result() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        let spawn = PaneSpawn {
            close_when_done: true,
            launch_dispatch_id: Some("dsp-l".into()),
            ..child_of("pane-p", &node)
        };
        e.store
            .upsert_pane(&pane("pane-c", "local", PaneStatus::Running, Some(spawn)))
            .unwrap();
        let mut d = running_dispatch("dsp-l", "pane-c", "pane-p");
        e.store.upsert_dispatch(&d, Some("x")).unwrap();

        e.on_context_delivered(&["dispatch:dsp-l".into()]);
        e.maybe_close_child_when_done("pane-c", "dsp-l");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            e.store
                .get_pane("pane-c")
                .unwrap()
                .unwrap()
                .status
                .is_live(),
            "unfinished task keeps the child open"
        );

        d.status = DispatchStatus::Done;
        e.store.upsert_dispatch(&d, None).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            e.store
                .get_pane("pane-c")
                .unwrap()
                .unwrap()
                .status
                .is_live(),
            "a finished task alone does not close the child before the parent got the result"
        );

        // Another finished task on the same child is not the launch result.
        let other = Dispatch {
            status: DispatchStatus::Done,
            ..running_dispatch("dsp-other", "pane-c", "pane-p")
        };
        e.store.upsert_dispatch(&other, Some("y")).unwrap();
        e.on_context_delivered(&["dispatch:dsp-other".into()]);
        e.maybe_close_child_when_done("pane-c", "dsp-other");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            e.store
                .get_pane("pane-c")
                .unwrap()
                .unwrap()
                .status
                .is_live(),
            "only the child's own launch task result closes it"
        );

        e.on_context_delivered(&["mcp:pane-x".into(), "dispatch:dsp-l".into()]);
        assert!(
            eventually(|| {
                e.store
                    .get_pane("pane-c")
                    .unwrap()
                    .is_none_or(|p| p.status == PaneStatus::Completed)
            })
            .await
        );
    }

    #[tokio::test]
    async fn await_children_all_closes_close_when_done_children() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        let spawn = PaneSpawn {
            close_when_done: true,
            launch_dispatch_id: Some("dsp-l".into()),
            ..child_of("pane-p", &node)
        };
        e.store
            .upsert_pane(&pane("pane-c", "local", PaneStatus::Running, Some(spawn)))
            .unwrap();
        let d = Dispatch {
            status: DispatchStatus::Done,
            output_excerpt: "ok".into(),
            ..running_dispatch("dsp-l", "pane-c", "pane-p")
        };
        e.store.upsert_dispatch(&d, Some("x")).unwrap();
        let res = e.await_children("pane-p", true, Some(2)).await;
        assert!(!res.timed_out);
        assert_eq!(res.children.len(), 1);
        assert_eq!(res.children[0].status, "done");
        assert_eq!(res.children[0].output_excerpt, "ok");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            e.store
                .get_pane("pane-c")
                .unwrap()
                .unwrap()
                .status
                .is_live(),
            "the wait alone does not close the child before the response is built"
        );
        e.on_children_delivered(res.delivery);
        assert!(
            eventually(|| {
                e.store
                    .get_pane("pane-c")
                    .unwrap()
                    .is_none_or(|p| p.status == PaneStatus::Completed)
            })
            .await
        );
    }

    /// Regression: a blocked-reason update that lands after the launch task finished rewrote
    /// the whole record and erased `Done` / `output_excerpt`; a hook queued behind later pane
    /// writes applied a stale reason.
    #[tokio::test]
    async fn blocked_reason_sync_never_rewrites_a_finished_task_or_applies_stale_state() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        let spawn = PaneSpawn {
            launch_dispatch_id: Some("dsp-l".into()),
            ..child_of("pane-p", &node)
        };
        e.store
            .upsert_pane(&PaneRecord {
                active_tool: Some("bash".into()),
                ..pane("pane-c", "local", PaneStatus::NeedsApproval, Some(spawn))
            })
            .unwrap();
        let done = Dispatch {
            status: DispatchStatus::Done,
            output_excerpt: "RESULT".into(),
            ..running_dispatch("dsp-l", "pane-c", "pane-p")
        };
        e.store.upsert_dispatch(&done, Some("task")).unwrap();
        e.sync_dispatch_blocked_reason("pane-c", Some("dsp-l".into()));
        let got = e.store.get_dispatch("dsp-l").unwrap().unwrap();
        assert_eq!(got.status, DispatchStatus::Done);
        assert_eq!(got.output_excerpt, "RESULT");
        assert_eq!(got.blocked_reason, None);

        // Unfinished task: the reason follows the pane's CURRENT state, not the queued one.
        e.store
            .upsert_dispatch(&running_dispatch("dsp-r", "pane-c", "pane-p"), Some("t"))
            .unwrap();
        e.sync_dispatch_blocked_reason("pane-c", Some("dsp-r".into()));
        assert_eq!(
            e.store
                .get_dispatch("dsp-r")
                .unwrap()
                .unwrap()
                .blocked_reason
                .as_deref(),
            Some("needs_approval: bash")
        );
        let mut resumed = e.store.get_pane("pane-c").unwrap().unwrap();
        resumed.status = PaneStatus::Running;
        e.store.upsert_pane(&resumed).unwrap();
        e.sync_dispatch_blocked_reason("pane-c", Some("dsp-r".into()));
        assert_eq!(
            e.store
                .get_dispatch("dsp-r")
                .unwrap()
                .unwrap()
                .blocked_reason,
            None
        );
    }

    type CountHook = Box<dyn FnOnce() + Send>;
    static AFTER_LIVE_COUNT: Mutex<Option<(String, CountHook)>> = Mutex::new(None);

    /// Test hook: runs once right after `reserve_child_slot` read the live count for `parent`.
    pub(super) fn after_live_count(parent: &str) {
        let hook = {
            let mut slot = AFTER_LIVE_COUNT.lock().unwrap();
            match slot.take() {
                Some((p, hook)) if p == parent => Some(hook),
                other => {
                    *slot = other;
                    None
                }
            }
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Regression: the live-children count was read outside the reservation lock, so another
    /// creation that reserved, persisted its child and released its slot in between let a 9th
    /// child through.
    #[test]
    fn concurrent_reservations_never_exceed_the_live_children_limit() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_d, e) = rt.block_on(engine());
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        for i in 0..MAX_LIVE_CHILDREN_PER_PARENT - 1 {
            e.store
                .upsert_pane(&pane(
                    &format!("pane-c{i}"),
                    "local",
                    PaneStatus::Running,
                    Some(child_of("pane-p", &node)),
                ))
                .unwrap();
        }
        let create = |id: &str| {
            let slot = e.reserve_child_slot("pane-p")?;
            e.store
                .upsert_pane(&pane(
                    id,
                    "local",
                    PaneStatus::Running,
                    Some(child_of("pane-p", &node)),
                ))
                .unwrap();
            drop(slot);
            Some(())
        };
        let (counted_tx, counted_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        *AFTER_LIVE_COUNT.lock().unwrap() = Some((
            "pane-p".into(),
            Box::new(move || {
                counted_tx.send(()).unwrap();
                // Give the other creation every chance to finish inside this window.
                let _ = done_rx.recv_timeout(Duration::from_millis(300));
            }),
        ));
        std::thread::scope(|scope| {
            let first = scope.spawn(|| create("pane-a"));
            counted_rx.recv().unwrap();
            let second = scope.spawn(|| {
                let r = create("pane-b");
                let _ = done_tx.send(());
                r
            });
            first.join().unwrap();
            second.join().unwrap();
        });
        assert_eq!(
            e.live_children_count("pane-p"),
            MAX_LIVE_CHILDREN_PER_PARENT
        );
    }

    /// Regression: the parent exited while its child was being created; its exit cascade ran
    /// before the child was persisted, leaving a permanent orphan.
    #[tokio::test]
    async fn parent_exit_during_child_creation_closes_the_new_child() {
        let Some(runner) = crate::find_sibling_runner_binary() else {
            eprintln!("skipping: tmate-runner not built");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let e = TmatedEngine::initialize(DaemonConfig {
            data_dir: data_dir.clone(),
            config_dir: dir.path().join("config"),
            ipc_endpoint: default_ipc_endpoint(&data_dir, true),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("delegation-test".into()),
            runner_binary: Some(runner),
            repo_root_hint: None,
        })
        .await
        .expect("init engine");
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        let hook_engine = e.clone();
        e.delegation.lock().before_child_create = Some(Box::new(move || {
            let _ = hook_engine.update_local_pane("pane-p", |p| {
                p.status = PaneStatus::Completed;
                true
            });
        }));
        let cwd = dir.path().to_string_lossy().to_string();
        let args = CreatePaneArgs {
            working_dir: cwd,
            extra_args: vec!["-c".into(), "cat".into()],
            ..create_args()
        };
        let resp = e
            .handle_delegated_create_pane(
                args,
                PaneSpawnRequest {
                    task: String::new(),
                    ..spawn_req("pane-p")
                },
                None,
            )
            .await;
        assert_eq!(error_code(resp), "unauthorized_parent_pane");
        assert!(
            eventually(|| {
                e.delegated_children_of("pane-p")
                    .into_iter()
                    .all(|c| !c.status.is_live())
            })
            .await,
            "no live orphan is left behind"
        );
    }

    #[test]
    fn n1_owner_dropping_spawn_is_unsupported_with_or_without_task() {
        let plain = PaneRecord::default();
        assert!(owner_dropped_spawn(false, &plain));
        let linked = PaneRecord {
            spawn: Some(Box::new(child_of("pane-p", "node-a"))),
            ..Default::default()
        };
        assert!(!owner_dropped_spawn(false, &linked));
        assert!(
            !owner_dropped_spawn(true, &plain),
            "a forwarded owner request is answered by the originating node"
        );
    }

    /// Two `any` answers for the same child (an older blocked state, then a newer state: its
    /// completion or a different blocked reason) whose delivery confirmations land in either
    /// order: the newer state stays seen and the next `any` does not return it again.
    async fn concurrent_any_confirmations(newer_is_done: bool, newer_confirmed_first: bool) {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        let spawn = PaneSpawn {
            launch_dispatch_id: Some("dsp-l".into()),
            ..child_of("pane-p", &node)
        };
        e.store
            .upsert_pane(&pane("pane-c", "local", PaneStatus::Running, Some(spawn)))
            .unwrap();
        e.store
            .upsert_dispatch(&running_dispatch("dsp-l", "pane-c", "pane-p"), Some("x"))
            .unwrap();

        let _ = e.update_local_pane("pane-c", |p| {
            p.status = PaneStatus::NeedsApproval;
            p.active_tool = Some("bash".into());
            true
        });
        let blocked = e.await_children("pane-p", false, Some(2)).await;
        assert!(!blocked.timed_out);
        assert!(blocked.children[0].blocked.is_some());

        if newer_is_done {
            let mut d = e.store.get_dispatch("dsp-l").unwrap().unwrap();
            d.status = DispatchStatus::Done;
            e.store.upsert_dispatch(&d, None).unwrap();
        } else {
            let _ = e.update_local_pane("pane-c", |p| {
                p.status = PaneStatus::WaitingCredential;
                true
            });
        }
        let newer = e.await_children("pane-p", false, Some(2)).await;
        assert!(!newer.timed_out);
        assert_eq!(newer.children[0].done, newer_is_done);
        assert_ne!(newer.children[0].blocked, blocked.children[0].blocked);

        if newer_confirmed_first {
            e.on_children_delivered(newer.delivery);
            e.on_children_delivered(blocked.delivery);
        } else {
            e.on_children_delivered(blocked.delivery);
            e.on_children_delivered(newer.delivery);
        }
        let again = e.await_children("pane-p", false, Some(1)).await;
        assert!(
            again.timed_out,
            "a confirmed newer state is not returned again \
             (done: {newer_is_done}, newer first: {newer_confirmed_first})"
        );
    }

    #[tokio::test]
    async fn await_children_seen_blocked_then_done_confirmation() {
        concurrent_any_confirmations(true, false).await;
    }

    #[tokio::test]
    async fn await_children_seen_done_then_late_blocked_confirmation() {
        concurrent_any_confirmations(true, true).await;
    }

    #[tokio::test]
    async fn await_children_seen_blocked_a_then_blocked_b_confirmation() {
        concurrent_any_confirmations(false, false).await;
    }

    #[tokio::test]
    async fn await_children_seen_blocked_b_then_late_blocked_a_confirmation() {
        concurrent_any_confirmations(false, true).await;
    }

    /// Review P2: snapshot A is read (blocked), then the child finishes and snapshot B reads
    /// Done before A is numbered. A must not get the larger sequence, or its late
    /// confirmation would replace the confirmed Done and `any` would return it again.
    #[tokio::test]
    async fn await_children_numbers_snapshots_in_read_order() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        let spawn = PaneSpawn {
            launch_dispatch_id: Some("dsp-l".into()),
            ..child_of("pane-p", &node)
        };
        e.store
            .upsert_pane(&pane("pane-c", "local", PaneStatus::Running, Some(spawn)))
            .unwrap();
        e.store
            .upsert_dispatch(&running_dispatch("dsp-l", "pane-c", "pane-p"), Some("x"))
            .unwrap();
        let _ = e.update_local_pane("pane-c", |p| {
            p.status = PaneStatus::NeedsApproval;
            p.active_tool = Some("bash".into());
            true
        });

        let (sampled_tx, sampled_rx) = std::sync::mpsc::channel();
        let (b_done_tx, b_done_rx) = std::sync::mpsc::channel::<()>();
        e.delegation.lock().after_children_sampled = Some(Box::new(move || {
            sampled_tx.send(()).unwrap();
            // Give snapshot B every chance to be numbered first.
            let _ = b_done_rx.recv_timeout(Duration::from_millis(300));
        }));
        let delivery = |(_, changed, seen): (_, Vec<ChildView>, _)| {
            (
                changed,
                ChildrenDelivery {
                    parent_pane_id: "pane-p".into(),
                    seen,
                    close: Vec::new(),
                },
            )
        };
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| e.sample_children("pane-p"));
            sampled_rx.recv().unwrap();
            let mut d = e.store.get_dispatch("dsp-l").unwrap().unwrap();
            d.status = DispatchStatus::Done;
            e.store.upsert_dispatch(&d, None).unwrap();
            let b = scope.spawn(|| {
                let b = e.sample_children("pane-p");
                let _ = b_done_tx.send(());
                b
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        let (a_changed, a_delivery) = delivery(a);
        let (b_changed, b_delivery) = delivery(b);
        assert!(a_changed[0].blocked.is_some() && !a_changed[0].done);
        assert!(b_changed[0].done);

        e.on_children_delivered(b_delivery);
        e.on_children_delivered(a_delivery);
        let (_, again, _) = e.sample_children("pane-p");
        assert!(
            again.is_empty(),
            "a confirmed Done is not replaced by an older snapshot: {again:?}"
        );
    }

    #[tokio::test]
    async fn await_children_any_wakes_on_blocked_and_done_once_each() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        let spawn = PaneSpawn {
            launch_dispatch_id: Some("dsp-l".into()),
            ..child_of("pane-p", &node)
        };
        e.store
            .upsert_pane(&PaneRecord {
                runtime: RuntimeKind::ClaudeCode,
                ..pane("pane-c", "local", PaneStatus::Running, Some(spawn))
            })
            .unwrap();
        e.store
            .upsert_dispatch(&running_dispatch("dsp-l", "pane-c", "pane-p"), Some("x"))
            .unwrap();

        let waiter = {
            let e = Arc::clone(&e);
            tokio::spawn(async move { e.await_children("pane-p", false, Some(10)).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = e.update_local_pane("pane-c", |p| {
            p.status = PaneStatus::NeedsApproval;
            p.active_tool = Some("bash".into());
            true
        });
        let res = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("blocked child wakes the waiter")
            .unwrap();
        assert!(!res.timed_out);
        assert_eq!(
            res.children[0].blocked.as_deref(),
            Some("needs_approval: bash")
        );
        assert_eq!(
            e.store
                .get_dispatch("dsp-l")
                .unwrap()
                .unwrap()
                .blocked_reason
                .as_deref(),
            Some("needs_approval: bash")
        );

        // An answer that never reached the parent is returned again; once delivered it is not.
        drop(res);
        let redo = e.await_children("pane-p", false, Some(1)).await;
        assert!(!redo.timed_out, "an undelivered change is not marked seen");
        assert_eq!(
            redo.children[0].blocked.as_deref(),
            Some("needs_approval: bash")
        );
        e.on_children_delivered(redo.delivery);
        let again = e.await_children("pane-p", false, Some(1)).await;
        assert!(again.timed_out);

        // Approval granted clears the reason.
        let _ = e.update_local_pane("pane-c", |p| {
            p.status = PaneStatus::Running;
            true
        });
        assert!(
            eventually(|| e
                .store
                .get_dispatch("dsp-l")
                .unwrap()
                .unwrap()
                .blocked_reason
                .is_none())
            .await
        );

        let mut d = e.store.get_dispatch("dsp-l").unwrap().unwrap();
        d.status = DispatchStatus::Done;
        e.store.upsert_dispatch(&d, None).unwrap();
        let done = e.await_children("pane-p", false, Some(2)).await;
        assert!(!done.timed_out);
        assert!(done.children[0].done);
        e.on_children_delivered(done.delivery);
        let again = e.await_children("pane-p", false, Some(1)).await;
        assert!(again.timed_out, "a completion is reported once");
    }

    #[tokio::test]
    async fn await_dispatch_wakes_when_target_becomes_blocked() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        let spawn = PaneSpawn {
            launch_dispatch_id: Some("dsp-a".into()),
            ..child_of("pane-p", &node)
        };
        e.store
            .upsert_pane(&pane("pane-c", "local", PaneStatus::Running, Some(spawn)))
            .unwrap();

        e.store
            .upsert_dispatch(&running_dispatch("dsp-a", "pane-c", "pane-p"), Some("x"))
            .unwrap();
        let waiter = {
            let e = Arc::clone(&e);
            tokio::spawn(async move {
                e.handle_await_dispatch(vec!["dsp-a".into()], Some(10))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = e.update_local_pane("pane-c", |p| {
            p.status = PaneStatus::WaitingCredential;
            true
        });
        let resp = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("blocked dispatch wakes AwaitDispatch")
            .unwrap();
        match resp {
            ClientResponse::AwaitDispatchResult {
                dispatches,
                timed_out,
            } => {
                assert!(!timed_out);
                assert_eq!(
                    dispatches[0].blocked_reason.as_deref(),
                    Some("waiting_credential")
                );
                assert_eq!(dispatches[0].status, DispatchStatus::Running);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_children_recursive_walks_the_subtree() {
        let (_d, e) = engine().await;
        let node = e.node_id.clone();
        e.store
            .upsert_pane(&pane("pane-p", "local", PaneStatus::Running, None))
            .unwrap();
        e.store
            .upsert_pane(&pane(
                "pane-c",
                "local",
                PaneStatus::Running,
                Some(child_of("pane-p", &node)),
            ))
            .unwrap();
        let grand = PaneSpawn {
            depth: 2,
            ..child_of("pane-c", &node)
        };
        e.store
            .upsert_pane(&pane("pane-g", "local", PaneStatus::Running, Some(grand)))
            .unwrap();
        let direct = e.list_delegated_children("pane-p", false);
        assert_eq!(direct.len(), 1);
        let mut all: Vec<_> = e
            .list_delegated_children("pane-p", true)
            .into_iter()
            .map(|v| (v.pane_id, v.depth))
            .collect();
        all.sort();
        assert_eq!(all, vec![("pane-c".into(), 1), ("pane-g".into(), 2)]);
    }
}
