//! E2-05 cross-epoch handshake against real Epoch 1 binaries (`docs/design/EPOCH2.md` §8).
//!
//! The Epoch 2 side is the first-frame code in `tmate_protocol::epoch2::cross_epoch` running
//! in this process; the Epoch 1 side is a released `tmate` / `tmated` / `tmate-runner`
//! (`TMATE_COMPAT_OLD_BIN_DIR`, e.g. the `v0.5.0` entry of `.github/ci/compat-baselines.toml`).
//! Both dial directions are covered for local IPC, runner and Mesh: Foreign within one
//! round trip, one Epoch-1-readable rejection, no spawn, no retry storm, no pairing change,
//! and an old runner left running.
//!
//! Every test is `#[ignore]`; `.github/ci/run-compat-matrix.sh` runs them per baseline, or:
//!   TMATE_COMPAT_OLD_BIN_DIR=<old> cargo test -p tmated --test cross_epoch -- --ignored

#![cfg(unix)]

use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{PaneStatus, RuntimeKind, ServerStatus};
use tmate_mesh_transport::{NodeIdentity, TlsMeshTransport, bind_tls_mesh_listener};
use tmate_protocol::epoch2::cross_epoch::{
    self, FIRST_FRAME_DEADLINE, FirstFrameError, Recovery, Role,
};
use tmate_protocol::epoch2::frame::Layer;
use tmate_protocol::epoch2::hello::{
    ForeignReason, HelloError, HelloMessage, HelloPath, IpcHello, IpcHelloAck, MeshHello,
    MeshHelloAck, Offer, RunnerHello, RunnerHelloAck, foreign_message,
};
use tmate_protocol::{RunnerDescriptor, RunnerRequest, RunnerResponse, send_runner_request};
use tokio::net::UnixListener;

const E2_VERSION: &str = "0.6.0-epoch2-test";

static SEQ: AtomicU64 = AtomicU64::new(1);

fn old_bin_dir() -> PathBuf {
    let dir = PathBuf::from(std::env::var("TMATE_COMPAT_OLD_BIN_DIR").expect(
        "TMATE_COMPAT_OLD_BIN_DIR must point to a directory with Epoch 1 tmated/tmate/tmate-runner",
    ));
    for bin in ["tmated", "tmate", "tmate-runner"] {
        assert!(
            dir.join(bin).is_file(),
            "missing {}",
            dir.join(bin).display()
        );
    }
    dir
}

/// SemVer core of the baseline's app version (`tmated --build-info`); build metadata after
/// `+` differs between the build-info and Hello renderings.
fn old_version(bin_dir: &Path) -> String {
    let out = Command::new(bin_dir.join("tmated"))
        .arg("--build-info")
        .output()
        .expect("tmated --build-info");
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).expect("build-info JSON");
    let version = info["app_version"]
        .as_str()
        .or_else(|| info["version"].as_str())
        .unwrap_or_else(|| panic!("build-info without a version: {info}"));
    let version = version.trim_start_matches('v');
    version.split('+').next().unwrap().trim().to_owned()
}

fn is_version(app_version: Option<&str>, semver: &str) -> bool {
    app_version.is_some_and(|v| v == semver || v.starts_with(&format!("{semver}+")))
}

fn offer(business: Layer) -> Offer {
    Offer::first(E2_VERSION, &[Layer::L0, business])
}

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Whether `pid` is a live process. On Linux a zombie (exited, not yet reaped) is not live,
/// unlike `kill -0`.
fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        sandbox_procs::is_live(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Environment marker every process this test starts in a sandbox carries, with the
/// sandbox root as value. Descendants inherit it across fork and exec, so a sandbox's
/// detached runners and their shells stay identifiable after reparenting.
const SANDBOX_ENV: &str = "TMXE_SANDBOX";

/// Finds and kills every process belonging to a sandbox root (Linux only).
///
/// Epoch 1 runners double-fork away from `tmated`, may write their descriptor late or not at
/// all, and outlive the daemon's process tree, so cleanup enumerates `/proc` instead of
/// trusting descriptors or bare PIDs. A process belongs to a sandbox only by its own
/// identity: it runs a binary from the sandbox root, or it inherited that sandbox's
/// [`SANDBOX_ENV`] marker. Parentage never confers membership, since a numeric PPID may name
/// a recycled, unrelated parent.
#[cfg(target_os = "linux")]
mod sandbox_procs {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// Process state from `/proc/<pid>/stat` (`R`, `S`, `Z`, ...); `None` when gone.
    fn state(pid: u32) -> Option<u8> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state ...`; `comm` may contain spaces and parentheses.
        let close = stat.iter().rposition(|b| *b == b')')?;
        stat.get(close + 2).copied()
    }

    /// Live, i.e. present and neither a zombie nor dead.
    pub fn is_live(pid: u32) -> bool {
        state(pid).is_some_and(|s| !matches!(s, b'Z' | b'X' | b'x'))
    }

    fn marker(root: &Path) -> Vec<u8> {
        let mut entry = format!("{}=", super::SANDBOX_ENV).into_bytes();
        entry.extend_from_slice(root.as_os_str().as_bytes());
        entry
    }

    /// Whether `pid` is a live process of sandbox `root`: `/proc/<pid>/exe` (or `argv[0]`
    /// when unreadable) lies under `root`, or `/proc/<pid>/environ` holds exactly this
    /// sandbox's marker. Zombies and this test process never match.
    pub fn belongs_to(pid: u32, root: &Path) -> bool {
        if pid == 0 || pid == std::process::id() || !is_live(pid) {
            return false;
        }
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let from_root = match std::fs::read_link(proc.join("exe")) {
            Ok(exe) => exe.starts_with(root),
            Err(_) => std::fs::read(proc.join("cmdline")).is_ok_and(|cmdline| {
                cmdline.split(|b| *b == 0).next().is_some_and(|argv0| {
                    !argv0.is_empty() && Path::new(OsStr::from_bytes(argv0)).starts_with(root)
                })
            }),
        };
        from_root || {
            let marker = marker(root);
            std::fs::read(proc.join("environ"))
                .is_ok_and(|env| env.split(|b| *b == 0).any(|entry| entry == marker))
        }
    }

    fn all_pids() -> Vec<u32> {
        std::fs::read_dir("/proc")
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every live process belonging to `root`.
    pub fn pids_under(root: &Path) -> Vec<u32> {
        all_pids()
            .into_iter()
            .filter(|&pid| belongs_to(pid, root))
            .collect()
    }

    /// An owned pidfd: a handle to one exact process that never follows a recycled PID.
    pub struct PidFd(libc::c_int);

    impl PidFd {
        /// Opens `pid` and only then checks `is_target(pid)`. If the check passes, it
        /// described either the process this pidfd refers to, or (when that process was
        /// reaped in between and the PID reused) a newcomer, in which case the pidfd is stale
        /// and signalling it is a no-op. Either way no process failing the check is ever
        /// signalled. `None` when the check fails, the process is gone, or `pidfd_open` is
        /// unavailable (kernel < 5.3: the check-then-signal window cannot be closed there,
        /// and a leaked test process is safer than signalling a stranger).
        pub fn open_verified(pid: u32, is_target: impl FnOnce(u32) -> bool) -> Option<Self> {
            // SAFETY: plain syscall with integer arguments; the result owns the fd.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
            if fd < 0 {
                return None;
            }
            let fd = Self(fd as libc::c_int);
            is_target(pid).then_some(fd)
        }

        pub fn kill(&self) {
            // SAFETY: `self.0` is a live pidfd; a null siginfo is allowed.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.0,
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
    }

    impl Drop for PidFd {
        fn drop(&mut self) {
            // SAFETY: closes the fd this value owns.
            unsafe { libc::close(self.0) };
        }
    }

    /// SIGKILLs `pid` only if it belongs to sandbox `root`.
    pub fn kill_verified(pid: u32, root: &Path) -> bool {
        PidFd::open_verified(pid, |pid| belongs_to(pid, root))
            .map(|fd| fd.kill())
            .is_some()
    }

    /// Kills sandbox processes until `/proc` shows none for two consecutive passes (a
    /// detached runner may still be forking); panics if any survive `budget`.
    pub fn reap(root: &Path, budget: Duration) {
        let deadline = Instant::now() + budget;
        let mut quiet = 0;
        while quiet < 2 {
            let pids = pids_under(root);
            if pids.is_empty() {
                quiet += 1;
            } else {
                quiet = 0;
                for pid in pids {
                    kill_verified(pid, root);
                }
            }
            if Instant::now() >= deadline {
                let left = pids_under(root);
                assert!(
                    left.is_empty() || std::thread::panicking(),
                    "sandbox processes survived cleanup: {left:?}"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A scratch directory under `/tmp` (short enough for Unix socket paths), removed on drop
/// together with the processes this test started in it.
struct Scratch {
    root: PathBuf,
    children: Vec<Child>,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let root = PathBuf::from("/tmp").join(format!(
            "tmxe-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Self {
            root,
            children: Vec::new(),
        }
    }

    /// A command for a process of this sandbox: it and its descendants carry the sandbox
    /// marker, so cleanup can find them after they detach.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env(SANDBOX_ENV, &self.root);
        cmd
    }

    /// Kills the children this test spawned (through their unreaped handles, so never a
    /// recycled PID) and, on Linux, every process still belonging to the sandbox.
    /// Elsewhere detached Epoch 1 runners are not reached; the real-binary matrix runs on
    /// Linux only.
    fn kill_all(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.children.clear();
        #[cfg(target_os = "linux")]
        sandbox_procs::reap(&self.root, Duration::from_secs(10));
    }
}

impl Drop for Scratch {
    /// The single cleanup owner for this sandbox's processes, on success and on panic.
    fn drop(&mut self) {
        self.kill_all();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Cleanup identifies sandbox processes by their own identity (binary or inherited marker),
/// never by a bare PID or parentage, and reaches detached processes the test holds no
/// handle or descriptor for.
#[cfg(target_os = "linux")]
#[test]
fn only_processes_belonging_to_the_sandbox_are_cleanup_targets() {
    use sandbox_procs::{PidFd, belongs_to, kill_verified, pids_under};

    /// SIGKILLs a process outside the sandbox when the test ends, even on a failed
    /// assertion. Holding a pidfd (or the `Child` handle) it never reaches a recycled PID.
    enum Outside {
        Child(Child),
        Detached(Option<PidFd>),
    }
    impl Drop for Outside {
        fn drop(&mut self) {
            match self {
                Self::Child(child) => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                Self::Detached(fd) => {
                    if let Some(fd) = fd {
                        fd.kill();
                    }
                }
            }
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "not reached: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `sh -c '<cmd> & echo $!'`: the PID of a detached process this test has no handle to.
    fn detach(mut sh: Command, cmd: &str) -> u32 {
        let out = sh
            .arg("-c")
            .arg(format!("{cmd} >/dev/null 2>&1 & echo $!"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Whether `pid` runs exactly `argv` (space-separated).
    fn runs_argv(pid: u32, argv: &str) -> bool {
        let expected: Vec<u8> = argv
            .split(' ')
            .flat_map(|a| [a.as_bytes(), b"\0".as_slice()])
            .flatten()
            .copied()
            .collect();
        std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c == expected)
    }

    /// Waits until `pid` has exec'd `argv`: `$!` is known at fork, before the exec.
    fn wait_exec(pid: u32, argv: &str) {
        wait_until(&format!("{pid} exec {argv}"), || runs_argv(pid, argv));
    }

    let scratch = Scratch::new("ident");
    let bin = scratch.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::copy("/bin/sleep", bin.join("sleep")).unwrap();
    std::fs::copy("/bin/sh", bin.join("sh")).unwrap();
    let sleep = bin.join("sleep").display().to_string();

    // Detached like an Epoch 1 runner, identified by its binary; no marker.
    let detached = detach(Command::new("sh"), &format!("{sleep} 61"));
    wait_exec(detached, &format!("{sleep} 61"));
    // Detached like a runner's shell: an outside binary identified by the inherited marker.
    let marked = detach(scratch.command("sh"), "sleep 62");
    wait_exec(marked, "sleep 62");
    // A sandbox binary's child that carries no marker: its parentage alone must not make
    // it a target (a numeric PPID may name a recycled, unrelated parent).
    let mut parent = Command::new(bin.join("sh"))
        .arg("-c")
        .arg("sleep 63 & echo $!; wait")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(parent.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    let unmarked_child: u32 = line.trim().parse().unwrap();
    wait_exec(unmarked_child, "sleep 63");
    let unmarked_child_guard = Outside::Detached(PidFd::open_verified(unmarked_child, |pid| {
        runs_argv(pid, "sleep 63")
    }));
    assert!(matches!(unmarked_child_guard, Outside::Detached(Some(_))));
    let parent_pid = parent.id();
    // Unregistered, so only the `/proc` pass reaches it; the handle keeps it an unreaped
    // zombie through that pass, which must not count it as live.
    let parent = Outside::Child(parent);
    let outside = Outside::Child(Command::new("sleep").arg("64").spawn().unwrap());
    let Outside::Child(outside_child) = &outside else {
        unreachable!()
    };
    let outside_pid = outside_child.id();

    assert!(belongs_to(detached, &scratch.root));
    assert!(!belongs_to(detached, &scratch.root.join("other")));
    assert!(belongs_to(marked, &scratch.root));
    assert!(!belongs_to(marked, &scratch.root.join("other")));
    assert!(belongs_to(parent_pid, &scratch.root));
    assert!(!belongs_to(unmarked_child, &scratch.root));
    assert!(!belongs_to(outside_pid, &scratch.root));
    assert!(!belongs_to(std::process::id(), &scratch.root));
    assert!(!belongs_to(0, &scratch.root));
    let mut expected = vec![detached, marked, parent_pid];
    expected.sort_unstable();
    assert_eq!(pids_under(&scratch.root), expected);
    assert!(
        !kill_verified(outside_pid, &scratch.root),
        "outsider signalled"
    );
    assert!(pid_alive(outside_pid));

    // A launcher outside the sandbox that starts a new sandbox process each time the last
    // one dies: one scan-and-kill pass leaves the next one running.
    let relauncher = Outside::Child(
        Command::new("sh")
            .arg("-c")
            .arg(format!(
                "for i in 1 2 3; do {sleep} 65; done >/dev/null 2>&1"
            ))
            .spawn()
            .unwrap(),
    );
    wait_until("relaunched sandbox process", || {
        pids_under(&scratch.root).len() == 4
    });

    let root = scratch.root.clone();
    drop(scratch);
    for pid in [detached, marked, parent_pid] {
        assert!(!pid_alive(pid), "sandbox process {pid} survived");
    }
    assert!(pids_under(&root).is_empty());
    assert!(
        pid_alive(outside_pid),
        "cleanup reached a process outside the sandbox"
    );
    assert!(
        pid_alive(unmarked_child),
        "cleanup reached a sandbox parent's unmarked child"
    );
    drop(parent);
    drop(relauncher);
    drop(unmarked_child_guard);
    drop(outside);
}

/// A released Epoch 1 `tmated` in its own sandbox.
struct OldNode {
    scratch: Scratch,
    data_dir: PathBuf,
    ipc: String,
    mesh_addr: String,
    /// The daemon's PID once it answered a control Hello.
    pid: Option<u32>,
}

impl OldNode {
    fn prepare(label: &str) -> Self {
        let scratch = Scratch::new(label);
        let data_dir = scratch.root.join("data");
        std::fs::create_dir_all(data_dir.join("runners")).unwrap();
        std::fs::create_dir_all(scratch.root.join("bin")).unwrap();
        for bin in ["tmated", "tmate", "tmate-runner"] {
            std::fs::copy(old_bin_dir().join(bin), scratch.root.join("bin").join(bin)).unwrap();
        }
        let ipc = data_dir.join("tm.sock").to_string_lossy().into_owned();
        Self {
            ipc,
            mesh_addr: format!("127.0.0.1:{}", free_port()),
            data_dir,
            scratch,
            pid: None,
        }
    }

    async fn start(label: &str) -> Self {
        let mut node = Self::prepare(label);
        node.spawn().await;
        node
    }

    async fn spawn(&mut self) {
        let root = &self.scratch.root;
        let log = std::fs::File::create(root.join("tmated.log")).unwrap();
        let child = self
            .scratch
            .command(root.join("bin/tmated"))
            .arg("--data-dir")
            .arg(&self.data_dir)
            .arg("--config-dir")
            .arg(root.join("cfg"))
            .args(["--ipc", &self.ipc, "--mesh-listen", &self.mesh_addr])
            .args([
                "--name",
                &format!("old-{}", SEQ.fetch_add(1, Ordering::Relaxed)),
            ])
            .arg("--sandbox")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        self.scratch.children.push(child);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(info) = self.client().control_hello().await {
                self.pid = Some(info.pid);
                return;
            }
            assert!(
                Instant::now() < deadline,
                "old tmated not ready:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn stop(&mut self) {
        self.scratch.kill_all();
        self.pid = None;
    }

    fn client(&self) -> TmateClient {
        TmateClient::new(ClientOptions {
            ipc_endpoint: self.ipc.clone(),
            data_dir: Some(self.data_dir.clone()),
            auto_spawn: false,
            sandbox_mode: true,
            daemon_binary: None,
        })
    }

    fn identity(&self) -> NodeIdentity {
        NodeIdentity::load_or_generate(&self.data_dir.join("identity")).unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.scratch.root.join("tmated.log")).unwrap_or_default()
    }
}

/// Outcomes of every connection an in-process Epoch 2 acceptor handled, in accept order.
#[derive(Clone, Default)]
struct Outcomes {
    done: Arc<Mutex<Vec<Result<(), FirstFrameError>>>>,
    accepted: Arc<AtomicUsize>,
}

impl Outcomes {
    fn lock(
        &self,
    ) -> std::sync::LockResult<std::sync::MutexGuard<'_, Vec<Result<(), FirstFrameError>>>> {
        self.done.lock()
    }
}

fn spawn_acceptor<T, S, F>(accept: F) -> Outcomes
where
    T: HelloMessage + Send + 'static,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<S>> + Send>>
        + Send
        + 'static,
{
    let outcomes = Outcomes::default();
    let sink = outcomes.clone();
    tokio::spawn(async move {
        while let Some(mut stream) = accept().await {
            sink.accepted.fetch_add(1, Ordering::SeqCst);
            let result = cross_epoch::accept_first_frame::<T, _>(
                &mut stream,
                E2_VERSION,
                FIRST_FRAME_DEADLINE,
            )
            .await;
            sink.done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(result.map(drop));
        }
    });
    outcomes
}

fn unix_acceptor<T: HelloMessage + Send + 'static>(path: &Path) -> Outcomes {
    let listener = Arc::new(UnixListener::bind(path).unwrap());
    spawn_acceptor::<T, _, _>(move || {
        let listener = listener.clone();
        Box::pin(async move { listener.accept().await.ok().map(|(s, _)| s) })
    })
}

/// Waits until the Unix acceptor at `sock` has settled every connection made so far and
/// returns the index of its own sentinel outcome: the listener accepts in connect order and
/// the acceptor handles one connection at a time, so once the sentinel (connected last) is
/// accepted and every accepted connection has an outcome, nothing earlier is in flight.
async fn settle(sock: &Path, outcomes: &Outcomes) -> usize {
    let mut sentinel = tokio::net::UnixStream::connect(sock).await.unwrap();
    tokio::io::AsyncWriteExt::shutdown(&mut sentinel)
        .await
        .unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(
        2 * FIRST_FRAME_DEADLINE,
        tokio::io::AsyncReadExt::read_to_end(&mut sentinel, &mut rest),
    )
    .await
    .expect("acceptor closes the sentinel")
    .ok();
    let accepted = outcomes.accepted.load(Ordering::SeqCst);
    wait_for("acceptor to settle", Duration::from_secs(10), || {
        outcomes.lock().unwrap().len() == accepted
    })
    .await;
    let sentinel = accepted - 1;
    let outcome = &outcomes.lock().unwrap()[sentinel];
    assert!(
        matches!(
            outcome,
            Err(FirstFrameError::Hello(HelloError::Truncated {
                have: 0,
                ..
            }))
        ),
        "sentinel: {outcome:?}"
    );
    sentinel
}

async fn wait_for(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn expect_foreign(err: &FirstFrameError) -> &cross_epoch::Refusal {
    err.refusal()
        .unwrap_or_else(|| panic!("expected a Foreign refusal, got {err:?}"))
}

// ---------------------------------------------------------------------------------------
// Local IPC
// ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Epoch 1 binaries (TMATE_COMPAT_OLD_BIN_DIR)"]
async fn epoch1_cli_against_epoch2_daemon_fails_fast_without_spawning() {
    let old = old_bin_dir();
    let scratch = Scratch::new("cli");
    let sock = scratch.root.join("tm.sock");
    let outcomes = unix_acceptor::<IpcHello>(&sock);

    // The CLI sits alone (no `tmated` beside it); any spawn attempt runs this marker.
    let cli_dir = scratch.root.join("cli");
    std::fs::create_dir_all(&cli_dir).unwrap();
    std::fs::copy(old.join("tmate"), cli_dir.join("tmate")).unwrap();
    let marker = scratch.root.join("spawned");
    let fake_daemon = scratch.root.join("fake-tmated");
    std::fs::write(
        &fake_daemon,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    Command::new("chmod")
        .arg("755")
        .arg(&fake_daemon)
        .status()
        .unwrap();

    for args in [&["status"][..], &["--json", "status"]] {
        let before = outcomes.lock().unwrap().len();
        let started = Instant::now();
        let out = tokio::task::spawn_blocking({
            let cli = cli_dir.join("tmate");
            let data_dir = scratch.root.join("data");
            let sock = sock.clone();
            let fake_daemon = fake_daemon.clone();
            let args = args.to_vec();
            let mut cmd = scratch.command(cli);
            move || {
                cmd.arg("--data-dir")
                    .arg(data_dir)
                    .arg("--ipc")
                    .arg(sock)
                    .arg("--sandbox")
                    .args(args)
                    .env("TMATE_DAEMON_BIN", fake_daemon)
                    .env("TMATE_INSTALL_DIR", "/nonexistent-tmate-install")
                    .stdin(Stdio::null())
                    .output()
                    .unwrap()
            }
        })
        .await
        .unwrap();
        let elapsed = started.elapsed();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let text = format!("{stdout}{stderr}");
        assert!(
            !out.status.success(),
            "{args:?}: Epoch 1 CLI must fail against Epoch 2: {text}"
        );
        let lower = text.to_lowercase();
        assert!(
            lower.contains("incompatible") || lower.contains("foreign"),
            "{args:?}: message must name the incompatible daemon: {text}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "{args:?}: took {elapsed:?}"
        );
        assert!(!marker.exists(), "{args:?}: Epoch 1 CLI tried to spawn");

        // The acceptor records an outcome only after its post-rejection linger.
        let sentinel = settle(&sock, &outcomes).await;
        let outcomes = outcomes.lock().unwrap();
        let seen = &outcomes[before..sentinel];
        assert!(
            !seen.is_empty() && seen.len() <= 3,
            "{args:?}: {} connections (retry storm?)",
            seen.len()
        );
        let refused: Vec<_> = seen
            .iter()
            .filter_map(|r| r.as_ref().err().and_then(FirstFrameError::refusal))
            .collect();
        assert!(!refused.is_empty(), "{args:?}: {seen:?}");
        for refusal in refused {
            assert_eq!(
                (refusal.peer.epoch, refusal.recovery),
                (1, Recovery::RejectedDialer)
            );
        }
        assert!(
            seen.iter().all(Result::is_err),
            "{args:?}: accepted an Epoch 1 dialer"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Epoch 1 binaries (TMATE_COMPAT_OLD_BIN_DIR)"]
async fn epoch2_client_against_epoch1_daemon_is_foreign_in_one_round_trip() {
    let node = OldNode::start("ipc").await;
    let started = Instant::now();
    let mut stream = tokio::net::UnixStream::connect(&node.ipc).await.unwrap();
    let err = cross_epoch::dial_first_frame::<IpcHelloAck, _, _>(
        &mut stream,
        &IpcHello::new(std::process::id(), offer(Layer::L1)),
        FIRST_FRAME_DEADLINE,
    )
    .await
    .unwrap_err();
    let refusal = expect_foreign(&err);
    assert_eq!(
        (refusal.path, refusal.role, refusal.recovery),
        (HelloPath::Ipc, Role::Dialer, Recovery::IncompatibleDaemon)
    );
    assert!(!err.is_retryable());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(
        err.to_string().contains("incompatible"),
        "user-facing text: {err}"
    );

    // The Epoch 1 daemon is unharmed and still the same process.
    let info = node.client().control_hello().await.unwrap();
    assert_eq!(Some(info.pid), node.pid);
}

// ---------------------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Epoch 1 binaries (TMATE_COMPAT_OLD_BIN_DIR)"]
async fn epoch2_daemon_refuses_an_epoch1_runner_and_leaves_it_running() {
    let node = OldNode::start("runner").await;
    let work_dir = node.scratch.root.join("ws");
    std::fs::create_dir_all(&work_dir).unwrap();
    let pane = node
        .client()
        .create_pane(
            "local".into(),
            work_dir.to_string_lossy().into_owned(),
            None,
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .expect("old daemon creates a pane");

    let runners = node.data_dir.join("runners");
    let mut desc: Option<RunnerDescriptor> = None;
    wait_for("runner descriptor", Duration::from_secs(10), || {
        desc = std::fs::read_dir(&runners).ok().and_then(|entries| {
            entries.flatten().find_map(|e| {
                let raw = std::fs::read_to_string(e.path()).ok()?;
                serde_json::from_str::<RunnerDescriptor>(&raw)
                    .ok()
                    .filter(|d| d.pane_id == pane.id)
            })
        });
        desc.is_some()
    })
    .await;
    let desc = desc.unwrap();
    // The runner's login shell is an outside binary; it belongs to the sandbox only through
    // the marker inherited from `tmated` and the runner.
    #[cfg(target_os = "linux")]
    let mut shells = Vec::new();
    #[cfg(target_os = "linux")]
    {
        let root = node.scratch.root.clone();
        wait_for("marked login shell", Duration::from_secs(10), || {
            shells = sandbox_procs::pids_under(&root)
                .into_iter()
                .filter(|pid| {
                    std::fs::read_link(format!("/proc/{pid}/exe"))
                        .is_ok_and(|e| !e.starts_with(&root))
                })
                .collect();
            !shells.is_empty()
        })
        .await;
    }

    let started = Instant::now();
    let mut stream = tokio::net::UnixStream::connect(&desc.endpoint)
        .await
        .unwrap();
    let err = cross_epoch::dial_first_frame::<RunnerHelloAck, _, _>(
        &mut stream,
        &RunnerHello::new(offer(Layer::L2)),
        FIRST_FRAME_DEADLINE,
    )
    .await
    .unwrap_err();
    drop(stream);
    let refusal = expect_foreign(&err);
    assert_eq!(
        (refusal.path, refusal.role, refusal.recovery),
        (HelloPath::Runner, Role::Dialer, Recovery::IsolateRunner)
    );
    assert!(!err.is_retryable());
    assert!(started.elapsed() < Duration::from_secs(2));

    // The old runner keeps its PTY and still serves its Epoch 1 daemon.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        pid_alive(desc.pid),
        "Epoch 1 runner {} was killed",
        desc.pid
    );
    match send_runner_request(&desc.endpoint, &RunnerRequest::GetInfo)
        .await
        .unwrap()
    {
        RunnerResponse::Info(info) => assert!(info.running),
        other => panic!("runner GetInfo: {other:?}"),
    }
    let panes = node.client().list_panes().await.unwrap();
    let pane = panes.iter().find(|p| p.id == pane.id).unwrap();
    assert_eq!(pane.status, PaneStatus::Running);

    // Cleanup reaches the detached runner, not only the daemon's process tree.
    drop(node);
    wait_for("detached runner cleanup", Duration::from_secs(5), || {
        !pid_alive(desc.pid)
    })
    .await;
    #[cfg(target_os = "linux")]
    for shell in shells {
        assert!(!pid_alive(shell), "login shell {shell} survived cleanup");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Epoch 1 binaries (TMATE_COMPAT_OLD_BIN_DIR)"]
async fn epoch1_daemon_isolates_an_epoch2_runner_once_and_never_kills_it() {
    let version = old_version(&old_bin_dir());
    let mut node = OldNode::prepare("reattach");
    let sock = node.scratch.root.join("e2-runner.sock");
    let outcomes = unix_acceptor::<RunnerHello>(&sock);

    // Stands in for the Epoch 2 runner process the descriptor points at.
    let host = node.scratch.command("sleep").arg("120").spawn().unwrap();
    let host_pid = host.id();
    node.scratch.children.push(host);
    let descriptor = node.data_dir.join("runners/run-e2test.json");
    std::fs::write(
        &descriptor,
        serde_json::to_vec(&RunnerDescriptor {
            runner_id: "run-e2test".into(),
            pane_id: "pane-e2test".into(),
            endpoint: sock.to_string_lossy().into_owned(),
            pid: host_pid,
            command: "sh".into(),
            working_dir: node.scratch.root.to_string_lossy().into_owned(),
            agent_http_addr: None,
            agent_token: None,
        })
        .unwrap(),
    )
    .unwrap();

    node.spawn().await;
    wait_for("re-attach probe", Duration::from_secs(10), || {
        !outcomes.lock().unwrap().is_empty()
    })
    .await;
    // No second attempt: not at startup, not on a later pass.
    tokio::time::sleep(Duration::from_secs(3)).await;
    {
        let outcomes = outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 1, "Epoch 1 daemon retried: {outcomes:?}");
        let err = outcomes[0].as_ref().unwrap_err();
        let refusal = expect_foreign(err);
        assert_eq!(
            (refusal.peer.epoch, refusal.peer.reason, refusal.recovery),
            (1, ForeignReason::EpochMismatch, Recovery::RejectedDialer)
        );
        assert!(
            is_version(refusal.peer.app_version.as_deref(), &version),
            "{refusal:?}"
        );
    }

    let report = node.client().list_incompatible_entities().await.unwrap();
    let runner = report
        .runners
        .iter()
        .find(|r| r.runner_id == "run-e2test")
        .unwrap_or_else(|| panic!("runner not isolated: {report:?}"));
    assert!(
        runner.reason.contains(&foreign_message(E2_VERSION)),
        "reason carries the Epoch 2 rejection: {}",
        runner.reason
    );
    assert!(descriptor.exists(), "Epoch 1 daemon deleted the descriptor");
    assert!(pid_alive(host_pid), "Epoch 1 daemon killed the runner");
}

// ---------------------------------------------------------------------------------------
// Mesh
// ---------------------------------------------------------------------------------------

/// Two paired Epoch 1 nodes; then `b` stops and its address and identity come back as an
/// Epoch 2 node (an in-place epoch upgrade of `b`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Epoch 1 binaries (TMATE_COMPAT_OLD_BIN_DIR)"]
async fn epoch1_and_epoch2_mesh_refuse_each_other_in_both_directions() {
    let version = old_version(&old_bin_dir());
    let a = OldNode::start("mesh-a").await;
    let mut b = OldNode::start("mesh-b").await;
    let (token, b_addr) = b.client().create_join_token().await.unwrap();
    a.client().join_peer(b_addr.clone(), token).await.unwrap();

    let a_id = a.identity().node_id;
    let b_identity = b.identity();
    let b_id = b_identity.node_id.clone();
    let b_record = |servers: &[tmate_domain::ServerRecord]| {
        servers
            .iter()
            .find(|s| s.node_id.as_deref() == Some(b_id.as_str()))
            .cloned()
    };
    let paired = b_record(&a.client().list_servers().await.unwrap()).expect("a paired with b");
    b.stop();

    // 1. Epoch 1 dials Epoch 2: one rejection per connection, Foreign, no storm.
    let (listener, _) = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match bind_tls_mesh_listener(&b.mesh_addr, &b_identity).await {
                Ok(bound) => break bound,
                Err(e) => {
                    assert!(Instant::now() < deadline, "rebind {}: {e}", b.mesh_addr);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    };
    let listener = Arc::new(listener);
    let peers: Arc<Mutex<Vec<String>>> = Arc::default();
    let outcomes = spawn_acceptor::<MeshHello, _, _>({
        let peers = peers.clone();
        move || {
            let listener = listener.clone();
            let peers = peers.clone();
            Box::pin(async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, peer)) => {
                            peers.lock().unwrap().push(peer);
                            return Some(stream);
                        }
                        Err(_) => continue,
                    }
                }
            })
        }
    });

    let client = a.client();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let _ = client.sync_mesh_now().await;
        let servers = client.list_servers().await.unwrap();
        if b_record(&servers).is_some_and(|s| s.status == ServerStatus::Foreign) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "a never marked b Foreign; b={:?}\n{}",
            b_record(&servers),
            a.log()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Outcomes land after the post-rejection linger.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after_detect = outcomes.lock().unwrap().len();
    assert!(
        (1..=8).contains(&after_detect),
        "{after_detect} dials to detect"
    );
    // A pooled Epoch 1 session that died reconnects with its pending request as the first
    // frame (no `epoch`); a fresh session starts with its epoch-1 Hello. Both are Foreign.
    for outcome in outcomes.lock().unwrap().iter() {
        let refusal = expect_foreign(outcome.as_ref().unwrap_err());
        assert_eq!(refusal.recovery, Recovery::ReinstallViaSsh, "{refusal:?}");
        assert!(
            refusal.peer.epoch == 0
                || (refusal.peer.epoch == 1
                    && is_version(refusal.peer.app_version.as_deref(), &version)),
            "{refusal:?}"
        );
    }
    assert!(peers.lock().unwrap().iter().all(|p| *p == a_id));

    // Epoch 1 keeps probing a Foreign peer on its fixed 15 s anti-entropy tick (so it
    // notices an SSH reinstall), a few dials per tick; it never tightens into a retry loop.
    // Each probe still gets exactly one rejection and is refused as Foreign.
    tokio::time::sleep(Duration::from_secs(16)).await;
    let periodic = outcomes.lock().unwrap().len() - after_detect;
    assert!(
        periodic <= 2 * 4,
        "Epoch 1 re-dialed a Foreign peer {periodic} times in 16 s (retry storm)"
    );
    for outcome in outcomes.lock().unwrap().iter() {
        expect_foreign(outcome.as_ref().unwrap_err());
    }

    let report = client.list_incompatible_entities().await.unwrap();
    let foreign = report
        .peers
        .iter()
        .find(|p| p.node_id == b_id)
        .unwrap_or_else(|| panic!("b not recorded incompatible: {report:?}"));
    assert!(foreign.foreign, "{foreign:?}");
    assert!(
        foreign.reason.contains("reinstall over SSH") || foreign.reason.contains("over SSH"),
        "{foreign:?}"
    );

    // 2. Epoch 2 dials Epoch 1 with the paired identity, pinned to `a`.
    let transport = TlsMeshTransport::new(b_identity).unwrap();
    let (mut stream, verified) = transport
        .connect_stream(&a.mesh_addr, Some(&a_id))
        .await
        .unwrap();
    assert_eq!(verified, a_id);
    let started = Instant::now();
    let err = cross_epoch::dial_first_frame::<MeshHelloAck, _, _>(
        &mut stream,
        &MeshHello::new(b_id.clone(), b.mesh_addr.clone(), offer(Layer::L3)),
        FIRST_FRAME_DEADLINE,
    )
    .await
    .unwrap_err();
    drop(stream);
    let refusal = expect_foreign(&err);
    assert_eq!(
        (
            refusal.path,
            refusal.role,
            refusal.peer.epoch,
            refusal.peer.reason,
            refusal.recovery
        ),
        (
            HelloPath::Mesh,
            Role::Dialer,
            1,
            ForeignReason::EpochMismatch,
            Recovery::ReinstallViaSsh
        )
    );
    assert!(
        is_version(refusal.peer.app_version.as_deref(), &version),
        "{refusal:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    // Neither direction changed pairing: same record, same NodeId, still Foreign.
    let now = b_record(&client.list_servers().await.unwrap()).expect("b still known to a");
    assert_eq!(
        (now.id.as_str(), now.node_id.as_deref(), now.status),
        (
            paired.id.as_str(),
            Some(b_id.as_str()),
            ServerStatus::Foreign
        )
    );
}

/// An Epoch 1 node joining an Epoch 2 address with a token gets the reinstall message and
/// pairs with nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Epoch 1 binaries (TMATE_COMPAT_OLD_BIN_DIR)"]
async fn epoch1_join_to_an_epoch2_node_pairs_nothing() {
    let a = OldNode::start("join").await;
    let identity = NodeIdentity::generate_ephemeral().unwrap();
    let addr = format!("127.0.0.1:{}", free_port());
    let (listener, _) = bind_tls_mesh_listener(&addr, &identity).await.unwrap();
    let listener = Arc::new(listener);
    let outcomes = spawn_acceptor::<MeshHello, _, _>(move || {
        let listener = listener.clone();
        Box::pin(async move { listener.accept().await.ok().map(|(s, _)| s) })
    });
    let before = a.client().list_servers().await.unwrap();

    let err = a
        .client()
        .join_peer(addr.clone(), "tm-join-e2test".into())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains(&foreign_message(E2_VERSION)),
        "join error carries the reinstall message: {err}"
    );
    // The acceptor records its outcome after the post-rejection linger.
    wait_for("join outcome", Duration::from_secs(5), || {
        !outcomes.lock().unwrap().is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    {
        let outcomes = outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(
            expect_foreign(outcomes[0].as_ref().unwrap_err()).recovery,
            Recovery::ReinstallViaSsh
        );
    }
    let after = a.client().list_servers().await.unwrap();
    assert_eq!(
        before.iter().map(|s| &s.id).collect::<Vec<_>>(),
        after.iter().map(|s| &s.id).collect::<Vec<_>>(),
        "join to an Epoch 2 node added a server"
    );
    assert!(
        !after
            .iter()
            .any(|s| s.node_id.as_deref() == Some(identity.node_id.as_str())),
        "paired with the Epoch 2 node"
    );
}
