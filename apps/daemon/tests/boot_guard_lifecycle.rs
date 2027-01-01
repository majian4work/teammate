//! P0-6 integration tests for `tmated` startup guard:
//! 1. `--build-info` and `--health-probe` (real IPC L0 ControlHello + PID check).
//! 2. Post-upgrade boot-loop guard: N consecutive unhealthy startups trigger automatic
//!    rollback of `*.prev` binaries + pre-upgrade SQLite WAL backup + re-exec of the
//!    previous binary + `UpgradeStatus.rolled_back == true`.
//! 3. Storage schema downgrade guard: downgrading to a lower `storage_schema` binary
//!    is rejected when no matching pre-upgrade DB backup exists, and accepted when one does.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{ServerRecord, ServerSource, ServerStatus};
use tmate_protocol::L0Response;
use tmate_storage::Store;
use tmated::boot_guard::{self, BootAttempt, PendingUpgradeGuard};

static EXEC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

fn copy_executable_atomic(src: &Path, dst: &Path) {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("bin");
    let seq = EXEC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    {
        let mut reader = std::fs::File::open(src).expect("open source executable");
        let mut writer = std::fs::File::create(&tmp).expect("create temp executable");
        io::copy(&mut reader, &mut writer).expect("copy executable bytes");
        writer.sync_all().expect("fsync temp executable");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .expect("chmod temp executable");
    }
    std::fs::rename(&tmp, dst).expect("rename temp executable into place");
}

#[cfg(unix)]
fn write_executable_atomic(dst: &Path, contents: &[u8]) {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("bin");
    let seq = EXEC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    {
        let mut writer = std::fs::File::create(&tmp).expect("create temp script");
        writer.write_all(contents).expect("write temp script");
        writer.sync_all().expect("fsync temp script");
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
        .expect("chmod temp script");
    std::fs::rename(&tmp, dst).expect("rename temp script into place");
}

fn spawn_retry_etxtbsy(cmd: &mut Command) -> io::Result<Child> {
    const MAX_ATTEMPTS: u32 = 10;
    for attempt in 0..MAX_ATTEMPTS {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e)
                if e.kind() == io::ErrorKind::ExecutableFileBusy && attempt + 1 < MAX_ATTEMPTS =>
            {
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt + 1)));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn short_ipc_endpoint(tag: &str) -> String {
    let id = format!(
        "tm-bg-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos()
    );
    #[cfg(unix)]
    {
        format!("/tmp/{id}.sock")
    }
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\{id}")
    }
}

fn tmated_exe_name() -> &'static str {
    if cfg!(windows) {
        "tmated.exe"
    } else {
        "tmated"
    }
}

fn make_client(ipc: &str) -> TmateClient {
    TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.to_string(),
        data_dir: None,
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    })
}

async fn wait_for_control_hello(ipc: &str, timeout: Duration) -> (u32, String) {
    let deadline = Instant::now() + timeout;
    let client = make_client(ipc);
    loop {
        if let Ok(info) = client.control_hello().await {
            return (info.pid, info.app_version);
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for tmated L0 ControlHello at {ipc}"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

async fn shutdown_daemon(ipc: &str, mut guard: ChildGuard) {
    let client = make_client(ipc);
    let _ = client.shutdown_daemon().await;
    if let Some(mut child) = guard.0.take() {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    }
    #[cfg(unix)]
    let _ = std::fs::remove_file(ipc);
}

#[tokio::test]
async fn build_info_and_health_probe_verify_live_ipc_hello() {
    let tmated_bin = PathBuf::from(env!("CARGO_BIN_EXE_tmated"));

    // 1. `--build-info` prints valid JSON with storage_schema and epoch.
    let out = Command::new(&tmated_bin)
        .arg("--build-info")
        .output()
        .expect("run tmated --build-info");
    assert!(out.status.success(), "--build-info must exit 0");
    let info: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse --build-info JSON");
    assert_eq!(
        info.get("storage_schema").and_then(|v| v.as_i64()),
        Some(tmate_storage::SCHEMA_VERSION)
    );
    assert_eq!(
        info.get("epoch").and_then(|v| v.as_u64()),
        Some(tmate_protocol::EPOCH as u64)
    );

    // 2. Start an isolated sandbox daemon and probe it via `--health-probe`.
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("cfg");
    let ipc = short_ipc_endpoint("hp");

    let child = Command::new(&tmated_bin)
        .args([
            "--sandbox",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--config-dir",
            config_dir.to_str().unwrap(),
            "--ipc",
            &ipc,
            "--mesh-listen",
            "127.0.0.1:0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tmated");
    let expected_pid = child.id();
    let guard = ChildGuard(Some(child));

    let (hello_pid, _) = wait_for_control_hello(&ipc, Duration::from_secs(10)).await;
    assert_eq!(hello_pid, expected_pid);

    // Matching PID succeeds.
    let probe_ok = Command::new(&tmated_bin)
        .args([
            "--sandbox",
            "--ipc",
            &ipc,
            "--health-probe",
            "--expect-pid",
            &expected_pid.to_string(),
        ])
        .status()
        .expect("run --health-probe");
    assert!(
        probe_ok.success(),
        "--health-probe with live PID must exit 0"
    );

    // Wrong PID must fail.
    let probe_wrong_pid = Command::new(&tmated_bin)
        .args([
            "--sandbox",
            "--ipc",
            &ipc,
            "--health-probe",
            "--expect-pid",
            "999999999",
        ])
        .status()
        .expect("run --health-probe with wrong pid");
    assert!(
        !probe_wrong_pid.success(),
        "--health-probe with mismatched PID must fail"
    );

    shutdown_daemon(&ipc, guard).await;
}

#[tokio::test]
async fn boot_loop_guard_rolls_back_prev_binary_and_db_backup_and_reexecs() {
    let real_tmated = PathBuf::from(env!("CARGO_BIN_EXE_tmated"));
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_dir = tmp.path().join("bin");
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    // Prepare pre-upgrade SQLite DB with a sentinel server record, then take a WAL backup.
    let db_path = data_dir.join("tmated.db");
    let backups_dir = data_dir.join("backups");
    std::fs::create_dir_all(&backups_dir).unwrap();
    let backup_path = backups_dir.join("tmated-pre-upgrade-test.db");
    {
        let store = Store::open(&db_path).expect("open store");
        store
            .upsert_server(&ServerRecord {
                id: "sentinel-before-upgrade".into(),
                display_name: "Sentinel Pre-Upgrade".into(),
                source: ServerSource::Custom,
                status: ServerStatus::Offline,
                ssh: None,
                mesh_addr: None,
                node_id: None,
                capabilities: Default::default(),
                path_aliases: vec![],
                local_venvs: vec![],
                default_workspace_root: None,
                last_seen_at: None,
                daemon_version: None,
                server_slug: None,
                server_slug_claimed: false,
                is_local_alias: false,
                superseded: false,
                name_updated_at_ms: 0,
                extra: Default::default(),
            })
            .expect("insert sentinel");
        store
            .checkpoint_and_backup(&backup_path)
            .expect("backup pre-upgrade DB");

        // Mutate the live DB to simulate changes made by the bad upgrade candidate.
        store
            .remove_server("sentinel-before-upgrade")
            .expect("delete sentinel in mutated DB");
    }

    // Install `tmated` (candidate) and `tmated.prev` (previous good binary) into bin_dir.
    let live_bin = bin_dir.join(tmated_exe_name());
    let prev_bin = bin_dir.join(format!("{}.prev", tmated_exe_name()));
    copy_executable_atomic(&real_tmated, &live_bin);
    copy_executable_atomic(&real_tmated, &prev_bin);

    // Arm boot guard with 3 prior unhealthy crash attempts in the current window so the
    // very next startup trips `TMATE_BOOT_GUARD_MAX_CRASHES=3` -> automatic rollback!
    let now = chrono::Utc::now();
    boot_guard::arm_pending_upgrade(
        &data_dir,
        PendingUpgradeGuard {
            upgraded_at: now - chrono::Duration::seconds(30),
            previous_version: Some("0.4.0+prev".to_string()),
            target_version: Some("0.4.0+bad".to_string()),
            install_dir: bin_dir.clone(),
            swapped_binaries: vec![tmated_exe_name().to_string()],
            db_backup_path: Some(backup_path.clone()),
        },
    );
    let mut state = boot_guard::load_state(&data_dir);
    state.recent_boots.push(BootAttempt {
        pid: 10001,
        started_at: now - chrono::Duration::seconds(15),
        ready_at: None,
        clean_shutdown: false,
    });
    state.recent_boots.push(BootAttempt {
        pid: 10002,
        started_at: now - chrono::Duration::seconds(10),
        ready_at: None,
        clean_shutdown: false,
    });
    state.recent_boots.push(BootAttempt {
        pid: 10003,
        started_at: now - chrono::Duration::seconds(5),
        ready_at: None,
        clean_shutdown: false,
    });
    boot_guard::save_state(&data_dir, &state);

    let ipc = short_ipc_endpoint("loop");
    let mut cmd = Command::new(&live_bin);
    cmd.env("TMATE_BOOT_GUARD_MAX_CRASHES", "3")
        .env("TMATE_BOOT_GUARD_WINDOW_SECS", "120")
        .env("TMATE_BOOT_GUARD_STABLE_SECS", "60")
        .args([
            "--sandbox",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--config-dir",
            config_dir.to_str().unwrap(),
            "--ipc",
            &ipc,
            "--mesh-listen",
            "127.0.0.1:0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = spawn_retry_etxtbsy(&mut cmd).expect("spawn candidate tmated");
    let guard = ChildGuard(Some(child));

    // Restored previous binary should be re-exec'd and answer L0 ControlHello!
    let (_pid, _ver) = wait_for_control_hello(&ipc, Duration::from_secs(12)).await;

    // 1. `tmated.prev` was restored into `tmated`.
    assert!(
        !prev_bin.exists(),
        "tmated.prev should be consumed by automatic rollback"
    );
    assert!(live_bin.is_file(), "restored tmated binary must exist");

    // 2. L0 ControlUpgradeStatus reports `rolled_back = true` with previous/target versions.
    let client = make_client(&ipc);
    let status = client
        .control_upgrade_status(None)
        .await
        .expect("query ControlUpgradeStatus");
    match status {
        L0Response::UpgradeStatus {
            rolled_back,
            phase,
            previous_version,
            target_version,
            message,
            ..
        } => {
            assert!(
                rolled_back,
                "expected rolled_back=true, got phase={phase} msg={message}"
            );
            assert_eq!(phase, "rolled_back");
            assert_eq!(previous_version.as_deref(), Some("0.4.0+prev"));
            assert_eq!(target_version.as_deref(), Some("0.4.0+bad"));
        }
        other => panic!("unexpected ControlUpgradeStatus response: {other:?}"),
    }

    // 3. Boot guard pending upgrade was cleared after rollback.
    let post_state = boot_guard::load_state(&data_dir);
    assert!(
        post_state.pending_upgrade.is_none(),
        "pending_upgrade must be cleared after rollback"
    );

    // 4. Pre-upgrade SQLite DB backup was restored (sentinel server is back!).
    shutdown_daemon(&ipc, guard).await;
    let restored_store = Store::open(&db_path).expect("reopen restored DB");
    assert!(
        restored_store
            .get_server("sentinel-before-upgrade")
            .expect("query sentinel")
            .is_some(),
        "pre-upgrade SQLite backup must be restored so sentinel server exists again"
    );
}

#[test]
fn schema_downgrade_requires_matching_pre_upgrade_backup() {
    let real_tmated = PathBuf::from(env!("CARGO_BIN_EXE_tmated"));
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path();
    let db_path = data_dir.join("tmated.db");

    // Create a DB at the real binary's schema, back it up, then bump the live DB one version past
    // it (simulating a future schema the candidate binary cannot open).
    let current = tmate_storage::SCHEMA_VERSION;
    let future = current + 1;
    let backups_dir = data_dir.join("backups");
    std::fs::create_dir_all(&backups_dir).unwrap();
    let backup = backups_dir.join(format!("tmated-pre-upgrade-v{current}.db"));
    {
        let store = Store::open(&db_path).expect("open current store");
        store.checkpoint_and_backup(&backup).expect("backup DB");
        store
            .set_meta("schema_version", &future.to_string())
            .expect("bump schema_version");
    }

    // Case 1: With a matching backup present -> downgrade is allowed and returns the backup path.
    let ok = tmated::check_storage_schema_downgrade(data_dir, &real_tmated)
        .expect("downgrade with matching backup should succeed");
    assert_eq!(ok.as_deref(), Some(Path::new(&backup)));

    // Case 2: Remove the backup -> downgrade MUST be rejected with a clear error!
    std::fs::remove_file(&backup).unwrap();
    let err = tmated::check_storage_schema_downgrade(data_dir, &real_tmated)
        .expect_err("downgrade without matching backup must be rejected");
    assert!(
        err.contains("refusing downgrade")
            && err.contains(&format!("v{future}"))
            && err.contains(&format!("v{current}")),
        "unexpected downgrade rejection error: {err}"
    );
}

#[cfg(unix)]
async fn wait_for_pid_change_hello(ipc: &str, old_pid: u32, timeout: Duration) -> (u32, String) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(info) = make_client(ipc).control_hello().await
            && info.pid != old_pid
        {
            return (info.pid, info.app_version);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for tmated pid to change from {old_pid} at {ipc}"
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn downgrade_with_matching_backup_restores_old_db_and_succeeds() {
    let real_tmated = PathBuf::from(env!("CARGO_BIN_EXE_tmated"));
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_dir = tmp.path().join("bin");
    let cand_dir = tmp.path().join("cand");
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("cfg");
    let backups_dir = data_dir.join("backups");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&cand_dir).unwrap();
    std::fs::create_dir_all(&backups_dir).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    // 1. Prepare a matching older-schema (v0) backup with marker "old-v0-backup",
    //    and a live (v1) DB with newer marker "fresh-v1-live".
    let db_path = data_dir.join("tmated.db");
    let v0_backup = backups_dir.join("tmated-pre-upgrade-20250101T000000Z.db");
    {
        let store = Store::open(&db_path).expect("open store");
        store.set_meta("marker", "old-v0-backup").unwrap();
        store.set_meta("schema_version", "0").unwrap();
        store.checkpoint_and_backup(&v0_backup).unwrap();

        // Advance live DB to v1 with fresh user data.
        store.set_meta("schema_version", "1").unwrap();
        store.set_meta("marker", "fresh-v1-live").unwrap();
    }

    // 2. Install real tmated into bin_dir and a healthy downgrade wrapper into cand_dir
    //    whose `--build-info` advertises `storage_schema: 0`.
    let live_bin = bin_dir.join("tmated");
    copy_executable_atomic(&real_tmated, &live_bin);
    let cand_bin = cand_dir.join("tmated");
    let wrapper = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--build-info\" ]; then\n\
           printf '{{\"storage_schema\":0,\"epoch\":1,\"l0_version\":1,\"protocol_version\":1,\"app_version\":\"0.4.0+old\"}}\\n'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           printf 'tmated 0.4.0+old\\n'\n\
           exit 0\n\
         fi\n\
         exec '{}' \"$@\"\n",
        real_tmated.display()
    );
    write_executable_atomic(&cand_bin, wrapper.as_bytes());

    // 3. Start live tmated and trigger real L0 ControlUpgrade (downgrade to schema 0).
    let ipc = short_ipc_endpoint("dgok");
    let mut cmd = Command::new(&live_bin);
    cmd.args([
        "--sandbox",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--config-dir",
        config_dir.to_str().unwrap(),
        "--ipc",
        &ipc,
        "--mesh-listen",
        "127.0.0.1:0",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let child = spawn_retry_etxtbsy(&mut cmd).expect("spawn tmated");
    let guard = ChildGuard(Some(child));

    let (old_pid, _) = wait_for_control_hello(&ipc, Duration::from_secs(12)).await;
    let resp = make_client(&ipc)
        .send_l0(tmate_protocol::l0::L0Request::ControlUpgrade {
            server_id: Some("local".into()),
            target_version: None,
            artifact_url: None,
            sha256: None,
            source: Some("local_copy".into()),
            local_bin_dir: Some(cand_dir.to_string_lossy().to_string()),
            dry_run: false,
        })
        .await
        .expect("send ControlUpgrade");
    match resp {
        L0Response::UpgradeResult { upgraded, .. } => {
            assert!(upgraded, "expected downgrade upgrade_result upgraded=true");
        }
        other => panic!("unexpected ControlUpgrade response: {other:?}"),
    }

    // 4. Wait for detached helper to restore v0 backup, boot downgraded tmated, and mark completed.
    let (_new_pid, _) = wait_for_pid_change_hello(&ipc, old_pid, Duration::from_secs(20)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = make_client(&ipc)
            .control_upgrade_status(None)
            .await
            .expect("query upgrade status");
        match status {
            L0Response::UpgradeStatus {
                rolled_back, phase, ..
            } if phase != "scheduled" => {
                assert!(!rolled_back, "healthy downgrade must not roll back");
                assert_eq!(phase, "completed");
                break;
            }
            L0Response::UpgradeStatus { .. } => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for upgrade-result.json to leave scheduled phase"
                );
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            other => panic!("unexpected ControlUpgradeStatus: {other:?}"),
        }
    }
    // Recorded rollback backup in upgrade-result.json must be a FRESH backup, NOT the old v0 backup!
    let result_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(data_dir.join("upgrade-result.json"))
            .expect("read upgrade-result.json"),
    )
    .expect("parse upgrade-result.json");
    let recorded = result_json
        .get("db_backup_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .expect("fresh db_backup_path must be recorded in upgrade-result.json");
    assert_ne!(
        Path::new(recorded),
        v0_backup.as_path(),
        "rollback backup must be fresh, not the stale v0 downgrade source"
    );
    let fresh_store = Store::open(Path::new(recorded)).expect("open fresh backup");
    assert_eq!(
        fresh_store.get_meta("marker").unwrap().as_deref(),
        Some("fresh-v1-live")
    );

    shutdown_daemon(&ipc, guard).await;

    // 5. Live DB must have been restored from the matching v0 backup!
    let downgraded_store = Store::open(&db_path).expect("reopen downgraded DB");
    assert_eq!(
        downgraded_store.get_meta("marker").unwrap().as_deref(),
        Some("old-v0-backup"),
        "downgrade must atomically restore the matching old-schema backup into tmated.db"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn failed_downgrade_rolls_back_to_fresh_backup_without_data_loss() {
    let real_tmated = PathBuf::from(env!("CARGO_BIN_EXE_tmated"));
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_dir = tmp.path().join("bin");
    let cand_dir = tmp.path().join("cand");
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("cfg");
    let backups_dir = data_dir.join("backups");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&cand_dir).unwrap();
    std::fs::create_dir_all(&backups_dir).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    // 1. Stale older-schema backup vs fresh live DB data.
    let db_path = data_dir.join("tmated.db");
    let v0_backup = backups_dir.join("tmated-pre-upgrade-20250101T000000Z.db");
    {
        let store = Store::open(&db_path).expect("open store");
        store.set_meta("marker", "stale-weeks-old").unwrap();
        store.set_meta("schema_version", "0").unwrap();
        store.checkpoint_and_backup(&v0_backup).unwrap();

        store.set_meta("schema_version", "1").unwrap();
        store
            .set_meta("marker", "fresh-live-data-must-not-be-lost")
            .unwrap();
    }

    // 2. Crashing downgrade candidate advertising `storage_schema: 0`.
    let live_bin = bin_dir.join("tmated");
    copy_executable_atomic(&real_tmated, &live_bin);
    let cand_bin = cand_dir.join("tmated");
    let crashing_wrapper = "#!/bin/sh\n\
         if [ \"$1\" = \"--build-info\" ]; then\n\
           printf '{\"storage_schema\":0,\"epoch\":1,\"l0_version\":1,\"protocol_version\":1,\"app_version\":\"0.4.0+bad-dg\"}\\n'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           printf 'tmated 0.4.0+bad-dg\\n'\n\
           exit 0\n\
         fi\n\
         exit 42\n";
    write_executable_atomic(&cand_bin, crashing_wrapper.as_bytes());

    // 3. Start live tmated and trigger downgrade to crashing candidate.
    let ipc = short_ipc_endpoint("dgfail");
    let mut cmd = Command::new(&live_bin);
    cmd.args([
        "--sandbox",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--config-dir",
        config_dir.to_str().unwrap(),
        "--ipc",
        &ipc,
        "--mesh-listen",
        "127.0.0.1:0",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let child = spawn_retry_etxtbsy(&mut cmd).expect("spawn tmated");
    let guard = ChildGuard(Some(child));

    let (old_pid, _) = wait_for_control_hello(&ipc, Duration::from_secs(12)).await;
    let resp = make_client(&ipc)
        .send_l0(tmate_protocol::l0::L0Request::ControlUpgrade {
            server_id: Some("local".into()),
            target_version: None,
            artifact_url: None,
            sha256: None,
            source: Some("local_copy".into()),
            local_bin_dir: Some(cand_dir.to_string_lossy().to_string()),
            dry_run: false,
        })
        .await
        .expect("send ControlUpgrade");
    match resp {
        L0Response::UpgradeResult { upgraded, .. } => {
            assert!(upgraded);
        }
        other => panic!("unexpected ControlUpgrade response: {other:?}"),
    }

    // 4. Wait for detached helper to detect crash, roll back binary + FRESH DB backup,
    //    and relaunch the original tmated.
    let (_rb_pid, _) = wait_for_pid_change_hello(&ipc, old_pid, Duration::from_secs(20)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = make_client(&ipc)
            .control_upgrade_status(None)
            .await
            .expect("query upgrade status");
        match status {
            L0Response::UpgradeStatus {
                rolled_back, phase, ..
            } if phase != "scheduled" => {
                assert!(rolled_back, "failed downgrade must roll back automatically");
                assert_eq!(phase, "rolled_back");
                break;
            }
            L0Response::UpgradeStatus { .. } => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for rollback upgrade-result.json"
                );
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            other => panic!("unexpected ControlUpgradeStatus: {other:?}"),
        }
    }

    shutdown_daemon(&ipc, guard).await;

    // 5. CRITICAL H1 ASSERTION: live DB must be restored to the FRESH backup, NOT stale v0!
    let restored_store = Store::open(&db_path).expect("reopen rolled-back DB");
    assert_eq!(
        restored_store.get_meta("marker").unwrap().as_deref(),
        Some("fresh-live-data-must-not-be-lost"),
        "failed downgrade rollback MUST restore the fresh pre-downgrade backup with zero data loss"
    );
}
