//! Shared OS-level process/handle helpers used by `tmate-client`, `tmated`, and `tmate-runner`.

use std::path::{Path, PathBuf};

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

/// A Teammate service binary that clients and `tmated` locate and launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceBinary {
    Daemon,
    Runner,
}

impl ServiceBinary {
    pub const fn file_name(self) -> &'static str {
        match (self, cfg!(windows)) {
            (Self::Daemon, true) => "tmated.exe",
            (Self::Daemon, false) => "tmated",
            (Self::Runner, true) => "tmate-runner.exe",
            (Self::Runner, false) => "tmate-runner",
        }
    }

    /// Environment variable naming this exact binary; it wins over every other location.
    pub const fn override_env(self) -> &'static str {
        match self {
            Self::Daemon => "TMATE_DAEMON_BIN",
            Self::Runner => "TMATE_RUNNER_BIN",
        }
    }
}

/// Environment variable replacing the standard install directory (e.g. for a custom
/// `install.sh --bin-dir`).
pub const INSTALL_DIR_ENV: &str = "TMATE_INSTALL_DIR";

/// Standard per-user install directory for `os` (`~/.local/bin` on Linux,
/// `%LOCALAPPDATA%\tmate\bin` on Windows), as laid down by the install scripts and SSH bootstrap.
pub fn standard_install_dir_for(
    os: crate::ssh_contract::ContractOs,
    home_dir: Option<&Path>,
    local_app_data: Option<&Path>,
) -> Option<PathBuf> {
    // Same layout as `ssh_contract::default_install_dir`, joined with host path separators.
    Some(match os {
        crate::ssh_contract::ContractOs::Linux => home_dir?.join(".local").join("bin"),
        crate::ssh_contract::ContractOs::Windows => local_app_data?.join("tmate").join("bin"),
    })
}

/// Standard per-user install directory on this host.
pub fn standard_install_dir() -> Option<PathBuf> {
    standard_install_dir_for(
        crate::ssh_contract::ContractOs::current(),
        dirs::home_dir().as_deref(),
        local_app_data_dir().as_deref(),
    )
}

/// `%LOCALAPPDATA%` as `scripts/install.ps1` sees it (the environment variable), falling back to
/// the Known Folder only when the variable is unset or empty.
pub fn local_app_data_dir() -> Option<PathBuf> {
    local_app_data_dir_from(std::env::var_os("LOCALAPPDATA"), dirs::data_local_dir)
}

fn local_app_data_dir_from(
    env: Option<std::ffi::OsString>,
    known_folder: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    env.filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(known_folder)
}

/// Executable names of Teammate's own binaries; any other `current_exe()` (e.g. a Cargo test
/// harness) must resolve service binaries as an isolated search.
pub fn is_teammate_product_exe(exe: &Path) -> bool {
    const NAMES: [&str; 4] = ["tmate", "tmate-desktop", "tmated", "tmate-runner"];
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let stem = if cfg!(windows) {
        let lower = name.to_ascii_lowercase();
        match lower.strip_suffix(".exe") {
            Some(stem) => stem.to_string(),
            None => return false,
        }
    } else {
        name.to_string()
    };
    NAMES.contains(&stem.as_str())
}

/// Whether this process is one of Teammate's own binaries (see [`is_teammate_product_exe`]).
pub fn current_exe_is_teammate_product() -> bool {
    std::env::current_exe().is_ok_and(|exe| is_teammate_product_exe(&exe))
}

/// Where to look for a [`ServiceBinary`], in priority order:
///
/// 1. the explicit binary override (`TMATE_DAEMON_BIN` / `TMATE_RUNNER_BIN`), used as-is when it
///    is an absolute path and rejected otherwise (a bare name would silently go through `PATH`);
/// 2. `TMATE_INSTALL_DIR`;
/// 3. the standard install directory — skipped when `isolated` (`--sandbox`, test harnesses),
///    so a build-directory binary never shadows the installed one and a sandbox never picks it up;
/// 4. the caller's own executable directories;
/// 5. `PATH`.
///
/// An isolated search skips every directory in 4–5 that is the standard install directory under
/// another spelling (trailing separator, `.`/`..`, symlink, case on Windows) and every candidate
/// whose real file lives there. The explicit overrides (1–2) stay the user's choice.
#[derive(Debug, Clone, Default)]
pub struct BinarySearch {
    pub isolated: bool,
    pub explicit_binary: Option<PathBuf>,
    pub explicit_install_dir: Option<PathBuf>,
    pub standard_dir: Option<PathBuf>,
    pub exe_dirs: Vec<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
}

impl BinarySearch {
    /// Reads the overrides, the standard install directory and `PATH` from this process.
    pub fn from_env(binary: ServiceBinary, isolated: bool, exe_dirs: Vec<PathBuf>) -> Self {
        let env_path = |key: &str| {
            std::env::var_os(key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Self {
            isolated,
            explicit_binary: env_path(binary.override_env()),
            explicit_install_dir: env_path(INSTALL_DIR_ENV),
            standard_dir: standard_install_dir(),
            exe_dirs,
            path_dirs: std::env::var_os("PATH")
                .map(|p| std::env::split_paths(&p).collect())
                .unwrap_or_default(),
        }
    }

    pub fn resolve(
        &self,
        binary: ServiceBinary,
        is_file: impl Fn(&Path) -> bool,
    ) -> Option<PathBuf> {
        if let Some(explicit) = &self.explicit_binary {
            return explicit.is_absolute().then(|| explicit.clone());
        }
        if let Some(dir) = &self.explicit_install_dir {
            let candidate = dir.join(binary.file_name());
            if is_file(&candidate) {
                return Some(candidate);
            }
        }
        let standard = self.standard_dir.as_deref();
        if !self.isolated {
            return standard
                .into_iter()
                .chain(self.exe_dirs.iter().map(PathBuf::as_path))
                .chain(self.path_dirs.iter().map(PathBuf::as_path))
                .map(|dir| dir.join(binary.file_name()))
                .find(|candidate| is_file(candidate));
        }
        let is_standard = |dir: &Path| standard.is_some_and(|std_dir| same_dir(dir, std_dir));
        self.exe_dirs
            .iter()
            .chain(&self.path_dirs)
            .filter(|dir| !is_standard(dir))
            .map(|dir| dir.join(binary.file_name()))
            .find(|candidate| {
                is_file(candidate)
                    && !std::fs::canonicalize(candidate)
                        .is_ok_and(|real| real.parent().is_some_and(is_standard))
            })
    }
}

/// Whether two paths name the same directory: equal after lexical normalization (separators,
/// trailing separator, `.`/`..`, case on Windows) or after resolving symlinks on disk.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    if lexical_key(a) == lexical_key(b) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => lexical_key(&a) == lexical_key(&b),
        _ => false,
    }
}

fn lexical_key(p: &Path) -> String {
    let raw = p.to_string_lossy();
    let (raw, sep) = if cfg!(windows) {
        (raw.replace('/', "\\").to_lowercase(), '\\')
    } else {
        (raw.into_owned(), '/')
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split(sep) {
        match seg {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            _ => parts.push(seg),
        }
    }
    let lead: String = raw.chars().take_while(|c| *c == sep).collect();
    format!("{lead}{}", parts.join(&sep.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_process_alive_reports_self_and_rejects_zero() {
        assert!(!is_process_alive(0));
        assert!(is_process_alive(std::process::id()));
    }

    fn search(isolated: bool) -> BinarySearch {
        BinarySearch {
            isolated,
            explicit_binary: None,
            explicit_install_dir: None,
            standard_dir: Some(PathBuf::from("/home/u/.local/bin")),
            exe_dirs: vec![PathBuf::from("/repo/target/release")],
            path_dirs: vec![
                PathBuf::from("/usr/bin"),
                PathBuf::from("/home/u/.local/bin/"),
            ],
        }
    }

    fn resolve_with(s: &BinarySearch, bin: ServiceBinary, existing: &[&str]) -> Option<PathBuf> {
        let existing: Vec<PathBuf> = existing
            .iter()
            .map(|dir| Path::new(dir).join(bin.file_name()))
            .collect();
        s.resolve(bin, |p| existing.iter().any(|e| e == p))
    }

    fn at(dir: &str, bin: ServiceBinary) -> Option<PathBuf> {
        Some(Path::new(dir).join(bin.file_name()))
    }

    #[test]
    fn standard_install_dir_wins_over_the_callers_build_directory() {
        for bin in [ServiceBinary::Daemon, ServiceBinary::Runner] {
            let all = ["/home/u/.local/bin", "/repo/target/release", "/usr/bin"];
            assert_eq!(
                resolve_with(&search(false), bin, &all),
                at("/home/u/.local/bin", bin)
            );
            // Without an installed copy: the caller's directory, then PATH.
            assert_eq!(
                resolve_with(&search(false), bin, &all[1..]),
                at("/repo/target/release", bin)
            );
            assert_eq!(
                resolve_with(&search(false), bin, &all[2..]),
                at("/usr/bin", bin)
            );
            assert_eq!(resolve_with(&search(false), bin, &[]), None);
        }
    }

    #[test]
    fn explicit_overrides_win_even_when_isolated() {
        let bin = ServiceBinary::Daemon;
        let all = ["/home/u/.local/bin", "/repo/target/release", "/opt/tm"];
        for isolated in [false, true] {
            let mut s = search(isolated);
            s.explicit_install_dir = Some(PathBuf::from("/opt/tm"));
            assert_eq!(resolve_with(&s, bin, &all), at("/opt/tm", bin));
            // A missing custom install dir falls through to the normal order.
            let expected = if isolated {
                "/repo/target/release"
            } else {
                "/home/u/.local/bin"
            };
            assert_eq!(resolve_with(&s, bin, &all[..2]), at(expected, bin));
            // The exact-binary override is used as-is, even when absent, so a typo fails loudly.
            // An absolute path on this host (`/dev/...` is not absolute on Windows).
            let custom = PathBuf::from(if cfg!(windows) {
                r"C:\dev\tmated-x"
            } else {
                "/dev/tmated-x"
            });
            s.explicit_binary = Some(custom.clone());
            assert_eq!(resolve_with(&s, bin, &all), Some(custom));
        }
    }

    #[test]
    fn isolated_search_never_reaches_the_standard_install_dir() {
        let bin = ServiceBinary::Runner;
        let s = search(true);
        assert_eq!(
            resolve_with(&s, bin, &["/home/u/.local/bin", "/repo/target/release"]),
            at("/repo/target/release", bin)
        );
        // Not even through a PATH entry (spelled with a trailing slash here).
        assert_eq!(resolve_with(&s, bin, &["/home/u/.local/bin"]), None);
        assert_eq!(
            resolve_with(&s, bin, &["/home/u/.local/bin", "/usr/bin"]),
            at("/usr/bin", bin)
        );
    }

    #[test]
    fn explicit_binary_override_must_be_an_absolute_path() {
        let bin = ServiceBinary::Daemon;
        let all = ["/home/u/.local/bin", "/repo/target/release", "/usr/bin"];
        for isolated in [false, true] {
            for bad in [bin.file_name(), "bin/tmated", "./tmated"] {
                let mut s = search(isolated);
                s.explicit_binary = Some(PathBuf::from(bad));
                // Rejected outright, never handed to `Command::new` (PATH lookup) nor replaced
                // by a silent fallback.
                assert_eq!(resolve_with(&s, bin, &all), None, "{bad}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn isolated_search_skips_every_real_spelling_of_the_standard_dir() {
        let bin = ServiceBinary::Daemon;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let std_dir = root.join("home").join(".local").join("bin");
        let build = root.join("build");
        let linked_dir = root.join("linked");
        let shim_dir = root.join("shim");
        for dir in [&std_dir, &build, &shim_dir] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(bin.file_name()), dir.to_string_lossy().as_bytes()).unwrap();
        }
        std::fs::remove_file(shim_dir.join(bin.file_name())).unwrap();
        std::os::unix::fs::symlink(&std_dir, &linked_dir).unwrap();
        std::os::unix::fs::symlink(
            std_dir.join(bin.file_name()),
            shim_dir.join(bin.file_name()),
        )
        .unwrap();
        let aliases = vec![
            std_dir.join(""),
            std_dir.join("."),
            std_dir.join("..").join("bin"),
            linked_dir.clone(),
            shim_dir.clone(),
        ];
        for alias in &aliases {
            for (exe_dirs, path_dirs) in [
                (vec![alias.clone()], vec![build.clone()]),
                (vec![], vec![alias.clone(), build.clone()]),
            ] {
                let s = BinarySearch {
                    isolated: true,
                    standard_dir: Some(std_dir.clone()),
                    exe_dirs,
                    path_dirs,
                    ..Default::default()
                };
                assert_eq!(
                    s.resolve(bin, Path::is_file),
                    Some(build.join(bin.file_name())),
                    "{}",
                    alias.display()
                );
            }
        }
        // A non-isolated search still takes the installed copy first, and the aliases do not
        // make an isolated search fail when nothing else exists.
        let s = BinarySearch {
            isolated: false,
            standard_dir: Some(std_dir.clone()),
            exe_dirs: vec![build.clone()],
            ..Default::default()
        };
        assert_eq!(
            s.resolve(bin, Path::is_file),
            Some(std_dir.join(bin.file_name()))
        );
        let s = BinarySearch {
            isolated: true,
            standard_dir: Some(std_dir.clone()),
            exe_dirs: aliases,
            ..Default::default()
        };
        assert_eq!(s.resolve(bin, Path::is_file), None);
    }

    #[test]
    fn same_dir_normalizes_lexically() {
        assert!(same_dir(
            Path::new("/home/u/.local/bin"),
            Path::new("/home/u/.local/./bin/")
        ));
        assert!(same_dir(
            Path::new("/home/u/.local/bin"),
            Path::new("/home/u/x/../.local/bin")
        ));
        assert!(!same_dir(
            Path::new("/home/u/.local/bin"),
            Path::new("/home/u/.local")
        ));
        assert!(!same_dir(
            Path::new("/home/u/.local/bin"),
            Path::new("home/u/.local/bin")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn same_dir_follows_symlinks_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        assert!(same_dir(&tmp.path().join("link"), &real));
        assert!(!same_dir(tmp.path(), &real));
    }

    #[test]
    fn local_app_data_prefers_the_environment_like_install_ps1() {
        let known = || Some(PathBuf::from(r"C:\Users\u\AppData\Local"));
        assert_eq!(
            local_app_data_dir_from(Some(r"D:\Redirected\Local".into()), known),
            Some(PathBuf::from(r"D:\Redirected\Local"))
        );
        assert_eq!(local_app_data_dir_from(Some("".into()), known), known());
        assert_eq!(local_app_data_dir_from(None, known), known());
        assert_eq!(local_app_data_dir_from(None, || None), None);
    }

    #[test]
    fn only_teammate_binaries_count_as_product_processes() {
        let ext = if cfg!(windows) { ".exe" } else { "" };
        for name in ["tmate", "tmate-desktop", "tmated", "tmate-runner"] {
            assert!(is_teammate_product_exe(Path::new(&format!(
                "/opt/tm/{name}{ext}"
            ))));
        }
        for name in [
            "tmate_client-0123456789abcdef",
            "tmated-0123456789abcdef",
            "cargo",
        ] {
            assert!(!is_teammate_product_exe(Path::new(&format!(
                "/repo/target/debug/deps/{name}{ext}"
            ))));
        }
    }

    #[test]
    fn standard_install_dir_follows_the_ssh_contract() {
        use crate::ssh_contract::ContractOs;
        let home = Path::new("/home/u");
        let lad = Path::new(r"C:\Users\u\AppData\Local");
        assert_eq!(
            standard_install_dir_for(ContractOs::Linux, Some(home), Some(lad)),
            Some(home.join(".local").join("bin"))
        );
        assert_eq!(
            standard_install_dir_for(ContractOs::Windows, Some(home), Some(lad)),
            Some(lad.join("tmate").join("bin"))
        );
        assert_eq!(
            standard_install_dir_for(ContractOs::Windows, Some(home), None),
            None
        );
    }
}
