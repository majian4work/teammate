//! Shared OS-level process/handle helpers used by `tmate-client`, `tmated`, and `tmate-runner`.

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
