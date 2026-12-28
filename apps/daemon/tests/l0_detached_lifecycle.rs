//! V4: Real-binary integration tests exercising `tmated`'s detached restart, in-place upgrade,
//! health-check auto-rollback, and manual `ControlRollback` helpers with spaces in install and
//! data directory paths.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{PaneStatus, RuntimeKind};
use tmate_protocol::{L0Response, UpdateSource};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn exe_name(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

fn find_or_build_runner_binary() -> PathBuf {
    let tmated = PathBuf::from(env!("CARGO_BIN_EXE_tmated"));
    let runner_name = exe_name("tmate-runner");
    let candidate = tmated
        .parent()
        .expect("tmated has parent dir")
        .join(&runner_name);
    if candidate.exists() {
        return candidate;
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let status = Command::new(cargo)
        .args(["build", "-p", "tmate-runner", "--bin", "tmate-runner"])
        .status()
        .expect("invoke cargo build for tmate-runner");
    assert!(status.success(), "cargo build tmate-runner failed");
    assert!(
        candidate.exists(),
        "expected tmate-runner at {}",
        candidate.display()
    );
    candidate
}

fn kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F", "/T"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct TestEnv {
    root: PathBuf,
    data_dir: PathBuf,
    config_dir: PathBuf,
    ipc_endpoint: String,
    tmated_path: PathBuf,
    children: Vec<std::process::Child>,
    tracked_pids: Vec<u32>,
}

impl TestEnv {
    fn new(label: &str, with_runner: bool) -> Self {
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        // Keep path short (Unix sun_path <= 104 bytes) while deliberately including spaces
        // in both install_dir and data_dir to cover V2/V4 Windows & Unix quoting.
        let root = std::env::temp_dir().join(format!("tm v4 {label} {pid}-{seq}"));
        let _ = std::fs::remove_dir_all(&root);
        let install_dir = root.join("inst dir");
        let data_dir = root.join("data dir");
        let config_dir = root.join("cfg dir");
        std::fs::create_dir_all(&install_dir).expect("create install_dir");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");
        std::fs::create_dir_all(&config_dir).expect("create config_dir");

        let src_tmated = PathBuf::from(env!("CARGO_BIN_EXE_tmated"));
        let tmated_path = install_dir.join(exe_name("tmated"));
        std::fs::copy(&src_tmated, &tmated_path).expect("copy tmated into install_dir");

        if with_runner {
            let src_runner = find_or_build_runner_binary();
            let dst_runner = install_dir.join(exe_name("tmate-runner"));
            std::fs::copy(&src_runner, &dst_runner).expect("copy tmate-runner into install_dir");
        }

        #[cfg(windows)]
        let ipc_endpoint = format!(r"\\.\pipe\tmated-v4-{label}-{pid}-{seq}");
        #[cfg(unix)]
        let ipc_endpoint = data_dir.join("tm.sock").to_string_lossy().to_string();

        Self {
            root,
            data_dir,
            config_dir,
            ipc_endpoint,
            tmated_path,
            children: Vec::new(),
            tracked_pids: Vec::new(),
        }
    }

    fn client(&self, auto_spawn: bool) -> TmateClient {
        TmateClient::new(ClientOptions {
            ipc_endpoint: self.ipc_endpoint.clone(),
            data_dir: Some(self.data_dir.clone()),
            sandbox_mode: true,
            auto_spawn,
            daemon_binary: Some(self.tmated_path.clone()),
        })
    }

    fn spawn_daemon(&mut self) -> u32 {
        let child = Command::new(&self.tmated_path)
            .args([
                "--sandbox",
                "--data-dir",
                &self.data_dir.to_string_lossy(),
                "--config-dir",
                &self.config_dir.to_string_lossy(),
                "--ipc",
                &self.ipc_endpoint,
                "--mesh-listen",
                "127.0.0.1:0",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn tmated");
        let pid = child.id();
        self.children.push(child);
        self.tracked_pids.push(pid);
        pid
    }

    async fn wait_for_ping(&mut self, exclude_pid: Option<u32>, timeout: Duration) -> u32 {
        let client = self.client(false);
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(info) = client.control_hello().await
                && info.pid != 0
                && exclude_pid != Some(info.pid)
            {
                if !self.tracked_pids.contains(&info.pid) {
                    self.tracked_pids.push(info.pid);
                }
                return info.pid;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for tmated control_hello (exclude_pid={exclude_pid:?}, ipc={})",
                    self.ipc_endpoint
                );
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn wait_for_upgrade_phase(
        &self,
        expected_phase: &str,
        timeout: Duration,
    ) -> (String, bool, String) {
        let client = self.client(false);
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(L0Response::UpgradeStatus {
                phase,
                rolled_back,
                message,
                ..
            }) = client.control_upgrade_status(None).await
                && phase == expected_phase
            {
                return (phase, rolled_back, message);
            }
            if Instant::now() >= deadline {
                let raw = std::fs::read_to_string(self.data_dir.join("upgrade-result.json"))
                    .unwrap_or_else(|_| "<missing>".to_string());
                panic!(
                    "timed out waiting for upgrade phase '{expected_phase}'; upgrade-result.json={raw}"
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn shutdown_cleanly(&mut self) {
        let client = self.client(false);
        if let Ok(info) = client.control_hello().await
            && info.pid != 0
            && !self.tracked_pids.contains(&info.pid)
        {
            self.tracked_pids.push(info.pid);
        }
        let _ = client.shutdown_daemon().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        // Also check daemon-ready.json in case a detached helper spawned a newer PID.
        if let Ok(raw) = std::fs::read_to_string(self.data_dir.join("daemon-ready.json"))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(pid) = v.get("pid").and_then(|p| p.as_u64())
        {
            kill_pid(pid as u32);
        }
        for &pid in &self.tracked_pids {
            kill_pid(pid);
        }
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        std::thread::sleep(Duration::from_millis(150));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn make_marked_candidate_dir(root: &Path, src_tmated: &Path, dir_name: &str) -> (PathBuf, u64) {
    let cand_dir = root.join(dir_name);
    std::fs::create_dir_all(&cand_dir).expect("create candidate dir");
    let dst = cand_dir.join(exe_name("tmated"));
    let mut bytes = std::fs::read(src_tmated).expect("read original tmated");
    // Harmless trailing marker bytes keep both Windows PE and Linux ELF executables valid
    // while giving the candidate a distinct file size.
    bytes.extend_from_slice(b"\nTMATE_V4_CANDIDATE_MARKER_BYTES_0123456789ABCDEF0123456789ABCD\n");
    std::fs::write(&dst, &bytes).expect("write candidate tmated");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755))
            .expect("chmod candidate tmated");
    }
    (cand_dir, bytes.len() as u64)
}

#[tokio::test]
async fn v4_a_control_restart_with_space_in_path_preserves_pane_via_runner() {
    let mut env = TestEnv::new("a", true);
    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    let ws_dir = env.root.join("work dir");
    std::fs::create_dir_all(&ws_dir).expect("create ws_dir");
    let pane = client
        .create_pane(
            "local".to_string(),
            ws_dir.to_string_lossy().to_string(),
            Some("v4-ws".to_string()),
            Some("v4-shell".to_string()),
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .expect("create live shell pane");
    assert_eq!(pane.status, PaneStatus::Running);

    let msg = client.control_restart().await.expect("control_restart");
    assert!(!msg.is_empty());

    let pid2 = env.wait_for_ping(Some(pid1), Duration::from_secs(20)).await;
    assert_ne!(pid1, pid2, "ControlRestart must launch a new tmated PID");

    // Allow a brief moment for runner re-attach after startup.
    let mut survived = false;
    for _ in 0..20 {
        if let Ok(panes) = client.list_panes().await
            && let Some(p) = panes.iter().find(|p| p.id == pane.id)
            && p.status == PaneStatus::Running
        {
            survived = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        survived,
        "pane {} should survive ControlRestart via tmate-runner re-attach",
        pane.id
    );

    let _ = client.stop_pane(pane.id).await;
    env.shutdown_cleanly().await;
}

#[tokio::test]
async fn v4_b_in_place_upgrade_runs_new_binary_after_kill_and_auto_spawn() {
    let mut env = TestEnv::new("b", false);
    let orig_size = std::fs::metadata(&env.tmated_path)
        .expect("orig metadata")
        .len();
    let (cand_dir, cand_size) = make_marked_candidate_dir(&env.root, &env.tmated_path, "cand dir");
    assert_ne!(orig_size, cand_size);

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(cand_dir.to_string_lossy().to_string()),
            Some("0.4.99-v4b".to_string()),
        )
        .await
        .expect("upgrade_node");
    assert!(
        outcome.succeeded,
        "upgrade should succeed: {}",
        outcome.message
    );

    let pid2 = env.wait_for_ping(Some(pid1), Duration::from_secs(25)).await;
    assert_ne!(pid1, pid2);

    let (phase, rolled_back, _) = env
        .wait_for_upgrade_phase("completed", Duration::from_secs(15))
        .await;
    assert_eq!(phase, "completed");
    assert!(!rolled_back);

    let installed_size = std::fs::metadata(&env.tmated_path)
        .expect("upgraded metadata")
        .len();
    assert_eq!(
        installed_size, cand_size,
        "installed tmated must be the NEW candidate binary"
    );
    let prev_path = PathBuf::from(format!("{}.prev", env.tmated_path.display()));
    assert_eq!(
        std::fs::metadata(&prev_path).expect("prev metadata").len(),
        orig_size,
        "first-ever upgrade must preserve original binary as .prev"
    );

    // Kill the upgraded daemon and verify client auto-spawn boots the NEW binary (not reverted).
    kill_pid(pid2);
    tokio::time::sleep(Duration::from_millis(400)).await;

    let auto_client = env.client(true);
    let _ = auto_client
        .status()
        .await
        .expect("auto-spawn after kill must succeed");
    let pid3 = auto_client
        .control_hello()
        .await
        .expect("control_hello after auto-spawn")
        .pid;
    env.tracked_pids.push(pid3);
    assert_ne!(pid3, pid2);
    assert_eq!(
        std::fs::metadata(&env.tmated_path)
            .expect("post-respawn metadata")
            .len(),
        cand_size,
        "auto-spawned daemon must still be the NEW in-place binary"
    );

    env.shutdown_cleanly().await;
}

#[tokio::test]
async fn v4_c_failed_candidate_auto_rolls_back_binary_and_db_backup() {
    let mut env = TestEnv::new("c", false);
    let orig_size = std::fs::metadata(&env.tmated_path)
        .expect("orig metadata")
        .len();

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    client
        .create_team(
            "team-before-bad-upgrade".to_string(),
            "baseline".to_string(),
            vec![],
        )
        .await
        .expect("create baseline team");

    // Prepare a candidate binary that fails to start / exits immediately.
    let bad_dir = env.root.join("bad cand dir");
    std::fs::create_dir_all(&bad_dir).expect("create bad_dir");
    let bad_bin = bad_dir.join(exe_name("tmated"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&bad_bin, b"#!/bin/sh\nexit 1\n").expect("write failing sh candidate");
        std::fs::set_permissions(&bad_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod failing candidate");
    }
    #[cfg(windows)]
    {
        std::fs::write(&bad_bin, b"not-a-valid-pe-candidate\n")
            .expect("write failing windows candidate");
    }

    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(bad_dir.to_string_lossy().to_string()),
            Some("0.4.99-bad".to_string()),
        )
        .await
        .expect("upgrade_node");
    assert!(outcome.succeeded, "upgrade scheduling should succeed");

    // Detached upgrade helper must fail health check, restore .prev + DB backup, and relaunch.
    let pid2 = env.wait_for_ping(Some(pid1), Duration::from_secs(30)).await;
    assert_ne!(pid1, pid2);

    let (phase, rolled_back, _) = env
        .wait_for_upgrade_phase("rolled_back", Duration::from_secs(15))
        .await;
    assert_eq!(phase, "rolled_back");
    assert!(rolled_back);

    assert_eq!(
        std::fs::metadata(&env.tmated_path)
            .expect("rolled-back metadata")
            .len(),
        orig_size,
        "tmated binary must be restored to original size after failed candidate"
    );
    let teams = client
        .list_teams()
        .await
        .expect("list_teams after rollback");
    assert!(
        teams.iter().any(|t| t.name == "team-before-bad-upgrade"),
        "baseline DB record must be intact after automatic rollback"
    );

    env.shutdown_cleanly().await;
}

#[tokio::test]
async fn v4_d_first_upgrade_manual_control_rollback_restores_prev_and_recorded_db_backup() {
    let mut env = TestEnv::new("d", false);
    let orig_size = std::fs::metadata(&env.tmated_path)
        .expect("orig metadata")
        .len();
    let (cand_dir, cand_size) = make_marked_candidate_dir(&env.root, &env.tmated_path, "cand dir");

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    client
        .create_team("team-pre-upgrade".to_string(), "before".to_string(), vec![])
        .await
        .expect("create pre-upgrade team");

    // First-ever upgrade.
    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(cand_dir.to_string_lossy().to_string()),
            Some("0.4.99-v4d".to_string()),
        )
        .await
        .expect("upgrade_node");
    assert!(outcome.succeeded);

    let pid2 = env.wait_for_ping(Some(pid1), Duration::from_secs(25)).await;
    assert_ne!(pid1, pid2);
    let (phase, _, _) = env
        .wait_for_upgrade_phase("completed", Duration::from_secs(15))
        .await;
    assert_eq!(phase, "completed");
    assert_eq!(
        std::fs::metadata(&env.tmated_path).unwrap().len(),
        cand_size
    );

    // Write a new DB row AFTER the upgrade so we can prove manual ControlRollback restores
    // the exact recorded pre-upgrade DB backup after clean shutdown (V1).
    client
        .create_team("team-post-upgrade".to_string(), "after".to_string(), vec![])
        .await
        .expect("create post-upgrade team");
    assert!(
        client
            .list_teams()
            .await
            .unwrap()
            .iter()
            .any(|t| t.name == "team-post-upgrade")
    );

    // Trigger manual L0 ControlRollback.
    let rb = client
        .control_rollback(None)
        .await
        .expect("control_rollback");
    match rb {
        L0Response::RollbackResult { rolled_back, .. } => {
            assert!(
                rolled_back,
                "ControlRollback should report rolled_back=true"
            );
        }
        other => panic!("unexpected rollback response: {other:?}"),
    }

    let pid3 = env.wait_for_ping(Some(pid2), Duration::from_secs(25)).await;
    assert_ne!(pid2, pid3);
    let (phase, rolled_back, _) = env
        .wait_for_upgrade_phase("rolled_back", Duration::from_secs(15))
        .await;
    assert_eq!(phase, "rolled_back");
    assert!(rolled_back);

    assert_eq!(
        std::fs::metadata(&env.tmated_path)
            .expect("post-rollback metadata")
            .len(),
        orig_size,
        "manual ControlRollback must restore original .prev binary"
    );
    let teams = client
        .list_teams()
        .await
        .expect("list_teams after manual rollback");
    assert!(
        teams.iter().any(|t| t.name == "team-pre-upgrade"),
        "pre-upgrade DB row must be present after manual rollback"
    );
    assert!(
        !teams.iter().any(|t| t.name == "team-post-upgrade"),
        "post-upgrade DB row must be reverted by restoring the recorded pre-upgrade DB backup"
    );

    env.shutdown_cleanly().await;
}
