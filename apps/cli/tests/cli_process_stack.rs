//! Real `tmate` subprocess runs under a main-thread stack no larger than Windows' 1 MiB default.
//!
//! Debug builds put hundreds of KiB of clap builder frames and the CLI's async poll frame on the
//! main thread; if they stack up again, even `--version` overflows on Windows.

use std::process::{Command, Output};

/// Below the ~1 MiB a debug build needed before the fix, with headroom over today's ~714 KiB.
#[cfg(unix)]
const STACK_LIMIT_KIB: u32 = 896;

fn run_tmate(args: &[&str]) -> Output {
    let bin = env!("CARGO_BIN_EXE_tmate");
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
    for args in [&["--version"][..], &["--help"], &["team", "post", "--help"]] {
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
