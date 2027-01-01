//! Owner-side pane retirement: a confirmed close or normal exit removes the pane record (and an
//! emptied workspace) and replicates `pane_deleted` / `workspace_deleted` tombstones over L3.
//!
//! Crash consistency uses machine-local `meta` markers (never replicated):
//! - `retire_pending:<pane_id>` is written *before* a confirmed ending is persisted (explicit
//!   close, or a runner-confirmed exit code 0) and removed by the same transaction that retires
//!   the record, so a daemon stopped in between resumes the retirement on startup.
//! - `runner_terminate_pending:<pane_id>` is written by that transaction and removed once the
//!   retired pane's runner is terminated (or proven gone), so a failed `Terminate` is retried.
//!   `CreatePane` writes it before spawning a runner and clears it once the pane record is
//!   committed, so a runner orphaned by a daemon stop (or a rejected commit) is reclaimed.
//! - `workspace_retire_pending:<ws_id>` is written when an emptied workspace's deletion is
//!   deferred by an in-flight `CreatePane`, and removed with that deletion, so it is re-judged
//!   on startup.
//!
//! Records without a marker (historical `Completed` / `Failed` panes) are never bulk-retired.

use crate::*;
use tmate_protocol::connect_runner_stream;

pub(crate) const RETIRE_PENDING_PREFIX: &str = "retire_pending:";
pub(crate) const RUNNER_TERMINATE_PREFIX: &str = "runner_terminate_pending:";
pub(crate) const WORKSPACE_RETIRE_PREFIX: &str = "workspace_retire_pending:";
const SELF_EVOLVE_WS_PREFIX: &str = "self_evolve_ws:";
/// Set once legacy (pre-marker) Self-Evolve workspaces were classified and marked.
const SELF_EVOLVE_BACKFILL_KEY: &str = "self_evolve_ws_backfilled";
/// Upper bound for one runner IPC call made while terminating, so a hung runner cannot stall
/// startup recovery or a close.
const RUNNER_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// A runner spawned by `CreatePane` may not listen yet: within this window after the spawn, a
/// missing endpoint is not proof that it exited.
const SPAWN_STARTUP_GRACE_MS: i64 = 30_000;
/// While the spawned process is still alive (pid known), keep waiting for it to listen up to
/// this age; beyond it the pid may have been reused.
const SPAWN_PID_WAIT_MAX_MS: i64 = 120_000;
/// Retry interval while a spawned runner may still be starting.
const SPAWN_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Value of a `runner_terminate_pending` marker: a plain endpoint (a retired or closed pane's
/// runner), or JSON written by `CreatePane` before spawning, which also records when the
/// runner was started, the workspace it was started for (so an explicit workspace deletion
/// finds it even when no pane record was ever committed) and, once known, its process id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminateMarker {
    pub(crate) endpoint: String,
    spawned_at_ms: Option<i64>,
    pid: Option<u32>,
    workspace_id: Option<String>,
}

impl TerminateMarker {
    pub(crate) fn parse(raw: &str) -> Self {
        if raw.starts_with('{')
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(raw)
            && let Some(endpoint) = value.get("endpoint").and_then(|e| e.as_str())
        {
            return Self {
                endpoint: endpoint.to_string(),
                spawned_at_ms: value.get("spawned_at_ms").and_then(|v| v.as_i64()),
                pid: value
                    .get("pid")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u32::try_from(p).ok()),
                workspace_id: value
                    .get("workspace_id")
                    .and_then(|v| v.as_str())
                    .filter(|w| !w.is_empty())
                    .map(ToOwned::to_owned),
            };
        }
        Self {
            endpoint: raw.to_string(),
            spawned_at_ms: None,
            pid: None,
            workspace_id: None,
        }
    }

    fn spawn_value(
        endpoint: &str,
        spawned_at_ms: i64,
        pid: Option<u32>,
        workspace_id: Option<&str>,
    ) -> String {
        serde_json::json!({
            "endpoint": endpoint,
            "spawned_at_ms": spawned_at_ms,
            "pid": pid,
            "workspace_id": workspace_id,
        })
        .to_string()
    }

    /// Remaining `(startup grace, live-pid wait)` for a spawn marker at `now_ms`; zero for a
    /// plain marker. A spawn time in the future (clock moved back) counts as just spawned.
    fn startup_waits(&self, now_ms: i64) -> (std::time::Duration, std::time::Duration) {
        let Some(at) = self.spawned_at_ms else {
            return (std::time::Duration::ZERO, std::time::Duration::ZERO);
        };
        let age = now_ms.saturating_sub(at).max(0);
        let left = |limit: i64| {
            std::time::Duration::from_millis(u64::try_from(limit.saturating_sub(age)).unwrap_or(0))
        };
        (left(SPAWN_STARTUP_GRACE_MS), left(SPAWN_PID_WAIT_MAX_MS))
    }
}

/// Why a pane is being retired. Only confirmed endings qualify: a lost runner, crash, or failed
/// restore keeps its record (it is restored or stays visible as `Failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetireReason {
    /// Explicit user close (`StopPane`).
    Closed,
    /// The runner confirmed the pane's process exited with code 0.
    Exited,
}

impl RetireReason {
    fn as_str(self) -> &'static str {
        match self {
            RetireReason::Closed => "closed",
            RetireReason::Exited => "exited",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "closed" => Some(RetireReason::Closed),
            "exited" => Some(RetireReason::Exited),
            _ => None,
        }
    }
}

/// In-flight `CreatePane` calls per workspace: an emptied workspace is not deleted while a
/// pane is being created in it; the deferred cleanup runs when the last create finishes.
/// `deleting` fences new creates while the workspace is being deleted explicitly.
#[derive(Debug, Default)]
pub(crate) struct PendingPaneCreates {
    count: usize,
    cleanup_deferred: bool,
    deleting: bool,
    /// Normalized working directories of the in-flight creates (one entry per reservation
    /// that named one): a Self-Evolve deletion treats them like live panes.
    paths: Vec<String>,
}

/// Result of [`TmatedEngine::try_retire_local_pane`].
#[derive(Debug)]
pub(crate) enum RetireOutcome {
    /// The record was removed; the runner endpoint to terminate (if any).
    Retired(Option<String>),
    /// A Self-Evolve pane: its record is kept by design. Carries the endpoint of a closed
    /// pane's runner still to terminate (recorded durably as `runner_terminate_pending`); an
    /// exited pane keeps its runner bound to the kept record.
    Kept(Option<String>),
    /// Not retirable (missing, live, or not owned here); nothing was written.
    Skipped,
}

/// Held by an explicit workspace deletion: `CreatePane` cannot reserve the workspace meanwhile.
pub(crate) struct WorkspaceDeleteFence<'a> {
    engine: &'a TmatedEngine,
    workspace_id: String,
}

impl Drop for WorkspaceDeleteFence<'_> {
    fn drop(&mut self) {
        let mut pending = self
            .engine
            .pending_pane_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = pending.get_mut(&self.workspace_id) {
            entry.deleting = false;
            if entry.count == 0 && !entry.cleanup_deferred {
                pending.remove(&self.workspace_id);
            }
        }
    }
}

/// Result of [`TmatedEngine::delete_fenced_workspace`].
#[derive(Debug)]
pub(crate) enum FencedDelete {
    /// Deleted with its panes; `(pane_id, runner endpoint)` pairs whose runners must still be
    /// terminated (each recorded durably as `runner_terminate_pending`).
    Deleted(Vec<(String, String)>),
    /// Live panes (to stop first) or in-flight creates remain; nothing was written.
    Busy(Vec<String>),
    /// `(pane_id, endpoint)` runners with an unconfirmed termination intent
    /// (`runner_terminate_pending` / `retire_pending`) remain; terminate them first. Nothing
    /// was written.
    RunnersPending(Vec<(String, String)>),
}

/// Held by `CreatePane` from workspace resolution until the new pane record is committed (or
/// creation fails). Dropping it releases the reservation.
pub(crate) struct PaneCreateReservation<'a> {
    engine: &'a TmatedEngine,
    workspace_id: String,
    path: Option<String>,
}

impl Drop for PaneCreateReservation<'_> {
    fn drop(&mut self) {
        self.engine
            .release_pane_create(&self.workspace_id, self.path.as_deref());
    }
}

fn retire_pending_key(pane_id: &str) -> String {
    format!("{RETIRE_PENDING_PREFIX}{pane_id}")
}

pub(crate) fn terminate_pending_key(pane_id: &str) -> String {
    format!("{RUNNER_TERMINATE_PREFIX}{pane_id}")
}

fn workspace_retire_key(workspace_id: &str) -> String {
    format!("{WORKSPACE_RETIRE_PREFIX}{workspace_id}")
}

/// Outcome of one runner `Terminate` attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminateAttempt {
    /// The runner acknowledged `Terminate` with `Ok`.
    Delivered,
    /// No runner is listening at the endpoint.
    Gone,
    /// Reachable (or unknown) but no valid acknowledgement within the timeout.
    Failed,
}

fn runner_endpoint_is_gone(err: &tmate_protocol::ProtocolError) -> bool {
    matches!(
        err,
        tmate_protocol::ProtocolError::Io(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
    )
}

async fn try_terminate_runner(endpoint: &str) -> TerminateAttempt {
    let call = async {
        let mut stream = match connect_runner_stream(endpoint).await {
            Ok(s) => s,
            Err(e) if runner_endpoint_is_gone(&e) => return TerminateAttempt::Gone,
            Err(_) => return TerminateAttempt::Failed,
        };
        if write_frame(&mut stream, &RunnerRequest::Terminate)
            .await
            .is_err()
        {
            return TerminateAttempt::Failed;
        }
        match read_frame::<_, RunnerResponse>(&mut stream).await {
            Ok(RunnerResponse::Ok) => TerminateAttempt::Delivered,
            _ => TerminateAttempt::Failed,
        }
    };
    tokio::time::timeout(RUNNER_CALL_TIMEOUT, call)
        .await
        .unwrap_or(TerminateAttempt::Failed)
}

fn normalize_path_for_compare(path: &str) -> String {
    let resolved = resolve_path_aliases(std::path::Path::new(path));
    let mut out = resolved
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    if let Some(rest) = out.strip_prefix("//?/UNC/") {
        out = format!("//{rest}");
    } else if let Some(rest) = out.strip_prefix("//?/") {
        out = rest.to_string();
    }
    if cfg!(windows) {
        out = out.to_ascii_lowercase();
    }
    out
}

/// The real path `path` names: the deepest existing ancestor is canonicalized (resolving
/// `..`, symlinks and NTFS junctions), and the missing remainder is appended with `.` / `..`
/// applied lexically. Aliases of one directory therefore compare equal.
fn resolve_path_aliases(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    // Relative paths are anchored at tmated's cwd — the same base CreatePane resolves them
    // against — so they can never slip past an absolute fence.
    let absolute;
    let path = if path.is_absolute() {
        path
    } else {
        match std::path::absolute(path) {
            Ok(p) => {
                absolute = p;
                absolute.as_path()
            }
            Err(_) => return lexically_clean(path),
        }
    };
    let comps: Vec<Component<'_>> = path.components().collect();
    for split in (1..=comps.len()).rev() {
        let prefix: std::path::PathBuf = comps[..split].iter().collect();
        let Ok(mut out) = std::fs::canonicalize(&prefix) else {
            continue;
        };
        for c in &comps[split..] {
            match c {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        return out;
    }
    lexically_clean(path)
}
fn lexically_clean(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether normalized `path` is `target` or lies inside it.
fn path_is_within(path: &str, target: &str) -> bool {
    !path.is_empty() && (path == target || path.starts_with(&format!("{target}/")))
}

/// Held by a Self-Evolve deletion from its conflict check until the worktree is removed: no pane
/// may be created and no workspace scanned inside the target path meanwhile.
pub(crate) struct SelfEvolvePathDeleteLock<'a> {
    engine: &'a TmatedEngine,
    target: String,
}

impl Drop for SelfEvolvePathDeleteLock<'_> {
    fn drop(&mut self) {
        let mut paths = self
            .engine
            .self_evolve_deleting_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = paths.iter().position(|p| p == &self.target) {
            paths.remove(pos);
        }
    }
}

impl TmatedEngine {
    /// Record that `workspace_id` was created by the Self-Evolve flow, with its stable
    /// `branch`, `worktree_path` and the `(repo_root, repo_id, worktree_id)` identity of the
    /// repository the worktree was added to and of the worktree instance itself.
    /// The marker is keyed by the stable `ws-*` id, so renames and `cd` never change the
    /// classification or the deletion target.
    pub(crate) fn mark_self_evolve_workspace(
        &self,
        workspace_id: &str,
        branch: &str,
        worktree_path: &str,
        repo: Option<(&str, &str, &str)>,
    ) -> Result<(), tmate_storage::StorageError> {
        if workspace_id.is_empty() {
            return Ok(());
        }
        let mut value = serde_json::json!({ "branch": branch, "worktree_path": worktree_path });
        if let Some((root, id, wt_id)) = repo.filter(|(r, _, _)| !r.trim().is_empty()) {
            value["repo_root"] = serde_json::Value::from(root);
            value["repo_id"] = serde_json::Value::from(id);
            value["worktree_id"] = serde_json::Value::from(wt_id);
        }
        self.store.set_meta(
            &format!("{SELF_EVOLVE_WS_PREFIX}{workspace_id}"),
            &value.to_string(),
        )
    }

    /// `(repo_root, repo_id, worktree_id)` recorded at launch for a Self-Evolve workspace (ids
    /// empty when unrecorded); `None` without a root. Git cleanup only ever runs in this
    /// repository, on this worktree instance.
    pub(crate) fn self_evolve_repo(&self, workspace_id: &str) -> Option<(String, String, String)> {
        let raw = self
            .store
            .get_meta(&format!("{SELF_EVOLVE_WS_PREFIX}{workspace_id}"))
            .ok()
            .flatten()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let root = value.get("repo_root")?.as_str()?.trim();
        let field = |key: &str| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        (!root.is_empty()).then(|| (root.to_string(), field("repo_id"), field("worktree_id")))
    }

    /// Persisted `(branch, worktree_path)` of a Self-Evolve workspace; `None` for unmarked
    /// workspaces or markers without metadata.
    pub(crate) fn self_evolve_metadata(&self, workspace_id: &str) -> Option<(String, String)> {
        let raw = self
            .store
            .get_meta(&format!("{SELF_EVOLVE_WS_PREFIX}{workspace_id}"))
            .ok()
            .flatten()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let branch = value.get("branch")?.as_str()?.trim();
        let worktree = value.get("worktree_path")?.as_str()?.trim();
        (!branch.is_empty() && !worktree.is_empty())
            .then(|| (branch.to_string(), worktree.to_string()))
    }

    /// Whether `ws` is an isolated Self-Evolve workspace (never auto-retired), by its id
    /// marker only. Pre-marker workspaces are classified once by
    /// [`Self::backfill_legacy_self_evolve_markers`] at startup.
    pub(crate) fn is_self_evolve_workspace(&self, ws: &tmate_domain::WorkspaceRecord) -> bool {
        self.is_self_evolve_workspace_id(&ws.id)
    }

    /// Bundled-skill tiers for a pane launched in `workspace_id`: Self-Evolve workspaces also
    /// receive Tier 2 self-improve skills (`docs/design/SKILLS_DISTRIBUTION.md`).
    pub(crate) fn skill_scope_for_workspace(
        &self,
        workspace_id: &str,
    ) -> tmate_agent_adapters::SkillScope {
        if self.is_self_evolve_workspace_id(workspace_id) {
            tmate_agent_adapters::SkillScope::SelfImprove
        } else {
            tmate_agent_adapters::SkillScope::Standard
        }
    }

    /// [`Self::is_self_evolve_workspace`] keyed by the stable `ws-*` id alone.
    pub(crate) fn is_self_evolve_workspace_id(&self, workspace_id: &str) -> bool {
        !workspace_id.is_empty()
            && self
                .store
                .get_meta(&format!("{SELF_EVOLVE_WS_PREFIX}{workspace_id}"))
                .ok()
                .flatten()
                .is_some()
    }

    /// Pre-marker heuristic: Self-Evolve created its workspaces with an explicit (pinned) name
    /// `self-evolve-<slug>` rooted at its worktree `<data_dir>/self-evolve-worktrees/tmate--<slug>`.
    /// A pinned name survives `cd` and a rename keeps the name pinned. A root inside the
    /// worktrees dir identifies the instance; a name alone only when its worktree still
    /// exists, so an ordinary pinned workspace with that name is not marked. Returns the slug.
    /// This only classifies for display (never auto-retired); it never authorizes a deletion.
    fn legacy_self_evolve_slug(&self, ws: &tmate_domain::WorkspaceRecord) -> Option<String> {
        if !ws.name_pinned {
            return None;
        }
        let worktrees_dir = self.config.data_dir.join("self-evolve-worktrees");
        let worktrees = normalize_path_for_compare(&worktrees_dir.to_string_lossy());
        let root = normalize_path_for_compare(&ws.root_path);
        if let Some(rest) = root.strip_prefix(&format!("{worktrees}/"))
            && let Some(dir) = rest.split('/').next()
            && let Some(slug) = dir.strip_prefix("tmate--")
            && !slug.is_empty()
        {
            return Some(slug.to_string());
        }
        let slug = ws.name.strip_prefix("self-evolve-")?;
        (!slug.is_empty() && worktrees_dir.join(format!("tmate--{slug}")).is_dir())
            .then(|| slug.to_string())
    }

    /// Why deleting `branch` / `worktree_path` for `workspace_id` could hit another
    /// workspace's work: another workspace claims the same branch or worktree, sits inside that
    /// worktree, or has a live pane whose current directory is inside it. `None` when
    /// `workspace_id` is its unique owner.
    pub(crate) fn self_evolve_target_conflict(
        &self,
        workspace_id: &str,
        branch: &str,
        worktree_path: &str,
    ) -> Result<Option<String>, tmate_storage::StorageError> {
        let target = normalize_path_for_compare(worktree_path);
        for o in self.store.list_workspaces()? {
            if o.id == workspace_id {
                continue;
            }
            if let Some((b, w)) = self.self_evolve_metadata(&o.id)
                && (b == branch || normalize_path_for_compare(&w) == target)
            {
                return Ok(Some(format!(
                    "workspace {} also owns branch '{b}' / worktree {w}",
                    o.id
                )));
            }
            if path_is_within(&normalize_path_for_compare(&o.root_path), &target) {
                return Ok(Some(format!(
                    "workspace {} is open inside worktree {worktree_path}",
                    o.id
                )));
            }
        }
        {
            // Creates reserved (under the pane write lock) but not yet committed: the pane
            // record would land after this check, so they count like live panes.
            let pending = self
                .pending_pane_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (ws_id, entry) in pending.iter() {
                if ws_id == workspace_id {
                    continue;
                }
                if entry.paths.iter().any(|p| path_is_within(p, &target)) {
                    return Ok(Some(format!(
                        "a pane of workspace {ws_id} is being created inside worktree {worktree_path}"
                    )));
                }
            }
        }
        for p in self.store.list_panes()? {
            if p.workspace_id == workspace_id
                || !p.status.is_live()
                || !self.is_local_server_id(&p.server_id)
            {
                continue;
            }
            if path_is_within(&normalize_path_for_compare(&p.working_dir), &target) {
                return Ok(Some(format!(
                    "pane {} of workspace {} is working inside worktree {worktree_path}",
                    p.id, p.workspace_id
                )));
            }
        }
        Ok(None)
    }

    /// Check `workspace_id`'s deletion target for conflicts and, when it is free, lock its path
    /// against new panes and workspaces until the returned guard drops. `Err` carries the
    /// conflict; nothing is locked then.
    pub(crate) fn lock_self_evolve_target(
        &self,
        workspace_id: &str,
        branch: &str,
        worktree_path: &str,
    ) -> Result<Result<SelfEvolvePathDeleteLock<'_>, String>, tmate_storage::StorageError> {
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let target = normalize_path_for_compare(worktree_path);
        {
            let paths = self
                .self_evolve_deleting_paths
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if paths.iter().any(|p| p == &target) {
                return Ok(Err(format!(
                    "worktree {worktree_path} is already being deleted"
                )));
            }
        }
        if let Some(conflict) =
            self.self_evolve_target_conflict(workspace_id, branch, worktree_path)?
        {
            return Ok(Err(conflict));
        }
        self.self_evolve_deleting_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(target.clone());
        Ok(Ok(SelfEvolvePathDeleteLock {
            engine: self,
            target,
        }))
    }

    /// Re-check a locked deletion target right before anything is removed, under the pane write
    /// lock (a pane of another workspace may have `cd`-ed into it since the lock was taken).
    pub(crate) fn recheck_locked_self_evolve_target(
        &self,
        workspace_id: &str,
        branch: &str,
        worktree_path: &str,
    ) -> Result<Option<String>, tmate_storage::StorageError> {
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.self_evolve_target_conflict(workspace_id, branch, worktree_path)
    }

    /// Whether `path` lies inside a worktree a Self-Evolve deletion is removing.
    pub(crate) fn path_is_being_deleted(&self, path: &str) -> bool {
        self.normalized_path_is_being_deleted(&normalize_path_for_compare(path))
    }

    fn normalized_path_is_being_deleted(&self, path: &str) -> bool {
        self.self_evolve_deleting_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|target| path_is_within(path, target))
    }

    /// Startup, once per data dir: classify pre-marker Self-Evolve workspaces by id before any
    /// rename or `cd` after the upgrade can hide them. A legacy workspace is only classified
    /// (kept, never auto-retired); no branch or worktree is ever inferred for it, because its
    /// current name or root cannot prove historical ownership (an ordinary workspace may sit in
    /// a renamed-away instance's directory), so it is never deletable through the Self-Evolve
    /// flow — not even once its directory is gone: the `{}` marker written here is a display
    /// classification, never the deletion authorization that only launch records (branch +
    /// worktree metadata) carry. The done bit is written only once every marker was persisted,
    /// so a failed write is retried on the next startup. Later workspaces are marked with
    /// metadata at launch.
    pub(crate) fn backfill_legacy_self_evolve_markers(&self) {
        if self
            .store
            .get_meta(SELF_EVOLVE_BACKFILL_KEY)
            .ok()
            .flatten()
            .is_some()
        {
            return;
        }
        let Ok(workspaces) = self.store.list_workspaces() else {
            return;
        };
        let mut all_marked = true;
        for ws in &workspaces {
            if !self.is_local_server_id(&ws.primary_server_id) || self.is_self_evolve_workspace(ws)
            {
                continue;
            }
            if self.legacy_self_evolve_slug(ws).is_none() {
                continue;
            }
            if let Err(e) = self
                .store
                .set_meta(&format!("{SELF_EVOLVE_WS_PREFIX}{}", ws.id), "{}")
            {
                tracing::warn!(workspace_id = %ws.id, error = %e, "failed to mark legacy Self-Evolve workspace");
                all_marked = false;
            }
        }
        if all_marked {
            let _ = self.store.set_meta(SELF_EVOLVE_BACKFILL_KEY, "1");
        }
    }

    /// Reserve `workspace_id` for a pane being created in `working_dir`. `Ok(None)` if the
    /// workspace no longer exists (it was retired after it was resolved); atomically refused
    /// (`Err`) while that directory lies inside a worktree being deleted.
    pub(crate) fn reserve_pane_create_at(
        &self,
        workspace_id: &str,
        working_dir: Option<&str>,
    ) -> Result<Option<PaneCreateReservation<'_>>, String> {
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = working_dir.map(normalize_path_for_compare);
        if let (Some(dir), Some(path)) = (working_dir, path.as_deref())
            && self.normalized_path_is_being_deleted(path)
        {
            return Err(format!("{dir} is inside a worktree being deleted"));
        }
        if !matches!(self.store.get_workspace(workspace_id), Ok(Some(_))) {
            return Ok(None);
        }
        {
            let mut pending = self
                .pending_pane_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = pending.entry(workspace_id.to_string()).or_default();
            if entry.deleting {
                return Ok(None);
            }
            entry.count += 1;
            if let Some(path) = &path {
                entry.paths.push(path.clone());
            }
        }
        Ok(Some(PaneCreateReservation {
            engine: self,
            workspace_id: workspace_id.to_string(),
            path,
        }))
    }

    fn release_pane_create(&self, workspace_id: &str, path: Option<&str>) {
        let closed = {
            let _guard = self
                .pane_write_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            {
                let mut pending = self
                    .pending_pane_creates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let Some(entry) = pending.get_mut(workspace_id) else {
                    return;
                };
                if let Some(path) = path
                    && let Some(pos) = entry.paths.iter().position(|p| p == path)
                {
                    entry.paths.remove(pos);
                }
                entry.count = entry.count.saturating_sub(1);
                if entry.count > 0 {
                    return;
                }
                if !entry.cleanup_deferred {
                    if !entry.deleting {
                        pending.remove(workspace_id);
                    }
                    return;
                }
            }
            // Storage first: the in-memory intent is dropped only once the durable
            // `workspace_retire_pending` marker is resolved with the deletion.
            match self.store.delete_workspace_if_empty(
                &self.node_id,
                workspace_id,
                &[workspace_retire_key(workspace_id)],
            ) {
                Ok(closed) => {
                    let mut pending = self
                        .pending_pane_creates
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = pending.get_mut(workspace_id) {
                        entry.cleanup_deferred = false;
                        if entry.count == 0 && !entry.deleting {
                            pending.remove(workspace_id);
                        }
                    }
                    closed
                }
                Err(e) => {
                    // The durable marker stays; startup re-judges the workspace.
                    tracing::warn!(workspace_id, error = %e, "failed to delete emptied workspace");
                    None
                }
            }
        };
        if let Some(ws) = closed {
            self.emit_workspace_closed(&ws);
        }
    }

    /// Fence `workspace_id` against new `CreatePane` reservations for an explicit deletion.
    /// `None` if another deletion already holds it.
    pub(crate) fn begin_workspace_delete(
        &self,
        workspace_id: &str,
    ) -> Option<WorkspaceDeleteFence<'_>> {
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut pending = self
            .pending_pane_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(workspace_id.to_string()).or_default();
        if entry.deleting {
            return None;
        }
        entry.deleting = true;
        Some(WorkspaceDeleteFence {
            engine: self,
            workspace_id: workspace_id.to_string(),
        })
    }

    fn pending_pane_create_count(&self, workspace_id: &str) -> usize {
        self.pending_pane_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(workspace_id)
            .map_or(0, |e| e.count)
    }

    /// Wait (bounded) until creates that reserved `workspace_id` before it was fenced finish.
    pub(crate) async fn wait_pane_creates_drained(
        &self,
        workspace_id: &str,
        timeout: std::time::Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while self.pending_pane_create_count(workspace_id) > 0 {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        true
    }

    /// Final step of an explicit (fenced) workspace deletion, under the pane write lock: if no
    /// pane is live and no create is in flight, delete the workspace with all its panes and a
    /// `workspace_deleted` tombstone, durably recording every runner still bound to a deleted
    /// pane for termination. Otherwise report the live panes to stop first.
    pub(crate) fn delete_fenced_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<FencedDelete, tmate_storage::StorageError> {
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let panes: Vec<PaneRecord> = self
            .store
            .list_panes()?
            .into_iter()
            .filter(|p| p.workspace_id == workspace_id)
            .collect();
        let live: Vec<String> = panes
            .iter()
            .filter(|p| p.status.is_live())
            .map(|p| p.id.clone())
            .collect();
        if !live.is_empty() || self.pending_pane_create_count(workspace_id) > 0 {
            return Ok(FencedDelete::Busy(live));
        }
        // A runner whose termination is still pending is never forgotten with its record: the
        // caller confirms it gone first. That includes runners started for this workspace whose
        // pane record was never committed (a failed or timed-out create).
        let mut unconfirmed: Vec<(String, String)> = Vec::new();
        for p in &panes {
            if let Some(marker) = self.terminate_marker(&p.id) {
                unconfirmed.push((p.id.clone(), marker.endpoint));
            }
        }
        for entry in self.workspace_spawn_markers(workspace_id)? {
            if !unconfirmed.contains(&entry) {
                unconfirmed.push(entry);
            }
        }
        if !unconfirmed.is_empty() {
            return Ok(FencedDelete::RunnersPending(unconfirmed));
        }
        // A pending retirement's runner was confirmed gone by the caller before this final
        // step; it is still terminated (best effort) after the delete, and the marker is
        // dropped only once the record it resumes is gone.
        let mut runners: Vec<(String, String)> = Vec::new();
        let mut retire_keys: Vec<(String, Option<String>)> = Vec::new();
        let mut updates: Vec<(String, Option<String>)> = Vec::new();
        for p in &panes {
            let retire = self.retire_pending(&p.id);
            if retire.is_some() {
                retire_keys.push((retire_pending_key(&p.id), None));
            }
            let retire_endpoint = retire.and_then(|(_, endpoint)| endpoint);
            if let Some(endpoint) = p.runner_socket.clone().or_else(|| retire_endpoint.clone()) {
                updates.push((terminate_pending_key(&p.id), Some(endpoint.clone())));
                runners.push((p.id.clone(), endpoint));
            }
            if let Some(endpoint) = retire_endpoint
                && !runners.contains(&(p.id.clone(), endpoint.clone()))
            {
                runners.push((p.id.clone(), endpoint));
            }
        }
        self.store.apply_meta_updates(&updates)?;
        self.delete_local_workspace_and_panes(workspace_id)?;
        let _ = self.store.apply_meta_updates(&retire_keys);
        let _ = self.store.delete_meta(&workspace_retire_key(workspace_id));
        let _ = self
            .store
            .delete_meta(&format!("{SELF_EVOLVE_WS_PREFIX}{workspace_id}"));
        Ok(FencedDelete::Deleted(runners))
    }

    /// Every `(pane_id, endpoint)` runner of `workspace_id` that may still be alive: bound to a
    /// record, recorded in a `runner_terminate_pending` / `retire_pending` marker, or started
    /// for the workspace without a committed record.
    pub(crate) fn workspace_runner_endpoints(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<(String, String)>, tmate_storage::StorageError> {
        let mut out: Vec<(String, String)> = Vec::new();
        for p in self
            .store
            .list_panes()?
            .into_iter()
            .filter(|p| p.workspace_id == workspace_id)
        {
            let candidates = [
                p.runner_socket.clone(),
                self.terminate_marker(&p.id).map(|m| m.endpoint),
                self.retire_pending(&p.id)
                    .and_then(|(_, endpoint)| endpoint),
            ];
            for endpoint in candidates.into_iter().flatten() {
                let entry = (p.id.clone(), endpoint);
                if !out.contains(&entry) {
                    out.push(entry);
                }
            }
        }
        for entry in self.workspace_spawn_markers(workspace_id)? {
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
        Ok(out)
    }

    /// The `runner_terminate_pending` marker of `pane_id`, if any.
    pub(crate) fn terminate_marker(&self, pane_id: &str) -> Option<TerminateMarker> {
        self.store
            .get_meta(&terminate_pending_key(pane_id))
            .ok()
            .flatten()
            .map(|raw| TerminateMarker::parse(&raw))
    }

    /// After `endpoint` was confirmed terminated: drop the terminate intent if it still points
    /// at it (compare-and-delete). A `retire_pending` marker is left alone: it is removed only
    /// by the transaction that actually retires the record.
    pub(crate) fn clear_terminated_runner_markers(&self, pane_id: &str, endpoint: &str) {
        let key = terminate_pending_key(pane_id);
        if let Ok(Some(raw)) = self.store.get_meta(&key)
            && TerminateMarker::parse(&raw).endpoint == endpoint
        {
            let _ = self.store.delete_meta_if_value(&key, &raw);
        }
    }

    /// Every `runner_terminate_pending` marker recorded for a runner started for
    /// `workspace_id`, whether or not its pane record was ever committed.
    fn workspace_spawn_markers(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<(String, String)>, tmate_storage::StorageError> {
        Ok(self
            .store
            .list_meta_with_prefix(RUNNER_TERMINATE_PREFIX)?
            .into_iter()
            .filter_map(|(key, raw)| {
                let marker = TerminateMarker::parse(&raw);
                (marker.workspace_id.as_deref() == Some(workspace_id)).then(|| {
                    (
                        key[RUNNER_TERMINATE_PREFIX.len()..].to_string(),
                        marker.endpoint,
                    )
                })
            })
            .collect())
    }

    /// Durably record that `CreatePane` (or a restore) is about to start a runner at
    /// `endpoint` for `pane_id` in `workspace_id`, with the spawn time; cleared once the pane
    /// record commits that runner. Returns the recorded spawn time.
    pub(crate) fn mark_runner_spawn_pending(
        &self,
        pane_id: &str,
        endpoint: &str,
        workspace_id: &str,
    ) -> Result<i64, tmate_storage::StorageError> {
        let spawned_at_ms = Utc::now().timestamp_millis();
        let workspace_id = (!workspace_id.is_empty()).then_some(workspace_id);
        self.store.set_meta(
            &terminate_pending_key(pane_id),
            &TerminateMarker::spawn_value(endpoint, spawned_at_ms, None, workspace_id),
        )?;
        Ok(spawned_at_ms)
    }

    /// Add the spawned runner's process id to its spawn marker (best effort: without it the
    /// startup grace alone bounds the wait).
    pub(crate) fn record_runner_spawn_pid(
        &self,
        pane_id: &str,
        endpoint: &str,
        spawned_at_ms: i64,
        pid: u32,
    ) {
        let key = terminate_pending_key(pane_id);
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(marker) = self.terminate_marker(pane_id)
            && marker.endpoint == endpoint
            && marker.spawned_at_ms == Some(spawned_at_ms)
        {
            let _ = self.store.set_meta(
                &key,
                &TerminateMarker::spawn_value(
                    endpoint,
                    spawned_at_ms,
                    Some(pid),
                    marker.workspace_id.as_deref(),
                ),
            );
        }
    }

    pub(crate) fn clear_runner_terminate_pending(&self, pane_id: &str) {
        let _ = self.store.delete_meta(&terminate_pending_key(pane_id));
    }

    /// Commit a newly created owner pane, but only while its workspace still exists. Returns
    /// `Ok(false)` (nothing written) if the workspace was deleted meanwhile.
    pub(crate) fn insert_created_local_pane(
        &self,
        pane: &PaneRecord,
    ) -> Result<bool, tmate_storage::StorageError> {
        let _guard = self
            .pane_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !pane.workspace_id.is_empty() && self.store.get_workspace(&pane.workspace_id)?.is_none()
        {
            return Ok(false);
        }
        self.persist_local_pane_locked(pane)?;
        // The committed record now owns the runner; a crash before this delete is resolved on
        // startup by the live record bound to the same endpoint.
        self.clear_runner_terminate_pending(&pane.id);
        Ok(true)
    }

    /// Durably record a confirmed ending before it is persisted, so a daemon stopped before the
    /// record is retired resumes the retirement on startup.
    pub(crate) fn mark_retire_pending(
        &self,
        pane_id: &str,
        reason: RetireReason,
        endpoint: Option<&str>,
    ) -> Result<(), tmate_storage::StorageError> {
        let value = serde_json::json!({ "reason": reason.as_str(), "endpoint": endpoint });
        self.store
            .set_meta(&retire_pending_key(pane_id), &value.to_string())
    }

    /// Record a runner-confirmed normal exit of owner pane `cur` (called inside the pane write
    /// that persists `Completed`, before it is committed).
    pub(crate) fn mark_exit_retire_pending(&self, cur: &PaneRecord, endpoint: Option<&str>) {
        if !self.is_local_server_id(&cur.server_id) {
            return;
        }
        let endpoint = endpoint.or(cur.runner_socket.as_deref());
        if let Err(e) = self.mark_retire_pending(&cur.id, RetireReason::Exited, endpoint) {
            tracing::warn!(pane_id = %cur.id, error = %e, "failed to record pending exit retirement");
        }
    }

    pub(crate) fn clear_retire_pending(&self, pane_id: &str) {
        let _ = self.store.delete_meta(&retire_pending_key(pane_id));
    }

    fn retire_pending(&self, pane_id: &str) -> Option<(RetireReason, Option<String>)> {
        let raw = self
            .store
            .get_meta(&retire_pending_key(pane_id))
            .ok()
            .flatten()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let reason = RetireReason::parse(value.get("reason")?.as_str()?)?;
        let endpoint = value
            .get("endpoint")
            .and_then(|e| e.as_str())
            .filter(|e| !e.is_empty())
            .map(ToOwned::to_owned);
        Some((reason, endpoint))
    }

    /// Remove a locally owned, already-final pane record in one storage transaction together
    /// with its `"pane_deleted"` tombstone and, when it was the last pane of a locally owned
    /// non-Self-Evolve workspace with no pane being created in it, that workspace with its
    /// `"workspace_deleted"` tombstone. The runner to terminate afterwards (`endpoint`, or the
    /// one still bound to the record) is recorded durably in the same transaction.
    /// Returns that endpoint; `None` means nothing was retired.
    ///
    /// Never touches live panes, remote mirrors, Self-Evolve workspaces, other workspaces (even
    /// in the same directory), or files on disk. Callers re-elect the workspace Lead before
    /// retiring so succession still sees the exited pane.
    pub(crate) fn retire_local_pane(
        &self,
        pane_id: &str,
        reason: RetireReason,
        endpoint: Option<String>,
    ) -> Option<Option<String>> {
        match self.try_retire_local_pane(pane_id, reason, endpoint) {
            Ok(RetireOutcome::Retired(endpoint)) => Some(endpoint),
            Ok(_) => None,
            Err(e) => {
                // Nothing was written; a `retire_pending` marker (if any) keeps the retirement
                // resumable on the next startup.
                tracing::warn!(pane_id, error = %e, "failed to retire pane record");
                None
            }
        }
    }

    /// [`Self::retire_local_pane`] distinguishing a kept Self-Evolve pane, a non-retirable
    /// record, and a storage failure (nothing written, `retire_pending` kept).
    pub(crate) fn try_retire_local_pane(
        &self,
        pane_id: &str,
        reason: RetireReason,
        endpoint: Option<String>,
    ) -> Result<RetireOutcome, tmate_storage::StorageError> {
        let retired = {
            let _guard = self
                .pane_write_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(pane) = self.store.get_pane(pane_id)? else {
                return Ok(RetireOutcome::Skipped);
            };
            if pane.status.is_live() || !self.is_local_server_id(&pane.server_id) {
                return Ok(RetireOutcome::Skipped);
            }
            let workspace = if pane.workspace_id.is_empty() {
                None
            } else {
                self.store.get_workspace(&pane.workspace_id)?
            };
            if workspace
                .as_ref()
                .is_some_and(|ws| self.is_self_evolve_workspace(ws))
            {
                // The record stays, but a closed pane's runner must still go: swap the
                // `retire_pending` intent for a durable terminate intent atomically. An exited
                // pane keeps its runner bound to the record (its scrollback stays readable).
                let endpoint = match reason {
                    RetireReason::Closed => endpoint.or_else(|| pane.runner_socket.clone()),
                    RetireReason::Exited => None,
                };
                let mut updates = vec![(retire_pending_key(pane_id), None)];
                if let Some(ep) = &endpoint {
                    updates.push((terminate_pending_key(pane_id), Some(ep.clone())));
                }
                self.store.apply_meta_updates(&updates)?;
                return Ok(RetireOutcome::Kept(endpoint));
            }
            let mut defer_workspace = None;
            let close_workspace = workspace.as_ref().is_some_and(|ws| {
                if !self.is_local_server_id(&ws.primary_server_id) {
                    return false;
                }
                let pending = self
                    .pending_pane_creates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match pending.get(&ws.id) {
                    Some(entry) if entry.count > 0 => {
                        defer_workspace = Some(ws.id.clone());
                        false
                    }
                    _ => true,
                }
            });
            let endpoint = endpoint.or_else(|| pane.runner_socket.clone());
            let mut meta_updates = vec![
                (retire_pending_key(pane_id), None),
                (terminate_pending_key(pane_id), endpoint.clone()),
            ];
            if let Some(ws_id) = &defer_workspace {
                meta_updates.push((workspace_retire_key(ws_id), Some("1".into())));
            }
            let Some(retired) =
                self.store
                    .retire_pane(&self.node_id, pane_id, close_workspace, &meta_updates)?
            else {
                return Ok(RetireOutcome::Skipped);
            };
            if let Some(ws_id) = &defer_workspace
                && let Some(entry) = self
                    .pending_pane_creates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(ws_id)
            {
                entry.cleanup_deferred = true;
            }
            (retired, endpoint)
        };
        let (retired, endpoint) = retired;
        self.agent_scan_seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pane_id);
        self.agent_control.forget_pane(pane_id);
        self.emit_event(
            "pane.retired",
            pane_id,
            format!("Pane {} removed ({})", retired.pane.title, reason.as_str()),
            serde_json::json!({
                "pane_id": pane_id,
                "workspace_id": retired.pane.workspace_id,
                "reason": reason.as_str(),
            }),
        );
        if let Some(ws) = &retired.workspace {
            self.emit_workspace_closed(ws);
        }
        Ok(RetireOutcome::Retired(endpoint))
    }

    fn emit_workspace_closed(&self, ws: &tmate_domain::WorkspaceRecord) {
        self.emit_event(
            "workspace.deleted",
            &ws.id,
            format!("Workspace {} closed (no panes left)", ws.name),
            serde_json::json!({ "workspace_id": ws.id }),
        );
    }

    /// Retire a pane whose runner just confirmed a normal exit (code 0), then terminate the
    /// runner that was kept alive only to serve the final output. Returns whether the record
    /// was removed.
    pub(crate) fn retire_exited_local_pane(&self, pane: &PaneRecord) -> bool {
        if pane.status != PaneStatus::Completed {
            return false;
        }
        let Some(endpoint) = self.retire_local_pane(&pane.id, RetireReason::Exited, None) else {
            return false;
        };
        self.spawn_runner_terminate(&pane.id, endpoint);
        true
    }

    /// Whether `endpoint` is the runner bound to `pane_id`'s live record.
    pub(crate) fn runner_is_current_binding(&self, pane_id: &str, endpoint: &str) -> bool {
        self.store
            .get_pane(pane_id)
            .ok()
            .flatten()
            .is_some_and(|p| p.status.is_live() && p.runner_socket.as_deref() == Some(endpoint))
    }

    /// Called by an L2 output pump after it stopped (and drained the tail): retire the pane if
    /// a confirmed normal exit is still pending.
    pub(crate) fn finish_exit_retire_after_pump(&self, pane_id: &str) {
        if !matches!(
            self.retire_pending(pane_id),
            Some((RetireReason::Exited, _))
        ) {
            return;
        }
        if let Ok(Some(pane)) = self.store.get_pane(pane_id) {
            self.retire_exited_local_pane(&pane);
        }
    }

    pub(crate) fn spawn_runner_terminate(&self, pane_id: &str, endpoint: Option<String>) {
        let Some(endpoint) = endpoint else {
            return;
        };
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pane_id = pane_id.to_string();
        rt.spawn(async move {
            engine.terminate_retired_runner(&pane_id, &endpoint).await;
        });
    }

    /// Terminate the runner of a retired pane, retrying transient failures. The durable
    /// `runner_terminate_pending` marker is cleared once `Terminate` was delivered or the runner
    /// is proven gone; otherwise it stays for the next startup.
    ///
    /// Each attempt is bounded by [`RUNNER_CALL_TIMEOUT`]; only an `Ok` acknowledgement counts
    /// as delivered, and only a missing endpoint (not any IPC error) counts as gone.
    pub(crate) async fn terminate_retired_runner(&self, pane_id: &str, endpoint: &str) -> bool {
        const BACKOFF_MS: [u64; 4] = [0, 100, 400, 1500];
        // A spawn marker may name a runner that is still starting (its endpoint not bound yet):
        // a missing endpoint only proves it gone after the startup grace and once its process
        // (when known) has exited.
        let now = std::time::Instant::now();
        let (grace_deadline, pid_deadline, pid) = match self.terminate_marker(pane_id) {
            Some(marker) if marker.endpoint == endpoint => {
                let (grace_left, pid_left) = marker.startup_waits(Utc::now().timestamp_millis());
                (now + grace_left, now + pid_left, marker.pid)
            }
            _ => (now, now, None),
        };
        let mut failures = 0usize;
        loop {
            // Re-judged before every attempt: a runner that is (again) the current binding of a
            // live record — a restore generation re-attached on startup, or a committed create —
            // is owned, never terminated; its stale spawn intent is dropped.
            if self.runner_is_current_binding(pane_id, endpoint) {
                self.clear_terminated_runner_markers(pane_id, endpoint);
                return false;
            }
            match try_terminate_runner(endpoint).await {
                TerminateAttempt::Delivered => {
                    self.clear_terminated_runner_markers(pane_id, endpoint);
                    return true;
                }
                TerminateAttempt::Gone => {
                    let now = std::time::Instant::now();
                    let starting = now < grace_deadline
                        || (now < pid_deadline
                            && pid.is_some_and(tmate_protocol::platform::is_process_alive));
                    if !starting {
                        self.clear_terminated_runner_markers(pane_id, endpoint);
                        return true;
                    }
                    tokio::time::sleep(SPAWN_RETRY_INTERVAL).await;
                }
                TerminateAttempt::Failed => {
                    failures += 1;
                    let Some(delay) = BACKOFF_MS.get(failures) else {
                        break;
                    };
                    tokio::time::sleep(std::time::Duration::from_millis(*delay)).await;
                }
            }
        }
        tracing::warn!(
            pane_id,
            endpoint,
            "runner did not acknowledge Terminate; will retry on next startup"
        );
        false
    }

    /// Retire a confirmed-exited pane only after its output tail was drained to subscribers:
    /// with an L2 pump available, (re)start it — it drains the tail and then retires via
    /// [`Self::finish_exit_retire_after_pump`]. Returns whether the record was removed now.
    pub(crate) fn retire_exited_after_tail_drain(&self, pane: &PaneRecord) -> bool {
        if pane.status != PaneStatus::Completed {
            return false;
        }
        if tokio::runtime::Handle::try_current().is_ok()
            && let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade())
        {
            engine.spawn_pane_output_pump(pane.id.clone());
            return false;
        }
        self.retire_exited_local_pane(pane)
    }

    /// Startup: finish retirements interrupted by a daemon stop, then terminate runners of
    /// retired panes whose `Terminate` was not confirmed. Only panes carrying a marker are
    /// touched; an exit marker whose record is still live was never confirmed and is dropped.
    /// A persisted normal exit is not retired here: its output tail may not have reached
    /// viewers yet, so the returned panes are handed to the L2 pump (drain, then retire) once
    /// runner descriptors were re-attached.
    pub(crate) async fn resume_pending_retirements(&self) -> Vec<String> {
        let mut deferred_exits = Vec::new();
        let pending = self
            .store
            .list_meta_with_prefix(RETIRE_PENDING_PREFIX)
            .unwrap_or_default();
        for (key, _) in pending {
            let pane_id = &key[RETIRE_PENDING_PREFIX.len()..];
            let Some((reason, endpoint)) = self.retire_pending(pane_id) else {
                self.clear_retire_pending(pane_id);
                continue;
            };
            let Ok(Some(pane)) = self.store.get_pane(pane_id) else {
                self.clear_retire_pending(pane_id);
                continue;
            };
            if pane.status.is_live() {
                if reason == RetireReason::Exited {
                    self.clear_retire_pending(pane_id);
                    continue;
                }
                // The user confirmed the close; the daemon stopped before it was persisted.
                let mut old_endpoint = None;
                if !matches!(
                    self.update_local_pane(pane_id, |cur| {
                        old_endpoint = cur.runner_socket.take();
                        cur.status = PaneStatus::Completed;
                        true
                    }),
                    PaneUpdate::Updated(_)
                ) {
                    continue;
                }
                self.retire_local_pane(pane_id, reason, endpoint.or(old_endpoint));
                continue;
            }
            if reason == RetireReason::Exited
                && pane.status == PaneStatus::Completed
                && self.is_local_server_id(&pane.server_id)
                && pane.runner_socket.is_some()
            {
                deferred_exits.push(pane_id.to_string());
                continue;
            }
            self.prune_closed_pane_from_teams(pane_id);
            self.retire_local_pane(pane_id, reason, endpoint);
        }
        let deferred = self
            .store
            .list_meta_with_prefix(WORKSPACE_RETIRE_PREFIX)
            .unwrap_or_default();
        for (key, _) in deferred {
            self.resume_workspace_retire(&key[WORKSPACE_RETIRE_PREFIX.len()..]);
        }
        let terminates = self
            .store
            .list_meta_with_prefix(RUNNER_TERMINATE_PREFIX)
            .unwrap_or_default();
        for (key, _) in terminates {
            let pane_id = &key[RUNNER_TERMINATE_PREFIX.len()..];
            let Some(marker) = self.terminate_marker(pane_id) else {
                continue;
            };
            // A committed live pane bound to this runner owns it (`CreatePane` stopped after
            // the commit, before clearing its spawn marker).
            let owned = self
                .store
                .get_pane(pane_id)
                .ok()
                .flatten()
                .is_some_and(|p| {
                    p.status.is_live()
                        && p.runner_socket.as_deref() == Some(marker.endpoint.as_str())
                });
            if owned {
                self.clear_runner_terminate_pending(pane_id);
                continue;
            }
            // A runner possibly still starting is waited out in the background, never blocking
            // startup for the grace window.
            let (grace_left, pid_left) = marker.startup_waits(Utc::now().timestamp_millis());
            if !grace_left.is_zero() || (marker.pid.is_some() && !pid_left.is_zero()) {
                self.spawn_runner_terminate(pane_id, Some(marker.endpoint));
                continue;
            }
            self.terminate_retired_runner(pane_id, &marker.endpoint)
                .await;
        }
        deferred_exits
    }

    /// Re-judge a workspace whose deletion was deferred by an in-flight create before a
    /// daemon stop: delete it if it is still an empty, locally owned, non-Self-Evolve
    /// workspace; drop the marker either way.
    fn resume_workspace_retire(&self, workspace_id: &str) {
        let closed = {
            let _guard = self
                .pane_write_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let key = workspace_retire_key(workspace_id);
            let eligible = self
                .store
                .get_workspace(workspace_id)
                .ok()
                .flatten()
                .is_some_and(|ws| {
                    self.is_local_server_id(&ws.primary_server_id)
                        && !self.is_self_evolve_workspace(&ws)
                });
            if !eligible {
                let _ = self.store.delete_meta(&key);
                return;
            }
            match self
                .store
                .delete_workspace_if_empty(&self.node_id, workspace_id, &[key])
            {
                Ok(closed) => closed,
                Err(e) => {
                    tracing::warn!(workspace_id, error = %e, "failed to delete emptied workspace");
                    None
                }
            }
        };
        if let Some(ws) = closed {
            self.emit_workspace_closed(&ws);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tmate_domain::WorkspaceRecord;

    async fn engine(dir: &std::path::Path) -> std::sync::Arc<TmatedEngine> {
        TmatedEngine::initialize(crate::DaemonConfig {
            data_dir: dir.join("data"),
            config_dir: dir.join("config"),
            ipc_endpoint: dir.join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("ws-lifecycle".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .expect("engine")
    }

    fn workspace(id: &str, name: &str, owner: &str) -> WorkspaceRecord {
        WorkspaceRecord {
            id: id.into(),
            workspace_num: 1,
            name: name.into(),
            primary_server_id: owner.into(),
            root_path: "/proj".into(),
            ..WorkspaceRecord::default()
        }
    }

    fn pane(id: &str, ws: &WorkspaceRecord, server: &str, status: PaneStatus) -> PaneRecord {
        PaneRecord {
            id: id.into(),
            title: id.into(),
            server_id: server.into(),
            workspace_id: ws.id.clone(),
            workspace_name: ws.name.clone(),
            status,
            runner_socket: Some(format!("runner-{id}")),
            ..PaneRecord::default()
        }
    }

    fn tombstoned(engine: &TmatedEngine, kind: &str, id: &str) -> bool {
        engine.store.has_causal_event(kind, id).unwrap()
    }

    fn unreachable_endpoint(dir: &std::path::Path, name: &str) -> String {
        crate::runner_ipc_endpoint(&dir.join("gone"), name)
    }

    #[tokio::test]
    async fn only_self_evolve_workspaces_get_self_improve_skills() {
        use tmate_agent_adapters::SkillScope;
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        engine
            .store
            .upsert_workspace(&workspace("ws-plain", "proj", &local))
            .unwrap();
        engine
            .mark_self_evolve_workspace("ws-evo", "self-evolve/x", "/wt/x", None)
            .unwrap();
        assert_eq!(
            engine.skill_scope_for_workspace("ws-evo"),
            SkillScope::SelfImprove
        );
        assert_eq!(
            engine.skill_scope_for_workspace("ws-plain"),
            SkillScope::Standard
        );
        assert_eq!(engine.skill_scope_for_workspace(""), SkillScope::Standard);
    }

    #[tokio::test]
    async fn only_final_owner_local_non_self_evolve_panes_are_retired() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        let evolve = workspace("ws-e", "self-evolve-fix", &local);
        // Renamed after `cd` and outside the worktree directory: the id marker still counts.
        let renamed = workspace("ws-r", "tmate", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine.store.upsert_workspace(&evolve).unwrap();
        engine.store.upsert_workspace(&renamed).unwrap();
        engine
            .mark_self_evolve_workspace("ws-e", "self-evolve/fix", "/wt/fix", None)
            .unwrap();
        engine
            .mark_self_evolve_workspace("ws-r", "self-evolve/r", "/wt/r", None)
            .unwrap();
        let live = pane("pane-live", &ws, &local, PaneStatus::Running);
        let remote = pane("pane-remote", &ws, "peer-node", PaneStatus::Completed);
        let evolved = pane("pane-evolve", &evolve, &local, PaneStatus::Completed);
        let split = pane("pane-split", &renamed, &local, PaneStatus::Completed);
        for p in [&live, &remote, &evolved, &split] {
            engine.store.upsert_pane(p).unwrap();
        }

        for p in [&live, &remote, &evolved, &split] {
            assert!(
                engine
                    .retire_local_pane(&p.id, RetireReason::Closed, None)
                    .is_none(),
                "{} must not be retired",
                p.id
            );
            assert!(engine.store.get_pane(&p.id).unwrap().is_some());
            assert!(!tombstoned(&engine, "pane_deleted", &p.id));
        }
        assert!(engine.store.get_workspace("ws-e").unwrap().is_some());
    }

    #[tokio::test]
    async fn self_evolve_name_prefix_alone_does_not_exempt_an_ordinary_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ordinary = workspace("ws-o", "self-evolve-notes", &local);
        let mut legacy = workspace("ws-l", "self-evolve-old", &local);
        legacy.root_path = engine
            .config
            .data_dir
            .join("self-evolve-worktrees")
            .join("tmate--old")
            .to_string_lossy()
            .into_owned();
        assert!(engine.legacy_self_evolve_slug(&ordinary).is_none());
        assert!(
            engine.legacy_self_evolve_slug(&legacy).is_none(),
            "an auto-named workspace never qualifies"
        );
        legacy.name_pinned = true;
        assert_eq!(
            engine.legacy_self_evolve_slug(&legacy).as_deref(),
            Some("old")
        );
        // A pinned name alone qualifies only while its worktree directory still exists.
        let mut pinned = ordinary.clone();
        pinned.name_pinned = true;
        assert!(engine.legacy_self_evolve_slug(&pinned).is_none());
        std::fs::create_dir_all(
            engine
                .config
                .data_dir
                .join("self-evolve-worktrees")
                .join("tmate--notes"),
        )
        .unwrap();
        assert_eq!(
            engine.legacy_self_evolve_slug(&pinned).as_deref(),
            Some("notes")
        );

        engine.store.upsert_workspace(&ordinary).unwrap();
        let done = pane("pane-o", &ordinary, &local, PaneStatus::Completed);
        engine.store.upsert_pane(&done).unwrap();
        assert!(
            engine
                .retire_local_pane("pane-o", RetireReason::Closed, None)
                .is_some()
        );
        assert!(engine.store.get_workspace("ws-o").unwrap().is_none());
    }

    #[tokio::test]
    async fn workspace_closes_only_when_its_last_pane_record_is_retired() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        let same_dir = workspace("ws-b", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine.store.upsert_workspace(&same_dir).unwrap();
        let done = pane("pane-done", &ws, &local, PaneStatus::Completed);
        let failed = pane("pane-failed", &ws, &local, PaneStatus::Failed);
        let other = pane("pane-other", &same_dir, &local, PaneStatus::Running);
        for p in [&done, &failed, &other] {
            engine.store.upsert_pane(p).unwrap();
        }

        // A failed exit is kept visible; only a code-0 exit retires automatically.
        assert!(!engine.retire_exited_local_pane(&failed));
        assert!(engine.store.get_pane("pane-failed").unwrap().is_some());

        assert_eq!(
            engine.retire_local_pane("pane-done", RetireReason::Exited, None),
            Some(Some("runner-pane-done".into()))
        );
        assert!(engine.store.get_pane("pane-done").unwrap().is_none());
        assert!(tombstoned(&engine, "pane_deleted", "pane-done"));
        assert!(
            engine.store.get_workspace("ws-a").unwrap().is_some(),
            "a remaining record keeps the workspace"
        );

        assert!(
            engine
                .retire_local_pane("pane-failed", RetireReason::Closed, None)
                .is_some()
        );
        assert!(engine.store.get_workspace("ws-a").unwrap().is_none());
        assert!(tombstoned(&engine, "workspace_deleted", "ws-a"));
        assert!(engine.store.get_workspace("ws-b").unwrap().is_some());
        assert!(engine.store.get_pane("pane-other").unwrap().is_some());
    }

    #[tokio::test]
    async fn pane_create_reservation_defers_empty_workspace_cleanup_until_commit() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .store
            .upsert_pane(&pane("pane-old", &ws, &local, PaneStatus::Completed))
            .unwrap();

        // Interleaving 1: CreatePane reserved the workspace, then its last pane retires.
        let reservation = engine
            .reserve_pane_create_at("ws-a", None)
            .unwrap()
            .expect("reserved");
        engine
            .retire_local_pane("pane-old", RetireReason::Closed, None)
            .unwrap();
        assert!(
            engine.store.get_workspace("ws-a").unwrap().is_some(),
            "an in-flight create keeps the workspace"
        );
        let created = pane("pane-new", &ws, &local, PaneStatus::Running);
        assert!(engine.insert_created_local_pane(&created).unwrap());
        drop(reservation);
        assert!(engine.store.get_workspace("ws-a").unwrap().is_some());
        assert!(engine.store.get_pane("pane-new").unwrap().is_some());
        assert!(!tombstoned(&engine, "workspace_deleted", "ws-a"));

        // A failed create releases the reservation and runs the deferred cleanup.
        engine
            .store
            .upsert_pane(&PaneRecord {
                status: PaneStatus::Completed,
                ..created
            })
            .unwrap();
        let reservation = engine
            .reserve_pane_create_at("ws-a", None)
            .unwrap()
            .expect("reserved");
        engine
            .retire_local_pane("pane-new", RetireReason::Closed, None)
            .unwrap();
        assert!(engine.store.get_workspace("ws-a").unwrap().is_some());
        drop(reservation);
        assert!(engine.store.get_workspace("ws-a").unwrap().is_none());
        assert!(tombstoned(&engine, "workspace_deleted", "ws-a"));

        // Interleaving 2: the workspace was retired first, so creation is refused.
        assert!(
            engine
                .reserve_pane_create_at("ws-a", None)
                .unwrap()
                .is_none()
        );
        let orphan = pane("pane-orphan", &ws, &local, PaneStatus::Running);
        assert!(!engine.insert_created_local_pane(&orphan).unwrap());
        assert!(engine.store.get_pane("pane-orphan").unwrap().is_none());
    }

    #[tokio::test]
    async fn interrupted_retirements_resume_on_startup_only_for_confirmed_endings() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        let mut panes = Vec::new();
        for (id, status) in [
            ("pane-closed-final", PaneStatus::Completed),
            ("pane-closed-live", PaneStatus::Running),
            ("pane-exit-live", PaneStatus::Running),
            ("pane-unmarked", PaneStatus::Completed),
        ] {
            let mut p = pane(id, &ws, &local, status);
            p.runner_socket = Some(unreachable_endpoint(dir.path(), id));
            engine.store.upsert_pane(&p).unwrap();
            panes.push(p);
        }
        engine
            .mark_retire_pending("pane-closed-final", RetireReason::Closed, None)
            .unwrap();
        engine
            .mark_retire_pending("pane-closed-live", RetireReason::Closed, None)
            .unwrap();
        engine
            .mark_retire_pending("pane-exit-live", RetireReason::Exited, None)
            .unwrap();
        engine
            .mark_retire_pending("pane-gone", RetireReason::Exited, None)
            .unwrap();

        engine.resume_pending_retirements().await;

        assert!(
            engine
                .store
                .get_pane("pane-closed-final")
                .unwrap()
                .is_none()
        );
        assert!(engine.store.get_pane("pane-closed-live").unwrap().is_none());
        assert_eq!(
            engine
                .store
                .get_pane("pane-exit-live")
                .unwrap()
                .unwrap()
                .status,
            PaneStatus::Running,
            "an unconfirmed exit never ends a live pane"
        );
        assert!(engine.store.get_pane("pane-unmarked").unwrap().is_some());
        assert!(engine.store.get_workspace("ws-a").unwrap().is_some());
        assert!(
            engine
                .store
                .list_meta_with_prefix(RETIRE_PENDING_PREFIX)
                .unwrap()
                .is_empty()
        );
        // The runners were unreachable, so their terminate markers are resolved too.
        assert!(
            engine
                .store
                .list_meta_with_prefix(RUNNER_TERMINATE_PREFIX)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn runner_terminate_marker_is_durable_until_the_runner_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        let endpoint = unreachable_endpoint(dir.path(), "runner-x");
        let mut p = pane("pane-x", &ws, &local, PaneStatus::Completed);
        p.runner_socket = Some(endpoint.clone());
        engine.store.upsert_pane(&p).unwrap();

        assert_eq!(
            engine.retire_local_pane("pane-x", RetireReason::Closed, None),
            Some(Some(endpoint.clone()))
        );
        assert_eq!(
            engine
                .store
                .list_meta_with_prefix(RUNNER_TERMINATE_PREFIX)
                .unwrap(),
            vec![(format!("{RUNNER_TERMINATE_PREFIX}pane-x"), endpoint.clone())],
            "committed with the retirement, before any Terminate attempt"
        );
        assert!(engine.terminate_retired_runner("pane-x", &endpoint).await);
        assert!(
            engine
                .store
                .list_meta_with_prefix(RUNNER_TERMINATE_PREFIX)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn exit_seen_while_output_pump_drains_waits_for_the_pump() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .store
            .upsert_pane(&pane("pane-x", &ws, &local, PaneStatus::Running))
            .unwrap();
        let pump = tokio::spawn(std::future::pending::<()>());
        engine
            .pane_output_pumps
            .lock()
            .unwrap()
            .insert("pane-x".into(), pump);

        engine.apply_runner_output_metadata("pane-x", None, None, false, true, Some(0));
        let kept = engine.store.get_pane("pane-x").unwrap().expect("kept");
        assert_eq!(kept.status, PaneStatus::Completed);
        assert!(matches!(
            engine.retire_pending("pane-x"),
            Some((RetireReason::Exited, _))
        ));

        // The pump finished draining the tail.
        if let Some(h) = engine.pane_output_pumps.lock().unwrap().remove("pane-x") {
            h.abort();
        }
        engine.finish_exit_retire_after_pump("pane-x");
        assert!(engine.store.get_pane("pane-x").unwrap().is_none());
        assert!(engine.store.get_workspace("ws-a").unwrap().is_none());
        assert!(engine.retire_pending("pane-x").is_none());
    }

    #[tokio::test]
    async fn retired_records_are_not_revived_by_late_remote_mirrors() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        let done = pane("pane-done", &ws, &local, PaneStatus::Completed);
        engine.store.upsert_pane(&done).unwrap();
        engine
            .retire_local_pane("pane-done", RetireReason::Closed, None)
            .unwrap();

        engine.persist_remote_pane_mirror(&done).unwrap();
        engine.persist_remote_workspace_mirror(&ws).unwrap();
        let mut sibling = pane("pane-late", &ws, "peer-node", PaneStatus::Running);
        sibling.runner_socket = None;
        engine.persist_remote_pane_mirror(&sibling).unwrap();

        assert!(engine.store.get_pane("pane-done").unwrap().is_none());
        assert!(engine.store.get_pane("pane-late").unwrap().is_none());
        assert!(engine.store.get_workspace("ws-a").unwrap().is_none());
    }

    /// One-shot fake runner at `endpoint`: reads one request, then replies with `reply`, or
    /// never replies when `None`.
    fn fake_runner(endpoint: &str, reply: Option<RunnerResponse>) -> tokio::task::JoinHandle<()> {
        #[cfg(windows)]
        let server = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(endpoint)
            .unwrap();
        #[cfg(unix)]
        let listener = {
            if let Some(parent) = std::path::Path::new(endpoint).parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            tokio::net::UnixListener::bind(endpoint).unwrap()
        };
        tokio::spawn(async move {
            #[cfg(windows)]
            let mut stream = {
                server.connect().await.unwrap();
                server
            };
            #[cfg(unix)]
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_frame::<_, RunnerRequest>(&mut stream).await;
            match reply {
                Some(r) => {
                    let _ = write_frame(&mut stream, &r).await;
                }
                None => std::future::pending::<()>().await,
            }
        })
    }

    fn terminate_marker(engine: &TmatedEngine, pane_id: &str) -> Option<String> {
        engine
            .store
            .get_meta(&terminate_pending_key(pane_id))
            .unwrap()
    }

    #[tokio::test]
    async fn terminate_counts_only_an_ok_ack_within_a_bounded_wait() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;

        let ok = crate::runner_ipc_endpoint(dir.path(), "runner-ok");
        let server = fake_runner(&ok, Some(RunnerResponse::Ok));
        engine
            .mark_runner_spawn_pending("pane-ok", &ok, "ws-a")
            .unwrap();
        assert!(engine.terminate_retired_runner("pane-ok", &ok).await);
        assert!(terminate_marker(&engine, "pane-ok").is_none());
        server.await.unwrap();

        // A wrong variant is not an acknowledgement.
        assert_eq!(
            {
                let bad = crate::runner_ipc_endpoint(dir.path(), "runner-bad");
                let server = fake_runner(
                    &bad,
                    Some(RunnerResponse::Error {
                        message: "busy".into(),
                    }),
                );
                let attempt = try_terminate_runner(&bad).await;
                server.abort();
                attempt
            },
            TerminateAttempt::Failed
        );

        // A runner that never answers is bounded by the per-request timeout.
        let hung = crate::runner_ipc_endpoint(dir.path(), "runner-hung");
        let server = fake_runner(&hung, None);
        let started = std::time::Instant::now();
        assert_eq!(try_terminate_runner(&hung).await, TerminateAttempt::Failed);
        assert!(started.elapsed() < RUNNER_CALL_TIMEOUT * 2);
        server.abort();

        // Both failures keep the durable marker for the next startup.
        engine
            .mark_runner_spawn_pending("pane-bad", &hung, "ws-a")
            .unwrap();
        assert!(terminate_marker(&engine, "pane-bad").is_some());
    }

    #[tokio::test]
    async fn spawn_marker_reclaims_uncommitted_runners_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();

        // Stopped between spawn and commit: no record owns the runner.
        let orphan = crate::runner_ipc_endpoint(dir.path(), "runner-orphan");
        let server = fake_runner(&orphan, Some(RunnerResponse::Ok));
        engine
            .mark_runner_spawn_pending("pane-orphan", &orphan, "ws-a")
            .unwrap();
        // Stopped after commit, before the marker was cleared: the live record owns it.
        let owned = unreachable_endpoint(dir.path(), "runner-owned");
        let mut p = pane("pane-owned", &ws, &local, PaneStatus::Running);
        p.runner_socket = Some(owned.clone());
        engine.store.upsert_pane(&p).unwrap();
        engine
            .mark_runner_spawn_pending("pane-owned", &owned, "ws-a")
            .unwrap();

        engine.resume_pending_retirements().await;

        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("orphan runner received Terminate")
            .unwrap();
        // A fresh spawn marker is terminated in the background: wait for the ack to clear it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while terminate_marker(&engine, "pane-orphan").is_some()
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(terminate_marker(&engine, "pane-orphan").is_none());
        assert!(terminate_marker(&engine, "pane-owned").is_none());
        assert_eq!(
            engine.store.get_pane("pane-owned").unwrap().unwrap().status,
            PaneStatus::Running
        );

        // A committed create clears its own marker.
        let created = pane("pane-new", &ws, &local, PaneStatus::Running);
        engine
            .mark_runner_spawn_pending("pane-new", "runner-pane-new", "ws-a")
            .unwrap();
        assert!(engine.insert_created_local_pane(&created).unwrap());
        assert!(terminate_marker(&engine, "pane-new").is_none());
    }

    #[tokio::test]
    async fn spawn_marker_survives_a_missing_endpoint_only_within_startup_grace() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;

        // A runner that may still be binding its endpoint is not treated as gone.
        let fresh = unreachable_endpoint(dir.path(), "runner-fresh");
        engine
            .mark_runner_spawn_pending("pane-fresh", &fresh, "ws-a")
            .unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(600),
                engine.terminate_retired_runner("pane-fresh", &fresh),
            )
            .await
            .is_err(),
            "keeps retrying inside the startup grace"
        );
        assert!(terminate_marker(&engine, "pane-fresh").is_some());

        // Past the grace with no known pid, a missing endpoint proves the runner gone.
        let old = unreachable_endpoint(dir.path(), "runner-old");
        let spawned = Utc::now().timestamp_millis() - SPAWN_STARTUP_GRACE_MS - 1_000;
        engine
            .store
            .set_meta(
                &terminate_pending_key("pane-old"),
                &TerminateMarker::spawn_value(&old, spawned, None, None),
            )
            .unwrap();
        assert!(engine.terminate_retired_runner("pane-old", &old).await);
        assert!(terminate_marker(&engine, "pane-old").is_none());
    }

    #[tokio::test]
    async fn clearing_a_terminated_runner_keeps_a_newer_endpoint_marker() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        engine
            .store
            .set_meta(&terminate_pending_key("pane-a"), "runner-new")
            .unwrap();
        engine
            .mark_retire_pending("pane-a", RetireReason::Closed, Some("runner-new"))
            .unwrap();
        engine.clear_terminated_runner_markers("pane-a", "runner-old");
        assert_eq!(
            terminate_marker(&engine, "pane-a").as_deref(),
            Some("runner-new")
        );
        assert!(engine.retire_pending("pane-a").is_some());

        engine.clear_terminated_runner_markers("pane-a", "runner-new");
        assert!(terminate_marker(&engine, "pane-a").is_none());
        // Review P2-1: a confirmed termination never drops the retire intent; only a
        // completed retirement does.
        assert!(engine.retire_pending("pane-a").is_some());
    }

    #[tokio::test]
    async fn fenced_delete_waits_for_unconfirmed_runner_terminations() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-d", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .store
            .upsert_pane(&pane("pane-d", &ws, &local, PaneStatus::Completed))
            .unwrap();
        engine
            .store
            .set_meta(&terminate_pending_key("pane-d"), "runner-closed")
            .unwrap();

        let fence = engine.begin_workspace_delete("ws-d").expect("fenced");
        match engine.delete_fenced_workspace("ws-d").unwrap() {
            FencedDelete::RunnersPending(pending) => assert_eq!(
                pending,
                vec![("pane-d".to_string(), "runner-closed".to_string())]
            ),
            other => panic!("expected RunnersPending, got {other:?}"),
        }
        assert!(engine.store.get_workspace("ws-d").unwrap().is_some());
        assert!(
            engine
                .workspace_runner_endpoints("ws-d")
                .unwrap()
                .contains(&("pane-d".to_string(), "runner-closed".to_string()))
        );

        engine.clear_terminated_runner_markers("pane-d", "runner-closed");
        assert!(matches!(
            engine.delete_fenced_workspace("ws-d").unwrap(),
            FencedDelete::Deleted(_)
        ));
        assert!(engine.store.get_workspace("ws-d").unwrap().is_none());
        drop(fence);
    }

    /// Review P1-1: a create that spawned a runner but stopped before committing its pane
    /// leaves only a spawn marker; the workspace delete still waits for (and reports) it.
    #[tokio::test]
    async fn fenced_delete_waits_for_uncommitted_spawn_markers() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-u", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .mark_runner_spawn_pending("pane-uncommitted", "runner-uncommitted", "ws-u")
            .unwrap();
        engine
            .mark_runner_spawn_pending("pane-elsewhere", "runner-elsewhere", "ws-other")
            .unwrap();

        let fence = engine.begin_workspace_delete("ws-u").expect("fenced");
        let expected = (
            "pane-uncommitted".to_string(),
            "runner-uncommitted".to_string(),
        );
        match engine.delete_fenced_workspace("ws-u").unwrap() {
            FencedDelete::RunnersPending(pending) => assert_eq!(pending, vec![expected.clone()]),
            other => panic!("expected RunnersPending, got {other:?}"),
        }
        assert_eq!(
            engine.workspace_runner_endpoints("ws-u").unwrap(),
            vec![expected]
        );
        assert!(engine.store.get_workspace("ws-u").unwrap().is_some());

        engine.clear_terminated_runner_markers("pane-uncommitted", "runner-uncommitted");
        assert!(matches!(
            engine.delete_fenced_workspace("ws-u").unwrap(),
            FencedDelete::Deleted(_)
        ));
        assert!(terminate_marker(&engine, "pane-elsewhere").is_some());
        drop(fence);
    }

    /// Review P1-2: a background terminate re-checks ownership before each attempt; a runner
    /// that became the live record's binding again is kept and its stale intent dropped.
    #[tokio::test]
    async fn terminate_skips_a_runner_that_is_the_current_binding() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-b", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        // A reachable runner that would ack: it must never be contacted.
        let ep = crate::runner_ipc_endpoint(dir.path(), "runner-bound");
        let server = fake_runner(&ep, Some(RunnerResponse::Ok));
        let mut p = pane("pane-b", &ws, &local, PaneStatus::Running);
        p.runner_socket = Some(ep.clone());
        engine.store.upsert_pane(&p).unwrap();
        engine
            .mark_runner_spawn_pending("pane-b", &ep, "ws-b")
            .unwrap();

        assert!(!engine.terminate_retired_runner("pane-b", &ep).await);
        assert!(terminate_marker(&engine, "pane-b").is_none());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), server)
                .await
                .is_err(),
            "the bound runner received no Terminate"
        );
    }

    /// Review P2-2: a persisted normal exit is handed back for the tail-drain path instead of
    /// being retired before its output reached viewers.
    #[tokio::test]
    async fn startup_defers_persisted_exits_to_the_tail_drain() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-x", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        let exited = pane("pane-exited", &ws, &local, PaneStatus::Completed);
        engine.store.upsert_pane(&exited).unwrap();
        engine
            .mark_retire_pending("pane-exited", RetireReason::Exited, None)
            .unwrap();

        assert_eq!(
            engine.resume_pending_retirements().await,
            vec!["pane-exited".to_string()]
        );
        assert!(engine.store.get_pane("pane-exited").unwrap().is_some());
        assert!(engine.retire_pending("pane-exited").is_some());
    }

    /// Review P2 (final): bytes an exited runner wrote while the daemon was stopped (in its
    /// ring, past what any pump delivered) reach viewers before the deferred retirement.
    #[tokio::test]
    async fn restarted_daemon_delivers_the_ring_tail_before_retiring_an_exit() {
        use crate::env_sync_tests::{test_mock_runner_info, test_runner_ipc_endpoint};
        const HISTORY: &[u8] = b"delivered-before-stop|";
        const TAIL: &[u8] = b"written-while-daemon-was-down";
        let ring: Vec<u8> = [HISTORY, TAIL].concat();
        let end = ring.len() as u64;

        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "exit-tail");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(&srv_ep).unwrap();
        let mock = tokio::spawn(async move {
            loop {
                #[cfg(windows)]
                let mut stream = {
                    let srv = tokio::net::windows::named_pipe::ServerOptions::new()
                        .create(&srv_ep)
                        .unwrap();
                    srv.connect().await.unwrap();
                    srv
                };
                #[cfg(unix)]
                let mut stream = listener.accept().await.unwrap().0;
                let ring = ring.clone();
                tokio::spawn(async move {
                    let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await else {
                        return;
                    };
                    let resp = match req {
                        RunnerRequest::GetInfo => {
                            let mut info = test_mock_runner_info("run-x", "pane-x", 4242);
                            info.running = false;
                            info.exit_code = Some(0);
                            info.total_bytes_written = end;
                            RunnerResponse::Info(Box::new(info))
                        }
                        RunnerRequest::ReadOutput { since_offset, .. } => {
                            let from = (since_offset.min(end)) as usize;
                            RunnerResponse::Output {
                                next_offset: end,
                                data: ring[from..].to_vec(),
                                exited: true,
                                exit_code: Some(0),
                                working_dir: None,
                                detected_agent: None,
                                detected_agent_checked: false,
                                last_command_exit_code: None,
                                total_history_lines: None,
                                history_oldest_seq: None,
                                history_generation: None,
                            }
                        }
                        _ => RunnerResponse::Ok,
                    };
                    let _ = write_frame(&mut stream, &resp).await;
                });
            }
        });

        let ws = workspace("ws-x", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        let mut exited = pane("pane-x", &ws, &local, PaneStatus::Completed);
        exited.runner_socket = Some(endpoint.clone());
        engine.store.upsert_pane(&exited).unwrap();
        engine
            .mark_retire_pending("pane-x", RetireReason::Exited, Some(&endpoint))
            .unwrap();
        assert_eq!(
            engine.resume_pending_retirements().await,
            vec!["pane-x".to_string()]
        );

        // A viewer reconnected after the restart.
        let mut rx = engine.pane_output_tx.subscribe();
        engine
            .active_l1_subscribers
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(!engine.retire_exited_after_tail_drain(&exited));

        let mut delivered = Vec::new();
        let saw_exit = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let chunk = rx.recv().await.expect("output stream");
                if chunk.pane_id != "pane-x" {
                    continue;
                }
                delivered.extend_from_slice(&chunk.data);
                if chunk.exited {
                    return chunk.next_offset;
                }
            }
        })
        .await
        .expect("tail and exit delivered");
        assert_eq!(saw_exit, end);
        assert!(
            delivered.ends_with(TAIL),
            "the bytes written while the daemon was down reached the viewer: {:?}",
            String::from_utf8_lossy(&delivered)
        );
        for _ in 0..100 {
            if engine.store.get_pane("pane-x").unwrap().is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            engine.store.get_pane("pane-x").unwrap().is_none(),
            "retired only after delivery"
        );
        mock.abort();
    }

    /// Review P1-3: the Self-Evolve delete target must be uniquely owned.
    #[tokio::test]
    async fn self_evolve_target_conflicts_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let wt = dir.path().join("wt").join("tmate--x");
        let wt_s = wt.to_string_lossy().into_owned();
        let mut owner = workspace("ws-o", "self-evolve-x", &local);
        owner.root_path = wt_s.clone();
        engine.store.upsert_workspace(&owner).unwrap();
        engine
            .mark_self_evolve_workspace("ws-o", "self-evolve/x", &wt_s, None)
            .unwrap();
        assert_eq!(
            engine
                .self_evolve_target_conflict("ws-o", "self-evolve/x", &wt_s)
                .unwrap(),
            None
        );

        // Another workspace opened inside the worktree.
        let mut inside = workspace("ws-i", "x-sub", &local);
        inside.root_path = wt.join("crates").to_string_lossy().into_owned();
        engine.store.upsert_workspace(&inside).unwrap();
        assert!(
            engine
                .self_evolve_target_conflict("ws-o", "self-evolve/x", &wt_s)
                .unwrap()
                .is_some()
        );
        engine.store.delete_workspace("ws-i").unwrap();

        // Another workspace claiming the same branch.
        engine
            .store
            .upsert_workspace(&workspace("ws-c", "copy", &local))
            .unwrap();
        engine
            .mark_self_evolve_workspace("ws-c", "self-evolve/x", "/elsewhere", None)
            .unwrap();
        assert!(
            engine
                .self_evolve_target_conflict("ws-o", "self-evolve/x", &wt_s)
                .unwrap()
                .is_some()
        );
    }

    /// Review P2-1: when the record cannot be retired, a confirmed runner termination must not
    /// drop the retire intent that startup recovery needs to finish the close.
    #[tokio::test]
    async fn stop_keeps_retire_intent_when_retirement_fails_after_terminate() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-s", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        let ep = crate::runner_ipc_endpoint(dir.path(), "runner-stop");
        let server = fake_runner(&ep, Some(RunnerResponse::Ok));
        let mut p = pane("pane-s", &ws, &local, PaneStatus::Running);
        p.runner_socket = Some(ep.clone());
        engine.store.upsert_pane(&p).unwrap();
        let db = engine
            .store
            .db_path()
            .expect("file-backed store")
            .to_path_buf();
        let side = rusqlite::Connection::open(&db).unwrap();
        side.execute_batch(
            "CREATE TRIGGER inject_pane_delete_failure BEFORE DELETE ON panes \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();

        let ClientResponse::Error { code, .. } =
            engine.handle_stop_pane("pane-s".into(), false).await
        else {
            panic!("a failed retirement is reported");
        };
        assert_eq!(code, "storage");
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("runner received Terminate")
            .unwrap();
        assert!(terminate_marker(&engine, "pane-s").is_none());
        assert!(
            matches!(
                engine.retire_pending("pane-s"),
                Some((RetireReason::Closed, _))
            ),
            "startup can still finish the close"
        );
        assert!(engine.store.get_pane("pane-s").unwrap().is_some());
    }

    /// Review P1-3: the delete flow never derives a target from a name or root, and refuses a
    /// worktree another workspace still works in.
    #[tokio::test]
    async fn self_evolve_delete_requires_a_recorded_uniquely_owned_target() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let wt = engine
            .config
            .data_dir
            .join("self-evolve-worktrees")
            .join("tmate--y");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_s = wt.to_string_lossy().into_owned();

        let mut unmarked = workspace("ws-n", "self-evolve-y", &local);
        unmarked.root_path = wt_s.clone();
        engine.store.upsert_workspace(&unmarked).unwrap();
        let ClientResponse::Error { code, .. } = engine
            .handle_delete_self_evolve_worktree("ws-n".into())
            .await
        else {
            panic!("a name/root match alone must not be deletable");
        };
        assert_eq!(code, "invalid_workspace");

        let mut owner = workspace("ws-y", "self-evolve-y", &local);
        owner.root_path = wt_s.clone();
        engine.store.upsert_workspace(&owner).unwrap();
        engine
            .mark_self_evolve_workspace("ws-y", "self-evolve/y", &wt_s, None)
            .unwrap();
        // `ws-n` is still open in the same worktree.
        let ClientResponse::Error { code, .. } = engine
            .handle_delete_self_evolve_worktree("ws-y".into())
            .await
        else {
            panic!("a shared worktree must not be deleted");
        };
        assert_eq!(code, "shared_worktree");
        assert!(wt.is_dir());
        assert!(engine.store.get_workspace("ws-y").unwrap().is_some());
        assert!(engine.store.get_workspace("ws-n").unwrap().is_some());
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Engine whose Self-Evolve repo is a throwaway Git repo with a real worktree
    /// `<data_dir>/self-evolve-worktrees/tmate--<slug>` on branch `self-evolve/<slug>`, holding
    /// one uncommitted file. Returns `(engine, worktree, uncommitted file)`.
    async fn engine_with_git_worktree(
        dir: &std::path::Path,
        slug: &str,
    ) -> (
        std::sync::Arc<TmatedEngine>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("AGENTS.md"), "x").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let engine = TmatedEngine::initialize(crate::DaemonConfig {
            data_dir: dir.join("data"),
            config_dir: dir.join("config"),
            ipc_endpoint: dir.join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("ws-lifecycle".into()),
            runner_binary: None,
            repo_root_hint: Some(repo.clone()),
        })
        .await
        .expect("engine");
        let wt = engine
            .config
            .data_dir
            .join("self-evolve-worktrees")
            .join(format!("tmate--{slug}"));
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("self-evolve/{slug}"),
                &wt.to_string_lossy(),
            ],
        );
        let dirty = wt.join("crates").join("uncommitted.rs");
        std::fs::create_dir_all(dirty.parent().unwrap()).unwrap();
        std::fs::write(&dirty, "work in progress").unwrap();
        (engine, wt, dirty)
    }

    /// `(repo_root, repo_id)` as a Self-Evolve launch records them.
    fn repo_identity(repo: &std::path::Path) -> (String, String) {
        (
            std::fs::canonicalize(repo)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            tmate_self_evolve::ensure_repo_identity(repo).unwrap(),
        )
    }

    /// `(repo_root, repo_id, worktree_id)` as a Self-Evolve launch records them.
    fn launch_identity(repo: &std::path::Path, wt: &std::path::Path) -> (String, String, String) {
        let (root, id) = repo_identity(repo);
        (
            root,
            id,
            tmate_self_evolve::ensure_worktree_identity(wt).unwrap(),
        )
    }

    /// Review P1-1 (final): an ordinary workspace sitting at a renamed-away Self-Evolve
    /// instance's directory looks like its unique legacy owner, but that proves nothing: it is
    /// only classified, never given a target, and the directory is never deleted through it.
    #[tokio::test]
    async fn legacy_workspace_is_classified_without_a_deletion_target() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, wt, dirty) = engine_with_git_worktree(dir.path(), "legacy").await;
        let local = engine.node_id.clone();
        let mut occupant = workspace("ws-occ", "self-evolve-legacy", &local);
        occupant.name_pinned = true;
        occupant.root_path = wt.to_string_lossy().into_owned();
        engine.store.upsert_workspace(&occupant).unwrap();
        engine.store.delete_meta(SELF_EVOLVE_BACKFILL_KEY).unwrap();

        engine.backfill_legacy_self_evolve_markers();
        assert!(
            engine.is_self_evolve_workspace(&occupant),
            "kept, never auto-retired"
        );
        assert!(engine.self_evolve_metadata("ws-occ").is_none());

        let ClientResponse::Error { code, .. } = engine
            .handle_delete_self_evolve_worktree("ws-occ".into())
            .await
        else {
            panic!("a legacy workspace must not be deletable through Self-Evolve");
        };
        assert_eq!(code, "invalid_workspace");
        assert!(dirty.is_file(), "uncommitted work survives");
        assert!(engine.store.get_workspace("ws-occ").unwrap().is_some());
    }

    /// Review P1-2 (final): a non-Lead pane of another workspace working inside the worktree
    /// blocks the deletion; while a deletion holds the path, no pane or workspace may enter it.
    #[tokio::test]
    async fn self_evolve_delete_respects_other_live_pane_cwds_and_locks_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, wt, dirty) = engine_with_git_worktree(dir.path(), "guard").await;
        let (repo_s, repo_id, wt_id) = launch_identity(&dir.path().join("repo"), &wt);
        let local = engine.node_id.clone();
        let wt_s = wt.to_string_lossy().into_owned();
        let mut owner = workspace("ws-own", "self-evolve-guard", &local);
        owner.root_path = wt_s.clone();
        engine.store.upsert_workspace(&owner).unwrap();
        engine
            .mark_self_evolve_workspace(
                "ws-own",
                "self-evolve/guard",
                &wt_s,
                Some((&repo_s, &repo_id, &wt_id)),
            )
            .unwrap();

        // Another workspace rooted (and led) elsewhere; only its second pane works in the
        // worktree.
        let mut other = workspace("ws-oth", "proj", &local);
        other.root_path = dir.path().join("elsewhere").to_string_lossy().into_owned();
        other.lead_pane_id = Some("pane-lead".into());
        engine.store.upsert_workspace(&other).unwrap();
        let mut lead = pane("pane-lead", &other, &local, PaneStatus::Running);
        lead.working_dir = other.root_path.clone();
        let mut inside = pane("pane-in", &other, &local, PaneStatus::Running);
        inside.working_dir = wt.join("crates").to_string_lossy().into_owned();
        engine.store.upsert_pane(&lead).unwrap();
        engine.store.upsert_pane(&inside).unwrap();

        let ClientResponse::Error { code, message } = engine
            .handle_delete_self_evolve_worktree("ws-own".into())
            .await
        else {
            panic!("a worktree another pane works in must not be deleted");
        };
        assert_eq!(code, "shared_worktree");
        assert!(message.contains("pane-in"), "{message}");
        assert!(dirty.is_file(), "uncommitted work survives");
        assert!(engine.store.get_workspace("ws-own").unwrap().is_some());

        // The pane left; a deletion now holds the path.
        inside.status = PaneStatus::Completed;
        engine.store.upsert_pane(&inside).unwrap();
        let lock = engine
            .lock_self_evolve_target("ws-own", "self-evolve/guard", &wt_s)
            .unwrap()
            .expect("free target is locked");
        let sub = wt.join("crates").to_string_lossy().into_owned();
        assert!(
            engine.reserve_pane_create_at("ws-oth", Some(&sub)).is_err(),
            "no pane may be created inside a worktree being deleted"
        );
        let ClientResponse::Error { code, .. } =
            engine.handle_scan_workspace("local".into(), sub.clone(), None)
        else {
            panic!("no workspace may be scanned inside a worktree being deleted");
        };
        assert_eq!(code, "busy");
        assert!(
            engine
                .lock_self_evolve_target("ws-own", "self-evolve/guard", &wt_s)
                .unwrap()
                .is_err(),
            "one deletion per path"
        );
        // A pane that `cd`-ed in after the lock is caught by the final re-check.
        let mut late = pane("pane-late", &other, &local, PaneStatus::Running);
        late.working_dir = sub.clone();
        engine.store.upsert_pane(&late).unwrap();
        assert!(
            engine
                .recheck_locked_self_evolve_target("ws-own", "self-evolve/guard", &wt_s)
                .unwrap()
                .is_some()
        );
        engine.store.delete_pane("pane-late").unwrap();
        drop(lock);
        assert!(
            engine
                .reserve_pane_create_at("ws-oth", Some(&sub))
                .unwrap()
                .is_some()
        );

        // With no other work inside, the deletion goes through.
        let resp = engine
            .handle_delete_self_evolve_worktree("ws-own".into())
            .await;
        assert!(
            !matches!(resp, ClientResponse::Error { .. }),
            "unique owner deletes: {resp:?}"
        );
        assert!(!wt.exists());
        assert!(engine.store.get_workspace("ws-own").unwrap().is_none());
    }

    /// Review P1 (final): a create reserved in another workspace before the deletion took its
    /// lock — not yet committed as a pane record — blocks the deletion like a live pane.
    #[tokio::test]
    async fn self_evolve_delete_refuses_a_reserved_uncommitted_create_inside_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, wt, dirty) = engine_with_git_worktree(dir.path(), "resv").await;
        let (repo_s, repo_id, wt_id) = launch_identity(&dir.path().join("repo"), &wt);
        let local = engine.node_id.clone();
        let wt_s = wt.to_string_lossy().into_owned();
        let mut owner = workspace("ws-own", "self-evolve-resv", &local);
        owner.root_path = wt_s.clone();
        engine.store.upsert_workspace(&owner).unwrap();
        engine
            .mark_self_evolve_workspace(
                "ws-own",
                "self-evolve/resv",
                &wt_s,
                Some((&repo_s, &repo_id, &wt_id)),
            )
            .unwrap();
        let mut other = workspace("ws-oth", "proj", &local);
        other.root_path = dir.path().join("elsewhere").to_string_lossy().into_owned();
        engine.store.upsert_workspace(&other).unwrap();

        let sub = wt.join("crates").to_string_lossy().into_owned();
        let reservation = engine
            .reserve_pane_create_at("ws-oth", Some(&sub))
            .unwrap()
            .expect("reserved");
        let ClientResponse::Error { code, message } = engine
            .handle_delete_self_evolve_worktree("ws-own".into())
            .await
        else {
            panic!("an in-flight create inside the worktree must block the deletion");
        };
        assert_eq!(code, "shared_worktree");
        assert!(message.contains("ws-oth"), "{message}");
        assert!(dirty.is_file(), "uncommitted work survives");
        assert!(
            engine
                .lock_self_evolve_target("ws-own", "self-evolve/resv", &wt_s)
                .unwrap()
                .is_err()
        );

        // Once the create finished (record committed or abandoned) the reservation is gone.
        drop(reservation);
        assert!(
            engine
                .lock_self_evolve_target("ws-own", "self-evolve/resv", &wt_s)
                .unwrap()
                .is_ok()
        );
    }

    fn link_dir(target: &std::path::Path, link: &std::path::Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link).is_ok()
                || std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .output()
                    .is_ok_and(|o| o.status.success())
        }
    }

    /// Review P1 (final): `..`, symlink and NTFS junction aliases of the worktree are the same
    /// directory for every occupancy check and the deletion path fence.
    #[tokio::test]
    async fn self_evolve_conflicts_see_through_path_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let wt = dir.path().join("wt").join("tmate--x");
        std::fs::create_dir_all(wt.join("crates")).unwrap();
        let wt_s = wt.to_string_lossy().into_owned();
        let mut owner = workspace("ws-o", "self-evolve-x", &local);
        owner.root_path = wt_s.clone();
        engine.store.upsert_workspace(&owner).unwrap();
        let mut other = workspace("ws-oth", "proj", &local);
        other.root_path = dir.path().join("elsewhere").to_string_lossy().into_owned();
        engine.store.upsert_workspace(&other).unwrap();

        let dotdot = dir
            .path()
            .join("wt")
            .join("other")
            .join("..")
            .join("tmate--x")
            .join("crates")
            .join("not-yet");
        let link = dir.path().join("alias");
        let mut aliases = vec![dotdot.to_string_lossy().into_owned()];
        if link_dir(&wt, &link) {
            aliases.push(link.join("crates").to_string_lossy().into_owned());
        } else {
            eprintln!("skipping symlink/junction alias: cannot create a directory link");
        }
        assert_eq!(
            normalize_path_for_compare(&aliases[0]),
            normalize_path_for_compare(&wt.join("crates").join("not-yet").to_string_lossy())
        );

        for alias in &aliases {
            let mut p = pane("pane-alias", &other, &local, PaneStatus::Running);
            p.working_dir = alias.clone();
            engine.store.upsert_pane(&p).unwrap();
            assert!(
                engine
                    .self_evolve_target_conflict("ws-o", "self-evolve/x", &wt_s)
                    .unwrap()
                    .is_some(),
                "pane in {alias} occupies the worktree"
            );
            engine.store.delete_pane("pane-alias").unwrap();

            let lock = engine
                .lock_self_evolve_target("ws-o", "self-evolve/x", &wt_s)
                .unwrap()
                .expect("free target is locked");
            assert!(
                engine
                    .reserve_pane_create_at("ws-oth", Some(alias))
                    .is_err(),
                "no create through alias {alias}"
            );
            assert!(engine.path_is_being_deleted(alias));
            drop(lock);
        }
    }

    /// Review P2 (final): after a daemon restart the exited runner's ring had wrapped, so the
    /// replay starts past a reconnected viewer's offset; the viewer's gap catch-up read must
    /// still find the record, and retirement follows it.
    #[tokio::test]
    async fn wrapped_ring_restart_tail_keeps_the_pane_readable_for_the_gap_catch_up() {
        use crate::env_sync_tests::{test_mock_runner_info, test_runner_ipc_endpoint};
        const RING_START: u64 = 4096;
        const RETAINED: &[u8] = b"retained-ring-after-wrap|written-while-daemon-was-down";
        let end = RING_START + RETAINED.len() as u64;

        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "wrap-tail");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(&srv_ep).unwrap();
        let mock = tokio::spawn(async move {
            loop {
                #[cfg(windows)]
                let mut stream = {
                    let srv = tokio::net::windows::named_pipe::ServerOptions::new()
                        .create(&srv_ep)
                        .unwrap();
                    srv.connect().await.unwrap();
                    srv
                };
                #[cfg(unix)]
                let mut stream = listener.accept().await.unwrap().0;
                tokio::spawn(async move {
                    let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await else {
                        return;
                    };
                    let resp = match req {
                        RunnerRequest::GetInfo => {
                            let mut info = test_mock_runner_info("run-w", "pane-w", 4243);
                            info.running = false;
                            info.exit_code = Some(0);
                            info.total_bytes_written = end;
                            info.ring_start_offset = RING_START;
                            RunnerResponse::Info(Box::new(info))
                        }
                        RunnerRequest::ReadOutput { since_offset, .. } => {
                            let from = since_offset.clamp(RING_START, end) - RING_START;
                            RunnerResponse::Output {
                                next_offset: end,
                                data: RETAINED[from as usize..].to_vec(),
                                exited: true,
                                exit_code: Some(0),
                                working_dir: None,
                                detected_agent: None,
                                detected_agent_checked: false,
                                last_command_exit_code: None,
                                total_history_lines: None,
                                history_oldest_seq: None,
                                history_generation: None,
                            }
                        }
                        _ => RunnerResponse::Ok,
                    };
                    let _ = write_frame(&mut stream, &resp).await;
                });
            }
        });

        let ws = workspace("ws-w", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        let mut exited = pane("pane-w", &ws, &local, PaneStatus::Completed);
        exited.runner_socket = Some(endpoint.clone());
        engine.store.upsert_pane(&exited).unwrap();
        engine
            .mark_retire_pending("pane-w", RetireReason::Exited, Some(&endpoint))
            .unwrap();
        assert_eq!(
            engine.resume_pending_retirements().await,
            vec!["pane-w".to_string()]
        );

        // A viewer that held only 10 bytes before the restart reconnects.
        let viewer_offset = 10u64;
        let mut rx = engine.pane_output_tx.subscribe();
        engine
            .active_l1_subscribers
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(!engine.retire_exited_after_tail_drain(&exited));

        let first_start = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut first = None;
            loop {
                let chunk = rx.recv().await.expect("output stream");
                if chunk.pane_id != "pane-w" {
                    continue;
                }
                first.get_or_insert(chunk.next_offset - chunk.data.len() as u64);
                if chunk.exited {
                    return first.unwrap();
                }
            }
        })
        .await
        .expect("replay and exit delivered");
        assert!(
            first_start > viewer_offset,
            "the replay starts past the viewer: it sees a gap"
        );

        // The Desktop's catch-up read arrives after the exit chunk (asynchronously).
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(
            engine.store.get_pane("pane-w").unwrap().is_some(),
            "not retired before the gapped viewer caught up"
        );
        let resp = engine
            .handle_request(ClientEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: "wrap-catchup".into(),
                idempotency_key: None,
                request: ClientRequest::ReadTerminal {
                    pane_id: "pane-w".into(),
                    since_offset: viewer_offset,
                    wait_ms: None,
                },
            })
            .await;
        let ClientResponse::Terminal(chunk) = resp else {
            panic!("catch-up read served: {resp:?}");
        };
        assert_eq!(chunk.data, RETAINED);
        assert_eq!(chunk.next_offset, end);
        for _ in 0..100 {
            if engine.store.get_pane("pane-w").unwrap().is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            engine.store.get_pane("pane-w").unwrap().is_none(),
            "retired right after the catch-up"
        );
        mock.abort();
    }

    #[tokio::test]
    async fn explicit_delete_fences_creates_and_records_every_runner() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-e", "self-evolve-x", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .mark_self_evolve_workspace("ws-e", "self-evolve/x", "/wt/x", None)
            .unwrap();

        // A create that reserved the workspace before the fence must finish first.
        let early = engine
            .reserve_pane_create_at("ws-e", None)
            .unwrap()
            .expect("reserved");
        let fence = engine.begin_workspace_delete("ws-e").expect("fenced");
        assert!(engine.begin_workspace_delete("ws-e").is_none());
        assert!(
            engine
                .reserve_pane_create_at("ws-e", None)
                .unwrap()
                .is_none(),
            "no new create while deleting"
        );
        assert!(matches!(
            engine.delete_fenced_workspace("ws-e").unwrap(),
            FencedDelete::Busy(live) if live.is_empty()
        ));
        assert!(
            !engine
                .wait_pane_creates_drained("ws-e", std::time::Duration::from_millis(100))
                .await
        );
        // That create committed a pane after the deletion took its snapshot.
        let late_ep = unreachable_endpoint(dir.path(), "runner-late");
        let mut late = pane("pane-late", &ws, &local, PaneStatus::Running);
        late.runner_socket = Some(late_ep.clone());
        assert!(engine.insert_created_local_pane(&late).unwrap());
        drop(early);
        assert!(
            engine
                .wait_pane_creates_drained("ws-e", std::time::Duration::from_millis(100))
                .await
        );
        assert!(engine.store.get_workspace("ws-e").unwrap().is_some());

        // The final re-check reports the new live pane instead of deleting under it.
        assert!(matches!(
            engine.delete_fenced_workspace("ws-e").unwrap(),
            FencedDelete::Busy(live) if live == vec!["pane-late".to_string()]
        ));
        // Stopped (Self-Evolve keeps the record), still bound to its runner.
        engine
            .store
            .upsert_pane(&PaneRecord {
                status: PaneStatus::Completed,
                ..late
            })
            .unwrap();
        let FencedDelete::Deleted(runners) = engine.delete_fenced_workspace("ws-e").unwrap() else {
            panic!("expected deletion");
        };
        assert_eq!(runners, vec![("pane-late".to_string(), late_ep.clone())]);
        assert_eq!(
            terminate_marker(&engine, "pane-late"),
            Some(late_ep.clone())
        );
        assert!(engine.store.get_workspace("ws-e").unwrap().is_none());
        assert!(engine.store.get_pane("pane-late").unwrap().is_none());
        assert!(!engine.is_self_evolve_workspace(&ws));
        assert!(engine.terminate_retired_runner("pane-late", &late_ep).await);
        assert!(terminate_marker(&engine, "pane-late").is_none());
        drop(fence);
        assert!(engine.pending_pane_creates.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deferred_workspace_retire_is_durable_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-a", "proj", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .store
            .upsert_pane(&pane("pane-old", &ws, &local, PaneStatus::Completed))
            .unwrap();

        let reservation = engine
            .reserve_pane_create_at("ws-a", None)
            .unwrap()
            .expect("reserved");
        engine
            .retire_local_pane("pane-old", RetireReason::Closed, None)
            .unwrap();
        assert_eq!(
            engine
                .store
                .list_meta_with_prefix(WORKSPACE_RETIRE_PREFIX)
                .unwrap()
                .len(),
            1,
            "deferred cleanup is committed with the retirement"
        );
        // Simulate a daemon stop: the in-memory reservation vanishes without a release.
        std::mem::forget(reservation);
        engine.pending_pane_creates.lock().unwrap().clear();

        engine.resume_pending_retirements().await;
        assert!(engine.store.get_workspace("ws-a").unwrap().is_none());
        assert!(tombstoned(&engine, "workspace_deleted", "ws-a"));
        assert!(
            engine
                .store
                .list_meta_with_prefix(WORKSPACE_RETIRE_PREFIX)
                .unwrap()
                .is_empty()
        );

        // A workspace that got a new pane meanwhile is kept; the marker is dropped.
        let ws_b = workspace("ws-b", "proj", &local);
        engine.store.upsert_workspace(&ws_b).unwrap();
        engine
            .store
            .upsert_pane(&pane("pane-b", &ws_b, &local, PaneStatus::Running))
            .unwrap();
        engine
            .store
            .set_meta(&workspace_retire_key("ws-b"), "1")
            .unwrap();
        engine.resume_pending_retirements().await;
        assert!(engine.store.get_workspace("ws-b").unwrap().is_some());
        assert!(
            engine
                .store
                .list_meta_with_prefix(WORKSPACE_RETIRE_PREFIX)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn retire_outcome_separates_kept_self_evolve_from_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let ws = workspace("ws-e", "tmate", &local);
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .mark_self_evolve_workspace("ws-e", "self-evolve/e", "/wt/e", None)
            .unwrap();
        engine
            .store
            .upsert_pane(&pane("pane-e", &ws, &local, PaneStatus::Completed))
            .unwrap();
        engine
            .store
            .upsert_pane(&pane("pane-live", &ws, &local, PaneStatus::Running))
            .unwrap();

        assert!(matches!(
            engine
                .try_retire_local_pane("pane-e", RetireReason::Closed, None)
                .unwrap(),
            RetireOutcome::Kept(Some(_))
        ));
        // The closed runner's terminate intent replaces any pending retire marker.
        assert_eq!(
            engine.terminate_marker("pane-e").map(|m| m.endpoint),
            Some("runner-pane-e".to_string())
        );
        assert!(
            engine
                .store
                .get_meta(&format!("{RETIRE_PENDING_PREFIX}pane-e"))
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            engine
                .try_retire_local_pane("pane-live", RetireReason::Closed, None)
                .unwrap(),
            RetireOutcome::Skipped
        ));
        assert!(matches!(
            engine
                .try_retire_local_pane("pane-missing", RetireReason::Closed, None)
                .unwrap(),
            RetireOutcome::Skipped
        ));
    }

    #[tokio::test]
    async fn legacy_self_evolve_workspaces_are_backfilled_once_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let mut pinned = workspace("ws-p", "self-evolve-fix", &local);
        pinned.name_pinned = true;
        let mut renamed = workspace("ws-r", "my-fix", &local);
        renamed.name_pinned = true;
        renamed.root_path = engine
            .config
            .data_dir
            .join("self-evolve-worktrees")
            .join("tmate--fix")
            .to_string_lossy()
            .into_owned();
        let auto = workspace("ws-a", "self-evolve-notes", &local);
        let remote = {
            let mut w = workspace("ws-x", "self-evolve-peer", "peer-node");
            w.name_pinned = true;
            w
        };
        let solo_dir = engine
            .config
            .data_dir
            .join("self-evolve-worktrees")
            .join("tmate--solo");
        let mut solo = workspace("ws-s", "solo", &local);
        solo.name_pinned = true;
        solo.root_path = solo_dir.to_string_lossy().into_owned();
        for w in [&pinned, &renamed, &auto, &remote, &solo] {
            engine.store.upsert_workspace(w).unwrap();
        }
        // A name-only match needs its worktree directory to still exist.
        std::fs::create_dir_all(
            engine
                .config
                .data_dir
                .join("self-evolve-worktrees")
                .join("tmate--fix"),
        )
        .unwrap();
        std::fs::create_dir_all(&solo_dir).unwrap();
        engine.store.delete_meta(SELF_EVOLVE_BACKFILL_KEY).unwrap();

        engine.backfill_legacy_self_evolve_markers();
        // Review P1-3: `ws-p` (name) and `ws-r` (root) both point at `tmate--fix`; neither
        // provably owns it, so both are only classified and neither gets a deletion target.
        assert!(engine.is_self_evolve_workspace(&pinned));
        assert!(engine.self_evolve_metadata("ws-p").is_none());
        assert!(engine.is_self_evolve_workspace(&renamed));
        assert!(engine.self_evolve_metadata("ws-r").is_none());
        // Review P1-1 (final): even a workspace rooted exactly at an existing worktree with no
        // competitor is only classified — its current root cannot prove historical ownership.
        assert!(engine.is_self_evolve_workspace(&solo));
        assert!(engine.self_evolve_metadata("ws-s").is_none());
        assert!(!engine.is_self_evolve_workspace(&auto));
        assert!(!engine.is_self_evolve_workspace(&remote));

        // After the one-time backfill, a later rename / `cd` keeps the classification and a
        // new prefix-only workspace is not adopted.
        let mut later = workspace("ws-l", "self-evolve-late", &local);
        later.name_pinned = true;
        engine.store.upsert_workspace(&later).unwrap();
        engine.backfill_legacy_self_evolve_markers();
        assert!(!engine.is_self_evolve_workspace(&later));
    }

    #[tokio::test]
    async fn peer_snapshot_honors_only_the_snapshot_peers_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        engine
            .store
            .upsert_server(&tmate_domain::ServerRecord {
                id: "peer-a".into(),
                node_id: Some("node-a".into()),
                source: tmate_domain::ServerSource::MeshPeer,
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .append_local_causal_event("node-impostor", "pane_deleted", "pane-x", "{}")
            .unwrap();
        engine
            .store
            .append_local_causal_event("node-a", "pane_deleted", "pane-y", "{}")
            .unwrap();
        let ws = workspace("ws-p", "repo", "peer-a");
        let remote = |id: &str| {
            let mut p = pane(id, &ws, "peer-a", PaneStatus::Running);
            p.runner_socket = None;
            p
        };
        let (upserted, _) = engine.apply_authoritative_peer_panes(
            "peer-a",
            Some("node-a"),
            vec![remote("pane-x"), remote("pane-y")],
        );
        assert_eq!(upserted, 2);
        assert!(
            engine.store.get_pane("pane-x").unwrap().is_some(),
            "a non-owner tombstone never hides the peer's pane"
        );
        assert!(
            engine.store.get_pane("pane-y").unwrap().is_none(),
            "the peer's own tombstone blocks the late snapshot"
        );
    }

    /// `path` relative to the process cwd (`..` up to the shared root, then down); `None`
    /// across Windows drives.
    fn relative_to_cwd(path: &std::path::Path) -> Option<std::path::PathBuf> {
        use std::path::Component;
        let cwd = std::env::current_dir().ok()?;
        let path = std::path::absolute(path).ok()?;
        fn anchor(p: &std::path::Path) -> Vec<Component<'_>> {
            p.components()
                .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
                .collect()
        }
        if anchor(&cwd) != anchor(&path) {
            return None;
        }
        let skip = anchor(&cwd).len();
        let mut rel = std::path::PathBuf::new();
        for _ in cwd.components().skip(skip) {
            rel.push("..");
        }
        for c in path.components().skip(skip) {
            rel.push(c.as_os_str());
        }
        Some(rel)
    }

    /// Review P1: a relative `working_dir` names the same directory as its absolute form for
    /// every occupancy check and the deletion path fence.
    #[tokio::test]
    async fn self_evolve_fences_see_relative_working_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let wt = dir.path().join("wt").join("tmate--rel");
        std::fs::create_dir_all(wt.join("crates")).unwrap();
        let wt_s = wt.to_string_lossy().into_owned();
        let Some(rel) = relative_to_cwd(&wt.join("crates")) else {
            eprintln!("skipping: tempdir and cwd are on different drives");
            return;
        };
        let rel = rel.to_string_lossy().into_owned();
        assert!(!std::path::Path::new(&rel).is_absolute());
        assert_eq!(
            normalize_path_for_compare(&rel),
            normalize_path_for_compare(&wt.join("crates").to_string_lossy())
        );
        let mut owner = workspace("ws-o", "self-evolve-rel", &local);
        owner.root_path = wt_s.clone();
        engine.store.upsert_workspace(&owner).unwrap();
        let mut other = workspace("ws-oth", "proj", &local);
        other.root_path = dir.path().join("elsewhere").to_string_lossy().into_owned();
        engine.store.upsert_workspace(&other).unwrap();

        // A reserved create and a live pane at the relative path both occupy the worktree.
        let reservation = engine
            .reserve_pane_create_at("ws-oth", Some(&rel))
            .unwrap()
            .expect("reserved");
        assert!(
            engine
                .self_evolve_target_conflict("ws-o", "self-evolve/rel", &wt_s)
                .unwrap()
                .is_some(),
            "a create reserved at {rel} occupies the worktree"
        );
        drop(reservation);
        let mut p = pane("pane-rel", &other, &local, PaneStatus::Running);
        p.working_dir = rel.clone();
        engine.store.upsert_pane(&p).unwrap();
        assert!(
            engine
                .self_evolve_target_conflict("ws-o", "self-evolve/rel", &wt_s)
                .unwrap()
                .is_some(),
            "a pane at {rel} occupies the worktree"
        );
        engine.store.delete_pane("pane-rel").unwrap();

        let lock = engine
            .lock_self_evolve_target("ws-o", "self-evolve/rel", &wt_s)
            .unwrap()
            .expect("free target is locked");
        assert!(
            engine.reserve_pane_create_at("ws-oth", Some(&rel)).is_err(),
            "no create through relative path {rel}"
        );
        assert!(engine.path_is_being_deleted(&rel));
        drop(lock);
    }

    fn has_branch(repo: &std::path::Path, branch: &str) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["show-ref", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Review P1: with the worktree directory gone, git cleanup runs only in the repository
    /// recorded at launch; an unrecorded or vanished root never falls back to another
    /// repository (here the daemon's repo hint) and deletes its same-named branch.
    #[tokio::test]
    async fn self_evolve_delete_with_missing_worktree_never_touches_another_repos_branch() {
        let dir = tempfile::tempdir().unwrap();
        // `dir/repo` is the daemon's re-resolvable repo hint.
        let (engine, _wt, _dirty) = engine_with_git_worktree(dir.path(), "unrelated").await;
        let hint_repo = dir.path().join("repo");
        let local = engine.node_id.clone();
        let worktrees = engine.config.data_dir.join("self-evolve-worktrees");
        let branch = "self-evolve/miss";
        git(&hint_repo, &["branch", branch]);

        let orig = dir.path().join("orig");
        std::fs::create_dir_all(&orig).unwrap();
        git(&orig, &["init", "-q"]);
        git(&orig, &["config", "user.email", "t@example.com"]);
        git(&orig, &["config", "user.name", "t"]);
        std::fs::write(orig.join("README"), "x").unwrap();
        git(&orig, &["add", "."]);
        git(&orig, &["commit", "-qm", "init"]);
        // The launched worktree of the recorded repository; its directory is deleted below
        // while git still registers it.
        let wt = worktrees.join("tmate--miss");
        let wt_s = wt.to_string_lossy().into_owned();
        git(&orig, &["worktree", "add", "-q", "-b", branch, &wt_s]);
        let (orig_s, orig_id, wt_id) = launch_identity(&orig, &wt);
        std::fs::remove_dir_all(&wt).unwrap();
        let gone = dir.path().join("gone-repo").to_string_lossy().into_owned();

        for (idx, recorded) in [
            None,
            Some((gone.as_str(), orig_id.as_str(), wt_id.as_str())),
            Some((orig_s.as_str(), orig_id.as_str(), wt_id.as_str())),
        ]
        .into_iter()
        .enumerate()
        {
            let ws_id = format!("ws-miss-{idx}");
            let mut ws = workspace(&ws_id, "self-evolve-miss", &local);
            ws.root_path = wt_s.clone();
            engine.store.upsert_workspace(&ws).unwrap();
            engine
                .mark_self_evolve_workspace(&ws_id, branch, &wt_s, recorded)
                .unwrap();
            let resp = engine
                .handle_delete_self_evolve_worktree(ws_id.clone())
                .await;
            assert!(
                !matches!(resp, ClientResponse::Error { .. }),
                "record cleanup succeeds ({recorded:?}): {resp:?}"
            );
            assert!(engine.store.get_workspace(&ws_id).unwrap().is_none());
            assert!(
                has_branch(&hint_repo, branch),
                "another repository's same-named branch survives ({recorded:?})"
            );
        }
        assert!(
            !has_branch(&orig, branch),
            "the recorded original repository's branch is deleted"
        );
    }

    /// Review P1: a recorded repository path that an independent repository took over (same
    /// path, same-named branch) fails the recorded identity check, so git cleanup is skipped:
    /// the newcomer's branch survives and only the workspace record is cleared.
    #[tokio::test]
    async fn self_evolve_delete_skips_git_when_another_repo_took_over_the_recorded_path() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let worktrees = engine.config.data_dir.join("self-evolve-worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();
        let branch = "self-evolve/takeover";
        let init_repo = |repo: &std::path::Path| {
            std::fs::create_dir_all(repo).unwrap();
            git(repo, &["init", "-q"]);
            git(repo, &["config", "user.email", "t@example.com"]);
            git(repo, &["config", "user.name", "t"]);
            std::fs::write(repo.join("README"), "x").unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-qm", "init"]);
            git(repo, &["branch", branch]);
        };
        let repo = dir.path().join("proj");
        init_repo(&repo);
        let (repo_s, orig_id) = repo_identity(&repo);

        // The original repository is replaced by an independent one at the same path.
        std::fs::remove_dir_all(&repo).unwrap();
        init_repo(&repo);

        let wt_s = worktrees
            .join("tmate--takeover")
            .to_string_lossy()
            .into_owned();
        let mut ws = workspace("ws-take", "self-evolve-takeover", &local);
        ws.root_path = wt_s.clone();
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .mark_self_evolve_workspace(
                "ws-take",
                branch,
                &wt_s,
                Some((&repo_s, &orig_id, "wt-gone")),
            )
            .unwrap();
        let resp = engine
            .handle_delete_self_evolve_worktree("ws-take".into())
            .await;
        assert!(
            !matches!(resp, ClientResponse::Error { .. }),
            "record cleanup succeeds: {resp:?}"
        );
        assert!(engine.store.get_workspace("ws-take").unwrap().is_none());
        assert!(
            has_branch(&repo, branch),
            "the independent repository's same-named branch survives"
        );
    }

    /// Review P1: the worktree path was reused by another branch of the same repository; it
    /// is not registered on the recorded `self-evolve/*` branch, so no
    /// `git worktree remove --force` runs and the new worktree's untracked files survive.
    #[tokio::test]
    async fn self_evolve_delete_never_force_removes_a_worktree_reused_by_another_branch() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, wt, _dirty) = engine_with_git_worktree(dir.path(), "reuse").await;
        let repo = dir.path().join("repo");
        let (repo_s, repo_id, wt_id) = launch_identity(&repo, &wt);
        let local = engine.node_id.clone();
        let wt_s = wt.to_string_lossy().into_owned();
        let mut ws = workspace("ws-reuse", "self-evolve-reuse", &local);
        ws.root_path = wt_s.clone();
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .mark_self_evolve_workspace(
                "ws-reuse",
                "self-evolve/reuse",
                &wt_s,
                Some((&repo_s, &repo_id, &wt_id)),
            )
            .unwrap();

        // The Self-Evolve worktree went away and a personal branch now lives at its path.
        git(&repo, &["worktree", "remove", "--force", &wt_s]);
        git(&repo, &["worktree", "add", "-q", "-b", "personal", &wt_s]);
        let untracked = wt.join("notes.txt");
        std::fs::write(&untracked, "personal work").unwrap();

        let resp = engine
            .handle_delete_self_evolve_worktree("ws-reuse".into())
            .await;
        assert!(
            !matches!(resp, ClientResponse::Error { .. }),
            "record cleanup succeeds: {resp:?}"
        );
        assert!(engine.store.get_workspace("ws-reuse").unwrap().is_none());
        assert!(untracked.is_file(), "the reused worktree's files survive");
        assert!(has_branch(&repo, "personal"));
    }

    /// Review P1: the Self-Evolve worktree was removed and re-created at the same path on the
    /// same branch of the same repository. The new instance lacks the recorded worktree
    /// token, so neither `git worktree remove --force` nor `branch -D` runs: its untracked
    /// files and branch survive, even once its directory is gone and pruned as well.
    #[tokio::test]
    async fn self_evolve_delete_never_removes_a_worktree_recreated_on_the_same_branch() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, wt, _dirty) = engine_with_git_worktree(dir.path(), "again").await;
        let repo = dir.path().join("repo");
        let branch = "self-evolve/again";
        let (repo_s, repo_id, wt_id) = launch_identity(&repo, &wt);
        let local = engine.node_id.clone();
        let wt_s = wt.to_string_lossy().into_owned();

        git(&repo, &["worktree", "remove", "--force", &wt_s]);
        git(&repo, &["worktree", "add", "-q", &wt_s, branch]);
        let untracked = wt.join("notes.txt");
        std::fs::write(&untracked, "new instance work").unwrap();

        for (ws_id, drop_dir) in [("ws-again", false), ("ws-again-gone", true)] {
            if drop_dir {
                std::fs::remove_dir_all(&wt).unwrap();
                git(&repo, &["worktree", "prune"]);
            }
            let mut ws = workspace(ws_id, "self-evolve-again", &local);
            ws.root_path = wt_s.clone();
            engine.store.upsert_workspace(&ws).unwrap();
            engine
                .mark_self_evolve_workspace(ws_id, branch, &wt_s, Some((&repo_s, &repo_id, &wt_id)))
                .unwrap();
            let resp = engine
                .handle_delete_self_evolve_worktree(ws_id.into())
                .await;
            assert!(
                !matches!(resp, ClientResponse::Error { .. }),
                "record cleanup succeeds: {resp:?}"
            );
            assert!(engine.store.get_workspace(ws_id).unwrap().is_none());
            assert!(
                has_branch(&repo, branch),
                "the new instance's branch survives"
            );
            if !drop_dir {
                assert!(
                    untracked.is_file(),
                    "the new instance's untracked files survive"
                );
            }
        }
    }
    /// Review P2: successive catch-up reads never extend the exit-tail wait past its hard
    /// total, and a shutdown wake-up reports that the caller must not retire.
    #[tokio::test]
    async fn exit_tail_catchup_wait_has_a_hard_deadline_and_reports_shutdown() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        engine
            .active_l1_subscribers
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        // A viewer keeps issuing gap reads faster than the next-read window.
        let notify = engine.register_exit_tail_catchup("pane-d", 4096);
        let reader = {
            let engine = engine.clone();
            tokio::spawn(async move {
                loop {
                    engine.note_exit_tail_catchup_read("pane-d", 0);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        };
        let (_shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let started = Instant::now();
        let shutdown = engine
            .wait_for_exit_tail_catchups_within(
                "pane-d",
                &notify,
                &mut shutdown_rx,
                Duration::from_secs(5),
                Duration::from_millis(300),
                Duration::from_millis(600),
            )
            .await;
        reader.abort();
        assert!(!shutdown);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "bounded by the total deadline: {:?}",
            started.elapsed()
        );
        assert!(
            !engine
                .exit_tail_catchups
                .lock()
                .unwrap()
                .contains_key("pane-d")
        );

        // Daemon shutdown wakes the wait, which reports it instead of retiring.
        let notify = engine.register_exit_tail_catchup("pane-s", 4096);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = shutdown_tx.send(true);
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(shutdown_tx);
        });
        let started = Instant::now();
        let shutdown = engine
            .wait_for_exit_tail_catchups_within(
                "pane-s",
                &notify,
                &mut shutdown_rx,
                Duration::from_secs(5),
                Duration::from_millis(300),
                Duration::from_secs(10),
            )
            .await;
        assert!(shutdown, "woken by shutdown");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// A launched Self-Evolve worktree whose directory (here the whole worktrees root) was
    /// removed from disk by hand still deletes: the workspace and pane records are cleared
    /// and the recorded repository's branch and stale registration are cleaned up.
    #[tokio::test]
    async fn self_evolve_delete_succeeds_after_the_worktree_dir_was_removed_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, wt, _dirty) = engine_with_git_worktree(dir.path(), "rm").await;
        let repo = dir.path().join("repo");
        let (repo_s, repo_id, wt_id) = launch_identity(&repo, &wt);
        let local = engine.node_id.clone();
        let wt_s = wt.to_string_lossy().into_owned();
        let mut ws = workspace("ws-rm", "self-evolve-rm", &local);
        ws.root_path = wt_s.clone();
        engine.store.upsert_workspace(&ws).unwrap();
        engine
            .mark_self_evolve_workspace(
                "ws-rm",
                "self-evolve/rm",
                &wt_s,
                Some((&repo_s, &repo_id, &wt_id)),
            )
            .unwrap();
        let mut stopped = pane("pane-rm", &ws, &local, PaneStatus::Completed);
        stopped.runner_socket = None;
        engine.store.upsert_pane(&stopped).unwrap();
        std::fs::remove_dir_all(wt.parent().unwrap()).unwrap();

        let resp = engine
            .handle_delete_self_evolve_worktree("ws-rm".into())
            .await;
        assert!(
            !matches!(resp, ClientResponse::Error { .. }),
            "a missing directory never blocks the deletion: {resp:?}"
        );
        assert!(engine.store.get_workspace("ws-rm").unwrap().is_none());
        assert!(engine.store.get_pane("pane-rm").unwrap().is_none());
        assert!(engine.self_evolve_metadata("ws-rm").is_none());
        assert!(!has_branch(&repo, "self-evolve/rm"));
        let listed = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        assert!(!String::from_utf8_lossy(&listed.stdout).contains("tmate--rm"));
    }

    /// Startup migration → delete: a pre-marker workspace the migration classified from its
    /// name or root (a `{}` marker) is display-only and never deletable, even once its folder is
    /// gone. Only the branch + worktree recorded at launch authorize a deletion (see
    /// `self_evolve_delete_succeeds_after_the_worktree_dir_was_removed_from_disk`).
    #[tokio::test]
    async fn self_evolve_delete_refuses_migrated_classifications_whose_dir_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let local = engine.node_id.clone();
        let worktrees = engine.config.data_dir.join("self-evolve-worktrees");
        let gone_root = |slug: &str| {
            worktrees
                .join(format!("tmate--{slug}"))
                .to_string_lossy()
                .into_owned()
        };
        let delete = |id: &str| engine.handle_delete_self_evolve_worktree(id.into());
        let refused = |code: &'static str| {
            move |resp: ClientResponse| match resp {
                ClientResponse::Error { code: c, .. } => assert_eq!(c, code),
                other => panic!("expected {code}, got {other:?}"),
            }
        };
        refused("not_found")(delete("ws-missing").await);

        // Startup migration classifies a pinned pre-marker workspace rooted in the managed
        // worktrees dir (its folder gone), plus one named `self-evolve-*` whose worktree still
        // exists, whose folder is removed afterwards.
        let mut legacy = workspace("ws-leg", "self-evolve-leg", &local);
        legacy.name_pinned = true;
        legacy.root_path = gone_root("leg");
        let named_wt = worktrees.join("tmate--nleg");
        std::fs::create_dir_all(&named_wt).unwrap();
        let mut named_legacy = workspace("ws-nleg", "self-evolve-nleg", &local);
        named_legacy.name_pinned = true;
        named_legacy.root_path = dir.path().join("nleg-root").to_string_lossy().into_owned();
        // Unmarked, directory gone: only named `self-evolve-*` (unpinned), or rooted in the
        // managed worktrees dir (unpinned), or neither.
        let mut named = workspace("ws-nam", "self-evolve-nam", &local);
        named.root_path = dir.path().join("moved-away").to_string_lossy().into_owned();
        let mut managed_root = workspace("ws-mgd", "mgd", &local);
        managed_root.root_path = gone_root("mgd");
        let mut plain = workspace("ws-plain", "notes", &local);
        plain.root_path = dir.path().join("nowhere").to_string_lossy().into_owned();
        let all = [&legacy, &named_legacy, &named, &managed_root, &plain];
        for ws in all {
            engine.store.upsert_workspace(ws).unwrap();
            let live = pane(&format!("pane-{}", ws.id), ws, &local, PaneStatus::Running);
            engine.store.upsert_pane(&live).unwrap();
        }
        engine.store.delete_meta(SELF_EVOLVE_BACKFILL_KEY).unwrap();
        engine.backfill_legacy_self_evolve_markers();
        std::fs::remove_dir_all(&named_wt).unwrap();
        assert!(engine.is_self_evolve_workspace(&legacy), "migrated");
        assert!(engine.is_self_evolve_workspace(&named_legacy), "migrated");
        for ws in [&named, &managed_root, &plain] {
            assert!(!engine.is_self_evolve_workspace(ws), "{} unmarked", ws.id);
        }

        // A migrated (display-only) classification never authorizes deleting the record or
        // stopping panes, even with its folder gone; neither do a name or managed root alone.
        for ws in all {
            refused("invalid_workspace")(delete(&ws.id).await);
            assert!(
                engine.store.get_workspace(&ws.id).unwrap().is_some(),
                "{} kept",
                ws.id
            );
            let p = engine.store.get_pane(&format!("pane-{}", ws.id)).unwrap();
            assert_eq!(
                p.map(|p| p.status),
                Some(PaneStatus::Running),
                "{} pane untouched",
                ws.id
            );
        }
        assert!(
            engine.is_self_evolve_workspace(&legacy),
            "classification kept"
        );

        // Owned by a Mesh peer with the same classification: never cleared here either.
        let mut remote = workspace("ws-remote", "self-evolve-remote", "peer-node");
        remote.root_path = gone_root("remote");
        engine.store.upsert_workspace(&remote).unwrap();
        engine
            .store
            .set_meta(&format!("{SELF_EVOLVE_WS_PREFIX}ws-remote"), "{}")
            .unwrap();
        refused("invalid_workspace")(delete("ws-remote").await);
        assert!(engine.store.get_workspace("ws-remote").unwrap().is_some());
    }
}
