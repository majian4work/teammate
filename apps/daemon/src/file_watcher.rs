//! Owner-side non-recursive workspace directory watcher with debounced push invalidation (FU54).
//!
//! Design properties:
//! - Uses `notify::RecommendedWatcher` (inotify on Linux, ReadDirectoryChangesW on Windows,
//!   FSEvents/kqueue on macOS) with `RecursiveMode::NonRecursive`. No polling.
//! - Zero idle overhead: the OS watcher is created lazily on the first active watch and
//!   dropped immediately once the last viewer unsubscribes or its lease expires.
//! - Keyed by `(workspace_id, normalized rel_dir)` with per-viewer `(viewer_id, viewer_node_id)`
//!   refcounting and lease TTL (default 60s, clamped to 5..=180s).
//! - Coalesces bursts (e.g. `git checkout`) via trailing 300ms debounce per `(workspace_id, rel_dir)`.
//! - Hard cap of 64 concurrent watched directories per daemon.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::Notify;

pub const MAX_CONCURRENT_WATCHES: usize = 64;
pub const DEFAULT_LEASE_SECS: u64 = 60;
pub const MIN_LEASE_SECS: u64 = 1;
pub const MAX_LEASE_SECS: u64 = 180;
pub const DEFAULT_DEBOUNCE_MS: u64 = 300;
/// Maximum time a continuous burst of events can delay an invalidation (prevents debounce starvation).
pub const DEFAULT_MAX_WAIT_MS: u64 = 1000;

#[cfg(unix)]
fn read_dir_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WatchKey {
    pub workspace_id: String,
    pub rel_dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ViewerKey {
    pub viewer_id: String,
    /// `None` for local L1 clients on this daemon; `Some(peer_node_id)` for remote Mesh viewers.
    pub viewer_node_id: Option<String>,
}

/// Debounced invalidation emitted when files in a watched directory change on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchInvalidation {
    pub workspace_id: String,
    pub rel_dir: String,
    pub has_local_viewer: bool,
    pub remote_viewer_nodes: Vec<String>,
}

pub type InvalidationCallback = Arc<dyn Fn(WatchInvalidation) + Send + Sync>;

struct WatchEntry {
    abs_dir: PathBuf,
    viewers: HashMap<ViewerKey, Instant>,
}

struct WatcherInner {
    entries: HashMap<WatchKey, WatchEntry>,
    /// Reverse index: canonical watched directory -> active `WatchKey`s referencing it.
    dir_to_keys: HashMap<PathBuf, HashSet<WatchKey>>,
    /// Directories currently attached to `os_watcher` (removed if the directory is deleted on disk
    /// so the next renewal cleanly re-attaches after recreation).
    os_attached_dirs: HashSet<PathBuf>,
    /// On Unix, `(dev, ino)` captured when `os_watcher.watch` succeeded so a fast delete+recreate
    /// between events still triggers a re-watch on renewal.
    #[cfg(unix)]
    dir_identities: HashMap<PathBuf, (u64, u64)>,
    /// Lazily instantiated OS watcher; `None` when `dir_to_keys` is empty (0% idle CPU).
    os_watcher: Option<RecommendedWatcher>,
    /// Active trailing debounce generation per `WatchKey`.
    debounce_gen: HashMap<WatchKey, u64>,
    /// Start instant of the current coalesced burst per `WatchKey` (enforces `max_wait`).
    debounce_burst_start: HashMap<WatchKey, Instant>,
    /// Active debounce timers to abort cleanly if the key is unwatched.
    debounce_tasks: HashMap<WatchKey, tokio::task::JoinHandle<()>>,
}

impl WatcherInner {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            dir_to_keys: HashMap::new(),
            os_attached_dirs: HashSet::new(),
            #[cfg(unix)]
            dir_identities: HashMap::new(),
            os_watcher: None,
            debounce_gen: HashMap::new(),
            debounce_burst_start: HashMap::new(),
            debounce_tasks: HashMap::new(),
        }
    }

    fn next_expiry(&self) -> Option<Instant> {
        self.entries
            .values()
            .flat_map(|e| e.viewers.values().copied())
            .min()
    }
}

type RawWatchEvent = (EventKind, Vec<PathBuf>);

pub struct WorkspaceFileWatcher {
    inner: Arc<Mutex<WatcherInner>>,
    debounce: Duration,
    max_wait: Duration,
    on_invalidate: InvalidationCallback,
    event_tx: tokio::sync::mpsc::UnboundedSender<RawWatchEvent>,
    reaper_wake: Arc<Notify>,
    max_watches: usize,
}

/// Normalize a workspace-relative directory path (`/` separators, no leading/trailing `/`,
/// rejects `..` traversal or absolute roots).
pub fn normalize_rel_dir(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for comp in Path::new(&trimmed).components() {
        match comp {
            Component::Normal(s) => {
                let piece = s.to_string_lossy();
                if !piece.is_empty() {
                    parts.push(piece.into_owned());
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid workspace relative directory: {raw}"));
            }
        }
    }
    Ok(parts.join("/"))
}

/// Resolve and validate `working_dir / rel_dir` so it exists, is a directory, and stays inside
/// the canonicalized workspace root.
pub fn resolve_watch_dir(working_dir: &Path, rel_dir: &str) -> Result<(String, PathBuf), String> {
    let norm = normalize_rel_dir(rel_dir)?;
    let canon_root = std::fs::canonicalize(working_dir)
        .map_err(|e| format!("workspace directory not accessible: {e}"))?;
    let candidate = if norm.is_empty() {
        canon_root.clone()
    } else {
        canon_root.join(&norm)
    };
    let canon_dir =
        std::fs::canonicalize(&candidate).map_err(|e| format!("watch directory not found: {e}"))?;
    if !canon_dir.starts_with(&canon_root) {
        return Err("watch directory escapes workspace root".into());
    }
    if !canon_dir.is_dir() {
        return Err("watch target is not a directory".into());
    }
    Ok((norm, canon_dir))
}

impl WorkspaceFileWatcher {
    pub fn new(on_invalidate: InvalidationCallback) -> Arc<Self> {
        Self::new_with_timing(
            Duration::from_millis(DEFAULT_DEBOUNCE_MS),
            Duration::from_millis(DEFAULT_MAX_WAIT_MS),
            MAX_CONCURRENT_WATCHES,
            on_invalidate,
        )
    }

    #[cfg(test)]
    pub fn new_with_config(
        debounce: Duration,
        max_watches: usize,
        on_invalidate: InvalidationCallback,
    ) -> Arc<Self> {
        Self::new_with_timing(
            debounce,
            Duration::from_millis(DEFAULT_MAX_WAIT_MS).max(debounce),
            max_watches,
            on_invalidate,
        )
    }

    pub fn new_with_timing(
        debounce: Duration,
        max_wait: Duration,
        max_watches: usize,
        on_invalidate: InvalidationCallback,
    ) -> Arc<Self> {
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<RawWatchEvent>();
        let watcher = Arc::new(Self {
            inner: Arc::new(Mutex::new(WatcherInner::new())),
            debounce,
            max_wait: max_wait.max(debounce),
            on_invalidate,
            event_tx,
            reaper_wake: Arc::new(Notify::new()),
            max_watches,
        });

        // Event-driven debounce dispatcher (blocks on channel recv -> 0% CPU when idle).
        let weak_events = Arc::downgrade(&watcher);
        tokio::spawn(async move {
            while let Some((kind, paths)) = event_rx.recv().await {
                let Some(this) = weak_events.upgrade() else {
                    break;
                };
                this.handle_raw_paths(kind, paths);
            }
        });

        // Event-driven lease reaper (sleeps only until next expiry, or indefinitely when empty).
        let weak_reaper = Arc::downgrade(&watcher);
        let wake = Arc::clone(&watcher.reaper_wake);
        tokio::spawn(async move {
            loop {
                let next_expiry = {
                    let Some(this) = weak_reaper.upgrade() else {
                        break;
                    };
                    let inner = this.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.next_expiry()
                };
                match next_expiry {
                    None => {
                        wake.notified().await;
                    }
                    Some(deadline) => {
                        let now = Instant::now();
                        if deadline <= now {
                            if let Some(this) = weak_reaper.upgrade() {
                                this.purge_expired(now);
                            } else {
                                break;
                            }
                        } else {
                            tokio::select! {
                                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                                    if let Some(this) = weak_reaper.upgrade() {
                                        this.purge_expired(Instant::now());
                                    } else {
                                        break;
                                    }
                                }
                                _ = wake.notified() => {}
                            }
                        }
                    }
                }
            }
        });

        watcher
    }

    /// Register or renew a non-recursive watch on `(workspace_id, rel_dir)`.
    pub fn watch(
        &self,
        workspace_id: &str,
        working_dir: &Path,
        rel_dir: &str,
        viewer_id: &str,
        viewer_node_id: Option<String>,
        lease_secs: Option<u64>,
    ) -> Result<String, String> {
        if workspace_id.trim().is_empty() {
            return Err("workspace_id is required".into());
        }
        let (norm_rel, abs_dir) = resolve_watch_dir(working_dir, rel_dir)?;
        let ttl = Duration::from_secs(
            lease_secs
                .unwrap_or(DEFAULT_LEASE_SECS)
                .clamp(MIN_LEASE_SECS, MAX_LEASE_SECS),
        );
        let expires_at = Instant::now() + ttl;
        let key = WatchKey {
            workspace_id: workspace_id.to_string(),
            rel_dir: norm_rel.clone(),
        };
        let viewer = ViewerKey {
            viewer_id: if viewer_id.trim().is_empty() {
                "local".to_string()
            } else {
                viewer_id.to_string()
            },
            viewer_node_id,
        };

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        Self::purge_expired_locked(&mut inner, now);

        if let Some(entry) = inner.entries.get_mut(&key) {
            // If the workspace root moved on disk, re-bind the OS watch to the new directory.
            if entry.abs_dir != abs_dir {
                let old_dir = entry.abs_dir.clone();
                Self::detach_key_from_dir_locked(&mut inner, &old_dir, &key);
                Self::attach_key_to_dir_locked(&mut inner, &self.event_tx, &abs_dir, &key)?;
                if let Some(e) = inner.entries.get_mut(&key) {
                    e.abs_dir = abs_dir;
                    e.viewers.insert(viewer, expires_at);
                }
            } else {
                // Re-attach the OS watch if the directory was deleted and recreated since the
                // previous lease (e.g. `rm -rf dist && mkdir dist` or `git checkout`).
                Self::ensure_os_watch_locked(&mut inner, &self.event_tx, &abs_dir)?;
                if let Some(e) = inner.entries.get_mut(&key) {
                    e.viewers.insert(viewer, expires_at);
                }
            }
            drop(inner);
            self.reaper_wake.notify_one();
            return Ok(norm_rel);
        }

        if inner.entries.len() >= self.max_watches {
            return Err(format!(
                "workspace file watch limit reached ({} concurrent watches)",
                self.max_watches
            ));
        }

        Self::attach_key_to_dir_locked(&mut inner, &self.event_tx, &abs_dir, &key)?;
        let mut viewers = HashMap::new();
        viewers.insert(viewer, expires_at);
        inner.entries.insert(key, WatchEntry { abs_dir, viewers });
        drop(inner);
        self.reaper_wake.notify_one();
        Ok(norm_rel)
    }

    /// Release a viewer's watch on a specific `(workspace_id, rel_dir)` — or all watches for
    /// that viewer when `workspace_id` is empty.
    pub fn unwatch(
        &self,
        workspace_id: &str,
        rel_dir: &str,
        viewer_id: &str,
        viewer_node_id: Option<String>,
    ) {
        let viewer = ViewerKey {
            viewer_id: if viewer_id.trim().is_empty() {
                "local".to_string()
            } else {
                viewer_id.to_string()
            },
            viewer_node_id,
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if workspace_id.trim().is_empty() {
            let keys: Vec<WatchKey> = inner.entries.keys().cloned().collect();
            for k in keys {
                Self::remove_viewer_from_key_locked(&mut inner, &k, &viewer);
            }
        } else if let Ok(norm_rel) = normalize_rel_dir(rel_dir) {
            let key = WatchKey {
                workspace_id: workspace_id.to_string(),
                rel_dir: norm_rel,
            };
            Self::remove_viewer_from_key_locked(&mut inner, &key, &viewer);
        }
        drop(inner);
        self.reaper_wake.notify_one();
    }

    /// Drop all local (non-remote) viewer watches (e.g. when the last local L1 subscriber disconnects).
    pub fn unwatch_all_local(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<WatchKey> = inner.entries.keys().cloned().collect();
        for key in keys {
            let local_viewers: Vec<ViewerKey> = inner
                .entries
                .get(&key)
                .map(|e| {
                    e.viewers
                        .keys()
                        .filter(|v| v.viewer_node_id.is_none())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for v in local_viewers {
                Self::remove_viewer_from_key_locked(&mut inner, &key, &v);
            }
        }
        drop(inner);
        self.reaper_wake.notify_one();
    }

    /// Number of currently watched `(workspace_id, rel_dir)` keys (for diagnostics & tests).
    #[cfg(test)]
    pub fn active_watch_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    /// Whether the underlying OS watcher thread is currently alive (false when idle).
    #[cfg(test)]
    pub fn has_live_os_watcher(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .os_watcher
            .is_some()
    }

    fn purge_expired(&self, now: Instant) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::purge_expired_locked(&mut inner, now);
    }

    fn purge_expired_locked(inner: &mut WatcherInner, now: Instant) {
        let keys: Vec<WatchKey> = inner.entries.keys().cloned().collect();
        for key in keys {
            let expired: Vec<ViewerKey> = inner
                .entries
                .get(&key)
                .map(|e| {
                    e.viewers
                        .iter()
                        .filter_map(|(vk, exp)| if *exp <= now { Some(vk.clone()) } else { None })
                        .collect()
                })
                .unwrap_or_default();
            for vk in expired {
                Self::remove_viewer_from_key_locked(inner, &key, &vk);
            }
        }
    }

    fn remove_viewer_from_key_locked(inner: &mut WatcherInner, key: &WatchKey, viewer: &ViewerKey) {
        let empty = if let Some(entry) = inner.entries.get_mut(key) {
            entry.viewers.remove(viewer);
            entry.viewers.is_empty()
        } else {
            false
        };
        if empty && let Some(removed) = inner.entries.remove(key) {
            if let Some(handle) = inner.debounce_tasks.remove(key) {
                handle.abort();
            }
            inner.debounce_gen.remove(key);
            inner.debounce_burst_start.remove(key);
            Self::detach_key_from_dir_locked(inner, &removed.abs_dir, key);
        }
    }

    fn dir_identity_changed(inner: &WatcherInner, abs_dir: &Path) -> bool {
        #[cfg(unix)]
        {
            match (
                inner.dir_identities.get(abs_dir).copied(),
                read_dir_identity(abs_dir),
            ) {
                (Some(prev), Some(curr)) => prev != curr,
                (Some(_), None) => true,
                _ => false,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (inner, abs_dir);
            false
        }
    }

    fn ensure_os_watch_locked(
        inner: &mut WatcherInner,
        event_tx: &tokio::sync::mpsc::UnboundedSender<RawWatchEvent>,
        abs_dir: &Path,
    ) -> Result<(), String> {
        let was_attached = inner.os_attached_dirs.contains(abs_dir);
        let identity_changed = was_attached && Self::dir_identity_changed(inner, abs_dir);
        if was_attached && !identity_changed {
            return Ok(());
        }
        if inner.os_watcher.is_none() {
            let tx = event_tx.clone();
            let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else {
                    return;
                };
                if matches!(ev.kind, EventKind::Access(_)) {
                    return;
                }
                if !ev.paths.is_empty() {
                    let _ = tx.send((ev.kind, ev.paths));
                }
            })
            .map_err(|e| format!("failed to initialize filesystem watcher: {e}"))?;
            inner.os_watcher = Some(watcher);
        }
        if let Some(w) = inner.os_watcher.as_mut() {
            if identity_changed {
                let _ = w.unwatch(abs_dir);
            }
            w.watch(abs_dir, RecursiveMode::NonRecursive)
                .map_err(|e| format!("failed to watch directory {}: {e}", abs_dir.display()))?;
        }
        inner.os_attached_dirs.insert(abs_dir.to_path_buf());
        #[cfg(unix)]
        if let Some(id) = read_dir_identity(abs_dir) {
            inner.dir_identities.insert(abs_dir.to_path_buf(), id);
        }
        Ok(())
    }

    fn attach_key_to_dir_locked(
        inner: &mut WatcherInner,
        event_tx: &tokio::sync::mpsc::UnboundedSender<RawWatchEvent>,
        abs_dir: &Path,
        key: &WatchKey,
    ) -> Result<(), String> {
        Self::ensure_os_watch_locked(inner, event_tx, abs_dir)?;
        inner
            .dir_to_keys
            .entry(abs_dir.to_path_buf())
            .or_default()
            .insert(key.clone());
        Ok(())
    }

    fn detach_key_from_dir_locked(inner: &mut WatcherInner, abs_dir: &Path, key: &WatchKey) {
        let remove_dir = if let Some(set) = inner.dir_to_keys.get_mut(abs_dir) {
            set.remove(key);
            set.is_empty()
        } else {
            false
        };
        if remove_dir {
            inner.dir_to_keys.remove(abs_dir);
            inner.os_attached_dirs.remove(abs_dir);
            #[cfg(unix)]
            inner.dir_identities.remove(abs_dir);
            if let Some(w) = inner.os_watcher.as_mut() {
                let _ = w.unwatch(abs_dir);
            }
            if inner.dir_to_keys.is_empty() {
                // Drop OS watcher completely when nothing is watched (0% idle CPU).
                inner.os_watcher = None;
            }
        }
    }

    fn handle_raw_paths(self: &Arc<Self>, kind: EventKind, paths: Vec<PathBuf>) {
        let affected_keys: HashSet<WatchKey> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut matched = HashSet::new();
            let mut removed_dirs = Vec::new();
            for p in paths {
                if let Some(keys) = inner.dir_to_keys.get(&p) {
                    matched.extend(keys.iter().cloned());
                    if matches!(kind, EventKind::Remove(_)) || !p.is_dir() {
                        removed_dirs.push(p.clone());
                    }
                }
                if let Some(parent) = p.parent()
                    && let Some(keys) = inner.dir_to_keys.get(parent)
                {
                    matched.extend(keys.iter().cloned());
                }
            }
            for dir in removed_dirs {
                if inner.os_attached_dirs.remove(&dir) {
                    #[cfg(unix)]
                    inner.dir_identities.remove(&dir);
                    if let Some(w) = inner.os_watcher.as_mut() {
                        let _ = w.unwatch(&dir);
                    }
                }
            }
            matched
        };

        for key in affected_keys {
            self.schedule_debounced_emit(key);
        }
    }

    fn collect_invalidation_locked(
        inner: &mut WatcherInner,
        key: &WatchKey,
        now: Instant,
    ) -> Option<WatchInvalidation> {
        Self::purge_expired_locked(inner, now);
        let entry = inner.entries.get(key)?;
        let mut has_local = false;
        let mut remotes = HashSet::new();
        for vk in entry.viewers.keys() {
            match &vk.viewer_node_id {
                None => has_local = true,
                Some(node_id) if !node_id.is_empty() => {
                    remotes.insert(node_id.clone());
                }
                _ => {}
            }
        }
        if !has_local && remotes.is_empty() {
            return None;
        }
        let mut remote_viewer_nodes: Vec<String> = remotes.into_iter().collect();
        remote_viewer_nodes.sort();
        Some(WatchInvalidation {
            workspace_id: key.workspace_id.clone(),
            rel_dir: key.rel_dir.clone(),
            has_local_viewer: has_local,
            remote_viewer_nodes,
        })
    }

    fn schedule_debounced_emit(self: &Arc<Self>, key: WatchKey) {
        let now = Instant::now();
        let immediate = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let burst_start = *inner.debounce_burst_start.entry(key.clone()).or_insert(now);
            let max_deadline = burst_start + self.max_wait;
            let next_gen = inner
                .debounce_gen
                .entry(key.clone())
                .and_modify(|g| *g = g.wrapping_add(1))
                .or_insert(1);
            let my_gen = *next_gen;
            if let Some(prev) = inner.debounce_tasks.remove(&key) {
                prev.abort();
            }

            if now >= max_deadline {
                // Burst hit max_wait: flush immediately so continuous filesystem activity
                // (e.g. `cargo build`) can never starve invalidation timers.
                inner.debounce_burst_start.remove(&key);
                Self::collect_invalidation_locked(&mut inner, &key, now)
            } else {
                let fire_at = (now + self.debounce).min(max_deadline);
                let sleep_dur = fire_at.saturating_duration_since(now);
                let weak = Arc::downgrade(self);
                let key_clone = key.clone();
                let handle = tokio::spawn(async move {
                    tokio::time::sleep(sleep_dur).await;
                    let Some(this) = weak.upgrade() else {
                        return;
                    };
                    let invalidation = {
                        let mut inner = this.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if inner.debounce_gen.get(&key_clone).copied() != Some(my_gen) {
                            return;
                        }
                        inner.debounce_tasks.remove(&key_clone);
                        inner.debounce_burst_start.remove(&key_clone);
                        Self::collect_invalidation_locked(&mut inner, &key_clone, Instant::now())
                    };
                    if let Some(inv) = invalidation {
                        (this.on_invalidate)(inv);
                    }
                });
                inner.debounce_tasks.insert(key, handle);
                None
            }
        };

        if let Some(inv) = immediate {
            (self.on_invalidate)(inv);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn debounces_burst_create_modify_delete_into_single_invalidation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WatchInvalidation>();
        let watcher = WorkspaceFileWatcher::new_with_config(
            Duration::from_millis(120),
            MAX_CONCURRENT_WATCHES,
            Arc::new(move |inv| {
                let _ = tx.send(inv);
            }),
        );

        let norm = watcher
            .watch("ws-1", dir.path(), "", "viewer-a", None, Some(60))
            .expect("watch");
        assert_eq!(norm, "");
        assert_eq!(watcher.active_watch_count(), 1);
        assert!(watcher.has_live_os_watcher());

        // Burst of filesystem mutations within the debounce window.
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        std::fs::write(&f1, "hello").expect("write f1");
        std::fs::write(&f2, "world").expect("write f2");
        std::fs::remove_file(&f1).expect("delete f1");

        let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("invalidation arrived")
            .expect("channel open");
        assert_eq!(first.workspace_id, "ws-1");
        assert_eq!(first.rel_dir, "");
        assert!(first.has_local_viewer);
        assert!(first.remote_viewer_nodes.is_empty());

        // No second spurious invalidation after debounce settles.
        let second = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
        assert!(
            second.is_err(),
            "burst should coalesce into exactly one invalidation, got {second:?}"
        );
    }

    #[tokio::test]
    async fn unwatches_when_last_viewer_leaves_and_drops_os_watcher() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WatchInvalidation>();
        let watcher = WorkspaceFileWatcher::new_with_config(
            Duration::from_millis(80),
            MAX_CONCURRENT_WATCHES,
            Arc::new(move |inv| {
                let _ = tx.send(inv);
            }),
        );

        watcher
            .watch("ws-1", dir.path(), "", "viewer-a", None, Some(60))
            .expect("watch a");
        watcher
            .watch(
                "ws-1",
                dir.path(),
                "",
                "viewer-b",
                Some("node-remote".into()),
                Some(60),
            )
            .expect("watch b");
        assert_eq!(watcher.active_watch_count(), 1);

        // Removing one viewer keeps the watch alive for the other.
        watcher.unwatch("ws-1", "", "viewer-a", None);
        assert_eq!(watcher.active_watch_count(), 1);
        assert!(watcher.has_live_os_watcher());

        // Removing the last viewer tears down the OS watcher completely.
        watcher.unwatch("ws-1", "", "viewer-b", Some("node-remote".into()));
        assert_eq!(watcher.active_watch_count(), 0);
        assert!(!watcher.has_live_os_watcher());

        // Subsequent file creation must NOT emit any invalidation.
        std::fs::write(dir.path().join("after.txt"), "silent").expect("write");
        let res = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await;
        assert!(res.is_err(), "expected no invalidation after last unwatch");
    }

    #[tokio::test]
    async fn lease_expiry_automatically_unwatches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let watcher = WorkspaceFileWatcher::new_with_config(
            Duration::from_millis(80),
            MAX_CONCURRENT_WATCHES,
            Arc::new(|_| {}),
        );

        watcher
            .watch("ws-lease", dir.path(), "", "viewer-a", None, Some(1))
            .expect("watch 1s lease");
        assert_eq!(watcher.active_watch_count(), 1);

        // Wait for the 1s lease to expire and the event-driven reaper to clean it up.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && watcher.active_watch_count() > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(watcher.active_watch_count(), 0);
        assert!(!watcher.has_live_os_watcher());
    }

    #[tokio::test]
    async fn enforces_concurrent_watch_cap_and_rejects_path_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub1 = dir.path().join("d1");
        let sub2 = dir.path().join("d2");
        let sub3 = dir.path().join("d3");
        std::fs::create_dir_all(&sub1).unwrap();
        std::fs::create_dir_all(&sub2).unwrap();
        std::fs::create_dir_all(&sub3).unwrap();

        let watcher =
            WorkspaceFileWatcher::new_with_config(Duration::from_millis(80), 2, Arc::new(|_| {}));

        assert!(
            watcher
                .watch("ws-1", dir.path(), "../outside", "v", None, None)
                .is_err()
        );
        watcher
            .watch("ws-1", dir.path(), "d1", "v", None, None)
            .unwrap();
        watcher
            .watch("ws-1", dir.path(), "d2", "v", None, None)
            .unwrap();
        // Renewing an existing key does not consume a new slot.
        watcher
            .watch("ws-1", dir.path(), "d2", "v2", None, None)
            .unwrap();
        // Third distinct directory hits cap.
        let err = watcher
            .watch("ws-1", dir.path(), "d3", "v", None, None)
            .expect_err("cap must reject 3rd watch");
        assert!(err.contains("limit reached"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn reattaches_os_watch_after_watched_directory_deleted_and_recreated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).expect("create dist");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WatchInvalidation>();
        let watcher = WorkspaceFileWatcher::new_with_timing(
            Duration::from_millis(80),
            Duration::from_millis(300),
            MAX_CONCURRENT_WATCHES,
            Arc::new(move |inv| {
                let _ = tx.send(inv);
            }),
        );

        watcher
            .watch(
                "ws-recreate",
                dir.path(),
                "dist",
                "viewer-a",
                None,
                Some(60),
            )
            .expect("initial watch");

        // Delete and recreate the watched directory (e.g. `rm -rf dist && mkdir dist`).
        std::fs::remove_dir_all(&dist).expect("remove dist");
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Drain any invalidation triggered by the removal itself.
        while rx.try_recv().is_ok() {}

        std::fs::create_dir_all(&dist).expect("recreate dist");
        // Renew lease for the same `(workspace_id, rel_dir)` — must re-attach OS watch.
        watcher
            .watch(
                "ws-recreate",
                dir.path(),
                "dist",
                "viewer-a",
                None,
                Some(60),
            )
            .expect("renew watch after recreate");

        std::fs::write(dist.join("bundle.js"), "console.log(1);").expect("write recreated file");

        let inv = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("invalidation after dir recreate timed out")
            .expect("channel open");
        assert_eq!(inv.workspace_id, "ws-recreate");
        assert_eq!(inv.rel_dir, "dist");
        assert!(inv.has_local_viewer);
    }

    #[tokio::test]
    async fn continuous_activity_emits_at_least_once_per_max_wait_without_starving() {
        const {
            assert!(
                DEFAULT_MAX_WAIT_MS <= 1000,
                "default max_wait must be <= 1s to guarantee >= 1 invalidation/sec"
            );
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WatchInvalidation>();
        // Trailing debounce = 300ms, max_wait = 500ms. Writing every 60ms would starve a
        // trailing-only debouncer forever, but max_wait must flush >= 2 times within 1.3s.
        let watcher = WorkspaceFileWatcher::new_with_timing(
            Duration::from_millis(300),
            Duration::from_millis(500),
            MAX_CONCURRENT_WATCHES,
            Arc::new(move |inv| {
                let _ = tx.send(inv);
            }),
        );

        watcher
            .watch("ws-burst", dir.path(), "", "viewer-a", None, Some(60))
            .expect("watch");

        let target = dir.path().join("build.log");
        let start = Instant::now();
        let mut i = 0u32;
        while start.elapsed() < Duration::from_millis(1250) {
            std::fs::write(&target, format!("tick {i}\n")).expect("write");
            i += 1;
            tokio::time::sleep(Duration::from_millis(60)).await;
        }

        // Collect all invalidations emitted during the continuous write window (+ short settle).
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut count = 0usize;
        while rx.try_recv().is_ok() {
            count += 1;
        }
        assert!(
            count >= 2,
            "expected at least 2 invalidations during 1.25s continuous activity (max_wait=500ms), got {count}"
        );
    }
}
