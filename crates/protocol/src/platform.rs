//! Shared OS-level process/handle helpers used by `tmate-client`, `tmated`, and `tmate-runner`.

/// Filename under `<data_dir>` marking an active `tmated` upgrade/rollback transition.
/// While this marker is valid (unexpired and `helper_pid` is alive), clients (`tmate-desktop`
/// and `tmate` CLI) wait and reconnect instead of auto-spawning a competing `tmated` process.
pub const UPGRADE_IN_PROGRESS_FILENAME: &str = "upgrade-in-progress.json";

/// Return `true` if a live (non-zombie) OS process currently exists for `pid`.
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
        if !proc_dir.exists() {
            return false;
        }
        // Treat Linux zombie (`Z`) processes as dead so a defunct helper cannot stall clients.
        if let Ok(stat) = std::fs::read_to_string(proc_dir.join("stat"))
            && let Some(after_comm) = stat.rfind(')')
            && let Some(state) = stat[after_comm + 1..].trim_start().chars().next()
            && state == 'Z'
        {
            return false;
        }
        true
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::process::{Command, Stdio};
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[cfg(windows)]
    {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> isize;
            fn GetExitCodeProcess(hProcess: isize, lpExitCode: *mut u32) -> i32;
            fn CloseHandle(hObject: isize) -> i32;
        }

        // SAFETY: Standard Win32 kernel32 process query; handle is always closed before return.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle == 0 {
                return false;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            let _ = CloseHandle(handle);
            ok != 0 && exit_code == STILL_ACTIVE
        }
    }
}

/// Clear `HANDLE_FLAG_INHERIT` on this process's own `stdin`, `stdout`, and `stderr` handles on
/// Windows.
///
/// Rust's `std::process::Command::spawn` calls `CreateProcessW(..., bInheritHandles = TRUE, ...)`
/// without `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`. When a process is invoked with captured pipes
/// (e.g. `Command::output()`, PowerShell `$(...)`, CI scripts, or `tmate evolve sandbox-trial`),
/// any detached child it spawns (`tmated`, `tmate-runner`, or self-restart helpers) would
/// otherwise inherit those pipe write handles and keep them open after the parent exits, hanging
/// the caller forever waiting for EOF. Clearing `HANDLE_FLAG_INHERIT` on the current process's
/// own std handles does not affect this process's own I/O, and Rust still marks explicitly
/// configured `Stdio::from(file)` handles inheritable when constructing `STARTUPINFO`.
#[cfg(windows)]
pub fn clear_windows_std_handle_inheritance() {
    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(nStdHandle: u32) -> isize;
        fn SetHandleInformation(hObject: isize, dwMask: u32, dwFlags: u32) -> i32;
    }

    for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: `GetStdHandle` and `SetHandleInformation` are standard Win32 kernel32 calls;
        // we skip null and `INVALID_HANDLE_VALUE` handles and ignore errors if the handle is
        // not a real kernel object (e.g., detached GUI subsystem without console).
        unsafe {
            let h = GetStdHandle(std_id);
            if h != 0 && h != INVALID_HANDLE_VALUE {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// No-op on non-Windows platforms.
#[cfg(not(windows))]
#[inline]
pub fn clear_windows_std_handle_inheritance() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_process_alive_reports_self_and_rejects_zero() {
        assert!(!is_process_alive(0));
        assert!(is_process_alive(std::process::id()));
    }
}
