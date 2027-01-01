use std::path::{Path, PathBuf};
use std::process::Stdio;

pub(crate) fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Quote a single command-line argument according to Microsoft's `CommandLineToArgvW`
/// rules so Windows `CreateProcessW` / `ProcessStartInfo.Arguments` preserves paths
/// containing spaces, embedded quotes, and trailing backslashes verbatim.
pub fn quote_windows_cmdline_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quotes = arg.chars().any(|c| c == ' ' || c == '\t' || c == '"');
    if !needs_quotes {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            // Double all preceding backslashes, then emit an escaped quote.
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    // Double any trailing backslashes so they don't escape the closing quote.
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Join a slice of OS arguments into a single Windows command-line string safe for
/// `ProcessStartInfo.Arguments` / `CreateProcessW`.
pub fn join_windows_cmdline_args(args: &[std::ffi::OsString]) -> String {
    args.iter()
        .map(|a| quote_windows_cmdline_arg(&a.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(target_os = "windows")]
pub(crate) fn detect_live_agent_windows(root_pid: u32) -> Option<String> {
    use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
    use std::ffi::c_void;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
        fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    if root_pid == 0 {
        return None;
    }

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut exe_by_pid: HashMap<u32, String> = HashMap::new();
    let mut children: BTreeMap<u32, Vec<(u32, String)>> = BTreeMap::new();
    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0u16; 260],
    };

    let mut ok = unsafe { Process32FirstW(snap, &mut entry) };
    while ok != 0 {
        let end = entry
            .sz_exe_file
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.sz_exe_file.len());
        let exe = String::from_utf16_lossy(&entry.sz_exe_file[..end]);
        exe_by_pid.insert(entry.th32_process_id, exe.clone());
        children
            .entry(entry.th32_parent_process_id)
            .or_default()
            .push((entry.th32_process_id, exe));
        ok = unsafe { Process32NextW(snap, &mut entry) };
    }
    unsafe {
        CloseHandle(snap);
    }

    if let Some(root_exe) = exe_by_pid.get(&root_pid)
        && let Some(agent) = tmate_domain::detect_agent_from_exe_name(root_exe)
    {
        return Some(agent.to_string());
    }

    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back((root_pid, 0u8));
    visited.insert(root_pid);

    while let Some((pid, depth)) = queue.pop_front() {
        if visited.len() > 64 || depth >= 5 {
            continue;
        }
        if let Some(kids) = children.get(&pid) {
            for (child_pid, exe) in kids {
                if let Some(agent) = tmate_domain::detect_agent_from_exe_name(exe) {
                    return Some(agent.to_string());
                }
                if visited.insert(*child_pid) {
                    queue.push_back((*child_pid, depth + 1));
                }
            }
        }
    }
    None
}

pub struct ShellEnvHookPaths {
    pub zsh_dir: PathBuf,
    pub bash_init: PathBuf,
    pub pwsh_init: PathBuf,
}

pub(crate) fn dotenv_gen_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("env-sync").join("gen")
}

pub(crate) fn write_dotenv_gen_file(data_dir: &Path, generation: u64) -> std::io::Result<()> {
    let path = dotenv_gen_file_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{generation}\n"))
}

/// Expand `%VAR%` references in a Windows registry PATH string using `lookup`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn expand_windows_env_vars(
    raw: &str,
    lookup: &impl Fn(&str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var_name = &after[..end];
            if !var_name.is_empty()
                && let Some(val) = lookup(var_name)
            {
                out.push_str(&val);
            } else {
                out.push('%');
                out.push_str(var_name);
                out.push('%');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Merge HKLM system PATH, HKCU user PATH, and any extra entries from the current process PATH,
/// expanding `%VAR%` placeholders and deduplicating case-insensitively while preserving order.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn merge_and_expand_windows_path(
    hklm_path: &str,
    hkcu_path: &str,
    current_path: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> String {
    let mut seen = std::collections::HashSet::<String>::new();
    let mut entries = Vec::<String>::new();
    for source in [hklm_path, hkcu_path, current_path] {
        let expanded = expand_windows_env_vars(source, &lookup);
        for raw_entry in expanded.split(';') {
            let trimmed = raw_entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            let norm = trimmed.trim_end_matches('\\').to_ascii_lowercase();
            if seen.insert(norm) {
                entries.push(trimmed.to_string());
            }
        }
    }
    entries.join(";")
}

#[cfg(windows)]
pub(crate) fn query_windows_registry_path(key: &str) -> Option<String> {
    let out = hidden_command("reg")
        .args(["query", key, "/v", "Path"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(pos) = trimmed.find("REG_EXPAND_SZ") {
            return Some(trimmed[pos + "REG_EXPAND_SZ".len()..].trim().to_string());
        }
        if let Some(pos) = trimmed.find("REG_SZ") {
            return Some(trimmed[pos + "REG_SZ".len()..].trim().to_string());
        }
    }
    None
}

#[cfg(windows)]
pub(crate) fn rebuild_windows_registry_path() -> Option<String> {
    let hklm = query_windows_registry_path(
        r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
    )
    .unwrap_or_default();
    let hkcu = query_windows_registry_path(r"HKCU\Environment").unwrap_or_default();
    if hklm.is_empty() && hkcu.is_empty() {
        return None;
    }
    let current = std::env::var("PATH").unwrap_or_default();
    let merged = merge_and_expand_windows_path(&hklm, &hkcu, &current, |name| {
        std::env::vars()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    });
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// Materialize lightweight, non-destructive Zsh (`ZDOTDIR` proxy), Bash (`--rcfile`), and
/// PowerShell (`init.ps1`) hooks under `<data_dir>/env-sync/`.
/// - Hot path (no dotenv change): pure shell/in-process file read (< 0.1ms, zero fork).
/// - Cold path (dotenv edited): single loopback request to `/_tmate/env.sh` or `/_tmate/env.ps1`.
/// - Preserves every existing user hook (`precmd_functions` / `PROMPT_COMMAND` / `prompt`).
/// - Defines Teammate-pane-only per-launch wrappers for `copilot`, `claude`, `codex`, and `gemini`
///   so manually invoked agents inside a LoginShell pane receive this pane's runner MCP and hooks
///   without ever modifying user rc files or user-global agent configs.
pub fn ensure_shell_env_hooks(data_dir: &Path) -> std::io::Result<ShellEnvHookPaths> {
    let base = data_dir.join("env-sync");
    let zsh_dir = base.join("zsh");
    let bash_dir = base.join("bash");
    let pwsh_dir = base.join("pwsh");
    std::fs::create_dir_all(&zsh_dir)?;
    std::fs::create_dir_all(&bash_dir)?;
    std::fs::create_dir_all(&pwsh_dir)?;

    let sync_fn = r#"__tmate_env_sync() {
  local __g=""
  [ -r "${TMATE_ENV_GEN_FILE:-}" ] && read -r __g < "$TMATE_ENV_GEN_FILE" 2>/dev/null || return 0
  [ -n "$__g" ] && [ "$__g" != "${TMATE_ENV_GEN:-}" ] || return 0
  local __s
  __s="$(curl --noproxy '*' -fsS --max-time 0.5 -H "Authorization: Bearer ${TMATE_ENV_TOKEN:-}" "${TMATE_ENV_URL:-}" 2>/dev/null)" || return 0
  eval "$__s"
  TMATE_ENV_GEN="$__g"
}
"#;

    let posix_agent_wrappers = r#"__tmate_agent_wrap_enabled() {
  [ "${TMATE_NO_AGENT_WRAP:-}" != "1" ] && [ -n "${TMATE_AGENT_WIRING_DIR:-}" ] && [ -n "${TMATE_HOOK_URL:-}" ]
}
unalias copilot claude codex gemini 2>/dev/null || true
copilot() {
  if __tmate_agent_wrap_enabled && [ -d "$TMATE_AGENT_WIRING_DIR/copilot-plugin" ] && [ -r "$TMATE_AGENT_WIRING_DIR/mcp-config.json" ]; then
    COPILOT_HOOK_ALLOW_LOCALHOST=1 COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS=1 command copilot \
      --plugin-dir "$TMATE_AGENT_WIRING_DIR/copilot-plugin" \
      --additional-mcp-config "@$TMATE_AGENT_WIRING_DIR/mcp-config.json" \
      "$@"
  else
    command copilot "$@"
  fi
}
claude() {
  if __tmate_agent_wrap_enabled && [ -r "$TMATE_AGENT_WIRING_DIR/claude-settings.json" ] && [ -r "$TMATE_AGENT_WIRING_DIR/mcp-config.json" ]; then
    if [ -d "$TMATE_AGENT_WIRING_DIR/skills-plugin" ]; then
      set -- --plugin-dir "$TMATE_AGENT_WIRING_DIR/skills-plugin" "$@"
    fi
    command claude \
      --settings "$TMATE_AGENT_WIRING_DIR/claude-settings.json" \
      --mcp-config "$TMATE_AGENT_WIRING_DIR/mcp-config.json" \
      "$@"
  else
    command claude "$@"
  fi
}
codex() {
  if __tmate_agent_wrap_enabled && [ -r "$TMATE_AGENT_WIRING_DIR/codex-args.txt" ]; then
    local __args=() __line=""
    while IFS= read -r __line; do
      [ -n "$__line" ] && __args+=("$__line")
    done < "$TMATE_AGENT_WIRING_DIR/codex-args.txt"
    command codex "${__args[@]}" "$@"
  else
    command codex "$@"
  fi
}
gemini() {
  if __tmate_agent_wrap_enabled && [ -r "$TMATE_AGENT_WIRING_DIR/gemini-settings.json" ]; then
    GEMINI_CLI_SYSTEM_DEFAULTS_PATH="$TMATE_AGENT_WIRING_DIR/gemini-settings.json" command gemini "$@"
  else
    command gemini "$@"
  fi
}
"#;

    std::fs::write(
        zsh_dir.join(".zshenv"),
        "__tmate_orig=\"${TMATE_ORIG_ZDOTDIR:-$HOME}\"\n[ -r \"$__tmate_orig/.zshenv\" ] && source \"$__tmate_orig/.zshenv\"\n",
    )?;
    std::fs::write(
        zsh_dir.join(".zprofile"),
        "__tmate_orig=\"${TMATE_ORIG_ZDOTDIR:-$HOME}\"\n[ -r \"$__tmate_orig/.zprofile\" ] && source \"$__tmate_orig/.zprofile\"\n",
    )?;
    std::fs::write(
        zsh_dir.join(".zshrc"),
        format!(
            "__tmate_orig=\"${{TMATE_ORIG_ZDOTDIR:-$HOME}}\"\n\
if [ -n \"${{TMATE_ORIG_ZDOTDIR:-}}\" ]; then\n  export ZDOTDIR=\"$TMATE_ORIG_ZDOTDIR\"\nelse\n  unset ZDOTDIR\nfi\n\
[ -r \"$__tmate_orig/.zshrc\" ] && source \"$__tmate_orig/.zshrc\"\n\
{sync_fn}\
{posix_agent_wrappers}\
autoload -Uz add-zsh-hook 2>/dev/null && add-zsh-hook precmd __tmate_env_sync\n\
unset __tmate_orig\n"
        ),
    )?;
    std::fs::write(
        zsh_dir.join(".zlogin"),
        "__tmate_orig=\"${TMATE_ORIG_ZDOTDIR:-$HOME}\"\n[ -r \"$__tmate_orig/.zlogin\" ] && source \"$__tmate_orig/.zlogin\"\n",
    )?;

    let bash_init = bash_dir.join("init.sh");
    std::fs::write(
        &bash_init,
        format!(
            "[ -r /etc/profile ] && source /etc/profile\n\
if [ -r \"$HOME/.bash_profile\" ]; then\n  source \"$HOME/.bash_profile\"\n\
elif [ -r \"$HOME/.bash_login\" ]; then\n  source \"$HOME/.bash_login\"\n\
elif [ -r \"$HOME/.profile\" ]; then\n  source \"$HOME/.profile\"\n\
elif [ -r \"$HOME/.bashrc\" ]; then\n  source \"$HOME/.bashrc\"\n\
fi\n\
{sync_fn}\
{posix_agent_wrappers}\
if [[ \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" == \"declare -a\"* ]]; then\n  PROMPT_COMMAND+=(__tmate_env_sync)\n\
elif [ -n \"${{PROMPT_COMMAND:-}}\" ]; then\n  PROMPT_COMMAND=\"__tmate_env_sync; ${{PROMPT_COMMAND}}\"\n\
else\n  PROMPT_COMMAND=\"__tmate_env_sync\"\n\
fi\n"
        ),
    )?;

    let pwsh_init = pwsh_dir.join("init.ps1");
    std::fs::write(
        &pwsh_init,
        r#"function global:__tmate_env_sync {
    if (-not $env:TMATE_ENV_GEN_FILE -or -not (Test-Path -LiteralPath $env:TMATE_ENV_GEN_FILE)) { return }
    try {
        $g = [System.IO.File]::ReadAllText($env:TMATE_ENV_GEN_FILE).Trim()
        if (-not $g -or $g -eq $env:TMATE_ENV_GEN) { return }
        if (-not $env:TMATE_ENV_URL) { return }
        $req = [System.Net.HttpWebRequest]::Create($env:TMATE_ENV_URL)
        $req.Method = 'GET'
        $req.Timeout = 500
        $req.Proxy = $null
        if ($env:TMATE_ENV_TOKEN) {
            $req.Headers.Add('Authorization', "Bearer $($env:TMATE_ENV_TOKEN)")
        }
        $resp = $req.GetResponse()
        try {
            $sr = New-Object System.IO.StreamReader($resp.GetResponseStream())
            $script = $sr.ReadToEnd()
            $sr.Close()
        } finally {
            $resp.Close()
        }
        if ($script) {
            Invoke-Expression $script
        }
        $env:TMATE_ENV_GEN = $g
    } catch {
        # Best-effort live refresh; never disrupt the user's prompt.
    }
}
function global:__tmate_resolve_real_bin([string]$Name) {
    $bin = Get-Command -Name $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $bin) {
        $bin = Get-Command -Name $Name -CommandType ExternalScript -ErrorAction SilentlyContinue | Select-Object -First 1
    }
    return $bin
}
function global:__tmate_agent_wrap_enabled {
    return ($env:TMATE_NO_AGENT_WRAP -ne '1') -and (-not [string]::IsNullOrEmpty($env:TMATE_AGENT_WIRING_DIR)) -and (-not [string]::IsNullOrEmpty($env:TMATE_HOOK_URL))
}
function global:copilot {
    $bin = __tmate_resolve_real_bin 'copilot'
    if (-not $bin) { Write-Error "copilot: command not found"; return }
    if (__tmate_agent_wrap_enabled) {
        $pluginDir = Join-Path $env:TMATE_AGENT_WIRING_DIR 'copilot-plugin'
        $mcpPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'mcp-config.json'
        if ((Test-Path -LiteralPath $pluginDir -PathType Container) -and (Test-Path -LiteralPath $mcpPath -PathType Leaf)) {
            $prevLocal = $env:COPILOT_HOOK_ALLOW_LOCALHOST
            $prevAuth = $env:COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS
            $env:COPILOT_HOOK_ALLOW_LOCALHOST = '1'
            $env:COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS = '1'
            try {
                & $bin.Source '--plugin-dir' $pluginDir '--additional-mcp-config' "@$mcpPath" @args
            } finally {
                if ($null -eq $prevLocal) { Remove-Item Env:COPILOT_HOOK_ALLOW_LOCALHOST -ErrorAction SilentlyContinue } else { $env:COPILOT_HOOK_ALLOW_LOCALHOST = $prevLocal }
                if ($null -eq $prevAuth) { Remove-Item Env:COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS -ErrorAction SilentlyContinue } else { $env:COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS = $prevAuth }
            }
            return
        }
    }
    & $bin.Source @args
}
function global:claude {
    $bin = __tmate_resolve_real_bin 'claude'
    if (-not $bin) { Write-Error "claude: command not found"; return }
    if (__tmate_agent_wrap_enabled) {
        $settingsPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'claude-settings.json'
        $mcpPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'mcp-config.json'
        if ((Test-Path -LiteralPath $settingsPath -PathType Leaf) -and (Test-Path -LiteralPath $mcpPath -PathType Leaf)) {
            $skillsDir = Join-Path $env:TMATE_AGENT_WIRING_DIR 'skills-plugin'
            $skillArgs = @()
            if (Test-Path -LiteralPath $skillsDir -PathType Container) { $skillArgs = @('--plugin-dir', $skillsDir) }
            & $bin.Source '--settings' $settingsPath '--mcp-config' $mcpPath @skillArgs @args
            return
        }
    }
    & $bin.Source @args
}
function global:codex {
    $bin = __tmate_resolve_real_bin 'codex'
    if (-not $bin) { Write-Error "codex: command not found"; return }
    if (__tmate_agent_wrap_enabled) {
        $argsPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'codex-args.txt'
        if (Test-Path -LiteralPath $argsPath -PathType Leaf) {
            $prefix = [System.IO.File]::ReadAllLines($argsPath) | Where-Object { -not [string]::IsNullOrEmpty($_) }
            & $bin.Source @prefix @args
            return
        }
    }
    & $bin.Source @args
}
function global:gemini {
    $bin = __tmate_resolve_real_bin 'gemini'
    if (-not $bin) { Write-Error "gemini: command not found"; return }
    if (__tmate_agent_wrap_enabled) {
        $settingsPath = Join-Path $env:TMATE_AGENT_WIRING_DIR 'gemini-settings.json'
        if (Test-Path -LiteralPath $settingsPath -PathType Leaf) {
            $prev = $env:GEMINI_CLI_SYSTEM_DEFAULTS_PATH
            $env:GEMINI_CLI_SYSTEM_DEFAULTS_PATH = $settingsPath
            try {
                & $bin.Source @args
            } finally {
                if ($null -eq $prev) { Remove-Item Env:GEMINI_CLI_SYSTEM_DEFAULTS_PATH -ErrorAction SilentlyContinue } else { $env:GEMINI_CLI_SYSTEM_DEFAULTS_PATH = $prev }
            }
            return
        }
    }
    & $bin.Source @args
}
function global:__tmate_ssh_args([object[]]$Argv) {
    $cfg = $env:TMATE_SSH_CONFIG
    if ([string]::IsNullOrEmpty($cfg) -or -not (Test-Path -LiteralPath $cfg -PathType Leaf)) { return ,$Argv }
    foreach ($a in $Argv) { if ("$a" -clike '-F*') { return ,$Argv } }
    return ,(@('-F', $cfg) + $Argv)
}
function global:ssh {
    $bin = __tmate_resolve_real_bin 'ssh'
    if (-not $bin) { Write-Error "ssh: command not found"; return }
    $a = __tmate_ssh_args $args
    if ($MyInvocation.ExpectingInput) { $input | & $bin.Source @a } else { & $bin.Source @a }
}
function global:scp {
    $bin = __tmate_resolve_real_bin 'scp'
    if (-not $bin) { Write-Error "scp: command not found"; return }
    $a = __tmate_ssh_args $args
    if ($MyInvocation.ExpectingInput) { $input | & $bin.Source @a } else { & $bin.Source @a }
}
function global:sftp {
    $bin = __tmate_resolve_real_bin 'sftp'
    if (-not $bin) { Write-Error "sftp: command not found"; return }
    $a = __tmate_ssh_args $args
    if ($MyInvocation.ExpectingInput) { $input | & $bin.Source @a } else { & $bin.Source @a }
}
$global:__tmate_env_prev_prompt = $function:prompt
function global:prompt {
    __tmate_env_sync
    if ($global:__tmate_env_prev_prompt) {
        & $global:__tmate_env_prev_prompt
    } else {
        "PS $($executionContext.SessionState.Path.CurrentLocation)> "
    }
}
"#,
    )?;

    Ok(ShellEnvHookPaths {
        zsh_dir,
        bash_init,
        pwsh_init,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_detached_runner_pending(
    runner_bin: &Path,
    runner_id: &str,
    pane_id: &str,
    endpoint: &str,
    descriptor_path: &Path,
    working_dir: &Path,
    cols: u16,
    rows: u16,
) -> std::io::Result<Option<u32>> {
    let mut cmd = std::process::Command::new(runner_bin);
    cmd.arg("--runner-id")
        .arg(runner_id)
        .arg("--pane-id")
        .arg(pane_id)
        .arg("--endpoint")
        .arg(endpoint)
        .arg("--descriptor")
        .arg(descriptor_path)
        .arg("--cwd")
        .arg(working_dir)
        .arg("--cols")
        .arg(cols.to_string())
        .arg("--rows")
        .arg(rows.to_string());
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach into its own session and double-fork so `tmated` stop/upgrade never sends
        // SIGHUP/SIGTERM to runners and exited runners never linger as `<defunct>` zombies.
        unsafe {
            cmd.pre_exec(|| {
                if libc_setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                match libc_fork() {
                    -1 => Err(std::io::Error::last_os_error()),
                    0 => Ok(()),
                    _ => libc_exit_immediate(0),
                }
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        tmate_protocol::platform::clear_windows_std_handle_inheritance();
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    }

    #[cfg(unix)]
    {
        // The double fork leaves no pid of the real runner to report.
        let mut child = cmd.spawn()?;
        let _ = child.wait();
        Ok(None)
    }
    #[cfg(not(unix))]
    {
        Ok(Some(cmd.spawn()?.id()))
    }
}

/// Hands free heap pages back to the OS after a large transient allocation burst.
///
/// glibc keeps up to `8 × cores` malloc arenas and never shrinks one below its peak on its own,
/// so a long-running daemon's RSS otherwise stays at the sum of every worker thread's worst
/// moment. Other allocators/platforms already return memory and make this a no-op.
pub(crate) fn release_free_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        unsafe {
            malloc_trim(0);
        }
    }
}

#[cfg(unix)]
pub(crate) fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}

#[cfg(unix)]
fn libc_fork() -> i32 {
    unsafe extern "C" {
        fn fork() -> i32;
    }
    unsafe { fork() }
}

#[cfg(unix)]
fn libc_exit_immediate(code: i32) -> ! {
    unsafe extern "C" {
        fn _exit(status: i32) -> !;
    }
    unsafe { _exit(code) }
}
