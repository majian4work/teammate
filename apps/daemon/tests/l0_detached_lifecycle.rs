//! V4: Real-binary integration tests exercising `tmated`'s detached restart, in-place upgrade,
//! health-check auto-rollback, and manual `ControlRollback` helpers with spaces in install and
//! data directory paths.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{PaneStatus, RuntimeKind};
use tmate_protocol::{L0Response, UpdateSource};
use tmate_storage::Store;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn copy_executable_atomic(src: &Path, dst: &Path) {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("bin");
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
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

fn write_executable_atomic(dst: &Path, contents: &[u8]) {
    use std::io::Write;
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("bin");
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    {
        let mut writer = std::fs::File::create(&tmp).expect("create temp executable");
        writer.write_all(contents).expect("write temp executable");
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
        // Kill children, process group, and the PID itself so runner + child shell cannot leak.
        let _ = Command::new("pkill")
            .args(["-9", "-P", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("kill")
            .args(["-9", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn collect_runner_pids_from_dir(runners_dir: &Path) -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir(runners_dir) else {
        return pids;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            for key in ["pid", "runner_pid"] {
                if let Some(p) = v.get(key).and_then(|x| x.as_u64())
                    && p > 0
                    && !pids.contains(&(p as u32))
                {
                    pids.push(p as u32);
                }
            }
        }
    }
    pids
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
        Self::new_at(label, with_runner, "inst dir")
    }

    /// `install_rel`: where the running `tmated` copy lives, relative to the test root.
    fn new_at(label: &str, with_runner: bool, install_rel: &str) -> Self {
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        // Keep path short (Unix sun_path <= 104 bytes) while deliberately including spaces
        // in both install_dir and data_dir to cover V2/V4 Windows & Unix quoting.
        let root = std::env::temp_dir().join(format!("tm v4 {label} {pid}-{seq}"));
        let _ = std::fs::remove_dir_all(&root);
        let install_dir = root.join(install_rel);
        let data_dir = root.join("data dir");
        let config_dir = root.join("cfg dir");
        std::fs::create_dir_all(&install_dir).expect("create install_dir");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");
        std::fs::create_dir_all(&config_dir).expect("create config_dir");

        let src_tmated = PathBuf::from(env!("CARGO_BIN_EXE_tmated"));
        let tmated_path = install_dir.join(exe_name("tmated"));
        copy_executable_atomic(&src_tmated, &tmated_path);

        if with_runner {
            let src_runner = find_or_build_runner_binary();
            let dst_runner = install_dir.join(exe_name("tmate-runner"));
            copy_executable_atomic(&src_runner, &dst_runner);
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
        let mut cmd = Command::new(&self.tmated_path);
        cmd.args([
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
        .stderr(Stdio::null());
        let child = spawn_retry_etxtbsy(&mut cmd).expect("spawn tmated");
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

    fn track_pid(&mut self, pid: u32) {
        if pid != 0 && !self.tracked_pids.contains(&pid) {
            self.tracked_pids.push(pid);
        }
    }

    async fn shutdown_cleanly(&mut self) {
        let client = self.client(false);
        if let Ok(info) = client.control_hello().await {
            self.track_pid(info.pid);
        }
        let _ = client.shutdown_daemon().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        // Collect any newer daemon PID from daemon-ready.json and all runner PIDs from runners/*.json.
        if let Ok(raw) = std::fs::read_to_string(self.data_dir.join("daemon-ready.json"))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(pid) = v.get("pid").and_then(|p| p.as_u64())
        {
            self.track_pid(pid as u32);
        }
        for rpid in collect_runner_pids_from_dir(&self.data_dir.join("runners")) {
            self.track_pid(rpid);
        }
        for &pid in &self.tracked_pids {
            kill_pid(pid);
        }
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Retry temp dir removal briefly while OS releases terminated exe file handles.
        for _ in 0..20 {
            if !self.root.exists() || std::fs::remove_dir_all(&self.root).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Change one digit that BUILD_VERSION (`<semver+sha> (<time>)`) and FULL_VERSION
/// (`<semver+sha> (<profile>, <time>)`) share: the last digit of the build time, or of the
/// semver/sha prefix when the time has none, never the profile that `--version` parsing strips.
fn patch_version_pair(build: &str, full: &str) -> (String, String) {
    let open = build
        .rfind(" (")
        .expect("BUILD_VERSION has a `(<time>)` suffix");
    let (prefix, time) = (&build[..open], &build[open + 2..build.len() - 1]);
    assert!(
        build.ends_with(')') && full.starts_with(prefix) && full.ends_with(&format!(", {time})"))
    );
    let flip = |b: &mut u8| *b = if *b == b'9' { b'8' } else { b'9' };
    let (mut b, mut f) = (build.as_bytes().to_vec(), full.as_bytes().to_vec());
    if let Some(i) = time.bytes().rposition(|c| c.is_ascii_digit()) {
        let from_end = time.len() + 1 - i;
        let (bl, fl) = (b.len(), f.len());
        flip(&mut b[bl - from_end]);
        flip(&mut f[fl - from_end]);
    } else {
        let i = prefix
            .bytes()
            .rposition(|c| c.is_ascii_digit())
            .expect("semver has a digit");
        flip(&mut b[i]);
        flip(&mut f[i]);
    }
    (String::from_utf8(b).unwrap(), String::from_utf8(f).unwrap())
}

/// Mirror of `release.rs` `parse_binary_version_output`'s profile strip
/// (`<v> (<profile>, <time>)` -> `<v> (<time>)`).
#[cfg(test)]
fn strip_profile(full: &str) -> String {
    match full.rfind(" (") {
        Some(open) if full.ends_with(')') => {
            match full[open + 2..full.len() - 1].split_once(", ") {
                Some((_, time)) => format!("{} ({})", &full[..open], time.trim()),
                None => full.to_string(),
            }
        }
        _ => full.to_string(),
    }
}

#[test]
fn version_pair_patch_edits_only_the_shared_part() {
    for (build, full) in [
        ("0.4.0 (ci)", "0.4.0 (release2, ci)"),
        ("0.4.0+abc1234 (ci)", "0.4.0+abc1234 (release2, ci)"),
        (
            "0.4.0 (2027-01-01 14:48Z)",
            "0.4.0 (release2, 2027-01-01 14:48Z)",
        ),
        (
            "0.4.9+61d9f68-dirty (2027-01-01 14:49Z)",
            "0.4.9+61d9f68-dirty (debug, 2027-01-01 14:49Z)",
        ),
    ] {
        assert_eq!(strip_profile(full), build);
        let (b, f) = patch_version_pair(build, full);
        assert_ne!(b, build, "{build}");
        assert_eq!((b.len(), f.len()), (build.len(), full.len()));
        assert_eq!(strip_profile(&f), b, "{build} / {full}");
    }
}

fn make_version_patched_candidate_dir(
    root: &Path,
    src_tmated: &Path,
    src_runner: Option<&Path>,
    dir_name: &str,
) -> (PathBuf, String, u64, Option<u64>) {
    let cand_dir = root.join(dir_name);
    std::fs::create_dir_all(&cand_dir).expect("create candidate dir");
    let dst = cand_dir.join(exe_name("tmated"));
    let mut bytes = std::fs::read(src_tmated).expect("read original tmated");

    // Patch the embedded version strings in-place (same exact byte length so PE/ELF layout and
    // Rust &str slices stay valid without needing a second Cargo target dir). Both the L0
    // `app_version` (BUILD_VERSION) and `--version` (FULL_VERSION) get the same shared digit
    // changed, so the upgrade's probed target version is exactly what the candidate reports even
    // for a build without a `+<sha>` token to fall back on.
    let (patched_build, patched_full) =
        patch_version_pair(tmate_domain::BUILD_VERSION, tmate_domain::FULL_VERSION);
    let (orig_ver, patched_ver) = (
        tmate_domain::BUILD_VERSION.as_bytes(),
        patched_build.as_bytes(),
    );
    let (orig_full, patched_full) = (
        tmate_domain::FULL_VERSION.as_bytes(),
        patched_full.as_bytes(),
    );
    let cand_ver = patched_build.clone();
    assert_ne!(cand_ver, tmate_domain::BUILD_VERSION);

    let mut replace_all = |from: &[u8], to: &[u8]| {
        let mut replacements = 0usize;
        let mut i = 0usize;
        while i + from.len() <= bytes.len() {
            if &bytes[i..i + from.len()] == from {
                bytes[i..i + from.len()].copy_from_slice(to);
                replacements += 1;
                i += from.len();
            } else {
                i += 1;
            }
        }
        replacements
    };
    assert!(
        replace_all(orig_ver, patched_ver) > 0,
        "expected embedded BUILD_VERSION '{}' in tmated binary",
        tmate_domain::BUILD_VERSION
    );
    assert!(
        replace_all(orig_full, patched_full) > 0,
        "expected embedded FULL_VERSION '{}' in tmated binary",
        tmate_domain::FULL_VERSION
    );

    // Also append harmless trailing marker bytes for distinct size.
    bytes.extend_from_slice(b"\nTMATE_V4_CANDIDATE_MARKER_BYTES_0123456789ABCDEF0123456789ABCD\n");
    write_executable_atomic(&dst, &bytes);

    let runner_cand_size = src_runner.map(|runner| {
        let rdst = cand_dir.join(exe_name("tmate-runner"));
        let mut rbytes = std::fs::read(runner).expect("read original tmate-runner");
        rbytes.extend_from_slice(b"\nTMATE_V8_RUNNER_CANDIDATE_MARKER_0123456789ABCDEF\n");
        write_executable_atomic(&rdst, &rbytes);
        rbytes.len() as u64
    });

    (cand_dir, cand_ver, bytes.len() as u64, runner_cand_size)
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
    if let Some(rpid) = pane.runner_pid {
        env.track_pid(rpid);
    }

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
            if let Some(rpid) = p.runner_pid {
                env.track_pid(rpid);
            }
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

    client
        .stop_pane(pane.id)
        .await
        .expect("stop_pane must succeed after ControlRestart");
    env.shutdown_cleanly().await;
}

#[tokio::test]
async fn v4_b_in_place_upgrade_runs_new_binary_after_kill_and_auto_spawn() {
    let mut env = TestEnv::new("b", false);
    let orig_size = std::fs::metadata(&env.tmated_path)
        .expect("orig metadata")
        .len();
    let (cand_dir, cand_ver, cand_size, _) =
        make_version_patched_candidate_dir(&env.root, &env.tmated_path, None, "cand dir");
    assert_ne!(orig_size, cand_size);

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    let hello1 = client.control_hello().await.expect("initial control_hello");
    assert_eq!(hello1.app_version, tmate_domain::BUILD_VERSION);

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

    // V8: assert the running process itself reports the NEW binary version via ControlHello.
    let hello2 = client
        .control_hello()
        .await
        .expect("post-upgrade control_hello");
    assert_eq!(
        hello2.app_version, cand_ver,
        "running daemon after upgrade must report the NEW candidate version via ControlHello"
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
    let hello3 = auto_client
        .control_hello()
        .await
        .expect("control_hello after auto-spawn");
    env.tracked_pids.push(hello3.pid);
    assert_ne!(hello3.pid, pid2);
    assert_eq!(
        hello3.app_version, cand_ver,
        "auto-spawned daemon must report the NEW binary version via ControlHello"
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

    // Prepare a candidate binary that passes the pre-install `--version` probe
    // (FU106) but fails immediately when launched with `tmated` daemon flags.
    let bad_dir = env.root.join("bad cand dir");
    std::fs::create_dir_all(&bad_dir).expect("create bad_dir");
    let bad_bin = bad_dir.join(exe_name("tmated"));
    let runner_src = tmated::find_sibling_runner_binary().expect("sibling tmate-runner binary");
    let runner_bytes = std::fs::read(&runner_src).expect("read tmate-runner");
    write_executable_atomic(&bad_bin, &runner_bytes);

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
    // V8: assert the live DB content actually equals the recorded pre-upgrade backup.
    let result_raw = std::fs::read_to_string(env.data_dir.join("upgrade-result.json"))
        .expect("read upgrade-result.json");
    let result_json: serde_json::Value =
        serde_json::from_str(result_raw.trim_start_matches('\u{feff}'))
            .expect("parse upgrade-result.json");
    let backup_path = PathBuf::from(
        result_json["db_backup_path"]
            .as_str()
            .expect("db_backup_path recorded in upgrade-result.json"),
    );
    assert!(
        backup_path.is_file(),
        "recorded db_backup_path must exist: {}",
        backup_path.display()
    );
    let backup_store = Store::open(&backup_path).expect("open recorded DB backup");
    let backup_teams: Vec<(String, String)> = backup_store
        .list_teams()
        .expect("list backup teams")
        .into_iter()
        .map(|t| (t.id, t.name))
        .collect();
    let live_teams: Vec<(String, String)> = client
        .list_teams()
        .await
        .expect("list_teams after rollback")
        .into_iter()
        .map(|t| (t.id, t.name))
        .collect();
    assert_eq!(
        live_teams, backup_teams,
        "live DB teams after auto-rollback must exactly match recorded backup"
    );
    assert!(
        live_teams
            .iter()
            .any(|(_, name)| name == "team-before-bad-upgrade"),
        "baseline DB record must be intact after automatic rollback"
    );

    env.shutdown_cleanly().await;
}

/// A sandbox daemon running from a cargo build directory upgrades into `<data_dir>/bin`, i.e. the
/// upgrade moves the install. When the candidate then fails its health check, rollback must bring
/// back the binary that was actually running (with the DB backup it took) — whether the target
/// directory was empty or held a stale leftover copy.
async fn failed_migrating_upgrade_restores_the_running_binary(label: &str, stale_target: bool) {
    let mut env = TestEnv::new_at(label, false, "build dir/target/debug");
    let running_bytes = std::fs::read(&env.tmated_path).expect("read running tmated");
    let target_dir = env.data_dir.join("bin");
    let target_bin = target_dir.join(exe_name("tmated"));
    let runner_src = tmated::find_sibling_runner_binary().expect("sibling tmate-runner binary");
    let runner_bytes = std::fs::read(&runner_src).expect("read tmate-runner");
    if stale_target {
        let mut stale = runner_bytes.clone();
        stale.extend_from_slice(b"\nTMATE_STALE_LEFTOVER_COPY\n");
        std::fs::create_dir_all(&target_dir).expect("create target dir");
        write_executable_atomic(&target_bin, &stale);
    }

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;
    let client = env.client(false);
    client
        .create_team(
            "team-before-migration".to_string(),
            "baseline".to_string(),
            vec![],
        )
        .await
        .expect("create baseline team");

    let bad_dir = env.root.join("bad cand dir");
    std::fs::create_dir_all(&bad_dir).expect("create bad_dir");
    write_executable_atomic(&bad_dir.join(exe_name("tmated")), &runner_bytes);
    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(bad_dir.to_string_lossy().to_string()),
            Some("0.4.99-bad".to_string()),
        )
        .await
        .expect("upgrade_node");
    assert!(
        outcome.succeeded,
        "upgrade scheduling should succeed: {}",
        outcome.message
    );

    let pid2 = env.wait_for_ping(Some(pid1), Duration::from_secs(30)).await;
    assert_ne!(pid1, pid2);
    let (_, rolled_back, _) = env
        .wait_for_upgrade_phase("rolled_back", Duration::from_secs(15))
        .await;
    assert!(rolled_back);

    assert!(
        std::fs::read(&target_bin).expect("rolled-back target") == running_bytes,
        "rollback must restore the binary that was running before the migrating upgrade"
    );
    assert!(
        std::fs::read(&env.tmated_path).expect("running copy") == running_bytes,
        "the original running copy is left untouched"
    );
    let result_raw = std::fs::read_to_string(env.data_dir.join("upgrade-result.json"))
        .expect("read upgrade-result.json");
    let result_json: serde_json::Value =
        serde_json::from_str(result_raw.trim_start_matches('\u{feff}'))
            .expect("parse upgrade-result.json");
    let backup_path = PathBuf::from(
        result_json["db_backup_path"]
            .as_str()
            .expect("db_backup_path recorded in upgrade-result.json"),
    );
    let backup_teams: Vec<(String, String)> = Store::open(&backup_path)
        .expect("open recorded DB backup")
        .list_teams()
        .expect("list backup teams")
        .into_iter()
        .map(|t| (t.id, t.name))
        .collect();
    let live_teams: Vec<(String, String)> = client
        .list_teams()
        .await
        .expect("list_teams after rollback")
        .into_iter()
        .map(|t| (t.id, t.name))
        .collect();
    assert_eq!(live_teams, backup_teams);
    assert!(
        live_teams
            .iter()
            .any(|(_, name)| name == "team-before-migration")
    );

    env.shutdown_cleanly().await;
}

#[tokio::test]
async fn v4_c2_failed_migrating_upgrade_into_empty_dir_restores_running_binary() {
    failed_migrating_upgrade_restores_the_running_binary("c2", false).await;
}

#[tokio::test]
async fn v4_c3_failed_migrating_upgrade_over_stale_copy_restores_running_binary() {
    failed_migrating_upgrade_restores_the_running_binary("c3", true).await;
}

/// The explicit local-copy source is the upgrade's target directory (or an alias of it) while the
/// daemon runs from elsewhere: seeding the target with the running binary must not overwrite the
/// verified candidate. The candidate is installed and `.prev` holds the binary that was running.
async fn migrating_upgrade_from_the_target_dir_installs_the_candidate(label: &str, alias: bool) {
    let mut env = TestEnv::new_at(label, false, "build dir/target/debug");
    let running_bytes = std::fs::read(&env.tmated_path).expect("read running tmated");
    let target_dir = env.data_dir.join("bin");
    let target_bin = target_dir.join(exe_name("tmated"));
    let (cand_dir, cand_ver, _, _) =
        make_version_patched_candidate_dir(&env.data_dir, &env.tmated_path, None, "bin");
    assert_eq!(cand_dir, target_dir);
    let cand_bytes = std::fs::read(&target_bin).expect("read candidate");
    let source_dir = if alias {
        #[cfg(unix)]
        {
            let link = env.root.join("alias of bin");
            std::os::unix::fs::symlink(&target_dir, &link).expect("symlink alias");
            link
        }
        #[cfg(not(unix))]
        unreachable!("directory aliases are exercised on unix only")
    } else {
        target_dir.clone()
    };

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;
    let client = env.client(false);
    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(source_dir.to_string_lossy().to_string()),
            Some(cand_ver.clone()),
        )
        .await
        .expect("upgrade_node");
    assert!(outcome.succeeded, "upgrade: {}", outcome.message);
    assert!(
        outcome.restarted_daemon,
        "the candidate must be installed, not reported up to date: {}",
        outcome.message
    );

    let pid2 = env.wait_for_ping(Some(pid1), Duration::from_secs(30)).await;
    assert_ne!(pid1, pid2);
    let (phase, rolled_back, _) = env
        .wait_for_upgrade_phase("completed", Duration::from_secs(15))
        .await;
    assert_eq!(phase, "completed");
    assert!(!rolled_back);
    assert!(
        std::fs::read(&target_bin).expect("installed target") == cand_bytes,
        "the target holds the verified candidate"
    );
    let prev = {
        let mut os = target_bin.clone().into_os_string();
        os.push(".prev");
        PathBuf::from(os)
    };
    assert!(
        std::fs::read(&prev).expect("read .prev") == running_bytes,
        ".prev holds the binary that was running before the upgrade"
    );
    assert!(
        !env.data_dir.join("ota-stage").exists()
            || std::fs::read_dir(env.data_dir.join("ota-stage"))
                .unwrap()
                .next()
                .is_none(),
        "staged candidates are cleaned up"
    );

    env.shutdown_cleanly().await;
}

#[tokio::test]
async fn v4_c4_migrating_upgrade_from_the_target_dir_installs_the_candidate() {
    migrating_upgrade_from_the_target_dir_installs_the_candidate("c4", false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn v4_c5_migrating_upgrade_from_an_alias_of_the_target_dir_installs_the_candidate() {
    migrating_upgrade_from_the_target_dir_installs_the_candidate("c5", true).await;
}

#[tokio::test]
async fn v4_d_first_upgrade_manual_control_rollback_restores_prev_and_recorded_db_backup() {
    let mut env = TestEnv::new("d", false);
    let orig_size = std::fs::metadata(&env.tmated_path)
        .expect("orig metadata")
        .len();
    let (cand_dir, _cand_ver, cand_size, _) =
        make_version_patched_candidate_dir(&env.root, &env.tmated_path, None, "cand dir");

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

#[tokio::test]
async fn v8_e_manual_rollback_with_running_companion_restores_all_binaries_and_db() {
    let mut env = TestEnv::new("e", true);
    let runner_path = env
        .tmated_path
        .parent()
        .expect("install_dir")
        .join(exe_name("tmate-runner"));
    let orig_tmated_size = std::fs::metadata(&env.tmated_path)
        .expect("orig tmated metadata")
        .len();
    let orig_runner_size = std::fs::metadata(&runner_path)
        .expect("orig runner metadata")
        .len();

    let (cand_dir, cand_ver, cand_tmated_size, cand_runner_size) =
        make_version_patched_candidate_dir(
            &env.root,
            &env.tmated_path,
            Some(&runner_path),
            "cand dir",
        );
    let cand_runner_size = cand_runner_size.expect("candidate runner created");
    assert_ne!(orig_runner_size, cand_runner_size);

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    client
        .create_team(
            "team-before-companion-upgrade".to_string(),
            "before".to_string(),
            vec![],
        )
        .await
        .expect("create pre-upgrade team");

    // Upgrade both tmated and tmate-runner in-place.
    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(cand_dir.to_string_lossy().to_string()),
            Some("0.4.99-v8e".to_string()),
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
        client.control_hello().await.unwrap().app_version,
        cand_ver,
        "upgraded daemon must report candidate version"
    );
    assert_eq!(
        std::fs::metadata(&env.tmated_path).unwrap().len(),
        cand_tmated_size
    );
    assert_eq!(
        std::fs::metadata(&runner_path).unwrap().len(),
        cand_runner_size
    );

    // Spawn a live pane using the upgraded tmate-runner from install_dir so tmate-runner.exe
    // is actively running and locked on Windows when manual ControlRollback executes (V7/V8).
    let ws_dir = env.root.join("work dir");
    std::fs::create_dir_all(&ws_dir).expect("create ws_dir");
    let pane = client
        .create_pane(
            "local".to_string(),
            ws_dir.to_string_lossy().to_string(),
            Some("v8-ws".to_string()),
            Some("v8-running-companion".to_string()),
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .expect("create live pane to lock tmate-runner binary");
    assert_eq!(pane.status, PaneStatus::Running);
    if let Some(rpid) = pane.runner_pid {
        env.track_pid(rpid);
    }
    for rpid in collect_runner_pids_from_dir(&env.data_dir.join("runners")) {
        env.track_pid(rpid);
    }

    client
        .create_team(
            "team-after-companion-upgrade".to_string(),
            "after".to_string(),
            vec![],
        )
        .await
        .expect("create post-upgrade team");

    // Manual rollback while tmate-runner is actively running from install_dir.
    let rb = client
        .control_rollback(None)
        .await
        .expect("control_rollback with running companion");
    match rb {
        L0Response::RollbackResult { rolled_back, .. } => {
            assert!(rolled_back, "ControlRollback should schedule rollback");
        }
        other => panic!("unexpected rollback response: {other:?}"),
    }

    let pid3 = env.wait_for_ping(Some(pid2), Duration::from_secs(25)).await;
    assert_ne!(pid2, pid3);
    let (phase, rolled_back, msg) = env
        .wait_for_upgrade_phase("rolled_back", Duration::from_secs(15))
        .await;
    assert_eq!(phase, "rolled_back", "rollback message: {msg}");
    assert!(rolled_back);

    // Both binaries AND the DB must be cleanly restored despite tmate-runner running!
    assert_eq!(
        client.control_hello().await.unwrap().app_version,
        tmate_domain::BUILD_VERSION,
        "running tmated after rollback must report the original version"
    );
    assert_eq!(
        std::fs::metadata(&env.tmated_path).unwrap().len(),
        orig_tmated_size,
        "tmated binary must be restored"
    );
    assert_eq!(
        std::fs::metadata(&runner_path).unwrap().len(),
        orig_runner_size,
        "locked running tmate-runner binary must be restored via rename-aside"
    );
    let teams = client
        .list_teams()
        .await
        .expect("list_teams after rollback");
    assert!(
        teams
            .iter()
            .any(|t| t.name == "team-before-companion-upgrade"),
        "pre-upgrade DB row must be present"
    );
    assert!(
        !teams
            .iter()
            .any(|t| t.name == "team-after-companion-upgrade"),
        "post-upgrade DB row must be reverted"
    );

    // Note: pane was created AFTER the upgrade so the rolled-back DB no longer has its row;
    // stop_pane is best-effort here and Drop explicitly kills the tracked runner PID tree.
    let _ = client.stop_pane(pane.id).await;
    env.shutdown_cleanly().await;
}

/// FU104 Layer 2 regression test:
/// If an external/legacy client auto-spawns the newly installed target `tmated` ahead of the
/// detached upgrade helper (causing the helper's own candidate spawn to exit on `tmated.lock`),
/// the helper MUST recognize the running target version as healthy (`phase == "completed"`,
/// `rolled_back == false`) instead of falsely rolling back binaries and overwriting the live DB.
#[tokio::test]
async fn fu104_preemptive_client_spawn_succeeds_without_false_rollback() {
    let mut env = TestEnv::new("f104a", false);
    let (cand_dir, cand_ver, cand_size, _) =
        make_version_patched_candidate_dir(&env.root, &env.tmated_path, None, "cand dir");

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    client
        .create_team(
            "team-before-preemptive".to_string(),
            "before".to_string(),
            vec![],
        )
        .await
        .expect("create pre-upgrade team");

    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(cand_dir.to_string_lossy().to_string()),
            Some(cand_ver.clone()),
        )
        .await
        .expect("upgrade_node");
    assert!(outcome.succeeded);

    // Simulate a legacy client that ignores `upgrade-in-progress.json` and immediately
    // auto-spawns `install_dir/tmated` the instant old `pid1` exits, racing ahead of the helper.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while tmate_protocol::platform::is_process_alive(pid1) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _preemptive_child = env.spawn_daemon();

    let pid2 = env.wait_for_ping(Some(pid1), Duration::from_secs(25)).await;
    assert_ne!(pid1, pid2);

    // Write a new DB row while the upgrade helper is still verifying health.
    client
        .create_team(
            "team-after-preemptive".to_string(),
            "after".to_string(),
            vec![],
        )
        .await
        .expect("create post-upgrade team");

    let (phase, rolled_back, msg) = env
        .wait_for_upgrade_phase("completed", Duration::from_secs(20))
        .await;
    assert_eq!(phase, "completed", "unexpected message: {msg}");
    assert!(
        !rolled_back,
        "preemptive target-version spawn must NOT trigger rollback: {msg}"
    );
    assert_eq!(
        std::fs::metadata(&env.tmated_path).unwrap().len(),
        cand_size,
        "upgraded binary must remain installed"
    );
    assert_eq!(
        client.control_hello().await.unwrap().app_version,
        cand_ver,
        "live daemon must still be running the target version"
    );
    let teams = client
        .list_teams()
        .await
        .expect("list_teams after preemptive upgrade");
    assert!(
        teams.iter().any(|t| t.name == "team-after-preemptive"),
        "DB writes made after preemptive spawn must NOT be overwritten by a false rollback"
    );

    // Helper must clean up upgrade-in-progress.json on exit.
    let marker = env
        .data_dir
        .join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);
    let marker_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while marker.exists() && std::time::Instant::now() < marker_deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !marker.exists(),
        "upgrade-in-progress.json must be removed once helper exits"
    );

    env.shutdown_cleanly().await;
}

/// FU104 Layer 3 regression test:
/// When a candidate fails health check AND `tmated.lock` is still held by an unstoppable live
/// process, the rollback helper MUST refuse to overwrite `tmated.db` or swap `*.prev`, recording
/// `phase == "rollback_failed"` and `rolled_back == false`.
#[tokio::test]
async fn fu104_rollback_refuses_to_overwrite_db_while_lock_is_held() {
    let mut env = TestEnv::new("f104b", false);
    let cand_dir = env.root.join("bad cand dir");
    std::fs::create_dir_all(&cand_dir).expect("create bad cand dir");
    let bad_bin = cand_dir.join(exe_name("tmated"));
    let runner_src = tmated::find_sibling_runner_binary().expect("sibling tmate-runner binary");
    let runner_bytes = std::fs::read(&runner_src).expect("read tmate-runner");
    write_executable_atomic(&bad_bin, &runner_bytes);

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(cand_dir.to_string_lossy().to_string()),
            Some("0.4.99-bad".to_string()),
        )
        .await
        .expect("upgrade_node");
    assert!(outcome.succeeded);

    // Wait for old daemon to exit, then immediately hold `tmated.lock` with an empty file
    // (no PID recorded, no IPC listener) so the helper cannot stop the holder and MUST abort.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let lock_path = env.data_dir.join("tmated.lock");
    let held_lock = loop {
        let old_alive = tmate_protocol::platform::is_process_alive(pid1);
        if !old_alive {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .expect("open tmated.lock");
            if f.try_lock().is_ok() {
                let _ = f.set_len(0);
                let _ = std::fs::remove_file(env.data_dir.join("tmated.pid"));
                break f;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out acquiring tmated.lock after old daemon exited (old_pid={pid1}, old_alive={old_alive})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // Place a distinct sentinel in tmated.db while holding the lock; rollback MUST NOT touch it.
    let db_path = env.data_dir.join("tmated.db");
    let sentinel = b"LIVE-DB-MUST-NOT-BE-OVERWRITTEN-WHILE-LOCK-HELD";
    std::fs::write(&db_path, sentinel).expect("write sentinel db");

    // Since the lock is held and helper refuses to spawn another daemon, poll upgrade-result.json
    // directly on disk.
    let result_path = env.data_dir.join("upgrade-result.json");
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(30);
    let parsed: serde_json::Value = loop {
        if let Ok(raw) = std::fs::read_to_string(&result_path)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
            && v.get("phase").and_then(|p| p.as_str()) == Some("rollback_failed")
        {
            break v;
        }
        assert!(
            std::time::Instant::now() < wait_deadline,
            "timed out waiting for rollback_failed in upgrade-result.json; current={}",
            std::fs::read_to_string(&result_path).unwrap_or_else(|_| "<missing>".to_string())
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    };
    let phase = parsed["phase"].as_str().unwrap_or("");
    let rolled_back = parsed["rolled_back"].as_bool().unwrap_or(true);
    let msg = parsed["message"].as_str().unwrap_or("");
    assert_eq!(phase, "rollback_failed", "unexpected message: {msg}");
    assert!(!rolled_back);
    assert!(
        msg.contains("tmated.lock"),
        "rollback_failed message should explain lock refusal, got: {msg}"
    );
    assert_eq!(
        std::fs::read(&db_path).expect("read db after refused rollback"),
        sentinel,
        "rollback MUST NOT overwrite tmated.db while tmated.lock is held"
    );

    drop(held_lock);

    // Helper must clean up upgrade-in-progress.json even when rollback aborts.
    let marker = env
        .data_dir
        .join(tmate_protocol::platform::UPGRADE_IN_PROGRESS_FILENAME);
    let marker_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while marker.exists() && std::time::Instant::now() < marker_deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !marker.exists(),
        "upgrade-in-progress.json must be cleaned up on rollback_failed"
    );
}

/// FU104 Layer 3 delayed-release regression test:
/// If `tmated.lock` is still briefly held (e.g. 1.5s) after the old daemon exits with no
/// identifiable holder PID (simulating delayed OS lock release after process termination,
/// such as Windows `LockFileEx`), the rollback helper MUST poll `--check-lock-free` for a
/// bounded window and complete the rollback cleanly once the lock clears.
#[tokio::test]
async fn fu104_rollback_succeeds_when_lock_releases_after_delay() {
    let mut env = TestEnv::new("f104c", false);
    let orig_size = std::fs::metadata(&env.tmated_path)
        .expect("orig tmated metadata")
        .len();
    let (cand_dir, cand_ver, _cand_size, _) =
        make_version_patched_candidate_dir(&env.root, &env.tmated_path, None, "cand dir");

    let _ = env.spawn_daemon();
    let pid1 = env.wait_for_ping(None, Duration::from_secs(15)).await;

    let client = env.client(false);
    client
        .create_team(
            "team-before-delay".to_string(),
            "before".to_string(),
            vec![],
        )
        .await
        .expect("create pre-upgrade team");

    let outcome = client
        .upgrade_node(
            "local".to_string(),
            UpdateSource::LocalCopy,
            Some(cand_dir.to_string_lossy().to_string()),
            Some(cand_ver),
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

    client
        .create_team("team-after-delay".to_string(), "after".to_string(), vec![])
        .await
        .expect("create post-upgrade team");

    // Trigger manual rollback, then hold tmated.lock for 1.5s with no holder PID (and no
    // tmated.pid sidecar) as soon as pid2 exits.
    let rb = client
        .control_rollback(None)
        .await
        .expect("control_rollback");
    assert!(matches!(
        rb,
        L0Response::RollbackResult {
            rolled_back: true,
            ..
        }
    ));

    let lock_path = env.data_dir.join("tmated.lock");
    let pid_path = env.data_dir.join("tmated.pid");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let held_lock = loop {
        if !tmate_protocol::platform::is_process_alive(pid2) {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .expect("open tmated.lock");
            if f.try_lock().is_ok() {
                let _ = f.set_len(0);
                let _ = std::fs::remove_file(&pid_path);
                break f;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out acquiring tmated.lock after pid2 exited"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // Release the lock after 1.5s — well within the helper's 5s bounded poll window.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    drop(held_lock);

    let pid3 = env.wait_for_ping(Some(pid2), Duration::from_secs(25)).await;
    assert_ne!(pid2, pid3);
    let (phase, rolled_back, msg) = env
        .wait_for_upgrade_phase("rolled_back", Duration::from_secs(15))
        .await;
    assert_eq!(phase, "rolled_back", "unexpected rollback message: {msg}");
    assert!(rolled_back);
    assert_eq!(
        std::fs::metadata(&env.tmated_path).unwrap().len(),
        orig_size,
        "original binary must be restored after delayed lock release"
    );
    let teams = client
        .list_teams()
        .await
        .expect("list_teams after delayed-lock rollback");
    assert!(teams.iter().any(|t| t.name == "team-before-delay"));
    assert!(!teams.iter().any(|t| t.name == "team-after-delay"));

    env.shutdown_cleanly().await;
}
