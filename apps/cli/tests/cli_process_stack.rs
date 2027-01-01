//! Real `tmate` subprocess runs under a reduced main-thread stack.
//!
//! Shipped Windows executables reserve 8 MiB, but debug builds put hundreds of KiB of clap
//! builder frames and the CLI's async poll frame on the main thread; if they stack up again,
//! `--version` needs ~1 MiB. The guard therefore keeps a small budget on every platform: a
//! `ulimit -s` on Unix and, on Windows, a copy of the binary whose PE reserve is cut to the
//! 1 MiB OS default.

use std::process::{Command, Output};

/// Below the ~1 MiB a debug build needed before the fix, with headroom over today's ~714 KiB.
#[cfg(unix)]
const STACK_LIMIT_KIB: u32 = 896;

/// Windows' default PE main-thread reserve, which the pre-fix debug CLI overflowed.
#[cfg(windows)]
const STACK_LIMIT_BYTES: u64 = 1024 * 1024;

/// A copy of the built `tmate` whose PE stack reserve is cut to `STACK_LIMIT_BYTES`; removed on drop.
#[cfg(windows)]
struct SmallStackTmate(std::path::PathBuf);

#[cfg(windows)]
impl SmallStackTmate {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let mut image = std::fs::read(env!("CARGO_BIN_EXE_tmate")).expect("read tmate");
        tmate_build_support::set_pe_stack_reserve(&mut image, STACK_LIMIT_BYTES)
            .expect("tmate is a PE image");
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("tmate-cli-stack-bin-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create copy dir");
        std::fs::write(dir.join("tmate.exe"), image).expect("write small-stack copy");
        Self(dir)
    }

    fn exe(&self) -> std::path::PathBuf {
        self.0.join("tmate.exe")
    }
}

#[cfg(windows)]
impl Drop for SmallStackTmate {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_tmate(args: &[&str]) -> Output {
    #[cfg(not(windows))]
    let bin = env!("CARGO_BIN_EXE_tmate");
    #[cfg(windows)]
    let small = SmallStackTmate::new();
    #[cfg(windows)]
    let bin = small.exe();
    let data_dir = std::env::temp_dir().join(format!("tmate-cli-stack-{}", std::process::id()));
    let data_dir = data_dir.to_string_lossy().into_owned();
    let mut full = vec!["--data-dir", data_dir.as_str()];
    full.extend_from_slice(args);
    #[cfg(unix)]
    let mut cmd = {
        // The main-thread stack of the exec'd process is sized from RLIMIT_STACK.
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg(format!("ulimit -s {STACK_LIMIT_KIB} && exec \"$0\" \"$@\""))
            .arg(bin)
            .args(&full);
        c
    };
    #[cfg(not(unix))]
    let mut cmd = {
        let mut c = Command::new(bin);
        c.args(&full);
        c
    };
    let out = cmd
        .env_remove("TMATE_PANE_ID")
        .env_remove("TMATE_TEAM_ID")
        .output()
        .expect("spawn tmate");
    let _ = std::fs::remove_dir_all(&data_dir);
    out
}

fn assert_no_crash(args: &[&str], out: &Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("overflow"),
        "tmate {args:?} overflowed its stack: {stderr}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(out.status.signal(), None, "tmate {args:?} killed: {stderr}");
    }
    // STATUS_STACK_OVERFLOW
    #[cfg(windows)]
    assert_ne!(out.status.code(), Some(0xC00000FDu32 as i32), "{stderr}");
}

#[test]
fn version_and_help_run_within_a_small_main_stack() {
    for args in [
        &["--version"][..],
        &["--help"],
        &["team", "post", "--help"],
        &["upgrade", "--help"],
    ] {
        let out = run_tmate(args);
        assert_no_crash(args, &out);
        assert!(out.status.success(), "tmate {args:?}: {:?}", out.status);
    }
    let out = run_tmate(&["--version"]);
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("tmate "));
}

#[test]
fn async_command_body_runs_within_a_small_main_stack() {
    // `logs` enters the async command body without needing a daemon.
    let args = ["logs", "--lines", "1"];
    let out = run_tmate(&args);
    assert_no_crash(&args, &out);
}

#[cfg(all(windows, target_env = "msvc"))]
#[test]
fn exe_reserves_the_shared_windows_main_stack() {
    tmate_build_support::assert_windows_main_stack(std::path::Path::new(env!(
        "CARGO_BIN_EXE_tmate"
    )));
}
