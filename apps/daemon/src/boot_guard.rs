//! Epoch 1 P0-6 Boot-Loop Guard.
//!
//! Tracks recent `tmated` boot attempts in `<data_dir>/boot-guard.json`.
//! When an upgrade is armed (`pending_upgrade`) and `tmated` suffers `K` consecutive
//! crashes / unhealthy starts within `N` seconds of the upgrade, the next boot
//! (before opening SQLite) automatically restores `*.prev` binaries and the recorded
//! pre-upgrade SQLite WAL backup, records the reason in `upgrade-result.json`, and
//! clears the armed window so the restored binary starts cleanly.

use crate::UpgradeResultRecord;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Default consecutive crashes / unhealthy starts within the upgrade window that trigger rollback.
pub const DEFAULT_BOOT_LOOP_MAX_CRASHES: usize = 3;
/// Default observation window (seconds) after an upgrade during which crashes count toward rollback.
pub const DEFAULT_BOOT_LOOP_WINDOW_SECS: u64 = 300;
/// Default healthy uptime (seconds) after which an armed upgrade is considered stable and cleared.
pub const DEFAULT_BOOT_STABLE_SECS: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootGuardConfig {
    pub max_crashes: usize,
    pub window_secs: u64,
    pub stable_secs: u64,
}

impl Default for BootGuardConfig {
    fn default() -> Self {
        Self {
            max_crashes: DEFAULT_BOOT_LOOP_MAX_CRASHES,
            window_secs: DEFAULT_BOOT_LOOP_WINDOW_SECS,
            stable_secs: DEFAULT_BOOT_STABLE_SECS,
        }
    }
}

impl BootGuardConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("TMATE_BOOT_GUARD_MAX_CRASHES")
            && let Ok(v) = raw.trim().parse::<usize>()
            && v >= 1
        {
            cfg.max_crashes = v;
        }
        if let Ok(raw) = std::env::var("TMATE_BOOT_GUARD_WINDOW_SECS")
            && let Ok(v) = raw.trim().parse::<u64>()
            && v >= 5
        {
            cfg.window_secs = v;
        }
        if let Ok(raw) = std::env::var("TMATE_BOOT_GUARD_STABLE_SECS")
            && let Ok(v) = raw.trim().parse::<u64>()
            && v >= 1
        {
            cfg.stable_secs = v;
        }
        cfg
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingUpgradeGuard {
    pub upgraded_at: DateTime<Utc>,
    #[serde(default)]
    pub previous_version: Option<String>,
    #[serde(default)]
    pub target_version: Option<String>,
    pub install_dir: PathBuf,
    #[serde(default)]
    pub swapped_binaries: Vec<String>,
    #[serde(default)]
    pub db_backup_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootAttempt {
    pub pid: u32,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub ready_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub clean_shutdown: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootGuardState {
    #[serde(default)]
    pub pending_upgrade: Option<PendingUpgradeGuard>,
    #[serde(default)]
    pub recent_boots: Vec<BootAttempt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupGuardDecision {
    Continue,
    TriggerRollback {
        pending: PendingUpgradeGuard,
        consecutive_crashes: usize,
        reason: String,
    },
}

pub fn boot_guard_path(data_dir: &Path) -> PathBuf {
    data_dir.join("boot-guard.json")
}

pub fn load_state(data_dir: &Path) -> BootGuardState {
    let path = boot_guard_path(data_dir);
    let Ok(bytes) = std::fs::read(&path) else {
        return BootGuardState::default();
    };
    let clean = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(clean).unwrap_or_default()
}

pub fn save_state(data_dir: &Path, state: &BootGuardState) {
    let _ = std::fs::create_dir_all(data_dir);
    let path = boot_guard_path(data_dir);
    let tmp = data_dir.join(format!(".boot-guard.{}.tmp", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec_pretty(state)
        && std::fs::write(&tmp, bytes).is_ok()
    {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Arm the boot-loop guard when an upgrade swaps binaries into `install_dir`.
pub fn arm_pending_upgrade(data_dir: &Path, pending: PendingUpgradeGuard) {
    let mut state = load_state(data_dir);
    state.pending_upgrade = Some(pending);
    state.recent_boots.clear();
    save_state(data_dir, &state);
}

/// Evaluate boot-loop state at process startup (BEFORE opening SQLite).
///
/// - If an armed `pending_upgrade` is still within `cfg.window_secs` and the trailing
///   consecutive crash/unhealthy boot count is `>= cfg.max_crashes`, returns
///   `StartupGuardDecision::TriggerRollback`.
/// - Otherwise records this boot attempt (`pid`, `started_at`) and returns `Continue`.
pub fn evaluate_on_startup(
    data_dir: &Path,
    pid: u32,
    cfg: &BootGuardConfig,
) -> StartupGuardDecision {
    let now = Utc::now();
    let mut state = load_state(data_dir);

    if let Some(pending) = state.pending_upgrade.clone() {
        let elapsed_secs = (now - pending.upgraded_at).num_seconds().max(0) as u64;
        if elapsed_secs > cfg.window_secs {
            // Observation window expired cleanly without hitting the crash threshold.
            state.pending_upgrade = None;
            state.recent_boots.clear();
        } else {
            // Count trailing consecutive unhealthy / crash attempts since the upgrade.
            let mut consecutive_crashes = 0usize;
            for attempt in state.recent_boots.iter().rev() {
                if attempt.started_at < pending.upgraded_at {
                    break;
                }
                if attempt.clean_shutdown {
                    break;
                }
                consecutive_crashes += 1;
            }
            if consecutive_crashes >= cfg.max_crashes {
                let target_label = pending
                    .target_version
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("new build");
                let prev_label = pending
                    .previous_version
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("previous build");
                let reason = format!(
                    "Boot-loop guard triggered after {consecutive_crashes} consecutive crashes within {}s of upgrading from {prev_label} to {target_label}; automatically rolled back to {prev_label} and pre-upgrade SQLite backup",
                    cfg.window_secs
                );
                return StartupGuardDecision::TriggerRollback {
                    pending,
                    consecutive_crashes,
                    reason,
                };
            }
        }
    }

    state.recent_boots.push(BootAttempt {
        pid,
        started_at: now,
        ready_at: None,
        clean_shutdown: false,
    });
    if state.recent_boots.len() > 16 {
        let drop_n = state.recent_boots.len() - 16;
        state.recent_boots.drain(0..drop_n);
    }
    save_state(data_dir, &state);
    StartupGuardDecision::Continue
}

/// Mark the current process boot as healthy/ready (SQLite opened + IPC & Mesh bound).
pub fn mark_boot_ready(data_dir: &Path, pid: u32) {
    let mut state = load_state(data_dir);
    if let Some(last) = state.recent_boots.iter_mut().rev().find(|b| b.pid == pid)
        && last.ready_at.is_none()
    {
        last.ready_at = Some(Utc::now());
        save_state(data_dir, &state);
    }
}

/// Mark the current process boot as having shut down cleanly so it does not count as a crash.
pub fn mark_clean_shutdown(data_dir: &Path, pid: u32) {
    let mut state = load_state(data_dir);
    if let Some(last) = state.recent_boots.iter_mut().rev().find(|b| b.pid == pid) {
        last.clean_shutdown = true;
        save_state(data_dir, &state);
    }
}

/// Clear `pending_upgrade` once the new build has remained healthy for `cfg.stable_secs`.
pub fn clear_pending_if_stable(data_dir: &Path, pid: u32, cfg: &BootGuardConfig) {
    let now = Utc::now();
    let mut state = load_state(data_dir);
    if state.pending_upgrade.is_none() {
        return;
    }
    let is_stable = state
        .recent_boots
        .iter()
        .rev()
        .find(|b| b.pid == pid)
        .and_then(|b| b.ready_at)
        .is_some_and(|ready_at| (now - ready_at).num_seconds().max(0) as u64 >= cfg.stable_secs);
    if is_stable {
        state.pending_upgrade = None;
        state.recent_boots.clear();
        save_state(data_dir, &state);
    }
}

/// Execute automatic boot-loop rollback BEFORE SQLite is opened:
/// 1. Atomically swap all `*.prev` binaries back into place (with rollback-of-rollback on error).
/// 2. Remove stale `-wal` / `-shm` and copy the recorded pre-upgrade SQLite backup over `tmated.db`.
/// 3. Write `upgrade-result.json` (`rolled_back = true`) so Desktop & CLI surface the notice.
/// 4. Clear `pending_upgrade` and `recent_boots` in `boot-guard.json`.
pub fn execute_startup_rollback(
    data_dir: &Path,
    pending: &PendingUpgradeGuard,
    reason: &str,
) -> Result<UpgradeResultRecord, String> {
    if let Some(bak) = pending.db_backup_path.as_ref()
        && !bak.is_file()
    {
        return Err(format!(
            "recorded pre-upgrade DB backup '{}' is missing",
            bak.display()
        ));
    }

    // Determine candidate binaries to restore: explicit swapped list, or any allowed `*.prev` in install_dir.
    let mut bin_names: Vec<String> = pending.swapped_binaries.clone();
    if bin_names.is_empty()
        && let Ok(entries) = std::fs::read_dir(&pending.install_dir)
    {
        for entry in entries.flatten() {
            if let Some(orig) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".prev"))
                .filter(|orig| crate::release::is_allowed_upgrade_binary(orig))
            {
                bin_names.push(orig.to_string());
            }
        }
    }

    let mut swapped: Vec<(PathBuf, PathBuf, PathBuf, bool)> = Vec::new();
    let mut restore_err: Option<String> = None;
    let pid = std::process::id();

    for name in &bin_names {
        let live = pending.install_dir.join(name);
        let prev = crate::release::binary_prev_path(&live);
        if !prev.is_file() {
            continue;
        }
        let aside = pending
            .install_dir
            .join(format!(".{name}.bootguard-old.{pid}"));
        let _ = std::fs::remove_file(&aside);
        let had_live = live.is_file();
        if had_live && let Err(e) = std::fs::rename(&live, &aside) {
            restore_err = Some(format!(
                "failed to move live binary '{}' aside: {e}",
                live.display()
            ));
            break;
        }
        if let Err(e) = std::fs::rename(&prev, &live) {
            if had_live && aside.is_file() {
                let _ = std::fs::rename(&aside, &live);
            }
            restore_err = Some(format!("failed to restore '{}': {e}", prev.display()));
            break;
        }
        swapped.push((live, prev, aside, had_live));
    }

    if restore_err.is_none() && swapped.is_empty() {
        restore_err = Some(format!(
            "no *.prev binaries found in '{}' to restore",
            pending.install_dir.display()
        ));
    }

    if restore_err.is_none()
        && let Some(bak) = pending.db_backup_path.as_ref()
        && let Err(e) = atomic_restore_db_from_backup(data_dir, bak)
    {
        restore_err = Some(e);
    }

    if let Some(err) = restore_err {
        // Undo partial binary swaps.
        for (live, prev, aside, had_live) in swapped.into_iter().rev() {
            let _ = std::fs::rename(&live, &prev);
            if had_live && aside.is_file() {
                let _ = std::fs::rename(&aside, &live);
            }
        }
        let rec = UpgradeResultRecord {
            target: "local".into(),
            phase: "rollback_failed".into(),
            result: "error".into(),
            rolled_back: false,
            previous_version: pending.previous_version.clone(),
            target_version: pending.target_version.clone(),
            message: format!("{reason}; rollback failed: {err}"),
            started_at: pending.upgraded_at.to_rfc3339(),
            completed_at: Some(Utc::now().to_rfc3339()),
            db_backup_path: pending
                .db_backup_path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
            swapped_binaries: bin_names,
            prev_binary_sha256: Default::default(),
        };
        write_upgrade_result_file(data_dir, &rec);
        // Clear pending_upgrade to avoid infinite failing rollback loops.
        save_state(data_dir, &BootGuardState::default());
        return Err(err);
    }

    for (_, _, aside, had_live) in swapped {
        if had_live {
            let _ = std::fs::remove_file(&aside);
        }
    }

    let rec = UpgradeResultRecord {
        target: "local".into(),
        phase: "rolled_back".into(),
        result: "rolled_back".into(),
        rolled_back: true,
        previous_version: pending.previous_version.clone(),
        target_version: pending.target_version.clone(),
        message: reason.to_string(),
        started_at: pending.upgraded_at.to_rfc3339(),
        completed_at: Some(Utc::now().to_rfc3339()),
        db_backup_path: pending
            .db_backup_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        swapped_binaries: bin_names,
        prev_binary_sha256: Default::default(),
    };
    write_upgrade_result_file(data_dir, &rec);
    // Clear armed upgrade state so the rolled-back binary boots cleanly.
    save_state(data_dir, &BootGuardState::default());
    Ok(rec)
}

/// Atomically restore `data_dir/tmated.db` from `backup_path`:
/// 1. Copy `backup_path` to a temp file in `data_dir` and `sync_all()` (`fsync`).
/// 2. Only after the copy is complete and synced, remove `-wal`/`-shm` sidecars and
///    atomically `rename` the temp file over `tmated.db`.
/// 3. On any failure before rename, remove the temp file and leave `tmated.db`,
///    `tmated.db-wal`, and `tmated.db-shm` completely untouched.
pub fn atomic_restore_db_from_backup(data_dir: &Path, backup_path: &Path) -> Result<(), String> {
    atomic_restore_db_from_backup_with(data_dir, backup_path, |src_path, tmp_path| {
        let mut src = std::fs::File::open(src_path)?;
        let mut dst = std::fs::File::create(tmp_path)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        Ok(())
    })
}

fn atomic_restore_db_from_backup_with<F>(
    data_dir: &Path,
    backup_path: &Path,
    copy_and_sync: F,
) -> Result<(), String>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    if !backup_path.is_file() {
        return Err(format!(
            "SQLite backup '{}' does not exist or is not a regular file",
            backup_path.display()
        ));
    }
    let db_path = data_dir.join("tmated.db");
    let tmp_path = data_dir.join(format!(".tmated.db.restore.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);

    if let Err(e) = copy_and_sync(backup_path, &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to stage SQLite backup '{}' to '{}': {e}",
            backup_path.display(),
            tmp_path.display()
        ));
    }

    let _ = std::fs::remove_file(data_dir.join("tmated.db-wal"));
    let _ = std::fs::remove_file(data_dir.join("tmated.db-shm"));
    if let Err(e) = std::fs::rename(&tmp_path, &db_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to atomically replace '{}' from '{}': {e}",
            db_path.display(),
            tmp_path.display()
        ));
    }
    Ok(())
}

fn write_upgrade_result_file(data_dir: &Path, rec: &UpgradeResultRecord) {
    let path = data_dir.join("upgrade-result.json");
    let tmp = data_dir.join(format!(".upgrade-result.{}.tmp", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec_pretty(rec)
        && std::fs::write(&tmp, bytes).is_ok()
    {
        let _ = std::fs::rename(&tmp, &path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_loop_triggers_rollback_after_k_consecutive_crashes_and_restores_prev_and_db() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let install_dir = dir.path().join("bin");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&install_dir).unwrap();

        let bin_name = if cfg!(windows) {
            "tmated.exe"
        } else {
            "tmated"
        };
        let live_bin = install_dir.join(bin_name);
        let prev_bin = crate::release::binary_prev_path(&live_bin);
        std::fs::write(&live_bin, b"broken-new-binary").unwrap();
        std::fs::write(&prev_bin, b"healthy-prev-binary").unwrap();

        // Create pre-upgrade DB backup and simulate a post-upgrade DB mutation.
        let db_path = data_dir.join("tmated.db");
        let bak_path = data_dir.join("backups").join("pre-upgrade.db");
        {
            let store = tmate_storage::Store::open(&db_path).unwrap();
            store.set_meta("marker", "before-upgrade").unwrap();
            store.checkpoint_and_backup(&bak_path).unwrap();
            store.set_meta("marker", "after-broken-upgrade").unwrap();
        }

        arm_pending_upgrade(
            &data_dir,
            PendingUpgradeGuard {
                upgraded_at: Utc::now(),
                previous_version: Some("0.4.0".into()),
                target_version: Some("0.4.1".into()),
                install_dir: install_dir.clone(),
                swapped_binaries: vec![bin_name.to_string()],
                db_backup_path: Some(bak_path.clone()),
            },
        );

        let cfg = BootGuardConfig {
            max_crashes: 3,
            window_secs: 300,
            stable_secs: 120,
        };
        // 3 consecutive crashes (no clean_shutdown)
        assert_eq!(
            evaluate_on_startup(&data_dir, 1001, &cfg),
            StartupGuardDecision::Continue
        );
        assert_eq!(
            evaluate_on_startup(&data_dir, 1002, &cfg),
            StartupGuardDecision::Continue
        );
        assert_eq!(
            evaluate_on_startup(&data_dir, 1003, &cfg),
            StartupGuardDecision::Continue
        );

        // 4th startup sees 3 consecutive crashes -> triggers rollback!
        let decision = evaluate_on_startup(&data_dir, 1004, &cfg);
        let (pending, reason) = match decision {
            StartupGuardDecision::TriggerRollback {
                pending,
                consecutive_crashes,
                reason,
            } => {
                assert_eq!(consecutive_crashes, 3);
                (pending, reason)
            }
            other => panic!("expected TriggerRollback, got {other:?}"),
        };

        let rec = execute_startup_rollback(&data_dir, &pending, &reason).unwrap();
        assert!(rec.rolled_back);
        assert_eq!(rec.phase, "rolled_back");
        assert_eq!(std::fs::read(&live_bin).unwrap(), b"healthy-prev-binary");
        assert!(!prev_bin.exists());

        // DB restored to pre-upgrade backup!
        let restored = tmate_storage::Store::open(&db_path).unwrap();
        assert_eq!(
            restored.get_meta("marker").unwrap().as_deref(),
            Some("before-upgrade")
        );

        // Boot guard state cleared so restored binary boots normally.
        assert_eq!(
            evaluate_on_startup(&data_dir, 1005, &cfg),
            StartupGuardDecision::Continue
        );
    }

    #[test]
    fn clean_shutdown_resets_crash_streak() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        arm_pending_upgrade(
            data_dir,
            PendingUpgradeGuard {
                upgraded_at: Utc::now(),
                previous_version: Some("0.4.0".into()),
                target_version: Some("0.4.1".into()),
                install_dir: data_dir.to_path_buf(),
                swapped_binaries: vec![],
                db_backup_path: None,
            },
        );
        let cfg = BootGuardConfig {
            max_crashes: 2,
            window_secs: 300,
            stable_secs: 120,
        };
        assert_eq!(
            evaluate_on_startup(data_dir, 2001, &cfg),
            StartupGuardDecision::Continue
        );
        mark_clean_shutdown(data_dir, 2001);
        assert_eq!(
            evaluate_on_startup(data_dir, 2002, &cfg),
            StartupGuardDecision::Continue
        );
        // Only 1 crash since the clean shutdown -> still Continue.
        assert_eq!(
            evaluate_on_startup(data_dir, 2003, &cfg),
            StartupGuardDecision::Continue
        );
    }

    #[test]
    fn stable_uptime_clears_pending_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        arm_pending_upgrade(
            data_dir,
            PendingUpgradeGuard {
                upgraded_at: Utc::now(),
                previous_version: Some("0.4.0".into()),
                target_version: Some("0.4.1".into()),
                install_dir: data_dir.to_path_buf(),
                swapped_binaries: vec![],
                db_backup_path: None,
            },
        );
        let cfg = BootGuardConfig {
            max_crashes: 2,
            window_secs: 300,
            stable_secs: 0,
        };
        assert_eq!(
            evaluate_on_startup(data_dir, 3001, &cfg),
            StartupGuardDecision::Continue
        );
        mark_boot_ready(data_dir, 3001);
        clear_pending_if_stable(data_dir, 3001, &cfg);
        assert!(load_state(data_dir).pending_upgrade.is_none());
    }

    #[test]
    fn atomic_db_restore_leaves_live_db_and_wal_untouched_on_copy_failure() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        let db_path = data_dir.join("tmated.db");
        let wal_path = data_dir.join("tmated.db-wal");
        let shm_path = data_dir.join("tmated.db-shm");
        let bak_path = data_dir.join("backup.db");

        std::fs::write(&db_path, b"live-db-bytes").unwrap();
        std::fs::write(&wal_path, b"live-wal-bytes").unwrap();
        std::fs::write(&shm_path, b"live-shm-bytes").unwrap();
        std::fs::write(&bak_path, b"backup-db-bytes").unwrap();

        // Simulate partial write followed by disk-full error during staging copy.
        let err = atomic_restore_db_from_backup_with(data_dir, &bak_path, |_src, tmp| {
            std::fs::write(tmp, b"partial-corrupt")?;
            Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "simulated ENOSPC",
            ))
        })
        .expect_err("simulated copy failure must return Err");
        assert!(err.contains("simulated ENOSPC"), "unexpected err: {err}");

        // Live DB, WAL, and SHM must remain completely intact and temp file cleaned up.
        assert_eq!(std::fs::read(&db_path).unwrap(), b"live-db-bytes");
        assert_eq!(std::fs::read(&wal_path).unwrap(), b"live-wal-bytes");
        assert_eq!(std::fs::read(&shm_path).unwrap(), b"live-shm-bytes");
        let leftover_tmps: Vec<_> = std::fs::read_dir(data_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".restore."))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "temp restore file must be removed on failure"
        );

        // Missing backup inside execute_startup_rollback must also leave DB + WAL + SHM intact
        // and undo binary swaps.
        let install_dir = data_dir.join("bin");
        std::fs::create_dir_all(&install_dir).unwrap();
        let bin_name = if cfg!(windows) {
            "tmated.exe"
        } else {
            "tmated"
        };
        let live_bin = install_dir.join(bin_name);
        let prev_bin = crate::release::binary_prev_path(&live_bin);
        std::fs::write(&live_bin, b"new-bin").unwrap();
        std::fs::write(&prev_bin, b"prev-bin").unwrap();

        let pending = PendingUpgradeGuard {
            upgraded_at: Utc::now(),
            previous_version: Some("0.4.0".into()),
            target_version: Some("0.4.1".into()),
            install_dir,
            swapped_binaries: vec![bin_name.to_string()],
            db_backup_path: Some(data_dir.join("does-not-exist.db")),
        };
        assert!(execute_startup_rollback(data_dir, &pending, "boot loop").is_err());
        assert_eq!(std::fs::read(&db_path).unwrap(), b"live-db-bytes");
        assert_eq!(std::fs::read(&wal_path).unwrap(), b"live-wal-bytes");
        assert_eq!(std::fs::read(&shm_path).unwrap(), b"live-shm-bytes");
        assert_eq!(std::fs::read(&live_bin).unwrap(), b"new-bin");
        assert_eq!(std::fs::read(&prev_bin).unwrap(), b"prev-bin");
    }
}
