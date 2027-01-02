//! P0-8 Epoch 1 Cross-Version Compatibility Matrix Harness (FU91).
//!
//! Runs real-binary cross-version tests between an older Epoch 1 baseline
//! (`TMATE_COMPAT_OLD_BIN_DIR`) and the current HEAD build (`TMATE_COMPAT_NEW_BIN_DIR`).
//!
//! Every test is `#[ignore]` so regular `cargo test` stays fast. Invoke via:
//!   .github/ci/run-compat-matrix.sh
//! or directly:
//!   TMATE_COMPAT_OLD_BIN_DIR=<old> TMATE_COMPAT_NEW_BIN_DIR=<new> \
//!     cargo test -p tmated --test compat_matrix -- --ignored --nocapture --test-threads=1

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{PaneStatus, RuntimeKind};
use tmate_protocol::{L0Response, UpdateSource};

static NEXT_NODE_SEQ: AtomicU64 = AtomicU64::new(1);

fn exe_name(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

/// Whether a recorded upgrade target names the same version a daemon reports (either may carry
/// a `v` prefix).
fn same_version(recorded: &str, running: &str) -> bool {
    recorded.trim().trim_start_matches('v') == running.trim().trim_start_matches('v')
}

fn resolve_bin_dirs() -> (PathBuf, PathBuf) {
    let old_dir = std::env::var("TMATE_COMPAT_OLD_BIN_DIR")
        .map(PathBuf::from)
        .expect(
            "TMATE_COMPAT_OLD_BIN_DIR must point to directory containing baseline tmated/tmate/tmate-runner",
        );
    let new_dir = std::env::var("TMATE_COMPAT_NEW_BIN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_BIN_EXE_tmated"))
                .parent()
                .expect("tmated has parent dir")
                .to_path_buf()
        });
    for (label, dir) in [("OLD", &old_dir), ("NEW", &new_dir)] {
        for bin in ["tmated", "tmate", "tmate-runner"] {
            let p = dir.join(exe_name(bin));
            assert!(
                p.is_file(),
                "{label} binary missing at {} (dir={})",
                p.display(),
                dir.display()
            );
        }
    }
    (old_dir, new_dir)
}

fn pick_free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
    listener.local_addr().expect("local addr").port()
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
        let _ = Command::new("pkill")
            .args(["-9", "-P", &pid.to_string()])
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

fn collect_runner_pids(runners_dir: &Path) -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir(runners_dir) else {
        return pids;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&p)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            for k in ["pid", "runner_pid"] {
                if let Some(pid) = v.get(k).and_then(|x| x.as_u64())
                    && pid > 0
                    && !pids.contains(&(pid as u32))
                {
                    pids.push(pid as u32);
                }
            }
        }
    }
    pids
}

struct IsolatedNode {
    root: PathBuf,
    install_dir: PathBuf,
    data_dir: PathBuf,
    config_dir: PathBuf,
    work_dir: PathBuf,
    ipc_endpoint: String,
    mesh_addr: String,
    node_name: String,
    children: Vec<Child>,
    tracked_pids: Vec<u32>,
}

impl IsolatedNode {
    fn new(label: &str, bin_dir: &Path) -> Self {
        let seq = NEXT_NODE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        // Keep path short on Unix (`/tmp`) so nested runner sockets
        // (`<data>/runners/run-<12hex>.sock`) never exceed the 108-byte sun_path limit
        // even when `$TMPDIR` is a long session directory.
        #[cfg(unix)]
        let base_tmp = PathBuf::from("/tmp");
        #[cfg(not(unix))]
        let base_tmp = std::env::temp_dir();
        let root = base_tmp.join(format!("tmcm-{label}-{pid}-{seq}"));
        let _ = std::fs::remove_dir_all(&root);
        let install_dir = root.join("bin");
        let data_dir = root.join("data");
        let config_dir = root.join("cfg");
        let work_dir = root.join("ws");
        std::fs::create_dir_all(&install_dir).expect("mkdir install_dir");
        std::fs::create_dir_all(&data_dir).expect("mkdir data_dir");
        std::fs::create_dir_all(&config_dir).expect("mkdir config_dir");
        std::fs::create_dir_all(&work_dir).expect("mkdir work_dir");

        for b in ["tmated", "tmate", "tmate-runner"] {
            let name = exe_name(b);
            std::fs::copy(bin_dir.join(&name), install_dir.join(&name))
                .unwrap_or_else(|e| panic!("copy {name} from {}: {e}", bin_dir.display()));
        }

        #[cfg(windows)]
        let ipc_endpoint = format!(r"\\.\pipe\tmcm-{label}-{pid}-{seq}");
        #[cfg(unix)]
        let ipc_endpoint = data_dir.join("tm.sock").to_string_lossy().to_string();

        let mesh_port = pick_free_loopback_port();
        let mesh_addr = format!("127.0.0.1:{mesh_port}");
        let node_name = format!("{label}-{seq}");

        Self {
            root,
            install_dir,
            data_dir,
            config_dir,
            work_dir,
            ipc_endpoint,
            mesh_addr,
            node_name,
            children: Vec::new(),
            tracked_pids: Vec::new(),
        }
    }

    fn tmated_path(&self) -> PathBuf {
        self.install_dir.join(exe_name("tmated"))
    }

    fn spawn_daemon(&mut self) -> u32 {
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.data_dir.join("tmated.log"))
            .expect("open node tmated.log");
        let log_err = log_file.try_clone().expect("clone log file");

        let child = Command::new(self.tmated_path())
            .arg("--data-dir")
            .arg(&self.data_dir)
            .arg("--config-dir")
            .arg(&self.config_dir)
            .arg("--ipc")
            .arg(&self.ipc_endpoint)
            .arg("--mesh-listen")
            .arg(&self.mesh_addr)
            .arg("--name")
            .arg(&self.node_name)
            .arg("--sandbox")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {}: {e}", self.tmated_path().display()));
        let pid = child.id();
        self.tracked_pids.push(pid);
        self.children.push(child);
        pid
    }

    fn client(&self) -> TmateClient {
        TmateClient::new(ClientOptions {
            ipc_endpoint: self.ipc_endpoint.clone(),
            data_dir: Some(self.data_dir.clone()),
            auto_spawn: false,
            sandbox_mode: true,
            daemon_binary: None,
        })
    }

    async fn wait_ready(&mut self, timeout: Duration) -> tmate_client::ControlHelloInfo {
        let deadline = Instant::now() + timeout;
        let client = self.client();
        loop {
            if let Ok(info) = client.control_hello().await {
                if !self.tracked_pids.contains(&info.pid) {
                    self.tracked_pids.push(info.pid);
                }
                return info;
            }
            if Instant::now() >= deadline {
                let log_tail = std::fs::read_to_string(self.data_dir.join("tmated.log"))
                    .unwrap_or_else(|_| "<no tmated.log>".into());
                panic!(
                    "timed out waiting for node `{}` (ipc={}) to become ready.\n--- tmated.log ---\n{}",
                    self.node_name, self.ipc_endpoint, log_tail
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn wait_new_pid(
        &mut self,
        old_pid: u32,
        timeout: Duration,
    ) -> tmate_client::ControlHelloInfo {
        let deadline = Instant::now() + timeout;
        let client = self.client();
        loop {
            if let Ok(info) = client.control_hello().await
                && info.pid != old_pid
                && info.pid != 0
            {
                if !self.tracked_pids.contains(&info.pid) {
                    self.tracked_pids.push(info.pid);
                }
                return info;
            }
            if Instant::now() >= deadline {
                let log_tail = std::fs::read_to_string(self.data_dir.join("tmated.log"))
                    .unwrap_or_else(|_| "<no tmated.log>".into());
                panic!(
                    "timed out waiting for node `{}` to restart from pid {old_pid}.\n--- tmated.log ---\n{}",
                    self.node_name, log_tail
                );
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// `started_at` of the last recorded upgrade, taken before triggering the next one so
    /// [`Self::wait_upgrade_completed`] accepts only that next upgrade's record
    /// (`UpgradeStatus` carries no operation ID).
    async fn last_upgrade_started_at(&self) -> Option<String> {
        match tokio::time::timeout(
            Duration::from_secs(5),
            self.client().control_upgrade_status(None),
        )
        .await
        {
            Ok(Ok(L0Response::UpgradeStatus { started_at, .. })) => started_at,
            _ => None,
        }
    }

    /// Waits until the detached restart helper has recorded *this* upgrade (started after
    /// `previous_started_at`, targeting `target_version` when the record names one) as healthy.
    /// Rolling back before that races the helper: the rollback would validate `*.prev` against
    /// the previous upgrade record and refuse with a checksum mismatch. Every status RPC is cut
    /// at the same deadline as the wait itself.
    async fn wait_upgrade_completed(
        &self,
        previous_started_at: Option<&str>,
        target_version: &str,
        timeout: Duration,
    ) {
        let deadline = Instant::now() + timeout;
        let client = self.client();
        let mut last = None;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Ok(Ok(resp)) =
                tokio::time::timeout(left, client.control_upgrade_status(None)).await
            {
                if let L0Response::UpgradeStatus {
                    phase,
                    result,
                    started_at,
                    target_version: recorded_target,
                    ..
                } = &resp
                    && phase == "completed"
                    && result == "ok"
                    && started_at
                        .as_deref()
                        .is_some_and(|s| !s.is_empty() && Some(s) != previous_started_at)
                    && recorded_target
                        .as_deref()
                        .filter(|t| !t.is_empty())
                        .is_none_or(|t| same_version(t, target_version))
                {
                    return;
                }
                last = Some(resp);
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for node `{}` upgrade to complete; last status: {last:?}\n--- tmated.log tail ---\n{}",
                    self.node_name,
                    self.read_log_tail(4096)
                );
            }
            tokio::time::sleep(
                Duration::from_millis(150).min(deadline.saturating_duration_since(Instant::now())),
            )
            .await;
        }
    }

    fn read_log_tail(&self, max_bytes: usize) -> String {
        let raw = std::fs::read_to_string(self.data_dir.join("tmated.log"))
            .unwrap_or_else(|_| "<no tmated.log>".into());
        if raw.len() <= max_bytes {
            raw
        } else {
            let start = raw.floor_char_boundary(raw.len() - max_bytes);
            format!("...<truncated>\n{}", &raw[start..])
        }
    }

    fn stop_daemon_only(&mut self) {
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.children.clear();
        // Also reap any restarted daemon PID recorded in `daemon-ready.json` that wasn't
        // observed yet (e.g., if a test panicked mid-restart).
        if let Ok(raw) = std::fs::read_to_string(self.data_dir.join("daemon-ready.json"))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(pid) = v.get("pid").and_then(|x| x.as_u64())
            && pid > 0
            && !self.tracked_pids.contains(&(pid as u32))
        {
            self.tracked_pids.push(pid as u32);
        }
        for pid in self.tracked_pids.drain(..) {
            kill_pid(pid);
        }
    }
}

impl Drop for IsolatedNode {
    fn drop(&mut self) {
        let runner_pids = collect_runner_pids(&self.data_dir.join("runners"));
        self.stop_daemon_only();
        for rpid in runner_pids {
            kill_pid(rpid);
        }
        for _ in 0..5 {
            if std::fs::remove_dir_all(&self.root).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

struct ChildDropGuard(Option<Child>);

impl Drop for ChildDropGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let pid = child.id();
            let _ = child.kill();
            let _ = child.wait();
            kill_pid(pid);
        }
    }
}

/// Run a `tmate` CLI binary against `node` with a hard timeout and file-backed stdio.
///
/// Using file-backed stdout/stderr instead of `Command::output()` anonymous pipes ensures that
/// older baseline `tmate.exe` binaries (pre-FU102, which did not clear `HANDLE_FLAG_INHERIT`
/// before spawning a detached `tmated.exe` on Windows) cannot hang waiting for pipe EOF after
/// `tmate.exe` exits. Always kills the child on timeout or unwind via `ChildDropGuard` and
/// prints stdout/stderr plus the `tmated.log` tail on failure.
fn run_cli_with_timeout(
    cli_bin: &Path,
    node: &IsolatedNode,
    args: &[&str],
    timeout: Duration,
) -> (std::process::ExitStatus, String, String) {
    let seq = NEXT_NODE_SEQ.fetch_add(1, Ordering::Relaxed);
    let out_path = node.root.join(format!("cli-out-{seq}.txt"));
    let err_path = node.root.join(format!("cli-err-{seq}.txt"));
    let out_file = std::fs::File::create(&out_path).expect("create cli stdout file");
    let err_file = std::fs::File::create(&err_path).expect("create cli stderr file");

    let child = Command::new(cli_bin)
        .arg("--data-dir")
        .arg(&node.data_dir)
        .arg("--ipc")
        .arg(&node.ipc_endpoint)
        .arg("--sandbox")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .unwrap_or_else(|e| panic!("exec {}: {e}", cli_bin.display()));
    let mut guard = ChildDropGuard(Some(child));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match guard.0.as_mut().unwrap().try_wait() {
            Ok(Some(st)) => {
                let _ = guard.0.take();
                break st;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    drop(guard);
                    let stdout = std::fs::read_to_string(&out_path).unwrap_or_default();
                    let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
                    panic!(
                        "CLI `{}` {:?} timed out after {:?}\nstdout={}\nstderr={}\n--- tmated.log tail ---\n{}",
                        cli_bin.display(),
                        args,
                        timeout,
                        stdout,
                        stderr,
                        node.read_log_tail(4096)
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("wait for CLI `{}` {:?}: {e}", cli_bin.display(), args),
        }
    };
    let stdout = std::fs::read_to_string(&out_path).unwrap_or_default();
    let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    (status, stdout, stderr)
}

/// `storage_schema` advertised by the `tmated` in `bin_dir` via `--build-info`.
fn binary_storage_schema(bin_dir: &Path) -> i64 {
    let bin = bin_dir.join(exe_name("tmated"));
    let out = Command::new(&bin)
        .arg("--build-info")
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("exec {} --build-info: {e}", bin.display()));
    assert!(
        out.status.success(),
        "{} --build-info failed: {}",
        bin.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{} --build-info produced invalid JSON ({e}): {}",
            bin.display(),
            String::from_utf8_lossy(&out.stdout)
        )
    });
    info.get("storage_schema")
        .and_then(|v| v.as_i64())
        .unwrap_or_else(|| {
            panic!(
                "{} --build-info lacks storage_schema: {info}",
                bin.display()
            )
        })
}

fn run_cli_json(cli_bin: &Path, node: &IsolatedNode, args: &[&str]) -> serde_json::Value {
    let mut full_args = Vec::with_capacity(args.len() + 1);
    full_args.push("--json");
    full_args.extend_from_slice(args);
    let (status, stdout, stderr) =
        run_cli_with_timeout(cli_bin, node, &full_args, Duration::from_secs(30));
    assert!(
        status.success(),
        "CLI `{}` {:?} failed (status={:?})\nstdout={}\nstderr={}\n--- tmated.log tail ---\n{}",
        cli_bin.display(),
        args,
        status.code(),
        stdout,
        stderr,
        node.read_log_tail(4096)
    );
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "CLI `{}` {:?} produced invalid JSON ({e}): {}\nstderr={}\n--- tmated.log tail ---\n{}",
            cli_bin.display(),
            args,
            stdout,
            stderr,
            node.read_log_tail(4096)
        )
    })
}

async fn wait_pane_output_contains(
    client: &TmateClient,
    pane_id: &str,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut offset = 0u64;
    let mut acc = String::new();
    while Instant::now() < deadline {
        if let Ok(chunk) = client.read_terminal(pane_id.to_string(), offset).await {
            if !chunk.data.is_empty() {
                acc.push_str(&String::from_utf8_lossy(&chunk.data));
            }
            offset = chunk.next_offset;
            if acc.contains(needle) {
                return acc;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for `{needle}` in pane `{pane_id}` output; got:\n{acc}");
}

// ============================================================================
// L0: Hello / Version Negotiation / OpStatus / ControlRestart (Bidirectional)
// ============================================================================

#[tokio::test]
#[ignore = "cross-version compat matrix; run via .github/ci/run-compat-matrix.sh"]
async fn l0_hello_opstatus_restart_bidirectional() {
    let started = Instant::now();
    let (old_dir, new_dir) = resolve_bin_dirs();

    for (label, bin_dir) in [("old", &old_dir), ("new", &new_dir)] {
        let mut node = IsolatedNode::new(&format!("l0r-{label}"), bin_dir);
        node.spawn_daemon();
        let h1 = node.wait_ready(Duration::from_secs(15)).await;
        assert_eq!(
            h1.epoch,
            tmate_protocol::l0::EPOCH,
            "L0 ControlHelloAck must advertise Epoch 1 for `{label}` daemon"
        );
        assert_eq!(h1.negotiated_l0, Some(tmate_protocol::l0::L0_VERSION));
        assert!(h1.l0_supported[0] <= h1.l0_supported[1]);

        let status_resp = node
            .client()
            .control_upgrade_status(None)
            .await
            .expect("L0 ControlUpgradeStatus must succeed");
        assert!(
            matches!(status_resp, L0Response::UpgradeStatus { .. }),
            "unexpected L0 upgrade status response: {status_resp:?}"
        );

        let _ = node
            .client()
            .control_restart()
            .await
            .expect("L0 ControlRestart must succeed");
        let h2 = node.wait_new_pid(h1.pid, Duration::from_secs(20)).await;
        assert_ne!(h2.pid, h1.pid);
        assert_eq!(h2.epoch, tmate_protocol::l0::EPOCH);
        assert_eq!(h2.negotiated_l0, Some(tmate_protocol::l0::L0_VERSION));

        // Reverse direction: OLD `tmate` CLI -> NEW `tmated` over L0 (ControlHello + ControlRestart).
        // The old CLI re-spawns the `tmated` sibling of its own executable, so it runs from the
        // node's install dir next to the NEW daemon: an older-schema `tmated` can never open the
        // newer database (that downgrade path is covered by the new -> old upgrade test).
        if label == "new" {
            let old_cli = node.install_dir.join(exe_name("tmate-old-cli"));
            std::fs::copy(old_dir.join(exe_name("tmate")), &old_cli)
                .expect("copy OLD tmate CLI next to NEW tmated");
            let (restart_status, restart_stdout, restart_stderr) = run_cli_with_timeout(
                &old_cli,
                &node,
                &["daemon", "restart"],
                Duration::from_secs(30),
            );
            assert!(
                restart_status.success(),
                "OLD CLI `daemon restart` against NEW tmated failed (status={:?})\nstdout={}\nstderr={}\n--- tmated.log tail ---\n{}",
                restart_status.code(),
                restart_stdout,
                restart_stderr,
                node.read_log_tail(4096)
            );
            let h3 = node.wait_new_pid(h2.pid, Duration::from_secs(20)).await;
            assert_ne!(h3.pid, h2.pid);
            assert_eq!(
                h3.app_version, h2.app_version,
                "OLD CLI restart must bring back the NEW tmated it sits next to"
            );
            assert_eq!(h3.epoch, tmate_protocol::l0::EPOCH);
            assert_eq!(h3.negotiated_l0, Some(tmate_protocol::l0::L0_VERSION));

            // Also verify NEW `tmate` CLI with piped `Command::output()` does NOT hang after
            // spawning/restarting `tmated` (regression guard for Windows handle inheritance).
            let new_cli = new_dir.join(exe_name("tmate"));
            let new_restart = Command::new(&new_cli)
                .arg("--data-dir")
                .arg(&node.data_dir)
                .arg("--ipc")
                .arg(&node.ipc_endpoint)
                .arg("--sandbox")
                .args(["daemon", "restart"])
                .output()
                .unwrap_or_else(|e| panic!("exec {}: {e}", new_cli.display()));
            assert!(
                new_restart.status.success(),
                "NEW CLI `daemon restart` (piped output) failed (status={:?})\nstdout={}\nstderr={}\n--- tmated.log tail ---\n{}",
                new_restart.status.code(),
                String::from_utf8_lossy(&new_restart.stdout),
                String::from_utf8_lossy(&new_restart.stderr),
                node.read_log_tail(4096)
            );
            let h4 = node.wait_new_pid(h3.pid, Duration::from_secs(20)).await;
            assert_ne!(h4.pid, h3.pid);

            let status_json = run_cli_json(&old_cli, &node, &["status"]);
            assert!(
                status_json.get("daemon_version").is_some(),
                "OLD CLI `status` against restarted NEW tmated must return daemon_version: {status_json}"
            );
        }
    }

    println!(
        "[compat_matrix] l0_hello_opstatus_restart_bidirectional: {:.2}s",
        started.elapsed().as_secs_f64()
    );
}

// ============================================================================
// L0: Stage / Activate Upgrade & Rollback (*.prev + DB backup) — Old -> New
// ============================================================================

#[tokio::test]
#[ignore = "cross-version compat matrix; run via .github/ci/run-compat-matrix.sh"]
async fn l0_stage_activate_upgrade_and_rollback_old_to_new() {
    let started = Instant::now();
    let (old_dir, new_dir) = resolve_bin_dirs();

    let mut node = IsolatedNode::new("l0u-o2n", &old_dir);
    node.spawn_daemon();
    let h_old = node.wait_ready(Duration::from_secs(15)).await;

    // Seed pre-upgrade state (a scanned workspace) so we can verify DB rollback.
    let pre_ws = node.work_dir.join("pre-upgrade-ws");
    std::fs::create_dir_all(&pre_ws).unwrap();
    let _ = node
        .client()
        .scan_workspace("local".into(), pre_ws.to_string_lossy().to_string(), None)
        .await
        .expect("scan pre-upgrade workspace");

    let since = node.last_upgrade_started_at().await;
    let outcome = node
        .client()
        .upgrade_node(
            "local".into(),
            UpdateSource::LocalCopy,
            Some(new_dir.to_string_lossy().to_string()),
            None,
        )
        .await
        .expect("L0 upgrade old -> new must succeed");
    assert!(
        outcome.succeeded,
        "upgrade should succeed and trigger detached restart: {outcome:?}"
    );

    let h_new = node.wait_new_pid(h_old.pid, Duration::from_secs(25)).await;
    assert_eq!(h_new.negotiated_l0, Some(tmate_protocol::l0::L0_VERSION));

    node.wait_upgrade_completed(
        since.as_deref(),
        &h_new.app_version,
        Duration::from_secs(25),
    )
    .await;

    // Mutate DB post-upgrade so we can confirm rollback restores the pre-upgrade DB snapshot.
    let post_ws = node.work_dir.join("post-upgrade-ws");
    std::fs::create_dir_all(&post_ws).unwrap();
    let _ = node
        .client()
        .scan_workspace("local".into(), post_ws.to_string_lossy().to_string(), None)
        .await
        .expect("scan post-upgrade workspace");

    // Trigger L0 ControlRollback and verify binary + DB restore.
    let rb = node
        .client()
        .control_rollback(None)
        .await
        .expect("L0 ControlRollback must succeed");
    assert!(
        matches!(
            rb,
            L0Response::RollbackResult {
                rolled_back: true,
                ..
            }
        ),
        "unexpected rollback response: {rb:?}"
    );

    let h_back = node.wait_new_pid(h_new.pid, Duration::from_secs(25)).await;
    assert_eq!(
        h_back.app_version, h_old.app_version,
        "rollback must restore previous daemon version"
    );
    let wss = node
        .client()
        .list_workspaces()
        .await
        .expect("list workspaces after rollback");
    assert!(
        wss.iter().any(|w| w.root_path.contains("pre-upgrade-ws")),
        "pre-upgrade workspace must be present after DB rollback: {wss:?}"
    );
    assert!(
        !wss.iter().any(|w| w.root_path.contains("post-upgrade-ws")),
        "post-upgrade workspace must be reverted by DB backup restore: {wss:?}"
    );

    println!(
        "[compat_matrix] l0_stage_activate_upgrade_and_rollback_old_to_new: {:.2}s",
        started.elapsed().as_secs_f64()
    );
}

// ============================================================================
// L0: Stage / Activate Upgrade & Rollback — New -> Old
// ============================================================================

#[tokio::test]
#[ignore = "cross-version compat matrix; run via .github/ci/run-compat-matrix.sh"]
async fn l0_stage_activate_upgrade_and_rollback_new_to_old() {
    let started = Instant::now();
    let (old_dir, new_dir) = resolve_bin_dirs();
    let old_schema = binary_storage_schema(&old_dir);
    let new_schema = binary_storage_schema(&new_dir);
    let schema_downgrade = new_schema > old_schema;

    // A storage_schema downgrade is only allowed with a matching pre-upgrade SQLite backup, so
    // the node starts on OLD and upgrades to NEW first, exactly like a real user: that upgrade
    // leaves the old-schema backup the downgrade later restores.
    let mut node = IsolatedNode::new("l0u-n2o", &old_dir);
    node.spawn_daemon();
    let h_start = node.wait_ready(Duration::from_secs(15)).await;

    let pre_ws = node.work_dir.join("pre-new-ws");
    std::fs::create_dir_all(&pre_ws).unwrap();
    let _ = node
        .client()
        .scan_workspace("local".into(), pre_ws.to_string_lossy().to_string(), None)
        .await
        .expect("scan workspace before old -> new upgrade");

    let since = node.last_upgrade_started_at().await;
    let outcome = node
        .client()
        .upgrade_node(
            "local".into(),
            UpdateSource::LocalCopy,
            Some(new_dir.to_string_lossy().to_string()),
            None,
        )
        .await
        .expect("L0 upgrade old -> new must succeed");
    assert!(outcome.succeeded, "upgrade old -> new failed: {outcome:?}");
    let h_new = node
        .wait_new_pid(h_start.pid, Duration::from_secs(25))
        .await;
    node.wait_upgrade_completed(
        since.as_deref(),
        &h_new.app_version,
        Duration::from_secs(25),
    )
    .await;
    assert_ne!(h_new.app_version, h_start.app_version);

    // State written under NEW only exists in the new-schema DB.
    let new_ws = node.work_dir.join("new-only-ws");
    std::fs::create_dir_all(&new_ws).unwrap();
    let _ = node
        .client()
        .scan_workspace("local".into(), new_ws.to_string_lossy().to_string(), None)
        .await
        .expect("scan workspace under NEW");

    let since = node.last_upgrade_started_at().await;
    let outcome = node
        .client()
        .upgrade_node(
            "local".into(),
            UpdateSource::LocalCopy,
            Some(old_dir.to_string_lossy().to_string()),
            None,
        )
        .await
        .expect("L0 upgrade new -> old must succeed");
    assert!(outcome.succeeded, "upgrade new -> old failed: {outcome:?}");

    let h_old = node.wait_new_pid(h_new.pid, Duration::from_secs(25)).await;
    node.wait_upgrade_completed(
        since.as_deref(),
        &h_old.app_version,
        Duration::from_secs(25),
    )
    .await;
    assert_eq!(h_old.negotiated_l0, Some(tmate_protocol::l0::L0_VERSION));
    assert_eq!(
        h_old.app_version, h_start.app_version,
        "new -> old must run the OLD daemon"
    );
    if schema_downgrade {
        let wss = node
            .client()
            .list_workspaces()
            .await
            .expect("list workspaces after schema downgrade");
        assert!(
            wss.iter().any(|w| w.root_path.contains("pre-new-ws")),
            "schema downgrade must restore the pre-upgrade backup: {wss:?}"
        );
        assert!(
            !wss.iter().any(|w| w.root_path.contains("new-only-ws")),
            "schema downgrade must not keep the new-schema DB: {wss:?}"
        );
    }

    let rb = node
        .client()
        .control_rollback(None)
        .await
        .expect("L0 ControlRollback back to new must succeed");
    assert!(
        matches!(
            rb,
            L0Response::RollbackResult {
                rolled_back: true,
                ..
            }
        ),
        "unexpected rollback response: {rb:?}"
    );
    let h_restored = node.wait_new_pid(h_old.pid, Duration::from_secs(25)).await;
    assert_eq!(h_restored.app_version, h_new.app_version);
    let wss = node
        .client()
        .list_workspaces()
        .await
        .expect("list workspaces after rollback to new");
    assert!(
        wss.iter().any(|w| w.root_path.contains("new-only-ws")),
        "rollback to NEW must restore the new-schema DB: {wss:?}"
    );

    // Without a matching pre-upgrade backup the schema downgrade must be refused up front,
    // leaving the NEW daemon running untouched.
    if schema_downgrade {
        let mut fresh = IsolatedNode::new("l0u-n2o-nobak", &new_dir);
        fresh.spawn_daemon();
        let h_fresh = fresh.wait_ready(Duration::from_secs(15)).await;
        let outcome = fresh
            .client()
            .upgrade_node(
                "local".into(),
                UpdateSource::LocalCopy,
                Some(old_dir.to_string_lossy().to_string()),
                None,
            )
            .await
            .expect("L0 upgrade request new -> old (no backup) must get an answer");
        assert!(
            !outcome.succeeded,
            "schema downgrade without a backup must be refused: {outcome:?}"
        );
        let expected = format!(
            "refusing downgrade from storage_schema v{new_schema} to v{old_schema}: no matching pre-upgrade SQLite backup"
        );
        assert!(
            outcome.message.contains(&expected),
            "refusal must say why (`{expected}`): {outcome:?}"
        );
        assert!(!outcome.restarted_daemon, "{outcome:?}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let h_after = fresh.wait_ready(Duration::from_secs(5)).await;
        assert_eq!(
            h_after.pid, h_fresh.pid,
            "refused downgrade must not restart"
        );
        assert_eq!(h_after.app_version, h_fresh.app_version);
    }

    println!(
        "[compat_matrix] l0_stage_activate_upgrade_and_rollback_new_to_old: {:.2}s",
        started.elapsed().as_secs_f64()
    );
}

// ============================================================================
// L1: Old CLI <-> New Daemon & New CLI <-> Old Daemon (`status`, `panes ls`)
// ============================================================================

#[tokio::test]
#[ignore = "cross-version compat matrix; run via .github/ci/run-compat-matrix.sh"]
async fn l1_cli_daemon_bidirectional_status_and_panes() {
    let started = Instant::now();
    let (old_dir, new_dir) = resolve_bin_dirs();
    let old_cli = old_dir.join(exe_name("tmate"));
    let new_cli = new_dir.join(exe_name("tmate"));

    // Direction A: Old CLI -> New Daemon
    {
        let mut node = IsolatedNode::new("l1-o2n", &new_dir);
        node.spawn_daemon();
        node.wait_ready(Duration::from_secs(15)).await;
        let pane = node
            .client()
            .create_pane(
                "local".into(),
                node.work_dir.to_string_lossy().to_string(),
                None,
                None,
                RuntimeKind::LoginShell,
                false,
                vec![],
                None,
                vec![],
            )
            .await
            .expect("create pane on new daemon");

        let status = run_cli_json(&old_cli, &node, &["status"]);
        assert_eq!(status["protocol_version"].as_u64(), Some(1));
        assert!(status["online_servers"].as_u64().unwrap_or(0) >= 1);

        let panes = run_cli_json(&old_cli, &node, &["panes", "ls"]);
        let arr = panes.as_array().expect("panes ls returns JSON array");
        assert!(
            arr.iter()
                .any(|p| p["id"].as_str() == Some(pane.id.as_str())),
            "old CLI must see pane created on new daemon"
        );
    }

    // Direction B: New CLI -> Old Daemon
    {
        let mut node = IsolatedNode::new("l1-n2o", &old_dir);
        node.spawn_daemon();
        node.wait_ready(Duration::from_secs(15)).await;
        let pane = node
            .client()
            .create_pane(
                "local".into(),
                node.work_dir.to_string_lossy().to_string(),
                None,
                None,
                RuntimeKind::LoginShell,
                false,
                vec![],
                None,
                vec![],
            )
            .await
            .expect("create pane on old daemon");

        let status = run_cli_json(&new_cli, &node, &["status"]);
        assert_eq!(status["protocol_version"].as_u64(), Some(1));
        assert!(status["online_servers"].as_u64().unwrap_or(0) >= 1);

        let panes = run_cli_json(&new_cli, &node, &["panes", "ls"]);
        let arr = panes.as_array().expect("panes ls returns JSON array");
        assert!(
            arr.iter()
                .any(|p| p["id"].as_str() == Some(pane.id.as_str())),
            "new CLI must see pane created on old daemon"
        );
    }

    println!(
        "[compat_matrix] l1_cli_daemon_bidirectional_status_and_panes: {:.2}s",
        started.elapsed().as_secs_f64()
    );
}

// ============================================================================
// L2: New Daemon Zero-Loss Re-Attach to Live Old `tmate-runner`
// ============================================================================

#[tokio::test]
#[ignore = "cross-version compat matrix; run via .github/ci/run-compat-matrix.sh"]
async fn l2_new_daemon_reattaches_live_old_runner_zero_loss() {
    let started = Instant::now();
    let (old_dir, new_dir) = resolve_bin_dirs();

    let mut node = IsolatedNode::new("l2-reatt", &old_dir);
    node.spawn_daemon();
    let h_old = node.wait_ready(Duration::from_secs(15)).await;

    let pane = node
        .client()
        .create_pane(
            "local".into(),
            node.work_dir.to_string_lossy().to_string(),
            None,
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .expect("create pane hosted by old tmate-runner");

    let runner_pids_before = collect_runner_pids(&node.data_dir.join("runners"));
    assert!(
        !runner_pids_before.is_empty(),
        "expected live old tmate-runner descriptor"
    );

    node.client()
        .write_terminal(pane.id.clone(), b"echo COMPAT_L2_BEFORE\r\n".to_vec())
        .await
        .expect("write before daemon upgrade");
    wait_pane_output_contains(
        &node.client(),
        &pane.id,
        "COMPAT_L2_BEFORE",
        Duration::from_secs(10),
    )
    .await;

    // Upgrade ONLY `tmated` to NEW while keeping the live old `tmate-runner` process running.
    let tmated_only_dir = node.root.join("new-tmated-only");
    std::fs::create_dir_all(&tmated_only_dir).unwrap();
    let tmated_name = exe_name("tmated");
    std::fs::copy(
        new_dir.join(&tmated_name),
        tmated_only_dir.join(&tmated_name),
    )
    .expect("copy new tmated");

    let outcome = node
        .client()
        .upgrade_node(
            "local".into(),
            UpdateSource::LocalCopy,
            Some(tmated_only_dir.to_string_lossy().to_string()),
            None,
        )
        .await
        .expect("upgrade tmated while old runner stays live");
    assert!(outcome.succeeded, "upgrade tmated failed: {outcome:?}");

    let _h_new = node.wait_new_pid(h_old.pid, Duration::from_secs(25)).await;

    // Confirm the same old runner PID survived and the pane is still Running.
    let runner_pids_after = collect_runner_pids(&node.data_dir.join("runners"));
    assert_eq!(
        runner_pids_before, runner_pids_after,
        "old tmate-runner must remain alive across tmated upgrade"
    );

    let panes = node
        .client()
        .list_panes()
        .await
        .expect("list panes on new tmated");
    let live = panes
        .iter()
        .find(|p| p.id == pane.id)
        .expect("pane must remain registered after re-attach");
    assert_eq!(live.status, PaneStatus::Running);

    // Verify PTY I/O works seamlessly and pre-upgrade ring buffer output was not lost.
    node.client()
        .write_terminal(pane.id.clone(), b"echo COMPAT_L2_AFTER\r\n".to_vec())
        .await
        .expect("write after re-attach");
    let output = wait_pane_output_contains(
        &node.client(),
        &pane.id,
        "COMPAT_L2_AFTER",
        Duration::from_secs(10),
    )
    .await;
    assert!(
        output.contains("COMPAT_L2_BEFORE"),
        "zero-loss re-attach must preserve pre-upgrade output in runner ring buffer"
    );

    println!(
        "[compat_matrix] l2_new_daemon_reattaches_live_old_runner_zero_loss: {:.2}s",
        started.elapsed().as_secs_f64()
    );
}

// ============================================================================
// L3: Bidirectional Mesh Sync + Unknown-Field Preservation Across N-1 Relay
// ============================================================================

#[tokio::test]
#[ignore = "cross-version compat matrix; run via .github/ci/run-compat-matrix.sh"]
async fn l3_mesh_bidirectional_sync_and_unknown_field_relay() {
    let started = Instant::now();
    let (old_dir, new_dir) = resolve_bin_dirs();

    let mut node_new = IsolatedNode::new("l3-new", &new_dir);
    let mut node_old = IsolatedNode::new("l3-old", &old_dir);
    node_new.spawn_daemon();
    node_old.spawn_daemon();
    node_new.wait_ready(Duration::from_secs(15)).await;
    node_old.wait_ready(Duration::from_secs(15)).await;

    let (token, mesh_addr) = node_new
        .client()
        .create_join_token()
        .await
        .expect("new node create_join_token");
    node_old
        .client()
        .join_peer(mesh_addr, token)
        .await
        .expect("old node join_peer -> new node");

    // Create a workspace + pane on NEW and verify OLD sees it via L3 sync.
    let new_pane = node_new
        .client()
        .create_pane(
            "local".into(),
            node_new.work_dir.to_string_lossy().to_string(),
            None,
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .expect("create pane on new node");

    // Create a workspace + pane on OLD and verify NEW sees it via L3 sync.
    let old_pane = node_old
        .client()
        .create_pane(
            "local".into(),
            node_old.work_dir.to_string_lossy().to_string(),
            None,
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .expect("create pane on old node");

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut synced = false;
    while Instant::now() < deadline {
        let _ = node_new.client().sync_mesh_now().await;
        let _ = node_old.client().sync_mesh_now().await;
        let panes_on_old = node_old.client().list_panes().await.unwrap_or_default();
        let panes_on_new = node_new.client().list_panes().await.unwrap_or_default();
        if panes_on_old.iter().any(|p| p.id == new_pane.id)
            && panes_on_new.iter().any(|p| p.id == old_pane.id)
        {
            synced = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        synced,
        "bidirectional L3 Mesh pane/workspace sync between new and old daemons did not converge"
    );

    // Real cross-process NEW -> OLD -> THIRD unknown-field relay test:
    // Inject unknown future L3 fields into NEW's causal_events ("server", "workspace", "pane"),
    // sync NEW -> OLD, stop NEW so THIRD cannot connect to NEW directly, then pair THIRD with
    // OLD and verify both OLD's SQLite storage and THIRD's relayed state preserve every unknown
    // field (including through OLD's `sanitize_causal_event_for_wire` on "server" events).
    let new_store =
        tmate_storage::Store::open(node_new.data_dir.join("tmated.db")).expect("open new store");
    let new_node_id = new_store
        .get_server("local")
        .unwrap()
        .and_then(|s| s.node_id)
        .expect("new local node_id");
    let new_local_srv = new_store.get_server("local").unwrap().unwrap();
    let new_ws = new_store
        .list_workspaces()
        .unwrap()
        .into_iter()
        .find(|w| w.id == new_pane.workspace_id)
        .expect("new workspace in new store");
    let new_pane_rec = new_store
        .get_pane(&new_pane.id)
        .unwrap()
        .expect("new pane in new store");

    let mut srv_val = serde_json::to_value(&new_local_srv).unwrap();
    srv_val
        .as_object_mut()
        .unwrap()
        .insert("future_server_v2".into(), serde_json::json!({"tier": 3}));
    srv_val["capabilities"]
        .as_object_mut()
        .unwrap()
        .insert("future_cap_v2".into(), serde_json::json!(true));
    let srv_with_extra: tmate_domain::ServerRecord =
        serde_json::from_value(srv_val.clone()).unwrap();
    new_store
        .upsert_server(&srv_with_extra)
        .expect("persist server with unknown fields on new node");
    new_store
        .append_local_causal_event(
            &new_node_id,
            "server",
            "local",
            &serde_json::to_string(&srv_val).unwrap(),
        )
        .expect("append server causal event with unknown fields");

    let mut ws_val = serde_json::to_value(&new_ws).unwrap();
    ws_val
        .as_object_mut()
        .unwrap()
        .insert("future_ws_v2".into(), serde_json::json!("from-new-ws"));
    let ws_with_extra: tmate_domain::WorkspaceRecord =
        serde_json::from_value(ws_val.clone()).unwrap();
    new_store
        .upsert_workspace(&ws_with_extra)
        .expect("persist workspace with unknown fields on new node");
    let vv_before_ws = new_store.version_vector().unwrap();
    let ws_seq = vv_before_ws.get(&new_node_id).copied().unwrap_or(0) + 1;
    let ws_event_with_envelope_extra: tmate_domain::CausalEvent =
        serde_json::from_value(serde_json::json!({
            "origin_node_id": new_node_id,
            "origin_seq": ws_seq,
            "hlc": {
                "wall_ms": chrono::Utc::now().timestamp_millis() + 10,
                "logical": 0,
                "node_id": new_node_id
            },
            "entity_type": "workspace",
            "entity_id": new_ws.id,
            "payload_json": serde_json::to_string(&ws_val).unwrap(),
            "future_envelope_v2": "relay-envelope-ok"
        }))
        .unwrap();
    assert!(
        new_store
            .apply_remote_causal_event(&ws_event_with_envelope_extra)
            .expect("append workspace causal event with payload + envelope unknown fields")
    );

    let mut pane_val = serde_json::to_value(&new_pane_rec).unwrap();
    pane_val
        .as_object_mut()
        .unwrap()
        .insert("future_pane_v2".into(), serde_json::json!(2026));
    let pane_with_extra: tmate_domain::PaneRecord =
        serde_json::from_value(pane_val.clone()).unwrap();
    new_store
        .upsert_pane(&pane_with_extra)
        .expect("persist pane with unknown fields on new node");
    new_store
        .append_local_causal_event(
            &new_node_id,
            "pane",
            &new_pane_rec.id,
            &serde_json::to_string(&pane_val).unwrap(),
        )
        .expect("append pane causal event with unknown fields");
    drop(new_store);

    // 1. Wait for OLD to receive & persist all three unknown-field events from NEW.
    let old_store =
        tmate_storage::Store::open(node_old.data_dir.join("tmated.db")).expect("open old store");
    let new_slug = node_new.node_name.clone();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut old_has_extras = false;
    while Instant::now() < deadline {
        let _ = node_new.client().sync_mesh_now().await;
        let _ = node_old.client().sync_mesh_now().await;
        let srv_ok = old_store
            .get_server(&new_slug)
            .ok()
            .flatten()
            .is_some_and(|s| {
                s.extra.get("future_server_v2") == Some(&serde_json::json!({"tier": 3}))
                    && s.capabilities.extra.get("future_cap_v2") == Some(&serde_json::json!(true))
            });
        let ws_ok = old_store
            .get_workspace(&new_ws.id)
            .ok()
            .flatten()
            .is_some_and(|w| {
                w.extra.get("future_ws_v2") == Some(&serde_json::json!("from-new-ws"))
            });
        let pane_ok = old_store
            .get_pane(&new_pane_rec.id)
            .ok()
            .flatten()
            .is_some_and(|p| p.extra.get("future_pane_v2") == Some(&serde_json::json!(2026)));
        let env_ok = old_store
            .events_missing_for(&tmate_domain::VersionVector::new())
            .ok()
            .is_some_and(|evs| {
                evs.iter().any(|e| {
                    e.entity_id == new_ws.id
                        && e.extra.get("future_envelope_v2")
                            == Some(&serde_json::json!("relay-envelope-ok"))
                })
            });
        if srv_ok && ws_ok && pane_ok && env_ok {
            old_has_extras = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        old_has_extras,
        "OLD daemon did not persist unknown L3 fields from NEW (server/workspace/pane): servers={:?}, ws={:?}, pane={:?}",
        old_store.list_servers().ok(),
        old_store.get_workspace(&new_ws.id).ok(),
        old_store.get_pane(&new_pane_rec.id).ok(),
    );
    drop(old_store);

    // 2. Stop NEW so THIRD can ONLY receive NEW's records via OLD's causal relay.
    node_new.stop_daemon_only();

    let mut node_third = IsolatedNode::new("l3m-third", &new_dir);
    node_third.spawn_daemon();
    node_third.wait_ready(Duration::from_secs(15)).await;
    let (tok_third, addr_old) = node_old
        .client()
        .create_join_token()
        .await
        .expect("old node create_join_token");
    node_third
        .client()
        .join_peer(addr_old, tok_third)
        .await
        .expect("third node join_peer -> old node");

    let third_store = tmate_storage::Store::open(node_third.data_dir.join("tmated.db"))
        .expect("open third store");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut third_has_extras = false;
    while Instant::now() < deadline {
        let _ = node_old.client().sync_mesh_now().await;
        let _ = node_third.client().sync_mesh_now().await;
        let srv_ok = third_store
            .get_server(&new_slug)
            .ok()
            .flatten()
            .is_some_and(|s| {
                s.extra.get("future_server_v2") == Some(&serde_json::json!({"tier": 3}))
                    && s.capabilities.extra.get("future_cap_v2") == Some(&serde_json::json!(true))
            });
        let ws_ok = third_store
            .get_workspace(&new_ws.id)
            .ok()
            .flatten()
            .is_some_and(|w| {
                w.extra.get("future_ws_v2") == Some(&serde_json::json!("from-new-ws"))
            });
        let pane_ok = third_store
            .get_pane(&new_pane_rec.id)
            .ok()
            .flatten()
            .is_some_and(|p| p.extra.get("future_pane_v2") == Some(&serde_json::json!(2026)));
        let env_ok = third_store
            .events_missing_for(&tmate_domain::VersionVector::new())
            .ok()
            .is_some_and(|evs| {
                evs.iter().any(|e| {
                    e.entity_id == new_ws.id
                        && e.extra.get("future_envelope_v2")
                            == Some(&serde_json::json!("relay-envelope-ok"))
                })
            });
        if srv_ok && ws_ok && pane_ok && env_ok {
            third_has_extras = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        third_has_extras,
        "unknown L3 fields did not survive NEW -> OLD (sanitizer+storage+relay) -> THIRD"
    );

    println!(
        "[compat_matrix] l3_mesh_bidirectional_sync_and_unknown_field_relay: {:.2}s",
        started.elapsed().as_secs_f64()
    );
}

// ============================================================================
// L3: Server Tombstone Prevents Resurrection by Older Mesh Peer
// ============================================================================

#[tokio::test]
#[ignore = "cross-version compat matrix; run via .github/ci/run-compat-matrix.sh"]
async fn l3_server_tombstone_prevents_resurrection_across_versions() {
    let started = Instant::now();
    let (old_dir, new_dir) = resolve_bin_dirs();

    let mut node_a = IsolatedNode::new("l3t-new", &new_dir);
    let mut node_b = IsolatedNode::new("l3t-old", &old_dir);
    let mut node_c = IsolatedNode::new("l3t-rm", &old_dir);
    node_a.spawn_daemon();
    node_b.spawn_daemon();
    node_c.spawn_daemon();
    node_a.wait_ready(Duration::from_secs(15)).await;
    node_b.wait_ready(Duration::from_secs(15)).await;
    node_c.wait_ready(Duration::from_secs(15)).await;

    let (tok_b, addr_a) = node_a.client().create_join_token().await.unwrap();
    node_b.client().join_peer(addr_a, tok_b).await.unwrap();

    let (tok_c, addr_a2) = node_a.client().create_join_token().await.unwrap();
    node_c.client().join_peer(addr_a2, tok_c).await.unwrap();

    let c_name = node_c.node_name.clone();
    // Wait for B to learn about C via Mesh gossip before removing C.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut b_saw_c = false;
    while Instant::now() < deadline {
        let _ = node_a.client().sync_mesh_now().await;
        let _ = node_b.client().sync_mesh_now().await;
        let srvs = node_b.client().list_servers().await.unwrap_or_default();
        if srvs.iter().any(|s| s.id == c_name) {
            b_saw_c = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(b_saw_c, "old peer B must observe C before removal");

    // Stop C so it cannot re-announce itself, then remove C from new node A.
    node_c.stop_daemon_only();
    let _ = node_a
        .client()
        .remove_server(c_name.clone())
        .await
        .expect("remove C on new node A");

    // Run multiple sync rounds between A (new) and B (old) and confirm C is removed on both
    // and never resurrected by B's historical server events.
    let settle_deadline = Instant::now() + Duration::from_secs(15);
    let mut both_removed = false;
    while Instant::now() < settle_deadline {
        let _ = node_a.client().sync_mesh_now().await;
        let _ = node_b.client().sync_mesh_now().await;
        let a_has = node_a
            .client()
            .list_servers()
            .await
            .unwrap_or_default()
            .iter()
            .any(|s| s.id == c_name);
        let b_has = node_b
            .client()
            .list_servers()
            .await
            .unwrap_or_default()
            .iter()
            .any(|s| s.id == c_name);
        if !a_has && !b_has {
            both_removed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        both_removed,
        "server tombstone must remove `{c_name}` on both new and old peers without resurrection"
    );

    // One extra sync round to be 100% sure B does not resurrect C.
    let _ = node_b.client().sync_mesh_now().await;
    let _ = node_a.client().sync_mesh_now().await;
    assert!(
        !node_a
            .client()
            .list_servers()
            .await
            .unwrap()
            .iter()
            .any(|s| s.id == c_name),
        "new node A must not resurrect removed server `{c_name}`"
    );

    println!(
        "[compat_matrix] l3_server_tombstone_prevents_resurrection_across_versions: {:.2}s",
        started.elapsed().as_secs_f64()
    );
}
