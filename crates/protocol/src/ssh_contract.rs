//! Frozen Epoch 1 SSH / CLI contract constants, schemas, and pure path helpers.
//!
//! This module records the exact Epoch 1 (`v0.4.0`) install paths, data/config directory
//! layout, Local IPC endpoint names, Mesh port & mTLS certificate locations, `tmated --build-info`
//! JSON schema, and CLI exit codes. All path/endpoint functions accept explicit `os` and base
//! directory strings so Linux CI can verify both Linux and Windows contract outputs.
//!
//! Scope boundary: freezes FORMATS, PATHS, COMMANDS, and EXIT CODES only — NOT trust
//! semantics. Current `paired => full trust / transitive peer discovery` behaviour is not part
//! of this contract and may be narrowed later via L3 capabilities; additional attestations
//! (e.g. user-signed node attestations) may be exchanged post-handshake at L3 without altering
//! the L0 node cert format.
//!
//! Compatibility policy: additive-only within the Epoch 1 L0 compatibility window
//! (>= 12 months or >= 2 minor releases, whichever is longer). Any future change must carry a
//! `// COMPAT(sunset: v0.x.0, scope: l0, reason: ...)` tag and update the golden snapshots under
//! `crates/protocol/snapshots/ssh/`.

use serde::{Deserialize, Serialize};

/// Target OS family for pure cross-platform contract evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContractOs {
    Linux,
    Windows,
}

impl ContractOs {
    pub const fn current() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(windows))]
        {
            Self::Linux
        }
    }
}

/// Canonical `tmated` / `tmate-runner` / `tmate` / `tmate-desktop` binary names for `os`.
pub const fn binary_names(os: ContractOs) -> &'static [&'static str] {
    match os {
        ContractOs::Linux => &["tmated", "tmate-runner", "tmate", "tmate-desktop"],
        ContractOs::Windows => &[
            "tmated.exe",
            "tmate-runner.exe",
            "tmate.exe",
            "tmate-desktop.exe",
        ],
    }
}

/// Default per-user binary installation directory for `os`.
///
/// - Linux: `<home>/.local/bin`
/// - Windows (`ssh-bootstrap`): `<local_app_data>\tmate\bin`
pub fn default_install_dir(os: ContractOs, base_dir: &str) -> String {
    match os {
        ContractOs::Linux => format!("{}/.local/bin", base_dir.trim_end_matches('/')),
        ContractOs::Windows => format!(r"{}\tmate\bin", base_dir.trim_end_matches('\\')),
    }
}

/// Naming convention for preserved pre-upgrade rollback binaries (`<binary>.prev`).
pub fn prev_binary_name(binary_name: &str) -> String {
    format!("{binary_name}.prev")
}

/// Default data directory under the OS local data root (`$XDG_DATA_HOME` / `~/.local/share` on
/// Linux, `%LOCALAPPDATA%` on Windows).
pub fn default_data_dir(os: ContractOs, data_local_root: &str, sandbox_mode: bool) -> String {
    let leaf = if sandbox_mode {
        "tmate-sandbox"
    } else {
        "tmate"
    };
    match os {
        ContractOs::Linux => format!("{}/{leaf}", data_local_root.trim_end_matches('/')),
        ContractOs::Windows => format!(r"{}\{leaf}", data_local_root.trim_end_matches('\\')),
    }
}

/// Default configuration directory under the OS config root (`$XDG_CONFIG_HOME` / `~/.config` on
/// Linux, `%APPDATA%` on Windows).
pub fn default_config_dir(os: ContractOs, config_root: &str, sandbox_mode: bool) -> String {
    let leaf = if sandbox_mode {
        "tmate-sandbox"
    } else {
        "tmate"
    };
    match os {
        ContractOs::Linux => format!("{}/{leaf}", config_root.trim_end_matches('/')),
        ContractOs::Windows => format!(r"{}\{leaf}", config_root.trim_end_matches('\\')),
    }
}

/// FNV-1a 64-bit hash used to derive deterministic Windows sandbox named-pipe names from `data_dir`.
pub fn windows_sandbox_pipe_hash(data_dir: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data_dir.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Local IPC endpoint name for `tmated` given `os`, `data_dir`, and `sandbox_mode`.
///
/// - Linux (prod & sandbox): `<data_dir>/tmated.sock`
/// - Windows (prod): `\\.\pipe\tmated`
/// - Windows (sandbox): `\\.\pipe\tmated-sandbox-<fnv1a64(data_dir):016x>`
pub fn ipc_endpoint_name(os: ContractOs, data_dir: &str, sandbox_mode: bool) -> String {
    match os {
        ContractOs::Linux => format!("{}/tmated.sock", data_dir.trim_end_matches('/')),
        ContractOs::Windows => {
            if sandbox_mode {
                let h = windows_sandbox_pipe_hash(data_dir);
                format!(r"\\.\pipe\tmated-sandbox-{h:016x}")
            } else {
                r"\\.\pipe\tmated".to_string()
            }
        }
    }
}

/// Local IPC endpoint name for a detached `tmate-runner` instance.
///
/// - Linux: `<data_dir>/runners/<runner_id>.sock`
/// - Windows: `\\.\pipe\tmate-runner-<runner_id>`
pub fn runner_ipc_endpoint_name(os: ContractOs, data_dir: &str, runner_id: &str) -> String {
    match os {
        ContractOs::Linux => format!(
            "{}/runners/{runner_id}.sock",
            data_dir.trim_end_matches('/')
        ),
        ContractOs::Windows => format!(r"\\.\pipe\tmate-runner-{runner_id}"),
    }
}

// ---------------------------------------------------------------------------
// Data & Config Directory Layout Constants
// ---------------------------------------------------------------------------

pub const DB_FILENAME: &str = "tmated.db";
pub const MEMORY_DB_FILENAME: &str = "memory.db";
pub const LOCK_FILENAME: &str = "tmated.lock";
pub const LOG_FILENAME: &str = "tmated.log";
pub const SOCKET_FILENAME: &str = "tmated.sock";
pub const RUNNERS_DIRNAME: &str = "runners";
pub const IDENTITY_DIRNAME: &str = "identity";
pub const NODE_CERT_FILENAME: &str = "node.crt.pem";
pub const NODE_KEY_FILENAME: &str = "node.key.pem";
pub const ARTIFACTS_DIRNAME: &str = "artifacts";
pub const ARTIFACTS_SUMS_FILENAME: &str = "SHA256SUMS";
pub const OTA_STAGE_DIRNAME: &str = "ota-stage";
pub const SCP_STAGE_DIRNAME: &str = ".tmate-scp-stage";
pub const BACKUPS_DIRNAME: &str = "backups";
pub const PRE_UPGRADE_BACKUP_PREFIX: &str = "tmated-pre-upgrade-";
pub const BOOT_GUARD_FILENAME: &str = "boot-guard.json";
pub const UPGRADE_RESULT_FILENAME: &str = "upgrade-result.json";
pub const DAEMON_READY_FILENAME: &str = "daemon-ready.json";
pub const AGENT_HOOKS_DIRNAME: &str = "agent-hooks";
pub const ENV_SYNC_GEN_REL: &str = "env-sync/gen";
pub const SERVERS_TOML_FILENAME: &str = "servers.toml";

// ---------------------------------------------------------------------------
// Mesh Network & mTLS Constants
// ---------------------------------------------------------------------------

pub const DEFAULT_MESH_PORT: u16 = 9876;
pub const DEFAULT_MESH_LISTEN_ADDR: &str = "0.0.0.0:9876";
pub const SANDBOX_MESH_LISTEN_ADDR: &str = "127.0.0.1:0";
pub const MESH_TLS_SNI: &str = "tmate.mesh.local";

/// Machine-readable JSON schema emitted by `tmated --build-info`.
///
/// Required fields (guaranteed present in all Epoch 1 builds): `app_version`, `epoch`,
/// `l0_version`, `protocol_version`, `storage_schema`. Future fields must be additive and
/// optional (`#[serde(default)]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonBuildInfoJson {
    pub app_version: String,
    pub epoch: u32,
    pub l0_version: u32,
    pub protocol_version: u32,
    pub storage_schema: i64,
}

/// Frozen `tmate` CLI process exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliExitCode {
    /// Command completed normally.
    Success = 0,
    /// Unhandled command / transport / remote RPC error (default `anyhow::Result` exit).
    GeneralError = 1,
    /// Local `tmated` protocol mismatch, L0 range incompatibility, or foreign epoch (`tmate status`).
    ProtocolMismatch = 2,
}

impl CliExitCode {
    pub const fn code(self) -> i32 {
        self as i32
    }
}
